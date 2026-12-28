use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
};

pub const NS: u64 = 1_000_000_000;
pub const MAX_RECORDS: usize = 8_000_000;

pub fn check(ok: bool, reason: &'static str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, reason))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Mode {
    Queued,
    Bounded,
    Capacity,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub path: String,
    pub request: String,
    pub response: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub mode: Mode,
    pub lanes: usize,
    pub workers: usize,
    pub seconds: u64,
    pub warmup_ms: u64,
    pub rate: u64,
    pub burst: u64,
    pub deadline_us: u64,
    pub routes: Vec<Fixture>,
    pub seed: u64,
}

impl Plan {
    pub fn validate(&self) -> io::Result<()> {
        check(
            (1..=512).contains(&self.lanes) && (1..=64).contains(&self.workers),
            "lane or worker limit",
        )?;
        check(
            (1..=120).contains(&self.seconds) && self.warmup_ms <= 30_000,
            "window limit",
        )?;
        check(
            (1..=10_000_000).contains(&self.deadline_us),
            "invalid deadline",
        )?;
        check(
            (1..=16).contains(&self.routes.len()),
            "missing or excessive routes",
        )?;
        for r in &self.routes {
            check(
                r.path.starts_with('/')
                    && r.path.len() <= 128
                    && r.path
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b)),
                "invalid request path",
            )?;
            check(
                r.request.len() <= 65_536 && r.response.len() <= 65_536,
                "body limit",
            )?;
        }
        check((1..=512).contains(&self.burst), "invalid burst")?;
        if self.mode == Mode::Capacity {
            check(
                self.rate == 0 && self.burst == 1,
                "capacity has no scheduled rate",
            )?;
        } else {
            check(
                (1..=250_000).contains(&self.rate)
                    && self.rate * self.seconds <= MAX_RECORDS as u64
                    && self.rate * self.seconds >= self.lanes as u64
                    && self.burst <= self.rate,
                "arrival limits",
            )?;
        }
        Ok(())
    }

    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(serde_json::to_vec(self).expect("serializable plan")).into()
    }

    /// Each consecutive group is due together. Integer arithmetic prevents cumulative drift.
    pub fn due(&self, index: u64) -> u64 {
        index / self.burst * self.burst * NS / self.rate
    }
    pub fn duration(&self) -> u64 {
        self.seconds * NS
    }
    pub fn route(&self, index: u64) -> &Fixture {
        &self.routes[(index.wrapping_add(self.seed) % self.routes.len() as u64) as usize]
    }
}

pub fn validate_target(source: Ipv4Addr, target: SocketAddrV4) -> io::Result<()> {
    let lambda = std::env::var_os("AWS_LAMBDA_FUNCTION_NAME").is_some()
        && std::env::var("CRUSH_TARGET").ok().as_deref() == Some(&target.ip().to_string())
        && target.port() == 17831;
    check_addresses(source, target, lambda)
}

fn check_addresses(source: Ipv4Addr, target: SocketAddrV4, lambda: bool) -> io::Result<()> {
    // The route inside the Lambda sandbox can originate on a link-local
    // adapter. The controller separately reconciles the VPC-side ENIs.
    check(
        (source.is_private() || (lambda && source.is_link_local()))
            && target.ip().is_private()
            && source != *target.ip()
            && target.port() >= 1024,
        "require an allowed source, distinct private IPv4 target and a non-system port",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn example() -> Plan {
        Plan {
            mode: Mode::Queued,
            lanes: 2,
            workers: 1,
            rate: 10,
            seconds: 2,
            warmup_ms: 10,
            burst: 1,
            deadline_us: 1000,
            seed: 0,
            routes: vec![Fixture {
                path: "/fork".into(),
                request: "{}".into(),
                response: "ok".into(),
            }],
        }
    }

    #[test]
    fn schedule_has_exact_counts_and_no_drift() {
        for rate in [7, 1000, 48000, 125000] {
            for burst in [1, 2, 7] {
                let p = Plan {
                    rate,
                    burst,
                    ..example()
                };
                p.validate().unwrap();
                for i in 0..rate * p.seconds {
                    assert_eq!(
                        p.due(i),
                        ((i - i % burst) as u128 * NS as u128 / rate as u128) as u64
                    );
                    assert!(p.due(i) < p.duration());
                }
            }
        }
    }

    #[test]
    fn local_or_public_targets_are_rejected() {
        let source = "10.1.2.3".parse().unwrap();
        for addr in [
            "127.0.0.1:1234",
            "10.1.2.3:8080",
            "192.0.2.1:1234",
            "10.1.2.4:80",
        ] {
            assert!(validate_target(source, addr.parse().unwrap()).is_err());
        }
        assert!(validate_target(source, "10.1.2.4:8080".parse().unwrap()).is_ok());
        let local = "169.254.76.1".parse().unwrap();
        let target = "10.1.2.4:17831".parse().unwrap();
        assert!(check_addresses(local, target, false).is_err());
        assert!(check_addresses(local, target, true).is_ok());
        assert!(check_addresses(local, "169.254.169.254:17831".parse().unwrap(), true).is_err());
    }

    #[test]
    fn invalid_plan() {
        let mut p = example();
        p.routes[0].path.push_str("\r\n");
        assert!(p.validate().is_err());
        assert!(
            Plan {
                rate: 0,
                ..example()
            }
            .validate()
            .is_err()
        );
        assert!(
            Plan {
                seconds: 121,
                ..example()
            }
            .validate()
            .is_err()
        );
    }
}

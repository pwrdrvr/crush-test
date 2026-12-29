use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
};
#[path = "payload.rs"]
mod payload;
pub use payload::Body;
pub type Variables = payload::Variables;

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

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Sequence {
    #[default]
    Echo,
    Send,
    None,
}

fn echo(v: &Sequence) -> bool {
    *v == Sequence::Echo
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub path: String,
    pub request: Body,
    pub response: Body,
    // Keep legacy profiles byte-for-byte stable when serializing for hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_status: Option<u16>,
    #[serde(default, skip_serializing_if = "echo")]
    pub sequence: Sequence,
}

fn authority(s: &str) -> bool {
    let (name, port) = if let Some((host, port)) = s.rsplit_once(':') {
        (host, Some(port))
    } else {
        (s, None)
    };
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && port.is_none_or(|s| {
            (1..=5).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_digit())
                && s.parse::<u16>().is_ok_and(|v| v > 0)
        })
}

impl Fixture {
    // Before configurable HTTP profiles, distinct text fixtures on the
    // same path were aggregated under that path. Keep this exception
    // confined to the exact historical wire contract during replay.
    fn legacy(&self) -> bool {
        self.name.is_none()
            && self.method.is_none()
            && self.host.is_none()
            && self.content_type.is_none()
            && self.expected_status.is_none()
            && self.sequence == Sequence::Echo
            && self.path.len() <= 128
            && self
                .path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b))
            && matches!(&self.request, Body::Text(s) if s.len() <= 65_536)
            && matches!(&self.response, Body::Text(s) if s.len() <= 65_536)
    }

    pub fn key(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.path)
    }
    pub fn method(&self) -> &str {
        self.method.as_deref().unwrap_or("POST")
    }
    pub fn status(&self) -> u16 {
        self.expected_status.unwrap_or(200)
    }
    pub fn bodyless(&self) -> bool {
        self.method() == "HEAD" || matches!(self.status(), 204 | 205 | 304)
    }

    fn validate(&self) -> io::Result<()> {
        check(
            self.path.starts_with('/')
                && self.path.len() <= 2048
                && self
                    .path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/-_.~?&=+%:@".contains(&b)),
            "invalid HTTP request target",
        )?;
        if let Some(name) = &self.name {
            check(
                (1..=64).contains(&name.len())
                    && name.as_bytes()[0].is_ascii_alphanumeric()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "invalid route name",
            )?;
        }
        check(
            matches!(
                self.method(),
                "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "PATCH" | "OPTIONS"
            ),
            "unsupported HTTP method",
        )?;
        check(
            self.host.as_deref().is_none_or(authority),
            "invalid HTTP Host",
        )?;
        check(
            self.content_type.as_deref().is_none_or(|s| {
                (1..=255).contains(&s.len())
                    && s.trim() == s
                    && s.contains('/')
                    && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            }),
            "invalid content type",
        )?;
        check(
            (200..=599).contains(&self.status()),
            "unsupported expected status",
        )?;
        check(
            !self.bodyless() || self.response.bound() == 0,
            "expected an empty response",
        )?;
        check(
            self.method() != "HEAD" || self.request.bound() == 0,
            "HEAD cannot carry a request body",
        )?;
        check(
            self.request.bound() <= 1 << 20 && self.response.bound() <= 1 << 20,
            "body limit",
        )
    }
}

impl Default for Body {
    fn default() -> Self {
        Self::Text(String::new())
    }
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
        self.validate_inner(false)
    }

    pub fn validate_replay(&self) -> io::Result<()> {
        self.validate_inner(self.legacy_routes())
    }

    pub(crate) fn legacy_routes(&self) -> bool {
        self.routes.iter().all(Fixture::legacy)
    }

    fn validate_inner(&self, legacy: bool) -> io::Result<()> {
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
        let mut keys = std::collections::BTreeMap::new();
        for r in &self.routes {
            r.validate()?;
            if let Some(old) = keys.insert(r.key(), r) {
                check(legacy || old == r, "ambiguous route, use distinct names")?;
            }
        }
        let request = self.routes.iter().map(|r| r.request.bound()).max().unwrap();
        let dynamic = self
            .routes
            .iter()
            .filter(|r| r.response.bytes().is_none())
            .map(|r| r.response.bound())
            .max()
            .unwrap_or(0);
        check(
            (request + self.max_response() + dynamic) * self.lanes <= 256 << 20,
            "lane payload memory limit",
        )?;
        check(
            legacy || serde_json::to_vec(self)?.len() <= 12 << 20,
            "profile exceeds wire limit",
        )?;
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

    pub fn max_response(&self) -> usize {
        self.routes
            .iter()
            .map(|r| r.response.bound())
            .max()
            .unwrap_or(0)
    }

    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(serde_json::to_vec(self).expect("serializable plan")).into()
    }

    pub fn hash_hex(&self) -> String {
        format!("{:x}", sha2::digest::Output::<Sha256>::from(self.hash()))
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
                ..Fixture::default()
            }],
        }
    }

    #[test]
    fn host_port_is_bounded_before_numeric_parsing() {
        for port in ["1", "00080", "65535"] {
            assert!(authority(&format!("app.example:{port}")));
        }
        for port in ["", "00000", "65536", "+80", "000080"] {
            assert!(!authority(&format!("app.example:{port}")));
        }
        let mut p = example();
        p.lanes = 512;
        p.rate = 512;
        p.routes[0].host = Some(format!("app.example:{}1", "0".repeat(1 << 20)));
        assert!(p.validate().is_err());
        assert!(p.validate_replay().is_err());
    }

    #[test]
    fn route_contracts_and_byte_counts() -> io::Result<()> {
        let p: Plan = serde_json::from_str(include_str!("../profiles/mixed.json"))?;
        p.validate()?;
        assert_eq!(p.routes[1].request.bytes().unwrap(), &[0, 255, 128]);
        for index in [0, 1, 9, 10, 31, 32, 33, 319, 320, 9999, u64::MAX] {
            let vars = Variables::arrival(index, p.lanes);
            let mut data = vec![];
            let body = &p.routes[0].response;
            body.append(&mut data, vars);
            let expected = format!(
                r#"{{"lane":{},"seq":{},"id":{index}}}"#,
                index % 32,
                index / 32
            );
            assert_eq!(expected.as_bytes(), data);
            assert_eq!(data.len(), body.len_at(vars));
            assert!(data.len() <= body.bound());
        }
        let mut repeated = p.clone();
        repeated.routes.push(p.routes[0].clone());
        repeated.validate()?;
        repeated.routes[3].expected_status = Some(409);
        assert!(repeated.validate().is_err());
        let input = serde_json::to_value(&p)?;
        for (key, bad) in [
            ("request", serde_json::json!({"template":"${bad}"})),
            ("request", serde_json::json!({"template":"${index"})),
            ("response", serde_json::json!({"base64":"***"})),
            (
                "request",
                serde_json::json!({"base64":"YQ==","template":"x"}),
            ),
            ("name", serde_json::json!("=SUM(1)")),
            ("path", serde_json::json!("/foo HTTP/1.1\r\n")),
            ("host", serde_json::json!("example.com\r\nX: injected")),
            ("host", serde_json::json!("a:99999")),
            (
                "content_type",
                serde_json::json!("text/plain\nOther: hello"),
            ),
            ("method", serde_json::json!("CONNECT")),
            ("expected_status", serde_json::json!(101)),
            ("expected_status", serde_json::json!(204)),
            ("sequence", serde_json::json!("typo")),
        ] {
            let mut edited = input.clone();
            edited["routes"][0][key] = bad;
            if let Ok(plan) = serde_json::from_value::<Plan>(edited) {
                assert!(plan.validate().is_err(), "accepted {key}");
            }
        }
        Ok(())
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

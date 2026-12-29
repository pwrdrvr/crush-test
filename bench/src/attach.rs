//! Wire protocol shared by the two independently installed endpoints.
//! A session owns only an abstract socket and this process. It cannot start,
//! stop or reconfigure the application or write to the server filesystem.
use crate::{host, measurement::Measurement, procfs::Monitor};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::net::UnixListener,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub schema: u8,
    pub run: String,
    pub source: Ipv4Addr,
    pub target: SocketAddrV4,
    pub until_ms: u64,
    #[serde(default)]
    pub measurement: Option<Measurement>,
    #[serde(default)]
    pub calibration_port: Option<u16>,
}

pub struct Session {
    pub hello: Hello,
    pub device: String,
    pub monitor: Option<Monitor>,
    _exclusive: UnixListener,
}

pub fn read<T: serde::de::DeserializeOwned>() -> Result<T> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(16 * 1024 * 1024)
        .read_until(b'\n', &mut bytes)?;
    ensure!(
        bytes.last() == Some(&b'\n'),
        "missing or oversized control message"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn barrier(expected: &str) -> Result<()> {
    let mut command = String::new();
    io::stdin().lock().take(32).read_line(&mut command)?;
    ensure!(
        command.trim_end() == expected,
        "expected {expected} barrier"
    );
    Ok(())
}

pub fn send(msg: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{msg}")?;
    Ok(out.flush()?)
}

#[cfg(target_os = "linux")]
fn lock(name: &[u8]) -> Result<UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
    UnixListener::bind_addr(&addr).context("another session already holds this guest")
}

#[cfg(not(target_os = "linux"))]
fn lock(_: &[u8]) -> Result<UnixListener> {
    anyhow::bail!("attached endpoints require Linux")
}

impl Session {
    pub fn open(generator: bool) -> Result<Self> {
        let exclusive = lock(b"crush-test.whole-guest")?;
        // SAFETY: only the single-use agent process is affected. Lost control
        // streams or a stalled peer cannot keep the guest locked indefinitely.
        unsafe {
            libc::alarm(30);
        }
        let hello: Hello = read()?;
        ensure!(
            matches!(hello.schema, 1 | 2)
                && (hello.measurement.is_none() || (!generator && hello.schema == 2))
                && hello.calibration_port.is_none_or(|p| hello.schema == 2
                    && p >= 1024
                    && p != hello.target.port()
                    && hello.measurement.is_none()
                    && hello.run.len() == 36)
                && !hello.run.is_empty()
                && hello.source.is_private()
                && hello.target.ip().is_private()
                && hello.target.port() >= 1024
                && hello.source != *hello.target.ip(),
            "invalid attachment"
        );
        let remaining = hello.until_ms.saturating_sub(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?,
        );
        ensure!(remaining >= 5000, "expired reservation or clock skew");
        // SAFETY: cap the entire session including warmup, drain and checkpoint.
        unsafe {
            libc::alarm((remaining / 1000).min(900) as u32);
        }
        let mut identity = host::identity()?;
        let (local, other) = if generator {
            (hello.source, *hello.target.ip())
        } else {
            (*hello.target.ip(), hello.source)
        };
        ensure!(
            identity["addrs"].get(other.to_string()).is_none(),
            "both addresses belong to this host"
        );
        let device = identity["addrs"][local.to_string()]
            .as_str()
            .context("address not on guest")?
            .to_owned();
        identity["arch"] = json!(std::env::consts::ARCH);
        identity["sha256"] = json!(host::sha(Path::new("/proc/self/exe"))?);
        identity["zone"] = fs::read("/run/cloud-init/instance-data.json")
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .and_then(|data| data["v1"]["availability_zone"].as_str().map(|s| json!(s)))
            .unwrap_or_default();
        let mut ready = json!({"stage":"ready","schema":hello.schema,"run":hello.run,
            "role":if generator {"generator"}else{"target"},"host":identity});
        let mut monitor = None;
        if generator {
            host::reserve_descriptors()?;
        } else if hello.calibration_port.is_none() {
            let mut sockets = crate::attach::sockets(hello.target)?;
            ensure!(
                sockets.ipv4_ready(hello.target.port())? && sockets.peers.is_empty(),
                "target must be listening and idle"
            );
            if let Some(spec) = &hello.measurement {
                let pinned = Monitor::open(spec)?;
                ready["listeners"] = json!(sockets.listeners);
                ready["sample"] = json!(pinned.sample(sockets.listeners)?);
                monitor = Some(pinned);
            }
        }
        send(ready)?;
        Ok(Self {
            hello,
            device,
            monitor,
            _exclusive: exclusive,
        })
    }
}

#[derive(Default)]
pub struct Sockets {
    listeners: std::collections::BTreeSet<u64>,
    wildcard_v6: std::collections::BTreeSet<u64>,
    pub peers: std::collections::BTreeMap<SocketAddrV4, u64>,
}

// procfs encodes addresses as native-endian 32-bit words. Include dual-stack
// listeners and IPv4-mapped peers. Any other established client disqualifies
// the dedicated measurement port.
fn address(s: &str) -> Result<(std::net::IpAddr, u16)> {
    let (ip, port) = s.split_once(':').context("missing TCP port")?;
    ensure!(ip.is_ascii() && matches!(ip.len(), 8 | 32), "TCP address");
    let mut bytes = [0u8; 16];
    for (i, word) in ip.as_bytes().as_chunks::<8>().0.iter().enumerate() {
        bytes[i * 4..i * 4 + 4]
            .copy_from_slice(&u32::from_str_radix(std::str::from_utf8(word)?, 16)?.to_ne_bytes());
    }
    let decoded = if ip.len() == 8 {
        Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).into()
    } else {
        std::net::Ipv6Addr::from(bytes).to_canonical()
    };
    Ok((decoded, u16::from_str_radix(port, 16)?))
}

impl Sockets {
    // procfs does not report IPV6_V6ONLY. Query the per-socket value once
    // during attachment, never in the measurement path. Require a matching
    // listener inode so another socket cannot supply the evidence.
    fn ipv4_ready(&mut self, port: u16) -> Result<bool> {
        if self.wildcard_v6.is_empty() {
            return Ok(!self.listeners.is_empty());
        }
        let output = std::process::Command::new("ss")
            .args([
                "-H",
                "-6",
                "-n",
                "-t",
                "-l",
                "-e",
                "sport",
                "=",
                &format!(":{port}"),
            ])
            .output()
            .context("ss required to check IPv6 wildcard listener")?;
        ensure!(output.status.success(), "ss listener query failed");
        self.dual_stack(&String::from_utf8(output.stdout)?);
        Ok(!self.listeners.is_empty())
    }

    fn dual_stack(&mut self, details: &str) {
        for row in details.lines() {
            let mut fields = row.split_ascii_whitespace();
            if fields.clone().any(|field| field == "v6only:0")
                && let Some(inode) =
                    fields.find_map(|field| field.strip_prefix("ino:")?.parse::<u64>().ok())
                && self.wildcard_v6.contains(&inode)
            {
                self.listeners.insert(inode);
            }
        }
    }

    fn add(&mut self, rows: &str, target: SocketAddrV4) -> Result<()> {
        for line in rows.lines().skip(1) {
            let mut fields = line.split_ascii_whitespace();
            let (ip, port) = address(fields.nth(1).context("missing TCP address")?)?;
            if port != target.port() {
                continue;
            }
            let remote = fields.next().context("missing TCP peer")?;
            match fields.next().context("missing TCP state")? {
                "0A" if ip.is_unspecified() || ip == *target.ip() => {
                    let inode = fields.nth(5).context("missing listener inode")?.parse()?;
                    ensure!(inode > 0, "invalid listener inode");
                    if ip.is_ipv6() {
                        self.wildcard_v6.insert(inode);
                    } else {
                        self.listeners.insert(inode);
                    }
                }
                "01" => {
                    let (peer, port) = address(remote)?;
                    let std::net::IpAddr::V4(peer) = peer else {
                        anyhow::bail!("unexpected IPv6 client")
                    };
                    ensure!(ip == *target.ip(), "unexpected local interface");
                    let inode = fields.nth(5).context("missing TCP inode")?.parse()?;
                    ensure!(
                        inode > 0
                            && self
                                .peers
                                .insert(SocketAddrV4::new(peer, port), inode)
                                .is_none(),
                        "invalid TCP socket"
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub fn sockets(target: SocketAddrV4) -> Result<Sockets> {
    let mut result = Sockets::default();
    result.add(&fs::read_to_string("/proc/net/tcp")?, target)?;
    match fs::read_to_string("/proc/net/tcp6") {
        Ok(rows) => result.add(&rows, target)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wildcard_v6_alone_does_not_prove_ipv4_readiness() -> Result<()> {
        let mut sockets = Sockets::default();
        sockets.add("sl local remote st\n0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 0:0 0:0 0 1000 0 2345", "10.0.0.2:8080".parse()?)?;
        assert!(sockets.listeners.is_empty());
        for (details, expected) in [
            ("ino:2345 v6only:1", false),
            ("ino:2345", false),
            ("ino:2345 v6only:1\nino:23450 v6only:0", false),
            ("ino:2345 v6only:0", true),
            ("ino:2345 v6only:01", false),
        ] {
            sockets.listeners.clear();
            sockets.dual_stack(details);
            assert_eq!(sockets.listeners.contains(&2345), expected, "{details}");
        }
        Ok(())
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn concurrent_attachments_are_exclusive_until_session_drop() -> Result<()> {
        let name = format!("crush-test.lock-test.{}", std::process::id());
        let first = lock(name.as_bytes())?;
        assert!(lock(name.as_bytes()).is_err());
        drop(first);
        let _second = lock(name.as_bytes())?;
        Ok(())
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn observed_streams_include_dual_stack_and_ignore_unrelated_ports() -> Result<()> {
        let mut sockets = Sockets::default();
        let addr = "10.0.0.2:8080".parse()?;
        sockets.add("sl local remote st\n0: 00000000:1F90 00000000:0000 0A 0:0 0:0 0 1000 0 1566\n1: 0200000A:1F90 0100000A:AAAA 01 0:0 0:0 0 1000 0 1567\n2: 0200000A:0016 0100000A:AAAA 01",addr)?;
        sockets.add("sl local remote st\n0: 0000000000000000FFFF00000200000A:1F90 0000000000000000FFFF00000100000A:AAAB 01 0:0 0:0 0 1000 0 1568",addr)?;
        assert!(sockets.listeners.contains(&1566));
        assert_eq!(sockets.peers.len(), 2);
        assert_eq!(sockets.peers[&"10.0.0.1:43690".parse()?], 1567);
        assert_eq!(sockets.peers[&"10.0.0.1:43691".parse()?], 1568);
        Ok(())
    }
}

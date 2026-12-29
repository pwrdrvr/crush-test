use crate::plan::{Mode, Plan};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, UdpSocket},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    trial: String,
    worker: u32,
    start_ms: u64,
    profile: Plan,
}

impl Event {
    fn validate(&self, now_ms: u64, trial: &str, target: &str) -> Result<Ipv4Addr> {
        ensure!(
            !trial.is_empty() && self.trial == trial,
            "inactive or mismatched trial"
        );
        let target: Ipv4Addr = target.parse()?;
        ensure!(target.is_private(), "expected private endpoint");
        ensure!(
            self.worker < 32 && (1..=45_000).contains(&self.start_ms.saturating_sub(now_ms)),
            "start time or worker out of range"
        );
        let p = &self.profile;
        p.validate()?;
        ensure!(
            matches!(p.mode, Mode::Queued | Mode::Bounded)
                && p.seconds <= 30
                && p.warmup_ms <= 3_000
                && p.workers <= 2
                && p.lanes <= 128
                && p.rate <= 10_000
                && p.rate * p.seconds <= 60_000
                && p.burst <= p.lanes as u64
                && p.routes.len() == 1
                && matches!(p.routes[0].path.as_str(), "/quote" | "/fork")
                && p.routes[0].method.is_none()
                && p.routes[0].host.is_none()
                && p.routes[0].content_type.is_none()
                && p.routes[0].expected_status.is_none()
                && p.routes[0].sequence == crate::plan::Sequence::Echo
                && matches!(&p.routes[0].request,crate::plan::Body::Text(s) if s.len()<=1024)
                && matches!(&p.routes[0].response,crate::plan::Body::Text(s) if s.len()<=1024),
            "unsupported scenario"
        );
        Ok(target)
    }
}

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Driver(Child);
impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .try_into()?)
}

fn barrier(due: u64) -> Result<(u64, u64)> {
    let available = now()?;
    ensure!(available < due, "missed barrier");
    let lead = due - available;
    thread::sleep(Duration::from_nanos(lead.saturating_sub(1_000_000)));
    loop {
        let begin = now()?;
        if begin >= due {
            return Ok((lead, begin - due));
        }
        std::hint::spin_loop();
    }
}

pub(super) fn handle(payload: &[u8], id: &str) -> Result<Vec<u8>> {
    let event: Event = serde_json::from_slice(payload)?;
    let target = event.validate(
        now()? / 1_000_000,
        &env::var("CRUSH_TRIAL")?,
        &env::var("CRUSH_TARGET")?,
    )?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((target, 17831))?;
    let source = socket.local_addr()?.ip();
    drop(socket);

    let folder = env::temp_dir().join(format!("trial-{id}"));
    fs::create_dir(&folder)?;
    let workspace = Workspace(folder);
    let plan = workspace.0.join("plan");
    let trace = workspace.0.join("events.gz");
    fs::write(&plan, serde_json::to_vec(&event.profile)?)?;
    let mut child = Driver(
        Command::new("/opt/bin/crush-driver")
            .arg("measure")
            .arg(plan)
            .arg(&trace)
            .arg(source.to_string())
            .arg(format!("{target}:17831"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut input = child.0.stdin.take().context("missing driver stdin")?;
    let mut lines = BufReader::new(child.0.stdout.take().context("missing driver stdout")?).lines();
    let mut line = || -> Result<Value> {
        Ok(serde_json::from_str(
            &lines.next().context("driver stopped")??,
        )?)
    };
    let ready = line()?;
    ensure!(ready["stage"] == "warm", "warmup failed");
    let (lead, lag) = barrier(
        event
            .start_ms
            .checked_mul(1_000_000)
            .context("invalid start")?,
    )?;
    input.write_all(b"start\nclose\n")?;
    drop(input);
    let end = line()?;
    let report = line()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    while child.0.try_wait()?.is_none() {
        ensure!(Instant::now() < deadline, "driver timeout");
        thread::sleep(Duration::from_millis(10));
    }
    ensure!(
        child.0.wait()?.success() && end["stage"] == "drained" && report["total"]["errors"] == 0,
        "incomplete driver"
    );
    let data = fs::read(trace)?;
    Ok(serde_json::to_vec(&json!({
        "trial": event.trial, "worker": event.worker,
        "link_local_adapter": matches!(source, std::net::IpAddr::V4(ip) if ip.is_link_local()),
        "ready": ready, "warm_lead_ns": lead, "signal_lag_ns": lag,
        "driver": end, "report": report,
        "trace": STANDARD.encode(&data), "sha256": format!("{:x}",Sha256::digest(&data)),
    }))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> Value {
        json!({"trial":"test","start_ms":2000,"worker":0,
              "profile":{"mode":"queued","rate":1000,"lanes":16,"workers":1,"burst":1,
                         "seconds":2,"warmup_ms":500,"deadline_us":1000,"seed":1,
                         "routes":[{"path":"/fork","request":"{}","response":"ok"}]}})
    }
    fn validate(v: Value, target: &str) -> Result<Ipv4Addr> {
        serde_json::from_value::<Event>(v)?.validate(1000, "test", target)
    }
    #[test]
    fn trial_and_placement_are_mandatory() {
        let ip = "10.0.0.2";
        assert!(validate(event(), ip).is_ok());
        assert!(handle(b"{}", "wake").is_err());
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "169.254.169.254",
            "8.8.8.8",
            "192.0.2.1",
            "::1",
        ] {
            assert!(validate(event(), bad).is_err());
        }
        for (field, value) in [
            ("trial", json!("")),
            ("trial", json!("other")),
            ("worker", json!(32)),
            ("worker", json!(-1)),
            ("target", json!(ip)),
            ("start_ms", json!(1000)),
            ("start_ms", json!(46001)),
        ] {
            let mut v = event();
            v[field] = value;
            assert!(validate(v, ip).is_err(), "{field}");
        }
    }
    #[test]
    fn reject_excessive_or_unexpected_work() {
        for (field, value) in [
            ("mode", json!("capacity")),
            ("rate", json!(10001)),
            ("seconds", json!(31)),
            ("lanes", json!(129)),
            ("workers", json!(3)),
            ("burst", json!(17)),
            ("warmup_ms", json!(3001)),
        ] {
            let mut v = event();
            v["profile"][field] = value;
            assert!(validate(v, "172.16.0.1").is_err(), "{field}");
        }
        let mut v = event();
        v["profile"]["routes"][0]["path"] = json!("/other");
        assert!(validate(v, "172.16.0.1").is_err());
        let mut v = event();
        v["profile"]["rate"] = json!(10000);
        v["profile"]["seconds"] = json!(7);
        assert!(validate(v, "172.16.0.1").is_err());
    }
}

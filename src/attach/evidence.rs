use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddrV4,
};

fn unique(values: &Value) -> Result<BTreeSet<u64>> {
    let items = list(values)?;
    let set = items.iter().map(uint).collect::<Result<BTreeSet<_>>>()?;
    ensure!(
        !set.is_empty() && set.len() == items.len(),
        "expected distinct values"
    );
    Ok(set)
}

pub(super) fn identities(pair: &Pair, r: &Value) -> Result<()> {
    let hello = &r["hello"];
    let id = uuid::Uuid::parse_str(text(&hello["run"])?)?;
    ensure!(
        !id.is_nil()
            && (hello["schema"] == 2
                || (hello["schema"] == 1
                    && pair.target.measurement.is_none()
                    && pair.link.is_none()
                    && pair.generator.sustained_mbps.is_none()
                    && pair.target.host.sustained_mbps.is_none()))
            && hello["source"] == pair.generator.ip.to_string()
            && hello["target"] == pair.address().to_string(),
        "wrong endpoint or protocol"
    );
    let mut boots = BTreeSet::new();
    for (role, guest, other) in [
        ("generator", &pair.generator, &pair.target.host),
        ("target", &pair.target.host, &pair.generator),
    ] {
        let ready = &r[role];
        let host = &ready["host"];
        ensure!(
            ready["stage"] == "ready"
                && ready["schema"] == hello["schema"]
                && ready["run"] == hello["run"]
                && ready["role"] == role,
            "unbound {role} response"
        );
        let boot = uuid::Uuid::parse_str(text(&host["boot"])?)?;
        ensure!(
            !boot.is_nil() && boots.insert(boot),
            "same or missing guest boot"
        );
        ensure!(
            host["instance"] == guest.instance
                && text(&host["addrs"][guest.ip.to_string()]).is_ok()
                && host["addrs"].get(other.ip.to_string()).is_none(),
            "unexpected instance or interfaces on {role}"
        );
        ensure!(
            guest.zone.as_ref().is_none_or(|z| host["zone"] == *z),
            "unexpected zone on {role}"
        );
        let hash = text(&host["sha256"])?;
        ensure!(
            digest_ok(hash)
                && guest
                    .agent_sha256
                    .as_deref()
                    .is_none_or(|expected| expected == hash),
            "agent binary mismatch on {role}"
        );
        text(&host["arch"])?;
        text(&host["kernel"])?;
        unique(&host["cpu"])?;
    }
    let a = &r["generator"]["host"]["zone"];
    let b = &r["target"]["host"]["zone"];
    ensure!(a.is_null() || b.is_null() || a == b, "cross-zone guests");
    Ok(())
}

pub(super) fn warm(p: &Plan, r: &Value) -> Result<()> {
    let w = &r["warm"];
    let ports = unique(&w["ports"])?;
    let calls = list(&w["warm_calls"])?;
    ensure!(
        w["stage"] == "warm"
            && w["plan_hash"] == p.hash_hex()
            && ports.len() == p.lanes
            && ports.iter().all(|n| (1..=65535).contains(n))
            && calls.len() == p.lanes
            && calls.iter().all(|n| n.as_u64().is_some_and(|n| n > 0)),
        "wrong plan or unverified warmup"
    );
    Ok(())
}

type Peers = BTreeMap<SocketAddrV4, u64>;
pub(super) fn observed(v: &Value) -> Result<Peers> {
    let map: Peers = serde_json::from_value(v.clone())?;
    let ids = map.values().collect::<BTreeSet<_>>();
    ensure!(
        ids.len() == map.len() && !map.values().any(|n| *n == 0),
        "invalid socket identities"
    );
    Ok(map)
}

pub(super) fn peers(pair: &Pair, r: &Value) -> Result<()> {
    let before = &r["begin"];
    let observed = observed(&before["peers"])?;
    let expected = unique(&r["warm"]["ports"])?
        .into_iter()
        .map(|port| SocketAddrV4::new(pair.generator.ip, port as u16));
    ensure!(
        before["stage"] == "begin" && expected.eq(observed.into_keys()),
        "target peers do not match warmed lanes"
    );
    Ok(())
}

fn metrics(m: &Value, seconds: f64) -> Result<()> {
    ensure!(num(&m["seconds"])? >= seconds, "counter window too short");
    for k in ["busy_cores", "steal_pct", "rx_mbps", "tx_mbps"] {
        ensure!(num(&m[k])? >= 0., "invalid {k} counter");
    }
    ensure!(list(&m["ticks"])?.len() == 8, "missing guest CPU counters");
    for count in m["ena_measured"]
        .as_object()
        .context("missing NIC counters")?
        .values()
    {
        uint(count)?;
    }
    Ok(())
}

pub(super) fn audit(root: &Path, pair: &Pair, p: &Plan, r: &Value) -> Result<Value> {
    let entered = uint(&r["entered_ms"])?;
    p.validate_replay()?;
    let until = pair.reservation(p, entered)?;
    let arm = uint(&r["arming_ms"])?;
    let start = uint(&r["started_ms"])?;
    let drained = uint(&r["drained_ms"])?;
    let saved = uint(&r["checkpoint_ms"])?;
    let end = uint(&r["finished_ms"])?;
    ensure!(
        r["hello"]["until_ms"] == until
            && r["hello"].get("calibration_port").is_none()
            && [entered, arm, start, drained, saved, end].is_sorted()
            && end < until
            && until - arm > p.warmup_ms + p.seconds * 1000 + 60_000
            && until - start > p.seconds * 1000 + 45_000,
        "outside reservation window"
    );
    identities(pair, r)?;
    warm(p, r)?;
    peers(pair, r)?;
    let driver = &r["drained"];
    let elapsed = uint(&driver["elapsed_ns"])?;
    let seconds = elapsed as f64 / 1e9;
    // Allow up to 100 ppm relative rate error between independent clocks.
    // Controller timestamps are quantized to milliseconds. All driver
    // measurements share a monotonic clock and remain exact.
    let remote_min_ns = elapsed - elapsed.div_ceil(10_000);
    ensure!(
        driver["stage"] == "drained"
            && r["end"]["stage"] == "end"
            && elapsed >= p.duration()
            && elapsed <= p.duration() + 10_000_000_000
            && remote_min_ns / 1_000_000 <= drained - start,
        "invalid drain interval"
    );
    metrics(&driver["metrics"], seconds)?;
    metrics(&r["end"]["metrics"], remote_min_ns as f64 / 1e9)?;
    let usage = uint(&driver["user_us"])? as f64 + uint(&driver["sys_us"])? as f64;
    uint(&driver["voluntary"])?;
    uint(&driver["involuntary"])?;
    let path = root.join("events.gz");
    ensure!(
        path.metadata()?.len() <= trace_bound(p) && r["trace_sha256"] == sha(&path)?,
        "trace checkpoint mismatch"
    );
    let data = trace::read(&path, p)?;
    let summary = trace::summarize(p, &data)?;
    ensure!(
        uint(&summary["total"]["last_ns"])? <= elapsed
            && data.iter().flatten().all(|e| e.release <= elapsed),
        "trace outlived driver"
    );
    let before = observed(&r["begin"]["peers"])?;
    let after = observed(&r["end"]["peers"])?;
    ensure!(
        after.iter().all(|(addr, id)| before.get(addr) == Some(id)),
        "unexpected or replaced connection"
    );
    for (lane, port) in data.iter().zip(list(&r["warm"]["ports"])?) {
        if lane.iter().all(|e| e.valid() || e.dropped()) {
            ensure!(
                after.contains_key(&SocketAddrV4::new(pair.generator.ip, uint(port)? as u16)),
                "successful lane missing on target"
            );
        }
    }
    let cpus = list(&r["generator"]["host"]["cpu"])?.len();
    let mut out = json!({
        "schema":r["hello"]["schema"],"kind":"attached-http","plan_hash":r["warm"]["plan_hash"],
        "evidence_sha256":digest(&json!({"pair":pair,"session":r})),
        "generator_arch":r["generator"]["host"]["arch"],"target_arch":r["target"]["host"]["arch"],
        "assigned_generator_cpus":cpus,"generator_cpu_fraction":usage/1e6/seconds/cpus as f64,
        "generator_counters":driver, "target_host_counters":r["end"]["metrics"],
        "warmed_lanes":before.len(),"persistent_lanes":after.len(),
        "summary":summary
    });
    if let Some(server) = process::report(pair, r, uint(&summary["total"]["correct"])?)? {
        out["server"] = server;
    }
    if out["schema"] == 2 {
        out["headroom"] = link::headroom(pair, p, r, &out)?;
    }
    Ok(out)
}

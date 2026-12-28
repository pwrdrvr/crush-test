//! Derive portable measurements exclusively from replayed trials.
use crate::state::{list, load, num, text, uint};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;

// The pinned pair has 16 vCPUs per guest and a 6.25 Gbit/s baseline.
const BASELINE_MBPS: f64 = 6250.;

pub(super) fn probe(folder: &Path) -> Result<f64> {
    let proof = load(folder.join("bandwidth.json"))?;
    let mut slowest = f64::INFINITY;
    for observer in ["server", "driver"] {
        for sender in ["server", "driver"] {
            let samples = list(&proof[observer]["mbps"][sender])?;
            ensure!(!samples.is_empty(), "empty bandwidth probe");
            for sample in samples {
                slowest = slowest.min(num(sample)?);
            }
        }
    }
    ensure!(slowest > 0., "invalid bandwidth probe");
    Ok(slowest)
}

fn counters(v: &Value) -> Result<Vec<u64>> {
    let values = list(v)?;
    ensure!(!values.is_empty(), "empty counter series");
    values.iter().map(uint).collect()
}

fn total(values: &[u64]) -> Result<u64> {
    values
        .iter()
        .copied()
        .try_fold(0u64, u64::checked_add)
        .context("counter overflow")
}

fn process(
    out: &mut Value,
    label: &str,
    cost: &Value,
    n: f64,
    seconds: f64,
    cpus: f64,
) -> Result<()> {
    ensure!(seconds > 0. && cpus > 0., "invalid CPU interval or layout");
    for k in ["user_us", "sys_us", "voluntary", "involuntary"] {
        out[format!("{label}_{k}")] = json!(uint(&cost[k])?);
    }
    let per_call = |a: &str, b: &str| -> Result<f64> {
        Ok(total(&[uint(&cost[a])?, uint(&cost[b])?])? as f64 / n)
    };
    let cpu = per_call("user_us", "sys_us")?;
    out[format!("{label}_cpu_us")] = json!(cpu);
    out[format!("{label}_switches")] = json!(per_call("voluntary", "involuntary")?);
    out[format!("{label}_pct")] = json!(cpu * n / 1e6 / seconds / cpus * 100.);
    Ok(())
}

fn network(out: &mut Value, row: &Value, probe: Option<f64>) -> Result<()> {
    let mut nic = 0f64;
    let mut checked = true;
    for role in ["server", "driver"] {
        let guest = &row[role]["guest"];
        out[format!("{role}_window_s")] = guest["seconds"].clone();
        for field in ["rx_mbps", "tx_mbps", "steal_pct"] {
            let value = num(&guest[field])?;
            if field != "steal_pct" {
                nic = nic.max(value * 100. / BASELINE_MBPS);
            }
            out[format!("{role}_{field}")] = guest[field].clone();
        }
        let ena = guest["ena"]
            .as_object()
            .context("missing network counters")?;
        let exceeded = total(&ena.values().map(uint).collect::<Result<Vec<_>>>()?)?;
        checked &= exceeded == 0
            && ["bw_in", "bw_out", "pps", "conntrack", "linklocal"]
                .iter()
                .all(|name| ena.contains_key(&format!("{name}_allowance_exceeded")));
        out[format!("{role}_ena_exceeded")] = json!((!ena.is_empty()).then_some(exceeded));
    }
    out["nic_pct"] = json!(nic);
    out["network_checked"] = json!(u8::from(checked));
    out["probe_min_mbps"] = json!(probe);
    out["probe_margin"] = json!(
        probe
            .filter(|_| nic > 0.)
            .map(|m| m / (BASELINE_MBPS * nic / 100.))
    );
    Ok(())
}

pub(super) fn trial(
    pair: usize,
    panel: &str,
    build: &Value,
    probe: Option<f64>,
    audited: &Value,
) -> Result<Value> {
    let (job, row, tail) = (&audited["job"], &audited["row"], &audited["tail"]);
    let p = &job["profile"];
    let route = &p["routes"][0];
    let t = &row["report"]["total"];
    let correct = uint(&t["correct"])?;
    let on_time = correct
        .checked_sub(uint(&t["deadline_misses"])?)
        .context("invalid misses")?;
    let offered = uint(&t["offered"])?;
    let goodput = num(&t["goodput"])?;
    ensure!(
        correct > 0 && offered >= correct && goodput > 0.,
        "empty trial"
    );
    let counts = counters(&t["per_second"])?;
    ensure!(
        counts.len() as u64 == uint(&p["seconds"])? && total(&counts)? == uint(&t["in_window"])?,
        "invalid per-second goodput"
    );
    let mean = num(&t["in_window"])? / counts.len() as f64;
    let variance = counts
        .iter()
        .map(|&x| (x as f64 - mean).powi(2))
        .sum::<f64>()
        / counts.len() as f64;
    let lanes = counters(&row["report"]["lane_calls"])?;
    let rate = uint(&p["rate"])?;
    let clean = t["dropped"] == 0 && t["errors"] == 0 && goodput >= rate as f64 * 0.99;
    let layout = job
        .get("layout")
        .cloned()
        .unwrap_or_else(|| json!({"generator_cpus":12,"price_workers":4}));
    let elapsed = num(&row["driver_cost"]["elapsed_ns"])? / 1e9;
    let mut out = json!({
        "pair": pair, "panel": panel, "route": route["path"],
        "request_bytes": text(&route["request"])?.len(), "response_bytes": text(&route["response"])?.len(),
        "driver_workers": p["workers"], "generator_cpus": layout["generator_cpus"], "price_workers": layout["price_workers"],
        "on_time": on_time, "on_time_pct": 100. * on_time as f64 / offered as f64,
        "per_second": counts, "goodput_cv_pct": variance.sqrt() * 100. / goodput,
        "min_rps": counts.iter().min(), "max_rps": counts.iter().max(),
        "warm_calls": total(&counters(&row["warm"]["warm_calls"])?)?,
        "min_lane": lanes.iter().min(), "max_lane": lanes.iter().max(),
        "gen_elapsed_s": elapsed, "clean_fixed": (rate > 0).then_some(u8::from(clean)),
        "trial_s": num(&row["checkpoint"])? - num(&row["begin"])?,
        "checkpoint_s": num(&row["checkpoint"])? - num(&row["end"])?,
        "trace_bytes": uint(&row["bytes"])?,
    });
    for (key, hash) in [
        ("trace_sha256", &row["sha256"]),
        ("plan_sha256", &row["warm"]["plan_hash"]),
        ("server_hash", &build["server_hash"]),
        ("driver_hash", &build["driver_hash"]),
    ] {
        super::check_hash(hash)?;
        out[key] = hash.clone();
    }
    for k in ["series", "block", "slot", "arm", "engine", "workers"] {
        out[k] = job[k].clone();
    }
    for k in [
        "mode",
        "rate",
        "burst",
        "lanes",
        "seconds",
        "warmup_ms",
        "deadline_us",
    ] {
        out[k] = p[k].clone();
    }
    for k in [
        "offered",
        "admitted",
        "sent",
        "correct",
        "validated_bytes",
        "errors",
        "dropped",
        "busy",
        "expired",
        "broken",
        "late_starts",
        "deadline_misses",
        "in_window",
        "drained",
        "goodput",
    ] {
        num(&t[k])?;
        out[k] = t[k].clone();
    }
    for (source, label) in [
        ("due_release_us", "release"),
        ("release_send_us", "dispatch"),
        ("send_validated_us", "http"),
        ("due_validated_us", "latency"),
    ] {
        for k in ["p50", "p95", "p99", "p999", "max"] {
            num(&t[source][k])?;
            out[format!("{label}_{k}_us")] = t[source][k].clone();
        }
    }
    let n = correct as f64;
    process(
        &mut out,
        "web",
        &row["server"]["cost"],
        n,
        num(&row["server"]["guest"]["seconds"])?,
        16.,
    )?;
    process(
        &mut out,
        "price",
        &row["driver"]["cost"],
        n,
        num(&row["driver"]["guest"]["seconds"])?,
        num(&layout["price_workers"])?,
    )?;
    process(
        &mut out,
        "gen",
        &row["driver_cost"],
        n,
        elapsed,
        num(&layout["generator_cpus"])?,
    )?;
    network(&mut out, row, probe)?;

    let sample = uint(&tail["sample"])?;
    ensure!(sample > 0, "empty tail sample");
    out["tail_n"] = json!(sample);
    out["tail_waited_pct"] = json!(100. * num(&tail["waited_for_lane"])? / sample as f64);
    for k in [
        "release",
        "prior_response",
        "ready_to_send",
        "send_to_verified",
    ] {
        out[format!("tail_mean_{k}_us")] =
            json!(num(&tail[format!("{k}_ns")])? / 1000. / sample as f64);
    }
    for k in ["lane", "second"] {
        let max = counters(&tail[format!("per_{k}")])?
            .into_iter()
            .max()
            .context("missing concentration")?;
        out[format!("tail_max_{k}_pct")] = json!(max as f64 * 100. / sample as f64);
    }
    out["after_window_send_us"] = json!(num(&tail["late_send_drain_ns"])? / 1000.);
    Ok(out)
}

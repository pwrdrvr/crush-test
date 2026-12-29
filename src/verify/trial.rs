use super::*;
use crate::plan::Plan;

pub(super) fn check(rows: &mut [Value]) -> Result<()> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    let mut traces = BTreeSet::new();
    for r in rows {
        ensure!(
            traces.insert(label(r, "trace_sha256")?.to_owned()),
            "reused trial trace"
        );
        groups
            .entry((count(r, "pair")?, label(r, "panel")?.to_owned()))
            .or_default()
            .push(r);
    }
    let catalog = crate::catalog();
    for ((pair, panel), records) in groups {
        let plan = jobs(&panel)?;
        ensure!(records.len() == plan.len(), "partial panel {panel}");
        for (r, job) in records.into_iter().zip(plan) {
            check_trial(r, &job, catalog[&panel].probe)
                .with_context(|| format!("pair {pair} {panel} {}", job["id"]))?;
        }
    }
    Ok(())
}

fn observed(r: &Value) -> Result<f64> {
    let mut peak = 0f64;
    for k in [
        "driver_rx_mbps",
        "driver_tx_mbps",
        "server_rx_mbps",
        "server_tx_mbps",
    ] {
        let rate = number(r, k)?;
        ensure!(rate >= 0., "negative bandwidth");
        peak = peak.max(rate);
    }
    Ok(peak)
}

fn check_trial(r: &mut Value, job: &Value, probed: bool) -> Result<()> {
    let p = &job["profile"];
    let plan: Plan = serde_json::from_value(p.clone())?;
    let route = &plan.routes[0];
    let layout = json!({"generator_cpus":12,"price_workers":4});
    same(
        r,
        job.get("layout").unwrap_or(&layout),
        "generator_cpus price_workers",
    )?;
    same(r, job, "series block slot arm engine workers")?;
    same(r, p, "rate seconds mode lanes burst warmup_ms deadline_us")?;
    ensure!(
        r["driver_workers"] == plan.workers
            && r["route"] == route.path
            && r["request_bytes"] == route.request.bound()
            && r["response_bytes"] == route.response.bound()
            && r["plan_sha256"]
                == format!("{:x}", sha2::digest::Output::<Sha256>::from(plan.hash())),
        "profile changed"
    );

    let n = count(r, "correct")?;
    let offered = count(r, "offered")?;
    let dropped = count(r, "dropped")?;
    let window = count(r, "in_window")?;
    let misses = count(r, "deadline_misses")?;
    ensure!(
        n > 0 && r["admitted"] == n && r["sent"] == n && r["errors"] == 0,
        "reply accounting"
    );
    ensure!(
        window > 0
            && window + count(r, "drained")? == n
            && n.checked_mul(route.response.bound() as u64) == Some(count(r, "validated_bytes")?),
        "drain or byte accounting"
    );
    ensure!(
        offered == n + dropped
            && dropped == count(r, "busy")? + count(r, "expired")? + count(r, "broken")?,
        "drop accounting"
    );
    ensure!(
        count(r, "late_starts")? <= misses && misses <= n && r["on_time"] == n - misses,
        "late counts"
    );
    derived(
        r,
        "on_time_pct",
        100. * (n - misses) as f64 / offered as f64,
    )?;
    let samples = bins(r, "per_second")?;
    ensure!(
        samples.len() == plan.seconds as usize
            && samples.iter().sum::<u64>() == window
            && samples.iter().min() == Some(&count(r, "min_rps")?)
            && samples.iter().max() == Some(&count(r, "max_rps")?),
        "per-second accounting"
    );
    let goodput = window as f64 / plan.seconds as f64;
    let variance = samples
        .iter()
        .map(|&v| (v as f64 - goodput).powi(2))
        .sum::<f64>()
        / plan.seconds as f64;
    derived(r, "goodput", goodput)?;
    derived(r, "goodput_cv_pct", variance.sqrt() * 100. / goodput)?;
    // Use pre-rounding values to reproduce paired percentage changes.
    r["goodput"] = json!(goodput);
    if plan.rate > 0 {
        ensure!(offered == plan.rate * plan.seconds, "offered schedule");
        ensure!(
            r["clean_fixed"] == u8::from(dropped == 0 && goodput >= 0.99 * plan.rate as f64),
            "fixed-rate eligibility"
        );
    } else {
        ensure!(
            r.get("clean_fixed") == Some(&Value::Null),
            "closed-loop eligibility"
        );
    }
    ensure!(count(r, "network_checked")? <= 1, "invalid network check");
    if r["network_checked"] == 1 {
        ensure!(
            r["driver_ena_exceeded"] == 0 && r["server_ena_exceeded"] == 0,
            "network limits"
        );
    }
    let peak = observed(r)?;
    ensure!(
        (number(r, "nic_pct")? - peak * 100. / 6250.).abs() <= 0.00000051,
        "bad NIC utilization"
    );
    if probed {
        let minimum = number(r, "probe_min_mbps")?;
        ensure!(
            minimum > 0.
                && peak > 0.
                && (minimum / peak - number(r, "probe_margin")?).abs() <= 0.0001,
            "probe margin"
        );
    } else {
        ensure!(
            r["probe_min_mbps"].is_null() && r["probe_margin"].is_null(),
            "unexpected probe"
        );
    }
    for (role, cpus, time) in [
        ("gen", count(r, "generator_cpus")?, "gen_elapsed_s"),
        ("price", count(r, "price_workers")?, "driver_window_s"),
        ("web", 16, "server_window_s"),
    ] {
        let elapsed = number(r, time)?;
        let counter = |key: &str| count(r, &format!("{role}_{key}"));
        let cpu = (counter("user_us")? + counter("sys_us")?) as f64 / n as f64;
        let switches = (counter("voluntary")? + counter("involuntary")?) as f64 / n as f64;
        for (metric, v) in [("cpu_us", cpu), ("switches", switches)] {
            let k = format!("{role}_{metric}");
            derived(r, &k, v)?;
            r[&k] = json!(v);
        }
        let utilization = cpu * n as f64 / 1e6 / elapsed / cpus as f64 * 100.;
        ensure!(
            elapsed > 0. && (utilization - number(r, &format!("{role}_pct"))?).abs() <= 0.0001,
            "bad {role} CPU utilization"
        );
    }
    for k in ["latency", "release", "dispatch", "http"] {
        let mut prev = 0.;
        for rank in ["p50", "p95", "p99", "p999", "max"] {
            let v = number(r, &format!("{k}_{rank}_us"))?;
            ensure!(v >= prev, "{k} percentile order");
            prev = v;
        }
    }
    Ok(())
}

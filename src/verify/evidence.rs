use super::*;

#[derive(Default)]
pub(super) struct Proof {
    pub workers: BTreeMap<u64, Vec<String>>,
    pub stops: Vec<(u64, String, usize, usize)>,
}

fn object(v: &Value) -> Result<&serde_json::Map<String, Value>> {
    v.as_object().context("expected evidence object")
}

pub(super) fn check(files: &Files, rows: &[Value]) -> Result<Proof> {
    let mut result = Proof::default();
    let mut groups = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
    let mut builds = BTreeMap::new();
    for r in rows {
        let pair = count(r, "pair")?;
        let build = (label(r, "driver_hash")?, label(r, "server_hash")?);
        ensure!(
            *builds.entry(pair).or_insert(build) == build,
            "multiple builds on a guest pair"
        );
        groups
            .entry(pair)
            .or_default()
            .entry(label(r, "panel")?)
            .or_default()
            .push(r);
    }
    if !files.has("evidence.json") {
        return Ok(result);
    }
    let bundle: Value = serde_json::from_str(files.get("evidence.json")?)?;
    let mut artifacts = json!({});
    for name in [
        "trials.csv",
        "pairs.csv",
        "summary.csv",
        "explore.html",
        "capacity.md",
        "repeatability.md",
        "lambda.csv",
    ] {
        if name != "lambda.csv" || files.has(name) {
            artifacts[name] = json!(hash(files.get(name)?));
        }
    }
    ensure!(bundle["artifacts"] == artifacts, "artifact digest mismatch");
    let proofs = list(&bundle["pairs"])?;
    ensure!(proofs.len() == groups.len(), "wrong guest pairs");
    let catalog = crate::catalog();
    for (proof, (pair, panels)) in proofs.iter().zip(groups) {
        ensure!(proof["pair"] == pair, "wrong guest pair");
        ensure!(
            proof["guest_units"] == 2
                && [
                    "distinct_stable_boot_ids",
                    "same_zone",
                    "same_subnet",
                    "network_and_storage_closed"
                ]
                .iter()
                .all(|&k| proof[k] == true),
            "missing grant, placement or cleanup check"
        );
        let build = &proof["binaries"];
        ensure!(
            (label(build, "driver_hash")?, label(build, "server_hash")?) == builds[&pair],
            "wrong published build"
        );
        if let Some(traces) = proof.get("lambda_traces") {
            let mut digests = Vec::new();
            for t in list(traces)? {
                ensure!(valid_sha(text(t)?), "bad Lambda trace");
                digests.push(text(t)?.to_owned());
            }
            if !digests.is_empty() {
                digests.sort();
                result.workers.insert(pair, digests);
            }
        }
        let mut planned: BTreeSet<_> = panels.keys().copied().collect();
        if let Some(stops) = proof.get("stopped_panels") {
            for (panel, stop) in object(stops)? {
                ensure!(planned.insert(panel), "excluded transfer in analysis");
                let (len, total) = check_stop(panel, stop)?;
                result.stops.push((pair, panel.clone(), len, total));
            }
        }
        let mut manifest = json!({});
        let mut expected = BTreeSet::new();
        for name in planned {
            let panel = catalog.get(name).context("unknown study panel")?;
            manifest[name] = json!(panel.sha256);
            if panel.probe {
                expected.insert(name);
            }
        }
        ensure!(proof["panel_sha256"] == manifest, "panel manifest mismatch");
        let links = object(&proof["preflights"])?;
        ensure!(
            links.keys().map(String::as_str).collect::<BTreeSet<_>>() == expected,
            "missing link calibration"
        );
        for (panel, link) in links {
            check_link(
                panel,
                link,
                panels.get(panel.as_str()).map_or(&[], Vec::as_slice),
            )?;
        }
    }
    Ok(result)
}

fn transfer(panel: &str) -> bool {
    matches!(panel, "transfer" | "transfer8")
}

fn check_stop(panel: &str, stop: &Value) -> Result<(usize, usize)> {
    ensure!(
        transfer(panel) && stop["reason"] == "ENA allowance exceeded",
        "unknown stop"
    );
    let plan = jobs(panel)?;
    let excluded = list(&stop["excluded"])?;
    ensure!(
        stop["planned"] == plan.len() && !excluded.is_empty() && excluded.len() <= plan.len(),
        "incomplete stop"
    );
    for (i, (trial, job)) in excluded.iter().zip(&plan).enumerate() {
        let p = &job["profile"];
        let offered = count(p, "rate")? * count(p, "seconds")?;
        ensure!(
            trial["id"] == job["id"]
                && valid_sha(label(trial, "trace_sha256")?)
                && trial["offered"] == offered
                && (1..=offered).contains(&count(trial, "correct")?)
                && object(&trial["ena"])?.len() == 2,
            "invalid excluded trial"
        );
        let mut exceeded = false;
        for role in ["driver", "server"] {
            let counters = &trial["ena"][role];
            ensure!(object(counters)?.len() == 5, "invalid ENA evidence");
            for key in ["bw_in", "bw_out", "pps", "conntrack", "linklocal"] {
                exceeded |= count(counters, &format!("{key}_allowance_exceeded"))? > 0;
            }
        }
        ensure!(exceeded == (i + 1 == excluded.len()), "wrong stop boundary");
    }
    Ok((excluded.len(), plan.len()))
}

fn check_link(panel: &str, link: &Value, rows: &[&Value]) -> Result<()> {
    let mut demand = 0f64;
    for job in jobs(panel)? {
        let p = &job["profile"];
        let route = &p["routes"][0];
        let bytes = label(route, "request")?
            .len()
            .max(label(route, "response")?.len());
        demand = demand.max((bytes + 512) as f64 * number(p, "rate")? * 8. / 1e6);
    }
    ensure!(
        link["ena_clear"] == true
            && demand * 2. < 6250.
            && close(number(link, "planned_mbps_each_direction")?, demand),
        "invalid preflight"
    );
    let floor = if transfer(panel) { demand * 2. } else { 0. };
    let mut minimum = f64::INFINITY;
    for observer in ["driver", "server"] {
        for sender in ["driver", "server"] {
            let rates = list(&link["mbps_by_observer_then_sender"][observer][sender])?;
            ensure!(rates.len() == 3, "missing probe samples");
            for rate in rates {
                let v = num(rate)?;
                ensure!(v > floor && v < 1e6, "insufficient measured bandwidth");
                minimum = minimum.min(v);
            }
        }
    }
    for r in rows {
        ensure!(
            (minimum - number(r, "probe_min_mbps")?).abs() <= 0.00051,
            "probe minimum"
        );
    }
    Ok(())
}

pub(super) fn workers(files: &Files, proof: &Proof) -> Result<()> {
    ensure!(
        files.has("lambda.csv") == !proof.workers.is_empty(),
        "missing or unbound Lambda table"
    );
    if proof.workers.is_empty() {
        return Ok(());
    }
    let mut seen = BTreeMap::<_, Vec<_>>::new();
    for r in files.rows("lambda.csv")? {
        let pair = count(&r, "pair")?;
        ensure!(
            proof.workers.contains_key(&pair),
            "unknown Lambda guest pair"
        );
        seen.entry(pair)
            .or_default()
            .push(label(&r, "trace_sha256")?.to_owned());
        let n = count(&r, "correct")?;
        let workers = count(&r, "workers")?;
        let duration = count(&r, "duration_s")?;
        let rate = count(&r, "rate_each")?;
        let lanes = count(&r, "lanes")?;
        ensure!(
            n > 0
                && r["scheduled"] == n
                && workers
                    .checked_mul(rate)
                    .and_then(|m| m.checked_mul(duration))
                    == Some(n)
                && count(&r, "deadline_misses")? <= n
                && number(&r, "min_ready_margin_ms")? > 0.
                && count(&r, "source_ips")? >= count(&r, "source_groups")?
                && lanes == 16 * workers
                && (1..=lanes).contains(&count(&r, "source_ports")?),
            "inconsistent Lambda trial"
        );
        ensure!(
            r.get("mode") == Some(&Value::Null)
                || (matches!(label(&r, "mode")?, "cli" | "sdk")
                    && number(&r, "controller_s")?
                        > duration as f64 + number(&r, "lead_ms")? / 1000.),
            "inconsistent worker timing"
        );
    }
    for digests in seen.values_mut() {
        digests.sort()
    }
    ensure!(
        seen == proof.workers,
        "Lambda traces differ from verified workers"
    );
    Ok(())
}

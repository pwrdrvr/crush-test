//! Publish only workload digests, arm labels and observations. Source addresses,
//! receipts, application payloads, paths and SSH aliases stay in private state.
use super::design::Point;
use super::*;
use std::collections::BTreeMap;
use std::fmt::Write;

fn stable(total: &Value, seconds: u64) -> Result<bool> {
    let bins = list(&total["per_second"])?;
    ensure!(bins.len() == seconds as usize, "missing one-second buckets");
    let count = uint(&total["in_window"])?;
    if count == 0 || seconds < 10 {
        return Ok(false);
    }
    for bin in bins {
        if (uint(bin)? * seconds).abs_diff(count) * 10 > count {
            return Ok(false);
        }
    }
    Ok(true)
}

// Independent lanes can run at very different speeds. A fast response
// on one lane must not make a capacity result look like the requested mix.
fn capacity_mix(p: &Plan, summary: &Value) -> Result<bool> {
    let count = uint(&summary["total"]["in_window"])?;
    let mut weights = BTreeMap::new();
    for route in &p.routes {
        *weights.entry(route.key()).or_insert(0u64) += 1;
    }
    for (key, weight) in weights {
        let actual = uint(&summary["routes"][key]["in_window"])? * p.routes.len() as u64;
        let expected = count * weight;
        if actual.abs_diff(expected) * 10 > expected {
            return Ok(false);
        }
    }
    Ok(count > 0)
}

pub(super) fn row(s: &Schedule, w: &Window, r: &Value) -> Result<Value> {
    let h = &r["headroom"];
    let total = &r["summary"]["total"];
    let p = &s.spec.profile;
    let matched = matches!(w.point, Point::Rate(_));
    let mut issues = Vec::new();
    if h["generator_cpu_ok"] != true {
        issues.push("generator CPU");
    }
    if h["network_ok"].is_null() {
        issues.push("unverified network");
    } else if h["network_ok"] != true {
        issues.push("network limit");
    }
    if num(&h["target_steal_pct"])? >= 1. {
        issues.push("target steal");
    }
    if matched && num(&total["due_release_us"]["p99"])? > s.spec.max_release_p99_us as f64 {
        issues.push("dispatch lag");
    }
    if uint(&total["errors"])? != 0 {
        issues.push("request errors");
    }
    if uint(&total["dropped"])? != 0 {
        issues.push("drops");
    }
    if uint(&total["drained"])? > uint(&r["warmed_lanes"])? {
        issues.push("backlog");
    }
    if r["persistent_lanes"] != r["warmed_lanes"] {
        issues.push("lost lanes");
    }
    if uint(&total["correct"])? == 0 {
        issues.push("no correct responses");
    }
    if p.warmup_ms < 1000 {
        issues.push("short warmup");
    }
    let is_stable = stable(total, p.seconds)?;
    if !matched && !is_stable {
        issues.push("unstable or short window");
    }
    if !matched && !capacity_mix(p, &r["summary"])? {
        issues.push("route mix drift");
    }
    let mut server = r["server"].clone();
    server
        .as_object_mut()
        .context("expected process costs")?
        .remove("revision");
    let mut routes = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (i, route) in p.routes.iter().enumerate() {
        if seen.insert(route.key()) {
            let key = format!("r{:02}-{}", i + 1, route.name.as_deref().unwrap_or("route"));
            routes.insert(key, &r["summary"]["routes"][route.key()]);
        }
    }
    Ok(json!({
        "window":w,"evidence_sha256":r["evidence_sha256"],"driver_arch":r["generator_arch"],
        "target_arch":r["target_arch"],"generator_cpu_fraction":r["generator_cpu_fraction"],
        "generator_sha256":r["generator_sha256"],"observer_sha256":r["observer_sha256"],
        "stable":is_stable,"eligible":issues.is_empty(),"issues":issues,"lanes":r["warmed_lanes"],
        "persistent_lanes":r["persistent_lanes"],"server":server,"headroom":h,"total":total,"routes":routes
    }))
}

fn delta(base: &Value, arm: &Value, path: &str) -> Option<f64> {
    let base = base.pointer(path)?.as_f64()?;
    let arm = arm.pointer(path)?.as_f64()?;
    (base > 0.).then(|| 100. * (arm / base - 1.))
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.
}

fn compare(s: &Schedule, rows: &[Value]) -> Result<(Vec<Value>, Vec<Value>)> {
    let mut comparisons = Vec::new();
    let mut peaks = BTreeMap::<(&str, Point), Vec<f64>>::new();
    let reference = s.spec.arms[0].name.as_str();
    ensure!(rows.len() == s.windows.len(), "incomplete results");
    for block in rows.chunks_exact(s.spec.arms.len()) {
        let base = block
            .iter()
            .find(|r| r["window"]["arm"] == reference)
            .context("missing reference arm")?;
        for r in block {
            let w: Window = serde_json::from_value(r["window"].clone())?;
            let arm = text(&r["window"]["arm"])?;
            if r["eligible"] == true && r["stable"] == true {
                peaks
                    .entry((arm, w.point))
                    .or_default()
                    .push(num(&r["total"]["goodput"])?);
            }
            if arm == reference {
                continue;
            }
            let ok = base["eligible"] == true && r["eligible"] == true;
            let change = |path| if ok { delta(base, r, path) } else { None };
            let latency = |path| {
                if matches!(w.point, Point::Rate(_)) {
                    change(path)
                } else {
                    None
                }
            };
            comparisons.push(json!({
                "block":w.block,"point":w.point,"reference":reference,"arm":arm,
                "reference_slot":base["window"]["slot"],"slot":w.slot,"eligible":ok,
                "goodput_pct":change("/total/goodput"),"cpu_pct":change("/server/cpu_us_per_correct"),
                "switches_pct":change("/server/switches_per_correct"),
                "p50_pct":latency("/total/due_validated_us/p50"),
                "p95_pct":latency("/total/due_validated_us/p95"),
                "p99_pct":latency("/total/due_validated_us/p99"),
                "p999_pct":latency("/total/due_validated_us/p999")
            }));
        }
    }
    // No cherry-picking individual windows: every repeat at the chosen
    // point must pass. Capacity and offered-rate sweeps stay separate.
    let mut best = BTreeMap::<(&str, &str), (Point, f64)>::new();
    for ((arm, point), values) in peaks {
        if values.len() != s.spec.repeats {
            continue;
        }
        let mode = match point {
            Point::Rate(_) => "rate",
            Point::Concurrency(_) => "concurrency",
        };
        let rate = median(values);
        let entry = best.entry((arm, mode)).or_insert((point, rate));
        if rate > entry.1 {
            *entry = (point, rate);
        }
    }
    let best=best.into_iter().map(|((arm,_),(point,value))|
        json!({"arm":arm,"point":point,"median_goodput":value,"windows":s.spec.repeats})
    ).collect();
    Ok((comparisons, best))
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(t) => t.clone(),
        Value::Null => String::new(),
        _ => v.to_string(),
    }
}
fn point(row: &Value) -> String {
    if let Some(n) = row["rate"].as_u64() {
        format!("{n} req/s")
    } else {
        format!("{} lanes", row["concurrency"])
    }
}

fn observations(rows: &[Value]) -> Result<Vec<u8>> {
    let mut csv = csv::Writer::from_writer(Vec::new());
    let stats = [
        "offered",
        "admitted",
        "sent",
        "correct",
        "errors",
        "dropped",
        "late_starts",
        "deadline_misses",
        "drained",
        "validated_bytes",
        "goodput",
    ];
    let mut labels = vec![
        "slot", "block", "repeat", "arm", "setting", "scope", "eligible", "issues",
    ];
    labels.extend(stats);
    labels.extend([
        "p50_us",
        "p95_us",
        "p99_us",
        "p999_us",
        "release_p99_us",
        "dispatch_p99_us",
        "user_us_per_correct",
        "sys_us_per_correct",
        "voluntary_per_correct",
        "involuntary_per_correct",
        "generator_active_fraction",
        "network_ok",
        "to_target_mbps",
        "to_generator_mbps",
    ]);
    csv.write_record(labels)?;
    for row in rows {
        let w = &row["window"];
        let total = std::iter::once(("total", &row["total"]));
        let routes = row["routes"]
            .as_object()
            .context("missing routes")?
            .iter()
            .map(|(key, t)| (key.as_str(), t));
        for (scope, t) in total.chain(routes) {
            let mut fields = vec![
                scalar(&w["slot"]),
                scalar(&w["block"]),
                scalar(&w["repeat"]),
                scalar(&w["arm"]),
                point(&w["point"]),
                scope.to_owned(),
                scalar(&row["eligible"]),
                list(&row["issues"])?
                    .iter()
                    .map(scalar)
                    .collect::<Vec<_>>()
                    .join(", "),
            ];
            fields.extend(stats.map(|key| scalar(&t[key])));
            fields.extend(
                ["p50", "p95", "p99", "p999"].map(|key| scalar(&t["due_validated_us"][key])),
            );
            fields.push(scalar(&t["due_release_us"]["p99"]));
            fields.push(scalar(&t["release_send_us"]["p99"]));
            // Per-process counters apply only to the complete mix.
            for key in [
                "user_us_per_correct",
                "sys_us_per_correct",
                "voluntary_per_correct",
                "involuntary_per_correct",
            ] {
                fields.push(if scope == "total" {
                    scalar(&row["server"][key])
                } else {
                    String::new()
                });
            }
            fields.extend(
                [
                    "generator_active_fraction",
                    "network_ok",
                    "to_target_mbps",
                    "to_generator_mbps",
                ]
                .map(|key| scalar(&row["headroom"][key])),
            );
            csv.write_record(fields)?;
        }
    }
    Ok(csv.into_inner()?)
}

fn contrasts(pairs: &[Value]) -> Result<Vec<u8>> {
    let mut csv = csv::Writer::from_writer(Vec::new());
    let fields = [
        "block",
        "point",
        "reference",
        "arm",
        "reference_slot",
        "slot",
        "eligible",
        "goodput_pct",
        "cpu_pct",
        "switches_pct",
        "p50_pct",
        "p95_pct",
        "p99_pct",
        "p999_pct",
    ];
    csv.write_record(fields)?;
    for pair in pairs {
        csv.write_record(fields.map(|key| {
            if key == "point" {
                point(&pair[key])
            } else {
                scalar(&pair[key])
            }
        }))?;
    }
    Ok(csv.into_inner()?)
}

fn metric(v: &Value, percent: bool) -> String {
    v.as_f64()
        .map(|n| {
            if percent {
                format!("{n:+.2}%")
            } else {
                format!("{n:.2}")
            }
        })
        .unwrap_or_else(|| "—".into())
}

fn html(rows: &[Value], pairs: &[Value], best: &[Value]) -> Result<String> {
    // Only validated arm names, numeric values and fixed labels are inserted.
    let mut h = String::from(
        r#"<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none';style-src 'unsafe-inline'">
<title>Crush Test · Off-host comparison</title>
<style>
body{color:#132e39;background:#f5f8f6;font:16px/1.5 system-ui;margin:4vw auto;max-width:78rem;padding:0 3vw}
h1,h2{line-height:1.15;letter-spacing:-.025em}h1{font-size:2.25rem}h2{margin:2.4rem 0 .5rem}
p{max-width:78ch}a{color:#006665;margin-right:1em}div{overflow:auto;background:white;border:1px solid #ceddda}
table{border-collapse:collapse;min-width:100%;font-size:.91rem;font-variant-numeric:tabular-nums;white-space:nowrap}
td,th{padding:.6em .9em;text-align:right;border-bottom:1px solid #dee9e5}
th,td:first-child{text-align:left}th{background:#133b46;color:white}tr.bad{background:#fff0dd;color:#743b0e}
</style><main><h1>Off-host HTTP comparison</h1>
<nav><a href="observations.csv">Window and route data</a><a href="comparisons.csv">Paired changes</a><a href="report.json">Full report</a></nav>
<h2>Best sustained goodput observed</h2>
<p>Median correct replies per second at each arm's best observed setting. Every repeat must pass the headroom and stability checks. Offered-rate and concurrency sweeps are separate.</p>"#,
    );
    if best.is_empty() {
        h.push_str("<p>No setting qualified across all repeats.</p>");
    } else {
        h.push_str("<div><table><tr><th>Arm<th>Setting<th>Correct/s<th>Repeats</tr>");
        for v in best {
            write!(
                h,
                "<tr><td>{}<td>{}<td>{}<td>{}</tr>",
                text(&v["arm"])?,
                point(&v["point"]),
                metric(&v["median_goodput"], false),
                v["windows"]
            )?;
        }
        h.push_str("</table></div>");
    }
    h.push_str("<h2>Paired changes</h2><p>Each row compares one arm with its reference in the same block. Lower CPU cost and lower latency are better. Dashes indicate excluded pairs, zero baselines or latency at unmatched load.</p><div><table><tr><th>Block<th>Setting<th>Reference<th>Arm<th>Goodput<th>CPU/reply<th>Switches/reply<th>p99<th>p99.9</tr>");
    for v in pairs {
        let class = if v["eligible"] == true { "" } else { "bad" };
        write!(
            h,
            "<tr class='{class}'><td>{}<td>{}<td>{}<td>{}",
            v["block"],
            point(&v["point"]),
            text(&v["reference"])?,
            text(&v["arm"])?
        )?;
        for k in [
            "goodput_pct",
            "cpu_pct",
            "switches_pct",
            "p99_pct",
            "p999_pct",
        ] {
            write!(h, "<td>{}", metric(&v[k], true))?;
        }
        h.push_str("</tr>");
    }
    h.push_str("</table></div><h2>All windows in execution order</h2><p>Latency spans intended arrival to validated reply. CPU cost includes system and user time. Amber rows remain visible and do not qualify for comparisons.</p><div><table><tr><th>Slot<th>Arm<th>Setting<th>Correct/s<th>p99 µs<th>CPU µs/reply<th>Drops<th>Errors<th>Deadline misses<th>Exclusions</tr>");
    for v in rows {
        let w = &v["window"];
        let t = &v["total"];
        let class = if v["eligible"] == true { "" } else { "bad" };
        let issues = list(&v["issues"])?
            .iter()
            .map(scalar)
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            h,
            "<tr class='{class}'><td>{}<td>{}<td>{}<td>{}<td>{}<td>{}<td>{}<td>{}<td>{}<td>{issues}</tr>",
            w["slot"],
            text(&w["arm"])?,
            point(&w["point"]),
            metric(&t["goodput"], false),
            metric(&t["due_validated_us"]["p99"], false),
            metric(&v["server"]["cpu_us_per_correct"], false),
            t["dropped"],
            t["errors"],
            t["deadline_misses"]
        )?;
    }
    h.push_str("</table></div></main></html>");
    Ok(h)
}

pub(super) fn write(out: &Path, s: &Schedule, rows: Vec<Value>, chain: &str) -> Result<Value> {
    let (pairs, best) = compare(s, &rows)?;
    let index = html(&rows, &pairs, &best)?;
    let csv = observations(&rows)?;
    let changes = contrasts(&pairs)?;
    let summary = json!({"series_sha256":s.id,"evidence_chain":chain,"windows":rows.len(),"comparisons":pairs.len(),
        "eligible_comparisons":pairs.iter().filter(|r|r["eligible"]==true).count(),"best_sustained":best});
    let p = &s.spec.profile;
    let report = json!({"version":1,"summary":summary,
        "policy":{"warmup_ms":p.warmup_ms,"seconds":p.seconds,"deadline_us":p.deadline_us,
        "max_release_p99_us":s.spec.max_release_p99_us,"minimum_stable_seconds":10,"max_bin_deviation_pct":10,
        "max_capacity_route_deviation_pct":10},
        "windows":rows,"comparisons":pairs});
    fresh(out)?;
    atomic(&out.join("observations.csv"), &csv, true)?;
    atomic(&out.join("comparisons.csv"), &changes, true)?;
    save(out.join("report.json"), &report)?;
    atomic(&out.join("index.html"), index.as_bytes(), true)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_requires_the_weighted_mix_within_ten_percent() -> Result<()> {
        let mut p: Plan = serde_json::from_str(crate::profile("mixed")?)?;
        p.routes[2] = p.routes[0].clone();
        p.validate()?;
        for binary in 0..=300 {
            let summary = json!({"total":{"in_window":300},"routes":{
                "binary":{"in_window":binary},"echo":{"in_window":300-binary}}});
            assert_eq!(capacity_mix(&p, &summary)?, (90..=110).contains(&binary));
        }
        Ok(())
    }
}

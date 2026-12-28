//! Match blocks in plan order and preserve the public table schemas.
use crate::state::{num, text, uint};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub(super) const TRIALS: &str = "
pair panel series block slot arm engine workers route request_bytes response_bytes mode rate
burst lanes seconds warmup_ms deadline_us driver_workers generator_cpus price_workers
offered admitted sent correct validated_bytes errors dropped busy expired broken late_starts
deadline_misses in_window drained goodput on_time on_time_pct per_second goodput_cv_pct
min_rps max_rps warm_calls min_lane max_lane release_p50_us release_p95_us release_p99_us
release_p999_us release_max_us dispatch_p50_us dispatch_p95_us dispatch_p99_us
dispatch_p999_us dispatch_max_us http_p50_us http_p95_us http_p99_us http_p999_us
http_max_us latency_p50_us latency_p95_us latency_p99_us latency_p999_us latency_max_us
web_user_us web_sys_us web_voluntary web_involuntary web_cpu_us web_switches price_user_us
price_sys_us price_voluntary price_involuntary price_cpu_us price_switches gen_user_us
gen_sys_us gen_voluntary gen_involuntary gen_cpu_us gen_switches gen_elapsed_s gen_pct
price_pct web_pct nic_pct server_window_s server_rx_mbps server_tx_mbps server_steal_pct
server_ena_exceeded driver_window_s driver_rx_mbps driver_tx_mbps driver_steal_pct
driver_ena_exceeded network_checked clean_fixed tail_n tail_waited_pct tail_mean_release_us
tail_mean_prior_response_us tail_mean_ready_to_send_us tail_mean_send_to_verified_us
tail_max_second_pct tail_max_lane_pct after_window_send_us trial_s checkpoint_s trace_bytes
trace_sha256 plan_sha256 probe_min_mbps probe_margin driver_hash server_hash";

pub(super) const PAIRS: &str = "
pair panel series block baseline candidate web_cpu_us_change_pct price_cpu_us_change_pct
gen_cpu_us_change_pct web_switches_change_pct goodput_change_pct latency_p50_us_change_pct
latency_p95_us_change_pct latency_p99_us_change_pct latency_p999_us_change_pct
both_network_checked both_clean_fixed";

pub(super) const LAMBDA: &str = "
pair order mode controller_s trace_sha256 memory_mb workers rate_each burst_each duration_s
lead_ms min_ready_margin_ms max_barrier_lag_us max_first_send_us source_groups source_ips
source_ports lanes scheduled correct deadline_misses release_p50_us release_p95_us
release_p99_us release_p999_us release_max_us dispatch_p50_us dispatch_p95_us
dispatch_p99_us dispatch_p999_us dispatch_max_us due_send_p50_us due_send_p95_us
due_send_p99_us due_send_p999_us due_send_max_us latency_p50_us latency_p95_us
latency_p99_us latency_p999_us";

const EFFECTS: [&str; 9] = [
    "web_cpu_us",
    "price_cpu_us",
    "gen_cpu_us",
    "web_switches",
    "goodput",
    "latency_p50_us",
    "latency_p95_us",
    "latency_p99_us",
    "latency_p999_us",
];

fn summary_metrics() -> impl Iterator<Item = &'static str> {
    EFFECTS
        .into_iter()
        .filter(|k| !matches!(*k, "price_cpu_us" | "gen_cpu_us"))
}

pub(super) fn summary_columns() -> String {
    let mut columns =
        "pair panel series baseline candidate blocks clean_blocks network_checked_blocks"
            .to_string();
    for label in ["all", "clean"] {
        for metric in summary_metrics() {
            for stat in ["median_pct", "min_pct", "max_pct", "lower_blocks"] {
                columns.push_str(&format!(" {label}_{metric}_{stat}"));
            }
        }
    }
    columns
}

fn groups<'a>(rows: &'a [Value], fields: &[&str]) -> Vec<Vec<&'a Value>> {
    let mut indexes = HashMap::new();
    let mut groups = Vec::new();
    for row in rows {
        let key = fields.iter().map(|k| &row[*k]).collect::<Vec<_>>();
        let index = *indexes.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(row);
    }
    groups
}

pub(super) fn comparisons(rows: &[Value]) -> Result<Vec<Value>> {
    let mut pairs = Vec::new();
    for group in groups(rows, &["pair", "panel", "series", "block"]) {
        let mut arms = HashMap::new();
        for row in group {
            ensure!(
                arms.insert(text(&row["arm"])?, row).is_none(),
                "duplicate arm"
            );
        }
        for (a, b) in [
            ("T", "U"),
            ("TI", "UI"),
            ("T", "AA"),
            ("U", "UU"),
            ("T", "T1"),
            ("TP4", "UP4"),
            ("TP4", "T"),
            ("UP4", "U"),
        ] {
            let (Some(x), Some(y)) = (arms.get(a), arms.get(b)) else {
                continue;
            };
            for key in ["plan_sha256", "server_hash", "driver_hash"] {
                ensure!(
                    text(&x[key])? == text(&y[key])?,
                    "unmatched profiles or binaries"
                );
            }
            let mut out = json!({"pair":x["pair"], "panel":x["panel"], "series":x["series"], "block":x["block"], "baseline":a, "candidate":b});
            for metric in EFFECTS {
                let (base, candidate) = (num(&x[metric])?, num(&y[metric])?);
                out[format!("{metric}_change_pct")] = if base == 0. {
                    Value::Null
                } else {
                    let change = 100. * (candidate / base - 1.);
                    ensure!(change.is_finite(), "non-finite change");
                    json!(change)
                };
            }
            let both = |k: &str| -> Result<Value> { Ok(json!(uint(&x[k])?.min(uint(&y[k])?))) };
            out["both_network_checked"] = both("network_checked")?;
            out["both_clean_fixed"] = if uint(&x["rate"])? > 0 {
                both("clean_fixed")?
            } else {
                Value::Null
            };
            pairs.push(out);
        }
    }
    ensure!(!pairs.is_empty(), "no paired comparisons");
    Ok(pairs)
}

pub(super) fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some((values[(n - 1) / 2] + values[n / 2]) / 2.)
}

pub(super) fn summarize(pairs: &[Value]) -> Vec<Value> {
    let keys = ["pair", "panel", "series", "baseline", "candidate"];
    let mut summary = Vec::new();
    for group in groups(pairs, &keys) {
        let mut out = json!({});
        for key in keys {
            out[key] = group[0][key].clone();
        }
        let clean = group
            .iter()
            .copied()
            .filter(|r| r["both_clean_fixed"] == 1)
            .collect::<Vec<_>>();
        out["blocks"] = json!(group.len());
        out["clean_blocks"] =
            json!((!group[0]["both_clean_fixed"].is_null()).then_some(clean.len()));
        out["network_checked_blocks"] = json!(
            group
                .iter()
                .filter(|r| r["both_network_checked"] == 1)
                .count()
        );
        for (label, selected) in [("all", &group), ("clean", &clean)] {
            for metric in summary_metrics() {
                let col = format!("{metric}_change_pct");
                let values = selected
                    .iter()
                    .filter_map(|r| r[&col].as_f64())
                    .collect::<Vec<_>>();
                let prefix = format!("{label}_{metric}");
                out[format!("{prefix}_min_pct")] = json!(values.iter().copied().reduce(f64::min));
                out[format!("{prefix}_max_pct")] = json!(values.iter().copied().reduce(f64::max));
                out[format!("{prefix}_lower_blocks")] =
                    json!((!values.is_empty()).then(|| values.iter().filter(|&&v| v < 0.).count()));
                out[format!("{prefix}_median_pct")] = json!(median(values));
            }
        }
        summary.push(out);
    }
    summary
}

// Preserve the published notation for tiny percentages, including the exponent width.
pub(super) fn decimal(value: f64) -> String {
    let s = format!("{value:?}");
    if let Some((mantissa, power)) = s.split_once("e-") {
        format!("{mantissa}e-{power:0>2}")
    } else if let Some((mantissa, power)) = s.split_once('e') {
        format!("{mantissa}e+{power:0>2}")
    } else {
        s
    }
}

// Markdown and the interactive viewer use the same rounded inputs as CSV readers.
fn cell(value: &mut Value, column: &str) -> Result<String> {
    Ok(match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => {
            let rounded: f64 = format!("{:.6}", num(value)?).parse()?;
            *value = json!(rounded);
            decimal(rounded)
        }
        Value::Number(n) => n.to_string(),
        Value::Array(_) if column == "per_second" => value.to_string(),
        _ => anyhow::bail!("invalid value for {column}"),
    })
}

pub(super) fn save(path: &Path, columns: &str, rows: &mut [Value]) -> Result<()> {
    let mut w = csv::Writer::from_path(path)?;
    w.write_record(columns.split_whitespace())?;
    for row in rows {
        for col in columns.split_whitespace() {
            w.write_field(cell(
                row.get_mut(col).with_context(|| format!("missing {col}"))?,
                col,
            )?)?;
        }
        w.write_record(None::<&[u8]>)?;
    }
    w.flush()?;
    Ok(())
}

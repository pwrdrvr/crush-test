//! Offline viewer and sustained-goodput checks use the same capacity criteria.
use super::{Stops, tables::median};
use crate::state::{list, num, text, uint};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const PANELS: [(&str, &str); 5] = [
    ("pressure", "Connection sweep"),
    ("headroom", "Generator workers"),
    ("upstream", "Price service workers"),
    ("width", "Extended connection sweep"),
    ("sustained", "Matched fixed rates"),
];

fn panel_index(row: &Value) -> Option<usize> {
    PANELS.iter().position(|(name, _)| row["panel"] == *name)
}

pub(super) fn flags(row: &Value) -> Result<Vec<&'static str>> {
    let mut failures = vec![];
    for (failed, reason) in [
        (
            row["errors"] != 0
                || row["dropped"] != 0
                || num(&row["goodput"])? < 0.99 * num(&row["rate"])?,
            "delivery",
        ),
        (num(&row["goodput_cv_pct"])? > 3., "variation"),
        (num(&row["gen_pct"])? >= 80., "driver"),
        (num(&row["price_pct"])? >= 80., "price"),
        (num(&row["nic_pct"])? >= 50., "NIC"),
        (row["network_checked"] != 1, "ENA"),
    ] {
        if failed {
            failures.push(reason);
        }
    }
    if row["probe_margin"].is_null() {
        failures.push("no probe");
    } else if num(&row["probe_margin"])? <= 2. {
        failures.push("link");
    }
    Ok(failures)
}

const LABELS: [&str; 5] = ["panel", "series", "arm", "route", "mode"];
const METRICS: &str = "
pair block workers lanes driver_workers generator_cpus price_workers rate burst seconds warmup_ms
response_bytes offered admitted sent correct errors dropped busy expired broken deadline_misses
late_starts drained goodput goodput_cv_pct web_cpu_us web_switches web_user_us web_sys_us
latency_p50_us latency_p95_us latency_p99_us latency_p999_us release_p99_us dispatch_p99_us
http_p99_us gen_pct price_pct nic_pct network_checked probe_margin tail_n tail_mean_release_us
tail_mean_prior_response_us tail_mean_ready_to_send_us tail_mean_send_to_verified_us tail_waited_pct";

fn label(s: &str) -> Result<&str> {
    ensure!(
        (1..=80).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b)),
        "invalid label"
    );
    Ok(s)
}

struct ViewerNumbers;

impl serde_json::ser::Formatter for ViewerNumbers {
    fn write_f64<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        writer.write_all(super::tables::decimal(value).as_bytes())
    }
}

pub(super) fn viewer(rows: &[Value], stops: &Stops) -> Result<String> {
    ensure!(!rows.is_empty(), "no results");
    let fields = LABELS
        .into_iter()
        .chain(["per_second"])
        .chain(METRICS.split_whitespace())
        .chain(["checks"])
        .collect::<Vec<_>>();
    let mut data = vec![];
    for row in rows {
        let mut values = vec![];
        for k in LABELS {
            values.push(json!(label(text(&row[k])?)?));
        }
        let counts = list(&row["per_second"])?;
        let sum = counts.iter().try_fold(0u64, |sum, v| {
            sum.checked_add(uint(v)?).context("counter overflow")
        })?;
        ensure!(
            counts.len() as u64 == uint(&row["seconds"])? && sum == uint(&row["in_window"])?,
            "invalid per-second goodput"
        );
        values.push(row["per_second"].clone());
        for k in METRICS.split_whitespace() {
            let v = &row[k];
            values.push(if k == "probe_margin" && v.is_null() {
                Value::Null
            } else {
                let n = num(v)?;
                if n.fract() == 0. {
                    json!(n as i64)
                } else {
                    v.clone()
                }
            });
        }
        values.push(if panel_index(row).is_some() {
            json!(flags(row)?)
        } else {
            Value::Null
        });
        data.push(values);
    }
    let mut encoded = vec![];
    (fields, data).serialize(&mut serde_json::Serializer::with_formatter(
        &mut encoded,
        ViewerNumbers,
    ))?;
    let payload = String::from_utf8(encoded)?.replace('<', "\\u003c");
    let mut notices = vec![];
    for (pair, panels) in stops {
        for (panel, stop) in panels {
            label(panel)?;
            ensure!(
                stop["reason"] == "ENA allowance exceeded",
                "unexpected stop"
            );
            notices.push(format!("Pair {pair} / {panel} stopped after {} of {} windows. ENA allowance exceeded. The entire panel is excluded. See evidence.json.", list(&stop["excluded"])?.len(), uint(&stop["planned"])?));
        }
    }
    let warning = if notices.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="note warn">{}</p>"#, notices.join("<br>"))
    };
    Ok(include_str!("../../bench/explore.html")
        .replace("<!--STOPS-->", &warning)
        .replace("<!--TRIALS-->", &payload))
}

pub(super) fn commas(n: u64) -> String {
    let mut s = n.to_string();
    for i in (1..s.len()).rev().skip(2).step_by(3) {
        s.insert(i, ',');
    }
    s
}

const INTRO: &str = "# Sustained goodput checks

Rates are medians of validated replies per measured second, excluding drain. Each row keeps all trials at one setting. Latencies are trial medians in µs. Misses are counts of correct replies later than 5 ms across those trials.

Each passing window had no errors or drops, delivered at least 99% of scheduled demand if applicable, and stayed at or below 3% variation in one-second goodput (population standard deviation divided by mean). The driver and price service each needed under 80% of their assigned CPUs. The busiest NIC direction had to stay below half of baseline, all ENA allowance counters had to stay clear, and the slowest measured calibration had to exceed twice the busiest observed direction. A missing probe makes that margin unknown.

The table shows the maximum CV, CPU and NIC percentages and minimum bandwidth multiple across each row. D and P denote driver and price worker counts. For closed loop, read latency from lane availability. Fixed rates measure from intended arrival. Check for further gains with more lanes and generator workers before concluding that a server plateau exists.";
const HEADER: &str = "| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |
| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |";

pub(super) fn capacity(rows: &[Value]) -> Result<String> {
    let mut panels = BTreeMap::new();
    for row in rows {
        let Some(index) = panel_index(row) else {
            continue;
        };
        let arm = match text(&row["arm"])? {
            "T" | "TP4" => "Tokio",
            "U" | "UP4" => "Unslow",
            _ => anyhow::bail!("unexpected capacity arm"),
        };
        let key = (
            uint(&row["lanes"])?,
            uint(&row["rate"])?,
            uint(&row["driver_workers"])?,
            uint(&row["price_workers"])?,
            arm,
        );
        panels
            .entry((uint(&row["pair"])?, index))
            .or_insert_with(BTreeMap::new)
            .entry(key)
            .or_insert_with(Vec::new)
            .push(row);
    }
    let mut sections = vec![INTRO.to_owned()];
    if panels.is_empty() {
        sections.push("This export has no pressure or high-rate panel.".into());
    }
    for ((pair, index), panel) in panels {
        sections.push(format!("## Pair {pair} · {}", PANELS[index].1));
        let mut lines = vec![HEADER.to_owned()];
        for ((lanes, rate, driver, price, arm), group) in panel {
            let values = |k: &str| group.iter().map(|r| num(&r[k])).collect::<Result<Vec<_>>>();
            let med = |k: &str| -> Result<String> {
                Ok(commas(
                    median(values(k)?)
                        .context("no observations")?
                        .round_ties_even() as u64,
                ))
            };
            let high = |k: &str| {
                values(k)?
                    .into_iter()
                    .reduce(f64::max)
                    .context("no observations")
            };
            let mut review = BTreeSet::new();
            let mut ok = 0;
            let mut misses = 0u64;
            let mut margin = f64::INFINITY;
            for row in &group {
                let issues = flags(row)?;
                ok += usize::from(issues.is_empty());
                review.extend(issues);
                misses = misses
                    .checked_add(uint(&row["deadline_misses"])?)
                    .context("miss count overflow")?;
                margin = margin.min(row["probe_margin"].as_f64().unwrap_or(0.));
            }
            let review = if review.is_empty() {
                "—".into()
            } else {
                review.into_iter().collect::<Vec<_>>().join(", ")
            };
            let link = if margin > 0. {
                format!("{margin:.2}×")
            } else {
                "—".into()
            };
            let demand = if rate == 0 {
                "Closed".into()
            } else {
                commas(rate)
            };
            lines.push(format!(
                "| {lanes} | {demand} | {driver} / {price} | {arm} | {} | {} / {} | {} | {:.2} | {:.1} / {:.1} | {:.1} | {link} | {ok}/{} | {review} |",
                med("goodput")?, med("latency_p99_us")?, med("latency_p999_us")?, commas(misses),
                high("goodput_cv_pct")?, high("gen_pct")?, high("price_pct")?, high("nic_pct")?, group.len()
            ));
        }
        sections.push(lines.join("\n"));
    }
    Ok(sections.join("\n\n") + "\n")
}

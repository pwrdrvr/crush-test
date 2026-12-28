//! Repeat controls compare matched windows, never pooled requests.
use super::{render::commas, tables::median};
use crate::state::{num, text, uint};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

const INTRO: &str = "# Repeated controls and time per comparison

Use the median change within matched blocks for the CPU effect. A/A columns give the median **absolute** percentage change between two runs of the same executable and schedule in that block, for server CPU, arrival p99 and p99.9 respectively. Do not pool requests across blocks.

A healthy window has zero drops and errors, at least 99% of offered work completed in the window, clear ENA counters, under 80% of assigned CPUs for the driver and price processes and under 50% of baseline bandwidth. These checks qualify a fixed-rate screen. Capacity requires additional tests.";
const HEADER: &str = "| Pair / experiment | Offered/s | Warm + measured s | Valid windows | Wall s | Unslow CPU | Lower CPU | p99 / p99.9 | Tokio A/A % | Unslow A/A % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |";
const NOTES: &str = "Wall time sums trial setup, warmup, measurement, drain and checkpoint time across all four arms. It excludes fleet launch, shared setup, the gaps between trials and teardown. The control panel replaces the Unslow repeat with a one-worker stock arm.

For a 5% p99 or 10% p99.9 regression threshold, a same-binary difference of that size is a warning to collect more evidence. A smaller median difference alone does not prove adequate precision.";
const SCREEN: &str = "The chosen screen requires healthy windows, the same direction and an absolute difference of at most two percentage points between the short and long median CPU effects at each rate. Warmup and measurement duration change together. Four blocks per rate and duration cannot prove equivalence.";

const CPU: &str = "web_cpu_us_change_pct";
const P99: &str = "latency_p99_us_change_pct";
const P999: &str = "latency_p999_us_change_pct";

pub(super) fn agreement(a: f64, b: f64) -> bool {
    a * b > 0. && (a - b).abs() <= 2.
}

fn healthy(r: &Value) -> Result<bool> {
    Ok(r["clean_fixed"] == 1
        && r["network_checked"] == 1
        && r["errors"] == 0
        && num(&r["gen_pct"])? < 80.
        && num(&r["price_pct"])? < 80.
        && num(&r["nic_pct"])? < 50.)
}

fn effect(rows: &[&Value], field: &str, absolute: bool) -> Result<f64> {
    let values = rows
        .iter()
        .map(|r| {
            let n = num(&r[field])?;
            Ok(if absolute { n.abs() } else { n })
        })
        .collect::<Result<Vec<_>>>()?;
    median(values).context("missing repeat effect")
}

fn repeat(rows: &[&Value]) -> Result<String> {
    if rows.is_empty() {
        return Ok("—".into());
    }
    Ok(format!(
        "{:.2} / {:.2} / {:.2}",
        effect(rows, CPU, true)?,
        effect(rows, P99, true)?,
        effect(rows, P999, true)?
    ))
}

struct Protocol {
    cpu: f64,
    wall: f64,
    valid: bool,
}

fn duration(
    sections: &mut Vec<String>,
    pair: u64,
    data: &BTreeMap<(u64, u64), Protocol>,
) -> Result<()> {
    sections.push(format!(
        "## Pair {pair} · Can the shorter protocol screen CPU changes?"
    ));
    sections.push(SCREEN.to_owned());
    let (mut quick, mut full) = (0., 0.);
    for rate in [50_000, 125_000] {
        let short = data.get(&(rate, 10)).context("missing short protocol")?;
        let long = data.get(&(rate, 30)).context("missing long protocol")?;
        let result = if short.valid && long.valid && agreement(short.cpu, long.cpu) {
            "Passed"
        } else {
            "Inconclusive"
        };
        sections.push(format!("**{}/s · {result}.** Short {:+.2}%, long {:+.2}%. The gap was {:.2} percentage points.", commas(rate), short.cpu, long.cpu, (short.cpu-long.cpu).abs()));
        quick += short.wall;
        full += long.wall;
    }
    ensure!(quick > 0., "empty short protocol");
    sections.push(format!("The same 32 trials took {quick:.1} s in the short protocol and {full:.1} s in the long protocol. The longer protocol used {:.2}× the trial time.", full/quick));
    Ok(())
}

pub(super) fn summarize(rows: &[Value], pairs: &[Value]) -> Result<String> {
    let mut groups = BTreeMap::new();
    for r in rows {
        let panel = text(&r["panel"])?;
        if matches!(panel, "control" | "confirm" | "quick" | "duration") {
            groups
                .entry((uint(&r["pair"])?, panel, text(&r["series"])?))
                .or_insert_with(Vec::new)
                .push(r);
        }
    }
    if groups.is_empty() {
        return Ok(format!("{INTRO}\n\nNo repeated controls in this export.\n"));
    }
    let mut lines = vec![HEADER.to_owned()];
    let mut protocols = BTreeMap::new();
    for ((pair, panel, series), trials) in groups {
        let first = trials[0];
        let rate = uint(&first["rate"])?;
        let warm = num(&first["warmup_ms"])? / 1000.;
        let seconds = uint(&first["seconds"])?;
        let contrasts = |a: &str, b: &str| {
            pairs
                .iter()
                .filter(|r| {
                    r["pair"] == pair
                        && r["panel"] == panel
                        && r["series"] == series
                        && r["baseline"] == a
                        && r["candidate"] == b
                })
                .collect::<Vec<_>>()
        };
        let changes = contrasts("T", "U");
        ensure!(changes.len() * 4 == trials.len(), "unmatched repeat blocks");
        let cpu = effect(&changes, CPU, false)?;
        let p99 = effect(&changes, P99, false)?;
        let p999 = effect(&changes, P999, false)?;
        let wins = changes
            .iter()
            .filter(|r| r[CPU].as_f64().is_some_and(|v| v < 0.))
            .count();
        let mut wall = 0.;
        let mut valid = 0;
        for trial in &trials {
            wall += num(&trial["trial_s"])?;
            valid += usize::from(healthy(trial)?);
        }
        lines.push(format!(
            "| {pair} / {panel} | {} | {warm} + {seconds} | {valid}/{} | {wall:.1} | {cpu:+.2}% | {wins}/{} | {p99:+.2}% / {p999:+.2}% | {} | {} |",
            commas(rate), trials.len(), changes.len(), repeat(&contrasts("T","AA"))?, repeat(&contrasts("U","UU"))?
        ));
        if panel == "duration" {
            protocols.entry(pair).or_insert_with(BTreeMap::new).insert(
                (rate, seconds),
                Protocol {
                    cpu,
                    wall,
                    valid: valid == trials.len(),
                },
            );
        }
    }
    let mut sections = vec![INTRO.to_owned(), lines.join("\n"), NOTES.to_owned()];
    for (pair, data) in protocols {
        duration(&mut sections, pair, &data)?;
    }
    Ok(sections.join("\n\n") + "\n")
}

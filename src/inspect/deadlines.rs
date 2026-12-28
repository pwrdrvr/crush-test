//! Locate the first phase to exceed the scheduled deadline.
use super::{folders, label};
use crate::{
    audit,
    cloud::Client,
    plan::{NS, Plan},
    state::{atomic, list, sha, text, uint},
    trace::{self, Trace},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// Reconcile scheduled deadline misses across audited state directories.
#[derive(clap::Args)]
pub struct Deadlines {
    /// Destination CSV.
    out: PathBuf,
    /// State directories in pair order.
    #[arg(required = true)]
    states: Vec<PathBuf>,
    /// Accepted for compatibility. Replay uses the built-in trace reader.
    #[arg(long)]
    binary: Option<PathBuf>,
}

#[derive(Serialize)]
struct Row<'a> {
    pair: usize,
    panel: &'a str,
    series: &'a str,
    block: u64,
    arm: &'a str,
    route: &'a str,
    trace_sha256: &'a str,
    deadline_us: u64,
    deadline_misses: usize,
    before_release: usize,
    waiting_for_lane: usize,
    dispatch: usize,
    after_write: usize,
    waited: usize,
    exchange_over_budget: usize,
    producer_total_ms: String,
    prior_reply_total_ms: String,
    ready_to_send_total_ms: String,
    exchange_total_ms: String,
    slow_exchange_lanes: usize,
    slow_send_span_ns: u64,
    slow_end_span_ns: u64,
    linked_misses: usize,
    linked_late_starts: usize,
    longest_chain: usize,
    most_in_one_second: usize,
    start_99_ns: u64,
    span_99_ns: u64,
    lanes_in_span: usize,
}

#[derive(Default)]
struct Summary {
    crossed: [usize; 4],
    totals: [u128; 4],
    waited: usize,
    slow_lanes: usize,
    slow: usize,
    send_range: Option<(u64, u64)>,
    end_range: Option<(u64, u64)>,
    linked: usize,
    linked_late: usize,
    longest: usize,
    per_second: Vec<usize>,
    events: Vec<(u64, usize)>,
}

fn extend(range: &mut Option<(u64, u64)>, value: u64) {
    let (min, max) = range.get_or_insert((value, value));
    *min = (*min).min(value);
    *max = (*max).max(value);
}

fn span(range: Option<(u64, u64)>) -> u64 {
    range.map_or(0, |(min, max)| max - min)
}

fn milliseconds(ns: u128) -> String {
    format!("{}.{:06}", ns / 1_000_000, ns % 1_000_000)
}

// Trace order within each lane is index order. Drops do not advance the
// previous reply. An on-time reply always ends the current chain.
fn summarize(trace: &Trace, budget: u64, seconds: u64) -> Result<Summary> {
    let mut s = Summary {
        per_second: vec![0; seconds as usize],
        ..Summary::default()
    };
    for (lane, records) in trace.iter().enumerate() {
        let mut previous = 0;
        let mut length = 0;
        let mut slow_lane = false;
        for e in records {
            if e.dropped() {
                continue;
            }
            let available = e.release.max(previous);
            ensure!(
                e.valid() && e.due <= e.release && available <= e.send && e.send <= e.end,
                "bad deadline record"
            );
            previous = e.end;
            if e.end - e.due <= budget {
                length = 0;
                continue;
            }
            s.events.push((e.due, lane));
            *s.per_second
                .get_mut((e.due / NS) as usize)
                .context("arrival outside window")? += 1;
            let times = [e.due, e.release, available, e.send, e.end];
            for (i, phase) in times.windows(2).enumerate() {
                s.totals[i] += u128::from(phase[1] - phase[0]);
                if phase[0] - e.due <= budget && phase[1] - e.due > budget {
                    s.crossed[i] += 1;
                }
            }
            let waited = available > e.release;
            s.waited += usize::from(waited);
            if e.end - e.send > budget {
                slow_lane = true;
                s.slow += 1;
                extend(&mut s.send_range, e.send);
                extend(&mut s.end_range, e.end);
                length = 1;
            } else if length > 0 && waited {
                s.linked += 1;
                s.linked_late += usize::from(e.send - e.due > budget);
                length += 1;
            } else {
                length = 0;
            }
            s.longest = s.longest.max(length);
        }
        s.slow_lanes += usize::from(slow_lane);
    }
    Ok(s)
}

fn concentration(events: &mut [(u64, usize)]) -> Result<(u64, u64, usize)> {
    ensure!(!events.is_empty(), "no deadline misses");
    events.sort_unstable();
    let n = (events.len() * 99).div_ceil(100);
    let (span, start) = events
        .windows(n)
        .map(|w| (w[n - 1].0 - w[0].0, w[0].0))
        .min()
        .unwrap();
    // Count all lanes tied at either inclusive endpoint.
    let lanes: BTreeSet<_> = events
        .iter()
        .filter(|(due, _)| (start..=start + span).contains(due))
        .map(|(_, lane)| *lane)
        .collect();
    Ok((start, span, lanes.len()))
}

fn trial_row<'a>(
    folder: &Path,
    panel: &'a str,
    pair: usize,
    trial: &'a Value,
) -> Result<Option<Row<'a>>> {
    let job = &trial["job"];
    let row = &trial["row"];
    let t = &row["report"]["total"];
    let plan: Plan = serde_json::from_value(job["profile"].clone())?;
    plan.validate()?;
    if plan.rate == 0 || uint(&t["deadline_misses"])? == 0 {
        return Ok(None);
    }
    let path = folder.join(text(&job["id"])?).join("events.gz");
    let trace_sha256 = text(&row["sha256"])?;
    // panel() has already validated the schedule, admissions and report.
    // Bind this separate pass to the very same compressed trace.
    ensure!(sha(&path)? == trace_sha256, "changed trace");
    let mut s = summarize(
        &trace::read(&path, &plan)?,
        plan.deadline_us * 1000,
        plan.seconds,
    )?;
    let deadline_misses = s.events.len();
    ensure!(
        s.crossed.iter().sum::<usize>() == deadline_misses
            && deadline_misses as u64 == uint(&t["deadline_misses"])?
            && s.crossed[..3].iter().sum::<usize>() as u64 == uint(&t["late_starts"])?,
        "inconsistent deadline or late-start counts"
    );
    let (start_99_ns, span_99_ns, lanes_in_span) = concentration(&mut s.events)?;
    let [before_release, waiting_for_lane, dispatch, after_write] = s.crossed;
    let [
        producer_total_ms,
        prior_reply_total_ms,
        ready_to_send_total_ms,
        exchange_total_ms,
    ] = s.totals.map(milliseconds);
    Ok(Some(Row {
        pair,
        panel,
        series: text(&job["series"])?,
        block: uint(&job["block"])?,
        arm: text(&job["arm"])?,
        route: text(&job["profile"]["routes"][0]["path"])?,
        trace_sha256,
        deadline_us: plan.deadline_us,
        deadline_misses,
        before_release,
        waiting_for_lane,
        dispatch,
        after_write,
        waited: s.waited,
        exchange_over_budget: s.slow,
        producer_total_ms,
        prior_reply_total_ms,
        ready_to_send_total_ms,
        exchange_total_ms,
        slow_exchange_lanes: s.slow_lanes,
        slow_send_span_ns: span(s.send_range),
        slow_end_span_ns: span(s.end_range),
        linked_misses: s.linked,
        linked_late_starts: s.linked_late,
        longest_chain: s.longest,
        most_in_one_second: s.per_second.into_iter().max().unwrap(),
        start_99_ns,
        span_99_ns,
        lanes_in_span,
    }))
}

impl Deadlines {
    pub fn run(self, client: &Client) -> Result<()> {
        let mut csv = csv::Writer::from_writer(Vec::new());
        let mut windows = 0;
        let mut misses = 0;
        let catalog = crate::catalog();
        for (i, root) in self.states.iter().enumerate() {
            for folder in folders(root)? {
                let receipt = folder.join("audit.json").is_file();
                if !receipt && !folder.join("complete.json").is_file() {
                    continue;
                }
                let name = label(&folder)?;
                // Worker plans have completion markers but no scheduled traces.
                if !receipt && !catalog.contains_key(name) {
                    continue;
                }
                let panel = audit::panel(root, name, client.slot(), false)
                    .with_context(|| format!("pair {} panel {name}", i + 1))?;
                ensure!(panel["stop"].is_null(), "incomplete panel");
                for trial in list(&panel["trials"])? {
                    if let Some(row) = trial_row(&folder, name, i + 1, trial)? {
                        windows += 1;
                        misses += row.deadline_misses;
                        csv.serialize(row)?;
                    }
                }
            }
        }
        ensure!(windows > 0, "no scheduled windows had late replies");
        atomic(&self.out, &csv.into_inner()?, false)?;
        let mut total = misses.to_string();
        let mut place = total.len();
        while place > 3 {
            place -= 3;
            total.insert(place, ',');
        }
        println!("Reconciled {total} late replies across {windows} scheduled windows.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Event, Status};

    fn reply(due: u64, release: u64, send: u64, end: u64) -> Event {
        Event {
            due,
            release,
            send,
            end,
            status: Status::Correct,
        }
    }

    #[test]
    fn first_crossing_is_strict_and_phase_totals_are_exact() -> Result<()> {
        let rows = vec![
            vec![reply(0, 11, 11, 11)],
            vec![reply(0, 0, 0, 11), reply(0, 0, 11, 11)],
            vec![reply(0, 10, 11, 11)],
            vec![reply(0, 0, 10, 11)],
        ];
        let s = summarize(&rows, 10, 1)?;
        assert_eq!(s.crossed, [1, 1, 1, 2]);
        assert_eq!(s.totals, [21, 11, 11, 12]);
        assert_eq!(milliseconds(25_025), "0.025025");
        assert_eq!(
            milliseconds(1_000_000_000_000_000_001),
            "1000000000000.000001"
        );
        Ok(())
    }

    #[test]
    fn linked_misses_need_a_blocking_predecessor_on_the_same_lane() -> Result<()> {
        let rows = vec![
            vec![
                reply(10, 10, 10, 22),
                reply(11, 11, 23, 26),
                reply(17, 17, 26, 30),
                reply(29, 29, 30, 31),
                reply(30, 30, 32, 42),
                reply(31, 31, 42, 54),
                reply(32, 54, 55, 56),
                reply(33, 55, 56, 66),
            ],
            vec![reply(11, 11, 23, 24)],
        ];
        let s = summarize(&rows, 10, 1)?;
        assert_eq!(
            (s.slow, s.slow_lanes, s.linked, s.linked_late, s.longest),
            (2, 1, 2, 1, 3)
        );
        assert_eq!((span(s.send_range), span(s.end_range)), (32, 32));
        Ok(())
    }

    #[test]
    fn concentration_prefers_earliest_interval_and_includes_ties() -> Result<()> {
        let mut events: Vec<_> = (0..100).rev().map(|i| (i * 2000, i as usize % 2)).collect();
        assert_eq!(concentration(&mut events)?, (0, 196000, 2));
        events[99] = (196000, 3);
        assert_eq!(concentration(&mut events)?, (2000, 194000, 3));
        events[0] = (2000, 4);
        assert_eq!(concentration(&mut events)?, (2000, 194000, 4));
        assert!(concentration(&mut []).is_err());
        Ok(())
    }
}

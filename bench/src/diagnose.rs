//! Decompose *the same* slow replies. Percentiles of independent phases do not add.
use crate::plan::{NS, Plan, check};
use crate::trace::Trace;
use serde_json::{Value, json};
use std::io;

pub fn tails(plan: &Plan, trace: &Trace) -> io::Result<Value> {
    let mut latencies: Vec<u64> = trace
        .iter()
        .flatten()
        .filter(|e| e.valid())
        .map(|e| e.end - e.due)
        .collect();
    if latencies.is_empty() {
        return Ok(Value::Null);
    }
    let rank = (latencies.len() * 99).div_ceil(100) - 1;
    let threshold = *latencies.select_nth_unstable(rank).1;
    let mut sum = [0_u128; 4];
    let mut by_second = vec![0_u64; plan.seconds as usize];
    let mut by_lane = vec![0_u64; plan.lanes];
    let mut counts = [0_u64; 4];
    let mut affected = 0;
    let mut n = 0;
    let mut last_send = 0;
    for (index, lane) in trace.iter().enumerate() {
        let mut last = 0;
        for e in lane {
            if e.dropped() {
                continue;
            }
            let available = last.max(e.release);
            last = e.end;
            if e.sent() {
                last_send = last_send.max(e.send);
            }
            if !e.valid() || e.end - e.due < threshold {
                continue;
            }
            check(
                e.due < plan.duration() && available <= e.send,
                "invalid timestamps",
            )?;
            let parts = [
                e.release - e.due,
                available - e.release,
                e.send - available,
                e.end - e.send,
            ];
            n += 1;
            affected += u64::from(available > e.release);
            counts[(0..4).max_by_key(|&i| parts[i]).unwrap()] += 1;
            by_second[(e.due / NS) as usize] += 1;
            by_lane[index] += 1;
            for (acc, amount) in sum.iter_mut().zip(parts) {
                *acc += amount as u128;
            }
        }
    }
    Ok(
        json!({"p99_threshold_ns":threshold,"sample":n,"waited_for_lane":affected,
             "late_send_drain_ns":last_send.saturating_sub(plan.duration()),"per_second":by_second,
             "per_lane":by_lane,"release_ns":sum[0],"prior_response_ns":sum[1],
             "ready_to_send_ns":sum[2],"send_to_verified_ns":sum[3],"largest_phase_counts":counts}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Event, Status};
    #[test]
    fn one_tail_event_with_overlapping_release_and_previous_response() {
        let mut p: Plan = serde_json::from_str(include_str!("../profiles/steady.json")).unwrap();
        p.lanes = 1;
        let trace = vec![vec![
            Event {
                due: 0,
                release: 25,
                send: 30,
                end: 150,
                status: Status::Correct,
            },
            Event {
                due: 80,
                release: 110,
                send: 155,
                end: 290,
                status: Status::Correct,
            },
        ]];
        let t = tails(&p, &trace).unwrap();
        assert_eq!(t["sample"], 1);
        assert_eq!(t["release_ns"], 30);
        assert_eq!(t["prior_response_ns"], 40);
        assert_eq!(t["ready_to_send_ns"], 5);
        assert_eq!(t["send_to_verified_ns"], 135);
    }
}

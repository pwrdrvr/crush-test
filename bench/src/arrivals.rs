//! Offline, one row per offered arrival. Never write CSV during the measured window.
use crate::plan::{Plan, check};
use crate::trace::{self, Status, Trace};
use std::io::{self, Write};

pub fn export(plan: &Plan, rows: &Trace, filter: &str, mut out: impl Write) -> io::Result<()> {
    check(
        matches!(
            filter,
            "all" | "exceptions" | "drops" | "deadlines" | "tail"
        ),
        "select all, exceptions, drops, deadlines or tail",
    )?;
    // Validate every lane and the full population before emitting even the header.
    trace::summarize(plan, rows)?;
    let threshold = if filter == "tail" {
        crate::diagnose::tails(plan, rows)?["p99_threshold_ns"].as_u64()
    } else {
        None
    };
    let budget = plan.deadline_us * 1000;
    writeln!(
        out,
        "index,lane,route,due_ns,release_ns,send_ns,end_ns,status,late_start,deadline_miss,drained,validated_bytes,producer_ns,prior_reply_ns,ready_to_send_ns,exchange_ns"
    )?;
    // Lane order also works for capacity traces where lanes have different lengths.
    for (lane, records) in rows.iter().enumerate() {
        let mut last = 0;
        for (ordinal, e) in records.iter().enumerate() {
            let index = (ordinal * plan.lanes + lane) as u64;
            let available = e.release.max(last);
            if !e.dropped() {
                last = e.end;
            }
            let late = !e.dropped() && e.send - e.due > budget;
            let missed = e.valid() && e.end - e.due > budget;
            let drained = e.valid() && e.end >= plan.duration();
            let selected = match filter {
                "all" => true,
                "exceptions" => !e.valid() || missed || drained,
                "drops" => e.dropped(),
                "deadlines" => missed,
                "tail" => e.valid() && threshold.is_some_and(|v| e.end - e.due >= v),
                _ => unreachable!(),
            };
            if !selected {
                continue;
            }
            let status = match e.status {
                Status::Correct => "correct",
                Status::Busy => "busy",
                Status::Expired => "expired",
                Status::Broken => "broken",
                Status::WriteError => "write_error",
                Status::ReplyError => "reply_error",
            };
            let route = plan.route(index);
            write!(
                out,
                "{index},{lane},{},{},{},",
                route.key(),
                e.due,
                e.release
            )?;
            if e.dropped() {
                writeln!(out, ",,{status},0,0,0,0,{},,,", e.release - e.due)?;
            } else {
                writeln!(
                    out,
                    "{},{},{status},{},{},{},{},{},{},{},{}",
                    e.send,
                    e.end,
                    u8::from(late),
                    u8::from(missed),
                    u8::from(drained),
                    if e.valid() {
                        route
                            .response
                            .len_at(crate::plan::Variables::arrival(index, plan.lanes))
                    } else {
                        0
                    },
                    e.release - e.due,
                    available - e.release,
                    e.send - available,
                    e.end - e.send
                )?;
            }
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Mode;
    use crate::trace::Event;

    #[test]
    fn selectors_preserve_lane_state_and_missing_writes() {
        let mut p: Plan = serde_json::from_str(include_str!("../profiles/steady.json")).unwrap();
        p.mode = Mode::Bounded;
        p.seconds = 1;
        p.rate = 3;
        p.lanes = 1;
        let rows = vec![vec![
            Event {
                due: 0,
                release: 6,
                send: 8,
                end: 400_000_000,
                status: Status::Correct,
            },
            Event {
                due: p.due(1),
                release: 410_000_000,
                send: 0,
                end: 0,
                status: Status::Busy,
            },
            Event {
                due: p.due(2),
                release: p.due(2) + 1,
                send: p.due(2) + 2,
                end: p.due(2) + 80,
                status: Status::Correct,
            },
        ]];
        let mut data = Vec::new();
        export(&p, &rows, "exceptions", &mut data).unwrap();
        let s = String::from_utf8(data).unwrap();
        assert!(s.lines().all(|row| row.split(',').count() == 16));
        assert!(s.contains("0,0,/fork,0,6,8,400000000,correct,0,1,0,68,6,0,2,399999992"));
        assert!(s.contains("1,0,/fork,333333333,410000000,,,busy,0,0,0,0,76666667,,,"));
        assert_eq!(s.lines().count(), 3);
        for filter in ["deadlines", "drops", "tail"] {
            let mut data = Vec::new();
            export(&p, &rows, filter, &mut data).unwrap();
            assert_eq!(String::from_utf8(data).unwrap().lines().count(), 2);
        }
        let mut bad = rows;
        bad[0][1].due += 1;
        let mut data = Vec::new();
        assert!(export(&p, &bad, "all", &mut data).is_err());
        assert!(data.is_empty());
    }

    #[test]
    fn filtering_out_prior_success_does_not_hide_lane_delay() {
        let mut p: Plan = serde_json::from_str(include_str!("../profiles/steady.json")).unwrap();
        p.seconds = 1;
        p.rate = 2;
        p.lanes = 1;
        p.deadline_us = 600_000;
        let rows = vec![vec![
            Event {
                due: 0,
                release: 0,
                send: 4,
                end: 550_000_000,
                status: Status::Correct,
            },
            Event {
                due: p.due(1),
                release: 510_000_000,
                send: 550_000_200,
                end: 1_000_000_000,
                status: Status::Correct,
            },
        ]];
        let mut data = Vec::new();
        export(&p, &rows, "exceptions", &mut data).unwrap();
        let s = String::from_utf8(data).unwrap();
        assert_eq!(s.lines().count(), 2);
        assert!(s.ends_with(",correct,0,0,1,68,10000000,40000000,200,449999800\n"));
    }
}

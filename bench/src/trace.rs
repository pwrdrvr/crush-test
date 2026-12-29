//! Per-lane rows preserve order for bounded admission. Record index is
//! lane + ordinal*lanes. The plan digest binds every row to its route and due time.
use crate::plan::{MAX_RECORDS, Mode, NS, Plan, check};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Correct,
    Busy,
    Expired,
    Broken,
    WriteError,
    ReplyError,
}

#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub due: u64,
    pub release: u64,
    pub send: u64,
    pub end: u64,
    pub status: Status,
}
impl Event {
    pub fn dropped(&self) -> bool {
        matches!(self.status, Status::Busy | Status::Expired | Status::Broken)
    }
    pub fn valid(&self) -> bool {
        self.status == Status::Correct
    }
    pub fn sent(&self) -> bool {
        !self.dropped() && self.status != Status::WriteError
    }
}

pub type Trace = Vec<Vec<Event>>;

pub fn write(path: &Path, plan: &Plan, trace: &Trace) -> io::Result<()> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    encode(file, plan, trace)?.sync_all()
}

pub fn encode<W: Write>(file: W, plan: &Plan, trace: &Trace) -> io::Result<W> {
    let mut out = BufWriter::with_capacity(128 * 1024, GzEncoder::new(file, Compression::fast()));
    out.write_all(b"CT01")?;
    out.write_all(&plan.hash())?;
    for lane in trace {
        out.write_all(&(lane.len() as u64).to_le_bytes())?;
        for row in lane {
            for v in [row.due, row.release, row.send, row.end] {
                out.write_all(&v.to_le_bytes())?;
            }
            out.write_all(&[row.status as u8])?;
        }
    }
    out.into_inner().map_err(|e| e.into_error())?.finish()
}

fn number(r: &mut impl Read) -> io::Result<u64> {
    let mut buf = [0; 8];
    r.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

pub fn read(path: &Path, plan: &Plan) -> io::Result<Trace> {
    plan.validate_replay()?;
    let mut r = BufReader::new(GzDecoder::new(BufReader::new(File::open(path)?)));
    let mut header = [0u8; 36];
    r.read_exact(&mut header)?;
    check(
        &header[..4] == b"CT01" && header[4..] == plan.hash(),
        "wrong profile or format",
    )?;
    let mut trace = Vec::new();
    let mut remaining = MAX_RECORDS;
    for _ in 0..plan.lanes {
        let count = number(&mut r)? as usize;
        check(count <= remaining, "trace limit")?;
        remaining -= count;
        let mut lane = Vec::with_capacity(count);
        for _ in 0..count {
            let (due, release, send, end) = (
                number(&mut r)?,
                number(&mut r)?,
                number(&mut r)?,
                number(&mut r)?,
            );
            let mut status = [0];
            r.read_exact(&mut status)?;
            let status = match status[0] {
                0 => Status::Correct,
                1 => Status::Busy,
                2 => Status::Expired,
                3 => Status::Broken,
                4 => Status::WriteError,
                5 => Status::ReplyError,
                _ => return Err(io::Error::other("unknown outcome")),
            };
            lane.push(Event {
                due,
                release,
                send,
                end,
                status,
            });
        }
        trace.push(lane);
    }
    check(r.read(&mut [0])? == 0, "extra events")?;
    check(
        r.into_inner().into_inner().read(&mut [0])? == 0,
        "trailing data after gzip stream",
    )?;
    Ok(trace)
}

fn quantiles(mut ns: Vec<u64>) -> Value {
    if ns.is_empty() {
        return Value::Null;
    }
    ns.sort_unstable();
    let q = |p: usize| ns[(ns.len() * p).div_ceil(1000) - 1] as f64 / 1000.;
    json!({"p50":q(500),"p95":q(950),"p99":q(990),"p999":q(999),"max":q(1000)})
}

#[derive(Default)]
struct Stats {
    counts: [usize; 6],
    within: usize,
    overdue: usize,
    late_start: usize,
    last: u64,
    release: Vec<u64>,
    dispatch: Vec<u64>,
    service: Vec<u64>,
    latency: Vec<u64>,
    bins: Vec<usize>,
    bytes: usize,
}
impl Stats {
    fn record(&mut self, plan: &Plan, event: &Event, bytes: usize) {
        let e = event;
        self.counts[e.status as usize] += 1;
        self.bins.resize(plan.seconds as usize, 0);
        self.release.push(e.release - e.due);
        self.last = self.last.max(e.end);
        if !e.dropped() {
            self.dispatch.push(e.send - e.release);
            self.late_start += usize::from(e.send - e.due > plan.deadline_us * 1000);
        }
        if e.valid() {
            self.latency.push(e.end - e.due);
            self.service.push(e.end - e.send);
            self.overdue += usize::from(e.end - e.due > plan.deadline_us * 1000);
            self.bytes += bytes;
            if e.end < plan.duration() {
                self.within += 1;
                self.bins[(e.end / NS) as usize] += 1;
            }
        }
    }
    fn finish(self, plan: &Plan) -> Value {
        let [ok, busy, expired, broken, write_errors, reply_errors] = self.counts;
        json!({
            "offered": self.counts.iter().sum::<usize>(),
            "admitted":ok+write_errors+reply_errors,"sent":ok+reply_errors,
            "correct":ok,"errors":write_errors+reply_errors,"write_errors":write_errors,
            "reply_errors":reply_errors,"dropped":busy+expired+broken,
            "busy":busy,"expired":expired,"broken":broken,"deadline_misses":self.overdue,
            "late_starts":self.late_start,"in_window":self.within,"drained":ok-self.within,
            "validated_bytes":self.bytes,"last_ns":self.last,"goodput":self.within as f64 /plan.seconds as f64,
            "per_second":self.bins,"due_release_us":quantiles(self.release),
            "release_send_us":quantiles(self.dispatch),"send_validated_us":quantiles(self.service),
            "due_validated_us":quantiles(self.latency)
        })
    }
}

pub fn summarize(plan: &Plan, trace: &Trace) -> io::Result<Value> {
    check(trace.len() == plan.lanes, "wrong lane count")?;
    let mut all = Stats::default();
    let mut by_route = BTreeMap::<&str, Stats>::new();
    let multiple = plan.routes.len() > 1;
    let mut total = 0;
    let mut per_lane = Vec::new();
    for (lane_id, lane) in trace.iter().enumerate() {
        check(!lane.is_empty(), "empty lane")?;
        total += lane.len();
        let mut last = 0;
        let mut broken = false;
        let mut calls = 0;
        let mut released = 0;
        for (i, e) in lane.iter().enumerate() {
            let idx = (i * plan.lanes + lane_id) as u64;
            let capacity = plan.mode == Mode::Capacity;
            if capacity {
                check(
                    e.due == e.release && e.due >= last && e.due < plan.duration() && !e.dropped(),
                    "invalid capacity event",
                )?;
            } else {
                check(
                    idx < plan.seconds * plan.rate && e.due == plan.due(idx),
                    "incorrect due time",
                )?;
                let expected = if broken {
                    Some(Status::Broken)
                } else if e.release >= plan.duration() {
                    Some(Status::Expired)
                } else if plan.mode == Mode::Bounded && e.due < last {
                    Some(Status::Busy)
                } else {
                    None
                };
                check(
                    expected == e.dropped().then_some(e.status),
                    "incorrect admission",
                )?;
            }
            check(
                e.release >= e.due && e.release >= released,
                "early or reordered release",
            )?;
            released = e.release;
            if !e.dropped() {
                check(
                    e.send >= e.release && e.send >= last && e.end >= e.send && !broken,
                    "invalid send or completion",
                )?;
                last = e.end;
                broken = !e.valid();
                calls += usize::from(e.sent());
            } else {
                check(e.send == 0 && e.end == 0, "dropped arrival was sent")?;
            }
            let route = plan.route(idx);
            let bytes = route
                .response
                .len_at(crate::plan::Variables::arrival(idx, plan.lanes));
            all.record(plan, e, bytes);
            if multiple {
                by_route
                    .entry(route.key())
                    .or_default()
                    .record(plan, e, bytes);
            }
        }
        per_lane.push(calls);
    }
    check(
        total > 0
            && total <= MAX_RECORDS
            && (plan.mode == Mode::Capacity || total as u64 == plan.rate * plan.seconds),
        "missing or excess events",
    )?;
    if plan.mode != Mode::Capacity {
        // Across lanes the single producer must have released in index order.
        // The complete count and per-lane index checks imply that every slot exists.
        let mut previous = 0;
        for i in 0..total {
            let e = &trace[i % plan.lanes][i / plan.lanes];
            check(e.release >= previous, "out-of-order producer")?;
            previous = e.release;
        }
    }
    let stats = all.finish(plan);
    let mut routes: BTreeMap<_, _> = by_route
        .into_iter()
        .map(|(k, v)| (k, v.finish(plan)))
        .collect();
    if !multiple {
        routes.insert(plan.routes[0].key(), stats.clone());
    }
    let mut summary = json!({"total":stats,"routes":routes,"lane_calls":per_lane});
    // The original checkpoints recorded only visited paths. Their summary
    // must still compare exactly, including the absence of unvisited paths.
    if multiple && !plan.legacy_routes() {
        include_unvisited(plan, &mut summary);
    }
    Ok(summary)
}

pub fn include_unvisited(plan: &Plan, summary: &mut Value) {
    for route in &plan.routes {
        if summary["routes"].get(route.key()).is_none() {
            summary["routes"][route.key()] = Stats::default().finish(plan);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan() -> Plan {
        Plan {
            mode: Mode::Bounded,
            rate: 4,
            seconds: 1,
            lanes: 1,
            workers: 1,
            warmup_ms: 0,
            burst: 1,
            seed: 0,
            deadline_us: 1,
            routes: vec![crate::plan::Fixture {
                path: "/fork".into(),
                request: "".into(),
                response: "ok".into(),
                ..crate::plan::Fixture::default()
            }],
        }
    }
    #[test]
    fn dynamic_and_binary_route_totals_match_offered_ordinals() -> io::Result<()> {
        let mut p: Plan = serde_json::from_str(include_str!("../profiles/mixed.json"))?;
        p.lanes = 4;
        p.rate = 120;
        p.seconds = 1;
        p.mode = Mode::Bounded;
        p.validate()?;
        let mut t = vec![vec![]; p.lanes];
        let (mut bytes, mut correct, mut busy) = (0usize, 0, 0);
        for i in 0..120usize {
            let due = (i / 8 * 8) as u64 * NS / 120;
            let dropped = i % 8 >= 4;
            if i % 3 == 0 {
                if dropped {
                    busy += 1;
                } else {
                    correct += 1;
                    bytes += format!(r#"{{"lane":{},"seq":{},"id":{i}}}"#, i % 4, i / 4).len();
                }
            }
            t[i % 4].push(Event {
                due,
                release: due,
                send: if dropped { 0 } else { due + 1 },
                end: if dropped { 0 } else { due + 2 },
                status: if dropped {
                    Status::Busy
                } else {
                    Status::Correct
                },
            });
        }
        let summary = summarize(&p, &t)?;
        let echo = &summary["routes"]["echo"];
        assert_eq!(echo["correct"], correct);
        assert_eq!(echo["dropped"], busy);
        assert_eq!(echo["validated_bytes"], bytes);
        assert_eq!(summary["routes"]["binary"]["validated_bytes"], 60);
        assert_eq!(summary["total"]["validated_bytes"], bytes + 60);
        let mut csv = Vec::new();
        crate::arrivals::export(&p, &t, "all", &mut csv)?;
        let exported = String::from_utf8(csv).unwrap();
        let total: usize = exported
            .lines()
            .skip(1)
            .map(|row| row.split(',').nth(11).unwrap().parse::<usize>().unwrap())
            .sum();
        assert_eq!(total, bytes + 60);
        Ok(())
    }

    #[test]
    fn bounded_uses_due_not_wakeup_and_preserves_drain() {
        let p = plan();
        let mut t = vec![vec![
            Event {
                due: 0,
                release: 0,
                send: 7,
                end: 300_000_000,
                status: Status::Correct,
            },
            Event {
                due: 250_000_000,
                release: 350_000_000,
                send: 0,
                end: 0,
                status: Status::Busy,
            },
            Event {
                due: 500_000_000,
                release: 500_000_005,
                send: 500_000_011,
                end: 750_000_000,
                status: Status::Correct,
            },
            Event {
                due: 750_000_000,
                release: 750_000_000,
                send: 750_000_010,
                end: NS + 1,
                status: Status::Correct,
            },
        ]];
        let s = summarize(&p, &t).unwrap();
        assert_eq!(s["total"]["in_window"], 2);
        assert_eq!(s["total"]["drained"], 1);
        assert_eq!(s["total"]["dropped"], 1);
        assert_eq!(s["total"]["due_release_us"]["max"], 100000.0);
        assert_eq!(s["total"]["due_validated_us"]["p999"], 300000.0);
        let path = std::env::temp_dir().join(format!(
            "crush-trace-{}-{}.gz",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        write(&path, &p, &t).unwrap();
        assert!(write(&path, &p, &t).is_err());
        assert_eq!(summarize(&p, &read(&path, &p).unwrap()).unwrap(), s);
        assert!(
            read(
                &path,
                &Plan {
                    rate: 5,
                    ..p.clone()
                }
            )
            .is_err()
        );
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        let length = f.metadata().unwrap().len();
        f.write_all(b"junk").unwrap();
        assert!(read(&path, &p).is_err());
        f.set_len(length - 4).unwrap();
        assert!(read(&path, &p).is_err());
        std::fs::remove_file(path).unwrap();
        t[0][1].status = Status::Expired;
        assert!(summarize(&p, &t).is_err());
        t[0].pop();
        assert!(summarize(&p, &t).is_err());
    }
    #[test]
    fn producer_order_is_global() {
        let mut p = plan();
        p.lanes = 2;
        p.rate = 2;
        p.burst = 2;
        let ok = |time| Event {
            due: 0,
            release: time,
            send: time,
            end: time + 1,
            status: Status::Correct,
        };
        assert!(summarize(&p, &vec![vec![ok(2)], vec![ok(1)]]).is_err());
        assert!(summarize(&p, &vec![vec![ok(1)], vec![ok(2)]]).is_ok());
        p.mode = Mode::Capacity;
        p.rate = 0;
        p.burst = 1;
        assert!(summarize(&p, &vec![vec![ok(0)], vec![]]).is_err());
    }
    #[test]
    fn nearest_rank() {
        let s = quantiles((1..=1000).map(|n| 1000 * n).collect());
        assert_eq!(
            s,
            json!({"p50":500.0,"p95":950.0,"p99":990.0,"p999":999.0,"max":1000.0})
        );
    }
    #[test]
    fn invalid_replies_and_later_broken_lanes_stay_in_route_totals() {
        let mut p = plan();
        let mut other = p.routes[0].clone();
        other.path = "/quote".into();
        p.routes.push(other);
        let trace = |failure| {
            let mut rows = Vec::new();
            for (i, status) in [Status::Correct, failure, Status::Broken, Status::Broken]
                .into_iter()
                .enumerate()
            {
                let due = p.due(i as u64);
                rows.push(Event {
                    due,
                    release: due,
                    send: if i < 2 { due + 1 } else { 0 },
                    end: if i < 2 { due + 10 } else { 0 },
                    status,
                });
            }
            vec![rows]
        };
        for failure in [Status::ReplyError, Status::WriteError] {
            let mut data = trace(failure);
            let s = summarize(&p, &data).unwrap();
            assert_eq!(s["routes"]["/fork"]["offered"], 2);
            assert_eq!(s["routes"]["/quote"]["errors"], 1);
            assert_eq!(s["routes"]["/quote"]["broken"], 1);
            assert_eq!(s["total"]["admitted"], 2);
            assert_eq!(s["total"]["correct"], 1);
            assert_eq!(
                s["total"]["sent"],
                if failure == Status::WriteError { 1 } else { 2 }
            );
            data[0][3].status = Status::Busy;
            assert!(summarize(&p, &data).is_err());
        }
    }
}

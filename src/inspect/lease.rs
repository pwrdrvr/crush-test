//! Reader for the split scheduler fixture. The driver validates each response
//! body against the next successful sequence. The CSV records that verdict,
//! not the response bytes. Reconcile it with both endpoints before reporting.
use crate::state::{list, load, num, text, uint};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, net::Ipv4Addr, path::PathBuf};

/// Verify a split-service window and summarize its original arrivals CSV.
#[derive(clap::Args)]
pub struct LeaseReport {
    /// Private trial, reservation and process records.
    window: PathBuf,
    /// Original PROBE_ARRIVALS file.
    trace: PathBuf,
    #[arg(long, default_value_t = 5000)]
    deadline_us: u64,
}

impl LeaseReport {
    pub fn run(self) -> Result<()> {
        let report = read_window(
            &load(self.window)?,
            &fs::read(self.trace)?,
            self.deadline_us,
        )?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        Ok(())
    }
}

#[derive(Deserialize)]
struct Job {
    case: String,
    load: String,
    bounded: bool,
    rate: u64,
    workers: u64,
    lanes: usize,
    per_lane: usize,
    rep: usize,
}

impl Job {
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                self.case.as_str(),
                "lease1"
                    | "lease64"
                    | "lease256"
                    | "ping"
                    | "fork"
                    | "relay"
                    | "pipeline"
                    | "mixed"
                    | "sliced"
                    | "echo"
                    | "first"
                    | "downstream"
                    | "fanin"
                    | "skew"
            ),
            "unknown split workload"
        );
        ensure!(
            matches!(self.load.as_str(), "even" | "pulse" | "bounded")
                && self.bounded == (self.load == "bounded"),
            "unknown admission mode"
        );
        ensure!(
            (1..=256).contains(&self.lanes)
                && (1..=256).contains(&self.workers)
                && (1..=2_000_000 / self.lanes).contains(&self.per_lane)
                && (1..=100_000).contains(&self.rate),
            "invalid split schedule"
        );
        ensure!(
            self.load != "pulse"
                || (self.rate == 4000 && (self.lanes * self.per_lane).is_multiple_of(32)),
            "invalid pulse"
        );
        Ok(())
    }

    fn route(&self, lane: usize) -> &str {
        if self.case == "mixed" {
            ["ping", "echo", "relay", "downstream", "fork"][lane % 5]
        } else {
            &self.case
        }
    }

    fn forwarded(&self, lane: usize) -> bool {
        matches!(self.route(lane), "downstream" | "pipeline")
    }

    fn due(&self, index: u64) -> u64 {
        if self.load == "pulse" {
            index / 32 * 8_000_000 + index % 32 * 125_000
        } else {
            index * 1_000_000_000 / self.rate
        }
    }
}

// Keep integer timestamps exact even when the controller uses nanoseconds.
fn compare(a: &Value, b: &Value) -> Result<std::cmp::Ordering> {
    let integer = |v: &Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    match (integer(a), integer(b)) {
        (Some(x), Some(y)) => return Ok(x.cmp(&y)),
        (Some(x), None) | (None, Some(x)) => {
            ensure!(x.abs() <= 1 << 53, "mixed timestamp precision");
        }
        _ => {}
    }
    num(a)?
        .partial_cmp(&num(b)?)
        .context("invalid reservation time")
}

fn verify_endpoints(w: &Value, job: &Job) -> Result<()> {
    let id = text(&w["id"])?;
    ensure!(
        id.len() == 64
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && id.bytes().any(|b| b != b'0'),
        "invalid trial identity"
    );
    let hosts = w["hosts"].as_object().context("missing hosts")?;
    let reports = w["reports"].as_object().context("missing reports")?;
    let mut roles = vec!["driver", "server"];
    if (0..job.lanes).any(|i| job.forwarded(i)) {
        roles.push("origin");
    }
    ensure!(
        hosts.len() == roles.len() && reports.len() == roles.len(),
        "endpoint roles"
    );
    ensure!(compare(&w["start"], &w["end"])?.is_lt(), "invalid window");
    let mut prior: Vec<&Value> = vec![];
    for role in roles {
        let h = hosts.get(role).context("missing reservation")?;
        let r = reports.get(role).context("missing endpoint result")?;
        ensure!(r["role"] == role && r["id"] == id, "trial identity");
        for key in ["machine", "allocation", "ip"] {
            let value = &h[key];
            ensure!(
                (value.as_str().is_some_and(|s| !s.is_empty())
                    || value.as_u64().is_some_and(|n| n > 0))
                    && prior.iter().all(|other| other[key] != *value),
                "missing or shared {key}"
            );
        }
        prior.push(h);
        ensure!(
            text(&h["ip"])?.parse::<Ipv4Addr>()?.is_private(),
            "private address required"
        );
        ensure!(
            text(&h["zone"])? == text(&w["hosts"]["server"]["zone"])?,
            "placement zone mismatch"
        );
        ensure!(
            h["exclusive"] == true
                && h["units"] == h["capacity"]
                && uint(&h["capacity"])? > 0
                && compare(&h["starts"], &w["start"])?.is_le()
                && compare(&w["end"], &h["expires"])?.is_le(),
            "incomplete reservation for {role}"
        );
        ensure!(
            h["released"] == true && h["retired"] == true,
            "missing cleanup for {role}"
        );
        ensure!(
            uint(&h["cpus"])? >= if role == "server" { job.workers } else { 3 },
            "insufficient CPU headroom"
        );
        if role != "origin" {
            ensure!(
                uint(&r["cpu_ns"])? > 0
                    && list(&r["usage"])?.len() == 4
                    && list(&r["usage"])?.iter().all(Value::is_u64),
                "invalid process usage"
            );
        }
    }
    let driver = &reports["driver"];
    ensure!(
        driver["errors"] == 0 && uint(&driver["elapsed_ns"])? > 0,
        "transport or body errors"
    );
    Ok(())
}

fn quantiles(values: &mut [u64]) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    values.sort_unstable();
    let q = |rank| values[(values.len() * rank - 1) / 1000];
    json!({"p50":q(500usize),"p95":q(950),"p99":q(990),"p999":q(999),"max":q(1000)})
}

#[derive(Default)]
struct Samples {
    release: Vec<u64>,
    dispatch: Vec<u64>,
    lag: Vec<u64>,
    exchange: Vec<u64>,
    latency: Vec<u64>,
    in_window: usize,
    late_starts: usize,
    misses: usize,
}

impl Samples {
    fn merge(&mut self, mut other: Self) {
        self.release.append(&mut other.release);
        self.dispatch.append(&mut other.dispatch);
        self.lag.append(&mut other.lag);
        self.exchange.append(&mut other.exchange);
        self.latency.append(&mut other.latency);
        self.in_window += other.in_window;
        self.late_starts += other.late_starts;
        self.misses += other.misses;
    }

    fn report(&mut self, nominal: u64) -> Value {
        let offered = self.release.len();
        let n = self.latency.len();
        json!({
            "offered":offered, "admitted":n, "sent":n, "correct":n, "errors":0, "dropped":offered-n,
            "late_starts":self.late_starts, "deadline_misses":self.misses, "on_time":n-self.misses,
            "in_window":self.in_window, "drained":n-self.in_window,
            "in_window_per_s":self.in_window as f64 * 1e9 / nominal as f64,
            "due_release_ns":quantiles(&mut self.release), "release_send_ns":quantiles(&mut self.dispatch),
            "due_send_ns":quantiles(&mut self.lag), "send_validated_ns":quantiles(&mut self.exchange),
            "due_validated_ns":quantiles(&mut self.latency)
        })
    }
}

const HEADER: [&str; 7] = [
    "index",
    "lane",
    "due_ns",
    "release_ns",
    "decision_ns",
    "end_ns",
    "status",
];

#[derive(Default)]
struct Lane {
    seen: usize,
    count: usize,
    completed: u64,
    last: u64,
}

fn read_window(w: &Value, raw: &[u8], deadline_us: u64) -> Result<Value> {
    let budget = deadline_us
        .checked_mul(1000)
        .filter(|b| *b > 0)
        .context("invalid deadline")?;
    ensure!(
        text(&w["trace_sha256"])? == format!("{:x}", Sha256::digest(raw)),
        "trace identity"
    );
    let job: Job = serde_json::from_value(w["job"].clone())?;
    job.validate()?;
    verify_endpoints(w, &job)?;
    let driver = &w["reports"]["driver"];
    let server = &w["reports"]["server"];
    let elapsed = uint(&driver["elapsed_ns"])?;
    let offered = job.per_lane * job.lanes;
    let nominal = offered as u64 * 1_000_000_000 / job.rate;
    let mut lanes: Vec<Lane> = (0..job.lanes).map(|_| Lane::default()).collect();
    let mut releases = vec![0; offered];
    let mut samples = BTreeMap::<&str, Samples>::new();
    // The CSV reader silently removes an initial BOM and empty lines.
    // Neither is part of the original seven-column fixture.
    ensure!(
        !raw.starts_with(b"\xef\xbb\xbf")
            && raw
                .split_inclusive(|&b| b == b'\n')
                .all(|line| line != b"\n" && line != b"\r\n"),
        "trace schema"
    );
    let mut reader = csv::Reader::from_reader(raw);
    ensure!(reader.headers()?.iter().eq(HEADER), "trace schema");
    for row in reader.records() {
        let row = row?;
        let i: usize = row[0].parse()?;
        let lane: usize = row[1].parse()?;
        let due: u64 = row[2].parse()?;
        let release: u64 = row[3].parse()?;
        let decision: u64 = row[4].parse()?;
        let end: u64 = row[5].parse()?;
        let state = lanes.get_mut(lane).context("invalid lane")?;
        // Each lane's expected IDs form a disjoint progression, even when
        // the file groups entire lanes in an arbitrary order.
        let first = (lane + job.lanes - job.rep % job.lanes) % job.lanes;
        ensure!(
            i < offered && i == first + state.seen * job.lanes,
            "scheduled ID, lane or order"
        );
        state.seen += 1;
        ensure!(
            due == job.due(i as u64)
                && due <= release
                && release <= decision
                && decision <= elapsed
                && decision >= state.last,
            "intended arrival or serialization"
        );
        releases[i] = release;
        let route = samples.entry(job.route(lane)).or_default();
        route.release.push(release - due);
        if job.bounded && due < state.completed {
            ensure!(
                &row[6] == "drop" && end == 0,
                "expected overlapping rejection"
            );
            state.last = decision;
            continue;
        }
        ensure!(
            &row[6] == "ok" && decision <= end && end <= elapsed,
            "reply not validated"
        );
        state.last = end;
        state.completed = end;
        state.count += 1;
        route.dispatch.push(decision - release);
        route.lag.push(decision - due);
        route.exchange.push(end - decision);
        route.latency.push(end - due);
        route.in_window += usize::from(end < nominal);
        route.late_starts += usize::from(decision - due > budget);
        route.misses += usize::from(end - due > budget);
    }
    ensure!(
        lanes.iter().all(|l| l.seen == job.per_lane) && releases.is_sorted(),
        "missing offers or reordered releases"
    );
    let counts: Vec<_> = lanes.iter().map(|l| l.count).collect();
    let good = counts.iter().sum::<usize>();
    ensure!(
        good > 0 && driver["dropped"] == offered - good,
        "incorrect admission count"
    );
    ensure!(
        driver["counts"] == json!(counts) && server["counts"] == driver["counts"],
        "per-lane completion counts"
    );
    if let Some(origin) = w["reports"].get("origin") {
        let forwarded: usize = (0..job.lanes)
            .filter(|&i| job.forwarded(i))
            .map(|i| counts[i])
            .sum();
        ensure!(origin["count"] == forwarded, "origin completion count");
    }

    // The audit and the report use the same validated samples, so a dropped
    // decision cannot become a dispatch in either the route or total clocks.
    let mut routes = BTreeMap::new();
    let mut combined = Samples::default();
    let multiple = samples.len() > 1;
    for (name, mut route) in samples {
        routes.insert(name, route.report(nominal));
        if multiple {
            combined.merge(route);
        }
    }
    let total = if routes.len() == 1 {
        routes.values().next().unwrap().clone()
    } else {
        combined.report(nominal)
    };
    ensure!(
        total["correct"] == good && total["offered"] == offered,
        "changed trial accounting"
    );
    let n = good as f64;
    let usage = &server["usage"];
    Ok(json!({
        "trace_sha256":w["trace_sha256"], "deadline_us":deadline_us, "nominal_ns":nominal,
        "routes":routes, "total":total,
        "process":{
            "cpu_ms_success":num(&server["cpu_ns"])?/n/1e6,
            "user_us":num(&usage[0])?/n, "sys_us":num(&usage[1])?/n,
            "voluntary":num(&usage[2])?/n, "involuntary":num(&usage[3])?/n,
            "driver_cpu_ms":num(&driver["cpu_ns"])?/n/1e6,
            "driver_cores":num(&driver["cpu_ns"])?/elapsed as f64
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSV: &str = "index,lane,due_ns,release_ns,decision_ns,end_ns,status
0,1,0,3,4,4000000,ok
2,1,2000000,2000003,4000001,0,drop
4,1,4000000,4000003,4000004,5000000,ok
1,0,1000000,1000003,1000004,1100000,ok
3,0,3000000,3000003,3000004,3100000,ok
5,0,5000000,5000003,5000004,6700000,ok
";

    fn window(raw: &str) -> Value {
        let id = "a".repeat(64);
        let mut w = json!({
            "job": {"case":"lease64", "lanes":2, "per_lane":3, "workers":4, "rate":1000, "rep":1,
                    "load":"bounded", "bounded":true},
            "start":10, "end":20, "id":id, "trace_sha256":format!("{:x}",Sha256::digest(raw.as_bytes()))
        });
        for (i, role) in [(1, "driver"), (2, "server")] {
            w["hosts"][role] = json!({"machine":i, "allocation":i+20, "ip":format!("10.0.0.{i}"),
                "zone":"same", "cpus":8, "exclusive":true, "units":1, "capacity":1,
                "starts":1,"expires":20, "retired":true, "released":true});
            w["reports"][role] = json!({"role":role,"id":id,"cpu_ns":5000000, "usage":[3000,2000,10,15], "counts":[3,2]});
        }
        let driver = &mut w["reports"]["driver"];
        driver["elapsed_ns"] = json!(7000000);
        driver["errors"] = json!(0);
        driver["dropped"] = json!(1);
        w
    }

    #[test]
    fn rotated_bounded_drops_are_decisions_not_writes() -> Result<()> {
        let mut w = window(CSV);
        let report = read_window(&w, CSV.as_bytes(), 1500)?;
        let t = &report["total"];
        assert_eq!(t["correct"], 5);
        assert_eq!(t["dropped"], 1);
        assert_eq!(t["drained"], 1);
        assert_eq!(t["due_send_ns"]["max"], 4);
        assert_eq!(t["release_send_ns"]["max"], 1);
        assert_eq!(t["deadline_misses"], 2);
        assert_eq!(t["send_validated_ns"]["p50"], 999996);
        assert_eq!(t["due_validated_ns"]["p999"], 4000000);
        assert_eq!(report["process"]["cpu_ms_success"], 1.0);
        w["job"]["case"] = json!("mixed");
        let mixed = read_window(&w, CSV.as_bytes(), 1500)?;
        assert_eq!(mixed["total"], *t);
        assert_eq!(mixed["routes"]["echo"]["dropped"], 1);
        assert_eq!(mixed["routes"]["ping"]["drained"], 1);
        Ok(())
    }

    #[test]
    fn wrong_identity_admission_and_completion_are_rejected() {
        let w = window(CSV);
        assert!(read_window(&w, b"changed", 1).is_err());
        assert!(read_window(&w, CSV.as_bytes(), 0).is_err());
        for (old, new) in [
            ("2,1,2000000", "0,1,2000000"),
            ("2,1,2000000", "2,0,2000000"),
            ("2000003,4000001", "2000003,3999999"),
            ("4000001,0,drop", "4000001,4000002,ok"),
            ("5000000,ok", "0,drop"),
            ("1100000,ok", "1100000,body_error"),
            ("6700000,ok", "7000001,ok"),
            ("5,0,5000000,5000003,5000004,6700000,ok\n", ""),
            ("release_ns", "extra"),
        ] {
            let raw = CSV.replace(old, new);
            assert!(
                read_window(&window(&raw), raw.as_bytes(), 1).is_err(),
                "{new}"
            );
        }
        for (path, bad) in [
            ("/hosts/driver/machine", json!(2)),
            ("/hosts/server/released", json!(false)),
            ("/hosts/server/ip", json!("127.0.0.1")),
            ("/hosts/server/expires", json!(19)),
            ("/hosts/server/cpus", json!(2)),
            ("/reports/driver/errors", json!(1)),
            ("/reports/driver/id", json!("wrong")),
            ("/reports/server/counts", json!([2, 3])),
            ("/job/case", json!("unknown")),
        ] {
            let mut changed = w.clone();
            *changed.pointer_mut(path).unwrap() = bad;
            assert!(read_window(&changed, CSV.as_bytes(), 1).is_err(), "{path}");
        }
    }

    #[test]
    fn forwarding_requires_a_separate_origin_and_correct_count() {
        let mut w = window(CSV);
        w["job"]["case"] = json!("pipeline");
        assert!(read_window(&w, CSV.as_bytes(), 1).is_err());
        w["hosts"]["origin"] = w["hosts"]["server"].clone();
        let h = &mut w["hosts"]["origin"];
        h["ip"] = json!("10.0.0.3");
        h["machine"] = json!(3);
        h["allocation"] = json!(23);
        w["reports"]["origin"] = json!({"role":"origin", "id":w["id"], "count":5});
        assert!(read_window(&w, CSV.as_bytes(), 1).is_ok());
        w["reports"]["origin"]["count"] = json!(6);
        assert!(read_window(&w, CSV.as_bytes(), 1).is_err());
    }

    #[test]
    fn pulse_cadence_and_global_producer_order() -> Result<()> {
        let mut raw = HEADER.join(",") + "\n";
        for i in 0..64 {
            let due = i / 32 * 8_000_000 + i % 32 * 125_000;
            raw.push_str(&format!(
                "{i},{},{due},{due},{due},{},ok\n",
                (i + 1) % 2,
                due + 1000
            ));
        }
        let mut w = window(&raw);
        w["job"]["load"] = json!("pulse");
        w["job"]["bounded"] = json!(false);
        w["job"]["per_lane"] = json!(32);
        w["job"]["rate"] = json!(4000);
        for role in ["driver", "server"] {
            w["reports"][role]["counts"] = json!([32, 32]);
        }
        w["reports"]["driver"]["elapsed_ns"] = json!(16000000);
        w["reports"]["driver"]["dropped"] = json!(0);
        let t = &read_window(&w, raw.as_bytes(), 1)?["total"];
        assert_eq!(t["on_time"], 64);
        assert_eq!(t["in_window_per_s"], 4000.0);
        let reordered = raw.replace("0,1,0,0,0,1000,ok", "0,1,0,125001,125001,126001,ok");
        w["trace_sha256"] = json!(format!("{:x}", Sha256::digest(reordered.as_bytes())));
        assert!(
            read_window(&w, reordered.as_bytes(), 1)
                .unwrap_err()
                .to_string()
                .contains("reordered")
        );
        Ok(())
    }
}

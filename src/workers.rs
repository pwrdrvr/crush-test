//! Offline Lambda evidence replay and portable worker reports.
use crate::{
    audit::identities,
    cloud::Client,
    plan::Plan,
    state::{atomic, deadline, digest, list, load, num, sha, text, uint},
    trace,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

const MS: u128 = 1_000_000;
const SECOND: u128 = 1_000_000_000;

fn workers(folder: &Path, plan: &Value) -> Result<Vec<Value>> {
    let count = uint(&plan["count"])?;
    ensure!((1..=16).contains(&count), "worker count");
    (0..count)
        .map(|i| load(folder.join(format!("worker{i}.json"))))
        .collect()
}

fn lead_ms(plan: &Value) -> Result<u64> {
    plan.get("lead_ms").map(uint).unwrap_or(Ok(12500))
}

/// Incomplete attempts still occupy time, but may have no worker artifacts.
pub fn interval(
    folder: &Path,
    data: &Value,
    grant: &Value,
    slot: Option<&str>,
) -> Result<(f64, f64)> {
    let expiry = deadline(data, grant, slot)?;
    let plan = load(folder.join("plan.json"))?;
    let profile = load(folder.join("profile.json"))?;
    let results = folder
        .join("complete.json")
        .is_file()
        .then(|| workers(folder, &plan))
        .transpose()?;
    bounds(folder, data, expiry, &plan, &profile, results.as_deref())
}

fn bounds(
    folder: &Path,
    data: &Value,
    expiry: f64,
    plan: &Value,
    profile: &Value,
    results: Option<&[Value]>,
) -> Result<(f64, f64)> {
    ensure!(
        folder.file_name().and_then(|name| name.to_str()) == Some(text(&plan["trial"])?),
        "wrong Lambda trial"
    );
    let barrier = u128::from(uint(&plan["start_ms"])?) * MS;
    let length = u128::from(uint(&profile["seconds"])?) * SECOND;
    ensure!(length > 0, "Lambda schedule");
    let mut inferred = barrier + length;
    for worker in results.unwrap_or_default() {
        let driver = &worker["driver"];
        let elapsed = uint(&driver["elapsed_ns"])?;
        let lag = uint(&worker["signal_lag_ns"])?;
        let last = uint(&worker["report"]["total"]["last_ns"])?;
        ensure!(
            driver["stage"] == "drained"
                && u128::from(elapsed) >= length
                && (1..=elapsed).contains(&last),
            "invalid worker drain interval"
        );
        inferred = inferred.max(barrier + u128::from(lag) + u128::from(elapsed));
    }

    let path = folder.join("timing.json");
    let (begin, finish) = if plan.get("begin_ns").is_some() || path.try_exists()? {
        let timing = load(path)?;
        let begin = uint(&timing["begin_ns"])?;
        let finish = u128::from(uint(&timing["finish_ns"])?);
        ensure!(
            plan["begin_ns"] == begin && u128::from(begin) < finish,
            "invalid Lambda controller timestamps"
        );
        ensure!(
            results.is_none() || inferred <= finish,
            "worker outlived the controller interval"
        );
        (u128::from(begin), finish)
    } else {
        // Legacy journals retain the barrier and monotonic driver intervals only.
        let begin = barrier
            .checked_sub(u128::from(lead_ms(plan)?) * MS)
            .context("invalid Lambda lead")?;
        (begin, inferred)
    };
    // The reservation deadline is recorded in whole milliseconds.
    let mut limit = (expiry * 1000.).round() as u128 * MS;
    if let Some(closed) = data.get("closed") {
        limit = limit.min((num(closed)? * 1e9) as u128);
    }
    ensure!(
        (num(&data["started"])? * 1e9) as u128 <= begin
            && begin <= barrier
            && barrier < limit
            && begin < finish
            && finish <= limit,
        "Lambda trial outside fleet or reservation lifetime"
    );
    Ok((begin as f64 / 1e9, finish as f64 / 1e9))
}

fn worker_profile(profile: &Value) -> Result<Plan> {
    let mut expected: Value = serde_json::from_str(crate::profile("steady")?)?;
    expected["lanes"] = json!(16);
    expected["workers"] = json!(1);
    expected["warmup_ms"] = json!(500);
    for field in ["rate", "seconds", "burst"] {
        expected[field] = profile[field].clone();
    }
    ensure!(profile == &expected, "worker profile mismatch");
    let plan: Plan = serde_json::from_value(expected)?;
    plan.validate()?;
    Ok(plan)
}

fn check_peers(
    folder: &Path,
    server: &Value,
    groups: usize,
    lanes: usize,
    calls: u64,
) -> Result<(usize, usize)> {
    let peers = load(folder.join("connections.json"))?;
    for role in ["web", "prices"] {
        let counts = &peers[role]["counts"];
        ensure!(
            counts["connections"] == lanes
                && counts["calls"] == calls
                && counts["at_most_one_call"] == 0,
            "unexpected connection churn"
        );
    }
    let server_ip = text(&server["ip"])?;
    for peer in list(&peers["prices"]["peers"])? {
        ensure!(
            text(peer)?.split(':').next() == Some(server_ip),
            "price peer mismatch"
        );
    }
    let mut sockets = HashSet::new();
    let mut ips = HashSet::new();
    let mut ports = HashSet::new();
    for peer in list(&peers["web"]["peers"])? {
        let (ip, port) = text(peer)?.split_once(':').context("invalid web peer")?;
        ensure!(sockets.insert((ip, port)), "duplicate source sockets");
        ips.insert(ip);
        ports.insert(port);
    }
    ensure!(sockets.len() == lanes, "missing source sockets");
    let addresses = load(folder.join("addresses.json"))?;
    let witnesses = list(&addresses)?;
    ensure!(witnesses.len() == groups, "missing source groups");
    let mut known = HashSet::new();
    for group in witnesses {
        let mut seen = false;
        for address in list(group)? {
            let ip = text(address)?;
            known.insert(ip);
            seen |= ips.contains(ip);
        }
        ensure!(seen, "unused source group");
    }
    ensure!(ips.is_subset(&known), "unexpected source ENIs");
    ensure!(ips.len() >= groups, "wanted more distinct source addresses");
    Ok((ips.len(), ports.len()))
}

// Round the binary float directly to decimal, including ties to even.
fn rounded(value: f64, digits: usize) -> f64 {
    format!("{value:.digits$}").parse().expect("finite decimal")
}

const RANKS: [(&str, usize); 5] = [
    ("p50", 500),
    ("p95", 950),
    ("p99", 990),
    ("p999", 999),
    ("max", 1000),
];

fn quantiles(mut ns: Vec<u64>, include_max: bool) -> Value {
    ns.sort_unstable();
    let mut result = json!({});
    for (label, fraction) in RANKS {
        if include_max || fraction < 1000 {
            let rank = (ns.len() * fraction).div_ceil(1000);
            result[label] = json!(ns[rank - 1] as f64 / 1000.);
        }
    }
    result
}

#[derive(Default)]
struct Observations {
    release: Vec<u64>,
    dispatch: Vec<u64>,
    due_send: Vec<u64>,
    max_first: u64,
}

impl Observations {
    fn record(&mut self, trace: &trace::Trace) {
        let mut first = u64::MAX;
        for e in trace.iter().flatten() {
            self.release.push(e.release - e.due);
            self.dispatch.push(e.send - e.release);
            self.due_send.push(e.send - e.due);
            first = first.min(e.send);
        }
        self.max_first = self.max_first.max(first);
    }
}

/// Replay also runs before the live controller writes summary.json and complete.json.
pub fn replay(root: &Path, trial: &str, slot: Option<&str>) -> Result<Value> {
    verify(root, trial, slot, None)
}

fn verify(root: &Path, trial: &str, slot: Option<&str>, row: Option<&mut Value>) -> Result<Value> {
    ensure!(
        trial.starts_with("elastic-") && trial.chars().all(|c| c.is_alphanumeric() || c == '-'),
        "trial name"
    );
    let folder = root.join(trial);
    let data = load(root.join("fleet.json"))?;
    let grant = load(root.join("grant.json"))?;
    let expiry = deadline(&data, &grant, slot)?;
    let hosts = &data["hosts"];
    identities(
        &load(folder.join("hosts.json"))?,
        hosts,
        &load(root.join("build.json"))?,
    )?;
    verify_trial(&folder, trial, &data, expiry, row)
}

fn verify_trial(
    folder: &Path,
    trial: &str,
    data: &Value,
    expiry: f64,
    row: Option<&mut Value>,
) -> Result<Value> {
    let profile = load(folder.join("profile.json"))?;
    let plan = load(folder.join("plan.json"))?;
    let access = load(folder.join("access.json"))?;
    let groups = list(&access["sources"])?.len();
    let server = &data["hosts"]["server"];
    ensure!(
        access["trial"] == trial
            && plan["trial"] == trial
            && plan["sources"] == groups
            && access["server"] == text(&server["sg"])?,
        "trial identity"
    );
    let p = worker_profile(&profile)?;
    let results = workers(folder, &plan)?;
    let count = results.len();
    ensure!((1..=count).contains(&groups), "worker count");
    bounds(folder, data, expiry, &plan, &profile, Some(&results))?;

    let scheduled = count as u64 * p.rate * p.seconds;
    let lanes = count * p.lanes;
    let plan_hash = crate::check(&p)?["sha256"].clone();
    let mut warm = 0u64;
    let mut misses = 0;
    let mut hashes = Vec::new();
    let mut lag = Vec::new();
    let mut lead = Vec::new();
    let mut durations = Vec::new();
    let mut samples = Observations::default();
    for (i, worker) in results.iter().enumerate() {
        let ready = &worker["ready"];
        let ports: HashSet<_> = list(&ready["ports"])?
            .iter()
            .map(uint)
            .collect::<Result<_>>()?;
        let calls = list(&ready["warm_calls"])?;
        let warm_lead = uint(&worker["warm_lead_ns"])?;
        ensure!(
            worker["trial"] == trial
                && worker["worker"] == i
                && ports.len() == p.lanes
                && calls.len() == p.lanes
                && warm_lead > 0
                && ready["plan_hash"] == plan_hash,
            "worker identity or readiness"
        );
        for call in calls {
            let n = uint(call)?;
            ensure!(n > 0, "cold lane");
            warm = warm.checked_add(n).context("warm calls overflow")?;
        }
        lead.push(rounded(warm_lead as f64 / 1e6, 2));
        lag.push(rounded(uint(&worker["signal_lag_ns"])? as f64 / 1000., 2));

        let path = folder.join(format!("worker{i}.gz"));
        let hash = sha(&path)?;
        ensure!(worker["sha256"] == hash, "worker digest");
        hashes.push(hash);
        let trace = trace::read(&path, &p)?;
        let report = trace::summarize(&p, &trace)?;
        ensure!(
            worker["report"] == report,
            "offline Lambda replay for worker {i}"
        );
        misses += uint(&report["total"]["deadline_misses"])?;
        // Compare durations only. Each worker has its own clock epoch.
        for e in trace.iter().flatten() {
            ensure!(e.valid(), "unsuccessful work");
            durations.push(e.end - e.due);
        }
        if row.is_some() {
            samples.record(&trace);
        }
    }
    let correct = durations.len() as u64;
    ensure!(correct == scheduled, "incomplete load");
    let calls = correct.checked_add(warm).context("call count overflow")?;
    let (ips, ports) = check_peers(folder, server, groups, lanes, calls)?;
    let summary = json!({
        "trial":trial, "workers":count, "source_groups":groups, "burst":p.burst,
        "scheduled":scheduled, "correct":correct, "latency_us":quantiles(durations, false),
        "deadline_misses":misses, "lanes":lanes, "source_ips":ips, "source_ports":ports,
        "signal_lag_us":lag, "warm_lead_ms":lead
    });
    if let Some(row) = row {
        row["trace_sha256"] = json!(digest(&json!(hashes)));
        row["memory_mb"] = access["memory_mb"].clone();
        row["rate_each"] = json!(p.rate);
        row["burst_each"] = json!(p.burst);
        row["duration_s"] = json!(p.seconds);
        row["lead_ms"] = json!(lead_ms(&plan)?);
        row["min_ready_margin_ms"] = json!(lead.into_iter().reduce(f64::min));
        row["max_barrier_lag_us"] = json!(lag.into_iter().reduce(f64::max));
        row["max_first_send_us"] = json!(samples.max_first as f64 / 1000.);
        for key in [
            "workers",
            "source_groups",
            "source_ips",
            "source_ports",
            "lanes",
            "scheduled",
            "correct",
            "deadline_misses",
        ] {
            row[key] = summary[key].clone();
        }
        for (name, values) in [
            ("release", quantiles(samples.release, true)),
            ("dispatch", quantiles(samples.dispatch, true)),
            ("due_send", quantiles(samples.due_send, true)),
            ("latency", summary["latency_us"].clone()),
        ] {
            for (label, value) in values.as_object().context("missing quantiles")? {
                row[format!("{name}_{label}_us")] = value.clone();
            }
        }
    }
    Ok(summary)
}

fn timings(state: &Path) -> Result<HashMap<String, Value>> {
    let path = state.join("fanout-timing.json");
    let mut timing = HashMap::new();
    if path.try_exists()? {
        for (index, sample) in list(&load(path)?)?.iter().enumerate() {
            let trial = text(&sample["trial"])?;
            ensure!(
                !timing.contains_key(trial)
                    && matches!(text(&sample["mode"])?, "cli" | "sdk")
                    && num(&sample["seconds"])? > 0.,
                "invalid timing record"
            );
            timing.insert(
                trial.to_owned(),
                json!({
                    "order":index+1, "mode":sample["mode"], "controller_s":sample["seconds"]
                }),
            );
        }
    }
    Ok(timing)
}

fn table(
    states: &[PathBuf],
    slot: Option<&str>,
    legacy_memory: Option<u64>,
) -> Result<(Vec<Value>, usize)> {
    ensure!(
        matches!(legacy_memory, None | Some(2048 | 4096)),
        "legacy memory must be 2048 or 4096"
    );
    let mut rows = Vec::new();
    let mut incomplete = 0;
    let mut seen = HashSet::new();
    for (index, state) in states.iter().enumerate() {
        ensure!(state.join("fleet.json").is_file(), "missing pair");
        let mut timing = timings(state)?;
        let mut trials = Vec::new();
        for entry in fs::read_dir(state)? {
            let name = entry?.file_name();
            if name.as_encoded_bytes().starts_with(b"elastic-") {
                trials.push(name.into_string().ok().context("invalid trial name")?);
            }
        }
        trials.sort();
        for trial in trials {
            ensure!(seen.insert(trial.clone()), "duplicate trial");
            let folder = state.join(&trial);
            if !folder.join("complete.json").try_exists()? {
                incomplete += 1;
                continue;
            }
            let mut row = timing
                .remove(&trial)
                .unwrap_or_else(|| json!({"order":null,"mode":null,"controller_s":null}));
            row["pair"] = json!(index + 1);
            let summary = verify(state, &trial, slot, Some(&mut row))
                .with_context(|| format!("replaying {trial}"))?;
            ensure!(
                load(folder.join("summary.json"))? == summary
                    && load(folder.join("complete.json"))?["verified"] == true,
                "Lambda summary changed"
            );
            if row["memory_mb"].is_null() {
                row["memory_mb"] = json!(legacy_memory);
            }
            rows.push(row);
        }
        ensure!(timing.is_empty(), "missing timed trial");
    }
    rows.sort_by_key(|row| {
        ["pair", "order", "memory_mb", "workers", "burst_each"]
            .map(|key| row[key].as_u64().unwrap_or_default())
    });
    Ok((rows, incomplete))
}

/// Return only fully verified rows. Empty pairs still count towards pair numbering.
pub fn collect(
    states: &[PathBuf],
    slot: Option<&str>,
    legacy_memory: Option<u64>,
) -> Result<Vec<Value>> {
    Ok(table(states, slot, legacy_memory)?.0)
}

// Keep the published column order independently of serde_json's map ordering.
const HEADER: &str = concat!(
    "pair,order,mode,controller_s,trace_sha256,memory_mb,workers,rate_each,burst_each,duration_s,",
    "lead_ms,min_ready_margin_ms,max_barrier_lag_us,max_first_send_us,source_groups,source_ips,",
    "source_ports,lanes,scheduled,correct,deadline_misses,",
    "release_p50_us,release_p95_us,release_p99_us,release_p999_us,release_max_us,",
    "dispatch_p50_us,dispatch_p95_us,dispatch_p99_us,dispatch_p999_us,dispatch_max_us,",
    "due_send_p50_us,due_send_p95_us,due_send_p99_us,due_send_p999_us,due_send_max_us,",
    "latency_p50_us,latency_p95_us,latency_p99_us,latency_p999_us"
);

pub fn save_csv(path: &Path, rows: &[Value]) -> Result<()> {
    ensure!(!rows.is_empty(), "no verified Lambda trial");
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(HEADER.split(','))?;
    for row in rows {
        writer.write_record(HEADER.split(',').map(|key| match &row[key] {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            Value::Number(n) if n.is_f64() => json!(rounded(n.as_f64().unwrap(), 6)).to_string(),
            value => value.to_string(),
        }))?;
    }
    atomic(path, &writer.into_inner()?, false)
}

#[derive(clap::Args)]
pub struct WorkerReport {
    state: PathBuf,
    path: PathBuf,
    /// Append another guest pair in order, including pairs without Lambda trials.
    #[arg(long)]
    also: Vec<PathBuf>,
    /// Known memory in MB for trials predating the memory field (2048 or 4096).
    #[arg(long)]
    legacy_memory: Option<u64>,
}

impl WorkerReport {
    pub fn run(self, client: &Client) -> Result<Value> {
        let mut states = vec![self.state];
        states.extend(self.also);
        let (rows, incomplete) = table(&states, client.slot(), self.legacy_memory)?;
        save_csv(&self.path, &rows)?;
        Ok(json!({"complete":rows.len(), "incomplete":incomplete, "path":self.path}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::save;
    use crate::trace::{Event, Status};

    #[test]
    fn interval_respects_drain_and_controller_envelope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("elastic-example");
        fs::create_dir(&folder)?;
        let data = json!({"allocation":"pair","started":100,"closed":130});
        let grant = json!({"resourceId":"pool","allocationId":"pair","units":2,
            "outcome":"granted","expiresAt":140000});
        let mut plan = json!({"trial":"elastic-example","count":1,"start_ms":120000});
        save(folder.join("plan.json"), &plan)?;
        save(folder.join("profile.json"), &json!({"seconds":3}))?;
        let check = || interval(&folder, &data, &grant, Some("pool"));
        assert!(interval(&folder, &data, &grant, None).is_err());
        assert_eq!(check()?, (107.5, 123.));
        save(folder.join("complete.json"), &json!({"verified":true}))?;
        assert!(check().is_err());
        let mut worker = json!({
            "driver":{"stage":"drained","elapsed_ns":3_100_000_000u64},
            "signal_lag_ns":1_000_000, "report":{"total":{"last_ns":3_050_000_000u64}}
        });
        save(folder.join("worker0.json"), &worker)?;
        assert_eq!(check()?, (107.5, 123.101));
        let mut shorter = grant.clone();
        shorter["deadlineAt"] = json!(123100);
        assert!(interval(&folder, &data, &shorter, Some("pool")).is_err());
        plan["begin_ns"] = json!(102_000_000_000u64);
        save(folder.join("plan.json"), &plan)?;
        assert!(check().is_err());
        let timing = |finish: u64| {
            save(
                folder.join("timing.json"),
                &json!({"begin_ns":plan["begin_ns"],"finish_ns":finish}),
            )
        };
        timing(123_100_999_999)?;
        assert!(check().is_err());
        timing(130_000_000_001)?;
        assert!(check().is_err());
        timing(125_000_000_000)?;
        assert_eq!(check()?, (102., 125.));
        worker["report"]["total"]["last_ns"] = json!(4_000_000_000u64);
        save(folder.join("worker0.json"), &worker)?;
        assert!(check().is_err());
        Ok(())
    }

    #[test]
    fn replay_before_completion_checks_trace_and_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let trial = "elastic-example";
        let folder = dir.path().join(trial);
        fs::create_dir(&folder)?;
        let data = json!({"hosts":{"server":{"sg":"server","ip":"10.0.0.1"}},"started":100});
        let mut profile: Value = serde_json::from_str(crate::profile("steady")?)?;
        profile["lanes"] = json!(16);
        profile["workers"] = json!(1);
        profile["seconds"] = json!(1);
        profile["rate"] = json!(16);
        profile["warmup_ms"] = json!(500);
        let p = worker_profile(&profile)?;
        save(folder.join("profile.json"), &profile)?;
        save(
            folder.join("plan.json"),
            &json!({
                "trial":trial,"count":1,"sources":1,"start_ms":120000
            }),
        )?;
        save(
            folder.join("access.json"),
            &json!({
                "trial":trial,"sources":["group"],"server":"server"
            }),
        )?;
        let ports: Vec<_> = (1000..1016).collect();
        let web: Vec<_> = ports
            .iter()
            .map(|port| format!("10.0.0.2:{port}"))
            .collect();
        let prices: Vec<_> = ports
            .iter()
            .map(|port| format!("10.0.0.1:{port}"))
            .collect();
        let counts = json!({"connections":16,"calls":32,"at_most_one_call":0});
        save(
            folder.join("connections.json"),
            &json!({
                "web":{"counts":counts,"peers":web},"prices":{"counts":counts,"peers":prices}
            }),
        )?;
        let addresses = folder.join("addresses.json");
        save(&addresses, &json!([["10.0.0.2"]]))?;
        let trace = (0..16)
            .map(|i| {
                let due = p.due(i);
                vec![Event {
                    due,
                    release: due + 100,
                    send: due + 250,
                    end: due + 1000 * (i + 1),
                    status: Status::Correct,
                }]
            })
            .collect();
        let path = folder.join("worker0.gz");
        trace::write(&path, &p, &trace)?;
        let mut worker = json!({
            "trial":trial,"worker":0,"sha256":sha(&path)?,
            "driver":{"stage":"drained","elapsed_ns":1_000_000_000},
            "signal_lag_ns":125,"warm_lead_ns":1_000_000,
            "ready":{"ports":ports,"warm_calls":vec![1;16],"plan_hash":crate::check(&p)?["sha256"]},
            "report":trace::summarize(&p,&trace)?
        });
        let result = folder.join("worker0.json");
        save(&result, &worker)?;
        let verify = |row: Option<&mut Value>| verify_trial(&folder, trial, &data, 130., row);
        let mut row = json!({});
        let summary = verify(Some(&mut row))?;
        assert_eq!(summary, verify(None)?);
        assert_eq!(
            summary["latency_us"],
            json!({"p50":8.,"p95":16.,"p99":16.,"p999":16.})
        );
        assert_eq!(summary["signal_lag_us"], json!([0.12]));
        assert_eq!(row["max_first_send_us"], 0.25);
        assert_eq!(row["dispatch_p99_us"], 0.15);
        assert_eq!(row["trace_sha256"], digest(&json!([worker["sha256"]])));
        save(&addresses, &json!([["10.0.0.3"]]))?;
        assert!(verify(None).is_err());
        save(&addresses, &json!([["10.0.0.2"]]))?;
        worker["report"]["total"]["correct"] = json!(15);
        save(&result, &worker)?;
        assert!(verify(None).is_err());
        worker["report"]["total"]["correct"] = json!(16);
        save(&result, &worker)?;
        fs::write(path, b"changed")?;
        assert!(verify(None).unwrap_err().to_string().contains("digest"));
        Ok(())
    }

    #[test]
    fn incomplete_trials_cannot_have_timings_or_duplicate_names() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path();
        save(state.join("fleet.json"), &json!({}))?;
        fs::create_dir(state.join("elastic-partial"))?;
        let states = [state.to_path_buf()];
        assert_eq!(table(&states, None, None)?, (vec![], 1));
        assert!(collect(&[states[0].clone(), states[0].clone()], None, None).is_err());
        let sample = json!({"trial":"elastic-partial","mode":"cli","seconds":30.});
        let timing = state.join("fanout-timing.json");
        save(&timing, &json!([sample]))?;
        assert!(collect(&states, None, None).is_err());
        save(&timing, &json!([sample, sample]))?;
        assert!(timings(state).is_err());
        Ok(())
    }
}

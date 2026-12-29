//! Real controller and codec, with deterministic, backpressured endpoint
//! streams and a virtual monotonic clock. No SSH, HTTP, cloud or real sleeps.
use super::*;
use crate::trace::{Event, Status};
use std::cell::Cell;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
mod series_cases;

const BASE: u64 = 1_900_000_000_000;
fn pair() -> Pair {
    let guest = |n| {
        json!({"ssh":format!("guest-{n}"),"ip":format!("10.0.0.{n}"),"instance":format!("node-{n}"),
        "whole_guest":true,"zone":"zone-a","grant":{"outcome":"granted","resourceId":"pool","units":1,
        "allocationId":format!("alloc-{n}"),"grantedAt":BASE-1000,"expiresAt":BASE+300_000}})
    };
    serde_json::from_value(json!({"generator":guest(1),"target":{"host":guest(2),"port":8080}}))
        .unwrap()
}

fn profile(lanes: usize, count: u64) -> Plan {
    let mut p: Plan = serde_json::from_str(crate::profile("steady").unwrap()).unwrap();
    p.rate = count;
    p.seconds = 1;
    p.warmup_ms = 0;
    p.lanes = lanes;
    p.workers = 1;
    p
}

#[test]
fn whole_guest_model() {
    let plan = profile(2, 10);
    let mut accepted = 0;
    for units in 0..=3 {
        for other in 0..=3 {
            for same in [false, true] {
                for whole in [false, true] {
                    for seconds in [0, 120, 122, 600] {
                        let mut pair = pair();
                        let (a, b) = (&mut pair.generator, &mut pair.target.host);
                        a.grant.units = units;
                        b.grant.units = other;
                        a.whole_guest = whole;
                        a.grant.deadline_at = Some(BASE + seconds * 1000);
                        if same {
                            b.grant.allocation_id.clone_from(&a.grant.allocation_id);
                            b.grant.deadline_at = a.grant.deadline_at;
                        }
                        let valid = whole
                            && seconds > 121
                            && matches!((units, other, same), (1, 1, false) | (2, 2, true));
                        assert_eq!(pair.validate(&plan, BASE).is_ok(), valid);
                        accepted += usize::from(valid);
                    }
                }
            }
        }
    }
    assert_eq!(accepted, 4);
    for alias in ["", "-Fbad", "bad@host", "bad host", "bad\n"] {
        let mut pair = pair();
        pair.generator.ssh = alias.into();
        assert!(pair.validate(&plan, BASE).is_err());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    SameBoot,
    OtherInstance,
    LocalAlias,
    WrongPlan,
    DuplicatePort,
    WrongPeer,
    LostObserver,
    TruncatedTrace,
    PartialHello,
    Stalled,
    WallRollback,
    SlowWarm,
    WrongClock,
    ReplacedSocket,
    ExtraOutput,
    Process(Change),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Stable,
    Sparse(usize),
    WrongBinary,
    OtherListener,
    MissingOwner,
    RestartDuringWarmup,
    RestartDuringRun,
    ThreadReuse,
    ThreadExited,
    ChangedMask,
    OwnershipTransfer,
    CounterReset,
}

fn measurement() -> Value {
    json!({"version":1,"revision":"example-2026","processes":[
        {"pid":41,"sha256":"b".repeat(64)},{"pid":42,"sha256":"c".repeat(64)}]})
}

fn sample(change: Change, stage: u8, sockets: Vec<usize>) -> Value {
    let last = u64::from(stage == 2);
    let mut processes = vec![];
    for pid in [41, 42] {
        let tasks = [pid, pid + 10].map(|tid| {
            json!({"tid":tid,"start_ticks":100,"cpus":if pid==41 {"0-2"} else {"2-3"},
            "voluntary":70+15*last,"involuntary":20+5*last})
        });
        processes.push(json!({
            "identity":{"pid":pid,"start_ticks":100,"device":8,"inode":pid,"sha256":if pid==41 {"b".repeat(64)} else {"c".repeat(64)}},
            "sockets": if pid==41 {sockets.clone()} else {vec![]},
            "user_ticks":100+15*last,"system_ticks":50+5*last,"tasks":tasks
        }));
    }
    use Change::*;
    if let Sparse(count) = change {
        let mask = (0..256)
            .step_by(2)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        for process in &mut processes {
            for task in process["tasks"].as_array_mut().unwrap() {
                task["cpus"] = json!(mask);
            }
        }
        let tasks = processes[0]["tasks"].as_array_mut().unwrap();
        for i in 0..count - 4 {
            let mut task = tasks[0].clone();
            task["tid"] = json!(1000 + i);
            tasks.push(task);
        }
    }
    let p = &mut processes[0];
    match (stage, change) {
        (0, WrongBinary) => p["identity"]["sha256"] = json!("d".repeat(64)),
        (0, OtherListener) | (1, MissingOwner) => p["sockets"] = json!([]),
        (1, RestartDuringWarmup) | (2, RestartDuringRun) => {
            p["identity"]["start_ticks"] = json!(101);
            p["tasks"][0]["start_ticks"] = json!(101);
            p["tasks"][1]["start_ticks"] = json!(101);
        }
        (2, ThreadReuse) => p["tasks"][1]["start_ticks"] = json!(110),
        (2, ThreadExited) => {
            p["tasks"].as_array_mut().unwrap().pop();
        }
        (2, ChangedMask) => p["tasks"][1]["cpus"] = json!("1"),
        (2, CounterReset) => p["tasks"][1]["voluntary"] = json!(0),
        (2, OwnershipTransfer) => processes[1]["sockets"] = p["sockets"].take(),
        _ => {}
    }
    json!({"version":1,"hz":100,"processes":processes})
}

#[tokio::test(start_paused = true)]
async fn measured_channel_accepts_sparse_affinity_at_thread_limit() -> Result<()> {
    let mut previous = 0;
    for count in [512, 1024, crate::measurement::MAX_TASKS] {
        let dir = tempfile::tempdir()?;
        let (result, g, t) = simulate(
            &profile(4, 16),
            dir.path(),
            Fault::Process(Change::Sparse(count)),
        )
        .await;
        let result = result?;
        let row = load(dir.path().join("session.json"))?;
        let size = serde_json::to_vec(&row["target"])?.len() + 1;
        eprintln!("threads={count} sparse ready bytes={size}");
        assert!(previous == 0 || size <= previous * 2 + count);
        previous = size;
        assert_eq!(result["server"]["threads"], count);
        assert_eq!(result["server"]["assigned_cpus"], 128);
        assert_eq!(g.len() + t.len() + 2, 7);
    }
    assert!(previous > 1 << 20);
    Ok(())
}

fn metrics(p: &Plan) -> Value {
    counters(p.seconds as f64 + 0.1)
}
fn counters(seconds: f64) -> Value {
    json!({"seconds":seconds,"busy_cores":0.4/seconds,"steal_pct":0.0,"rx_mbps":2.0/seconds,"tx_mbps":3.2/seconds,
        "clock_ticks_per_second":100,"rx_bytes":250000,"tx_bytes":400000,
        "ena_measured":{},"ticks":[20,0,20,400,0,0,0,0]})
}

async fn send(io: &mut BufReader<DuplexStream>, reply: Value) -> Result<()> {
    io.get_mut()
        .write_all(format!("{reply}\n").as_bytes())
        .await?;
    Ok(())
}

async fn receive(io: &mut BufReader<DuplexStream>) -> Result<String> {
    let mut line = String::new();
    ensure!(io.read_line(&mut line).await? > 0, "EOF");
    Ok(line.trim_end().to_string())
}

async fn endpoint(
    stream: DuplexStream,
    p: &Plan,
    f: Fault,
    generator: bool,
    seen: &mut Vec<String>,
) -> Result<()> {
    let mut io = BufReader::new(stream);
    let h: Value = serde_json::from_str(&receive(&mut io).await?)?;
    let n = if generator { 1 } else { 2 };
    let boot = if generator || f == Fault::SameBoot {
        1
    } else {
        2
    };
    let ip = format!("10.0.0.{n}");
    let mut ready = json!({"stage":"ready","run":h["run"],"schema":h["schema"],"role":if generator{"generator"}else{"target"},
        "host":{"instance":format!("node-{n}"),"boot":format!("00000000-0000-0000-0000-{boot:012}"),
            "arch":if generator{"x86_64"}else{"aarch64"},"sha256":"a".repeat(64),"addrs":{ip:"eth0"},
            "kernel":"linux","cpu":[0,1,2,3],"zone":"zone-a"}});
    if !generator {
        match f {
            Fault::Process(change) => {
                assert_eq!(h["measurement"], measurement());
                ready["listeners"] = json!([900]);
                ready["sample"] = sample(change, 0, vec![900]);
            }
            Fault::OtherInstance => ready["host"]["instance"] = json!("wrong"),
            Fault::LocalAlias => ready["host"]["addrs"]["10.0.0.1"] = json!("eth1"),
            Fault::PartialHello => {
                io.get_mut().write_all(b"{").await?;
                return Ok(());
            }
            Fault::Stalled => {
                // Progress only when the controller disconnects on timeout.
                receive(&mut io).await?;
                panic!("stalled target was allowed to continue");
            }
            _ => {}
        }
    } else {
        assert!(h.get("measurement").is_none());
    }
    send(&mut io, ready).await?;
    if let Some(port) = h.get("calibration_port") {
        assert!(h.get("measurement").is_none());
        if !generator {
            seen.push(receive(&mut io).await?);
            assert_eq!(seen.last().unwrap(), "listen");
            send(&mut io, json!({"stage":"listening","port":port})).await?;
        }
        let probe: crate::measurement::Probe = serde_json::from_str(&receive(&mut io).await?)?;
        seen.push("probe".to_owned());
        tokio::time::advance(Duration::from_millis(10)).await;
        let rates = if generator {
            json!({"driver":[80,90,100],"server":[110,100,105]})
        } else {
            json!({"driver":[85,82,81],"server":[125,99,115]})
        };
        return send(
            &mut io,
            json!({"stage":"calibrated","run":h["run"],"mbps":rates,"ena":nic(),"probe_until_ms":probe.probe_until_ms}),
        )
        .await;
    }
    let mut ports = (0..p.lanes).map(|i| 2000 + i).collect::<Vec<_>>();
    if !generator {
        let mut peers = Value::Object(Default::default());
        for port in &ports {
            peers[format!("10.0.0.1:{port}")] = json!(port + 1);
        }
        if f == Fault::WrongPeer {
            peers["10.0.0.3:2900"] = json!(88);
        }
        seen.push(receive(&mut io).await?);
        assert_eq!(seen.last().unwrap(), "begin");
        let annotate = |mut row: Value, stage| {
            if let Fault::Process(change) = f {
                row["sample"] = sample(change, stage, ports.iter().map(|n| n + 1).collect());
            }
            row
        };
        send(&mut io, annotate(json!({"stage":"begin","peers":peers}), 1)).await?;
        seen.push(receive(&mut io).await?);
        assert_eq!(seen.last().unwrap(), "end");
        if f == Fault::LostObserver {
            return Ok(());
        }
        if f == Fault::ReplacedSocket {
            peers["10.0.0.1:2000"] = json!(89);
        }
        send(
            &mut io,
            annotate(json!({"stage":"end","peers":peers,"metrics":metrics(p)}), 2),
        )
        .await?;
        if f == Fault::ExtraOutput {
            send(&mut io, json!("extra")).await?;
        }
        return Ok(());
    }
    let plan: Plan = serde_json::from_str(&receive(&mut io).await?)?;
    assert_eq!(plan.hash(), p.hash());
    seen.push("warm".into());
    let mut hash = check(p)?["sha256"].clone();
    if f == Fault::WrongPlan {
        hash = json!("wrong")
    }
    if f == Fault::DuplicatePort {
        ports[1] = ports[0]
    }
    if f == Fault::SlowWarm {
        tokio::time::advance(Duration::from_secs(50)).await;
    }
    send(
        &mut io,
        json!({"stage":"warm","ports":ports,"warm_calls":vec![1;p.lanes],"plan_hash":hash}),
    )
    .await?;
    seen.push(receive(&mut io).await?);
    assert_eq!(seen.last().unwrap(), "start");
    tokio::time::advance(Duration::from_millis(p.seconds * 1000 + 1)).await;
    send(
        &mut io,
        json!({"stage":"drained","elapsed_ns":p.duration(),"user_us":400000,"sys_us":100000,
        "voluntary":100,"involuntary":5,"metrics":metrics(p)}),
    )
    .await?;
    seen.push(receive(&mut io).await?);
    assert_eq!(seen.last().unwrap(), "close");
    let mut data = vec![vec![]; p.lanes];
    let capacity = p.mode == crate::plan::Mode::Capacity;
    let rate = if capacity {
        p.lanes as u64 * 10
    } else {
        p.rate
    };
    for i in 0..rate * p.seconds {
        let due = (1_000_000_000u64 * (i - i % p.burst)) / rate;
        data[i as usize % p.lanes].push(Event {
            due,
            release: if capacity { due } else { due + 100 },
            send: due + 200,
            end: due + 1000,
            status: Status::Correct,
        });
    }
    let mut buf = trace::encode(vec![], p, &data)?;
    if f == Fault::TruncatedTrace {
        buf.truncate(buf.len() - 6);
    }
    io.get_mut().write_all(&buf).await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn independent_clocks_can_drift_but_same_clock_checks_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let p = Plan {
        seconds: 120,
        ..profile(2, 4)
    };
    simulate(&p, root, Fault::None).await.0.unwrap();
    let mut record = load(root.join("session.json")).unwrap();
    record["drained"]["elapsed_ns"] = json!(120_000_500_000u64);
    let check = |r: &Value| evidence::audit(root, &pair(), &p, r);
    record["end"]["metrics"] = counters(119.998);
    check(&record).unwrap();
    record["drained_ms"] = json!(uint(&record["started_ms"]).unwrap() + 119_995);
    check(&record).unwrap();
    for (pointer, value) in [
        ("/end/metrics/seconds", json!(119.9)),
        ("/drained/metrics/seconds", json!(120.0004)),
        ("/drained/elapsed_ns", json!(119_999_999_999u64)),
        (
            "/drained_ms",
            json!(uint(&record["started_ms"]).unwrap() + 119_900),
        ),
    ] {
        let mut invalid = record.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert!(check(&invalid).is_err(), "accepted {pointer}");
    }
}

async fn simulate(plan: &Plan, root: &Path, f: Fault) -> (Result<Value>, Vec<String>, Vec<String>) {
    let mut pair = pair();
    if let Fault::Process(_) = f {
        pair.target.measurement = Some(serde_json::from_value(measurement()).unwrap());
    }
    if f == Fault::SlowWarm {
        pair.target.host.grant.expires_at = BASE + 122_000;
    }
    save(root.join("plan.json"), &json!(plan)).unwrap();
    save(root.join("pair.json"), &json!(pair)).unwrap();
    let (ga, gb) = tokio::io::duplex(127);
    let (ta, tb) = tokio::io::duplex(127);
    let mut g = vec![];
    let mut t = vec![];
    let origin = Instant::now();
    let marks = Cell::new(0);
    let clock = || {
        marks.set(marks.get() + 1);
        Ok(match (f, marks.get()) {
            (Fault::WallRollback, 3) => BASE - 1,
            (Fault::WrongClock, 3) => BASE + 60_000,
            _ => BASE + origin.elapsed().as_millis() as u64,
        })
    };
    let (result, driver, server) = tokio::join!(
        execute(
            root,
            plan,
            &pair,
            Channel::simulated(ga),
            Channel::simulated(ta),
            clock,
            series::Guard::default()
        ),
        endpoint(gb, plan, f, true, &mut g),
        endpoint(tb, plan, f, false, &mut t)
    );
    if matches!(f, Fault::None | Fault::Process(Change::Stable)) {
        driver.unwrap();
        server.unwrap();
    }
    let published = result.and_then(|()| {
        let result = replay(root)?;
        save(root.join("result.json"), &result)?;
        audit(root)
    });
    (published, g, t)
}

#[tokio::test(start_paused = true)]
async fn audit_preserves_exact_historical_route_sets_and_aggregates() -> Result<()> {
    for duplicate in [false, true] {
        let dir = tempfile::tempdir()?;
        let run = dir.path().join("run");
        fs::create_dir(&run)?;
        let root = run.as_path();
        let mut p = profile(1, if duplicate { 2 } else { 1 });
        p.seed = 0;
        p.routes[0].request = "a".into();
        p.routes[0].response = "ok".into();
        let mut expected = simulate(&p, root, Fault::None).await.0?;
        let path = root.join("events.gz");
        let trace = trace::read(&path, &p)?;
        let mut second = p.routes[0].clone();
        second.request = "b".into();
        if !duplicate {
            second.path = "/unvisited".into();
        }
        p.routes.push(second);
        assert_eq!(p.validate().is_err(), duplicate);
        // Construct the old checkpoint from the one-path run. Only the
        // plan digest and dependent evidence change. Every response is
        // still attributed to /fork, with no extra zero-valued paths.
        fs::write(&path, trace::encode(vec![], &p, &trace)?)?;
        let mut session = load(root.join("session.json"))?;
        session["warm"]["plan_hash"] = json!(p.hash_hex());
        session["trace_sha256"] = json!(sha(&path)?);
        expected["plan_hash"] = session["warm"]["plan_hash"].clone();
        expected["evidence_sha256"] = json!(digest(&json!({"pair":pair(), "session":session})));
        save(root.join("plan.json"), &json!(p))?;
        save(root.join("session.json"), &session)?;
        save(root.join("result.json"), &expected)?;
        assert_eq!(audit(root)?, expected);
        save(dir.path().join("plan.json"), &json!(p))?;
        save(dir.path().join("generator.json"), &json!(pair().generator))?;
        save(dir.path().join("target.json"), &json!(pair().target))?;
        let preset = Preset::load(dir.path().into())?;
        assert_eq!(preset.audit()?["plan_hash"], p.hash_hex());
        assert!(preset.run(&p.hash_hex()).await.is_err());
        assert_eq!(
            expected["summary"]["routes"]["/fork"],
            expected["summary"]["total"]
        );
        assert_eq!(expected["summary"]["routes"].as_object().unwrap().len(), 1);
        if !duplicate {
            trace::include_unvisited(&p, &mut expected["summary"]);
            assert_eq!(expected["summary"]["routes"]["/unvisited"]["offered"], 0);
            save(root.join("result.json"), &expected)?;
            assert!(
                audit(root).is_err(),
                "audit must still match the original shape"
            );
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn deterministic_barrier_and_disconnect_matrix() {
    use Fault::*;
    for fault in [
        None,
        SameBoot,
        OtherInstance,
        LocalAlias,
        PartialHello,
        Stalled,
        WrongPlan,
        DuplicatePort,
        WrongPeer,
        WallRollback,
        SlowWarm,
        WrongClock,
        LostObserver,
        TruncatedTrace,
        ReplacedSocket,
        ExtraOutput,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (result, g, t) = simulate(&profile(4, 16), root, fault).await;
        let started = matches!(
            fault,
            None | LostObserver | TruncatedTrace | ReplacedSocket | ExtraOutput
        );
        assert_eq!(
            g.contains(&"start".into()),
            started,
            "{fault:?} {:?}",
            result.as_ref().err()
        );
        assert_eq!(t.contains(&"end".into()), started);
        if matches!(
            fault,
            SameBoot | OtherInstance | LocalAlias | PartialHello | Stalled
        ) {
            assert!(g.is_empty() && t.is_empty());
        }
        if fault == None {
            let r = result.unwrap();
            assert_eq!(r["target_arch"], "aarch64");
            assert_eq!(r["persistent_lanes"], 4);
            assert_eq!(r["summary"]["total"]["correct"], 16);
            assert_eq!(r["generator_cpu_fraction"], 0.125);
        } else {
            assert!(result.is_err(), "{fault:?}");
            assert!(!root.join("result.json").exists(), "{fault:?}");
            if fault == LostObserver {
                assert!(root.join("events.gz").exists());
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn audit_binds_guest_identity_timing_and_trace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    simulate(&profile(2, 16), root, Fault::None)
        .await
        .0
        .unwrap();
    let record = load(root.join("session.json")).unwrap();
    for (key, value) in [
        ("/hello/source", json!("10.0.0.3")),
        ("/finished_ms", json!(BASE + 500_000)),
        ("/started_ms", json!(BASE + 2000)),
        ("/drained/elapsed_ns", json!(5)),
        ("/begin/peers", json!({})),
        (
            "/target/host/boot",
            record["generator"]["host"]["boot"].clone(),
        ),
        ("/generator/host/arch", json!("aarch64")),
        ("/trace_sha256", json!("0".repeat(64))),
    ] {
        let mut next = record.clone();
        *next.pointer_mut(key).unwrap() = value;
        save(root.join("session.json"), &next).unwrap();
        assert!(audit(root).is_err(), "accepted edit to {key}");
    }
}

#[tokio::test(start_paused = true)]
async fn constant_control_round_trips_and_linear_checkpoint_bound() {
    for (lanes, count) in [
        (4, 512),
        (4, 1024),
        (4, 2048),
        (8, 512),
        (16, 512),
        (8, 1024),
        (16, 2048),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let p = profile(lanes, count);
        let (result, g, t) = simulate(&p, dir.path(), Fault::None).await;
        let bytes = fs::metadata(dir.path().join("events.gz")).unwrap().len();
        assert_eq!(g, ["warm", "start", "close"]);
        assert_eq!(t, ["begin", "end"]);
        assert_eq!(result.unwrap()["summary"]["total"]["correct"], count);
        assert!(bytes <= trace_bound(&p));
        eprintln!(
            "lanes={lanes} events={count} control messages={} checkpoint={bytes}",
            g.len() + t.len() + 2
        );
    }
}

#[tokio::test(start_paused = true)]
async fn process_lifetime_and_ownership_barriers() {
    use Change::*;
    // Model: each change has a first observable stage. No later barrier
    // may be released and only complete evidence can become a result.
    for (change, warm, start) in [
        (Stable, true, true),
        (WrongBinary, false, false),
        (OtherListener, false, false),
        (MissingOwner, true, false),
        (RestartDuringWarmup, true, false),
        (RestartDuringRun, true, true),
        (ThreadReuse, true, true),
        (ChangedMask, true, true),
        (ThreadExited, true, true),
        (OwnershipTransfer, true, true),
        (CounterReset, true, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (result, g, t) = simulate(&profile(4, 16), dir.path(), Fault::Process(change)).await;
        assert_eq!(g.contains(&"warm".into()), warm, "{change:?}");
        assert_eq!(g.contains(&"start".into()), start, "{change:?}");
        assert_eq!(t.contains(&"end".into()), start, "{change:?}");
        assert_eq!(dir.path().join("events.gz").exists(), start, "{change:?}");
        assert_eq!(
            dir.path().join("result.json").exists(),
            change == Stable,
            "{change:?} {result:?}"
        );
        if change != Stable {
            assert!(result.is_err(), "{change:?}");
            continue;
        }
        let result = result.unwrap();
        let server = &result["server"];
        assert_eq!(server["revision"], "example-2026");
        assert_eq!(server["assigned_cpus"], 4);
        assert_eq!(server["threads"], 4);
        for (key, value) in [
            ("user_us", 300000.),
            ("sys_us", 100000.),
            ("voluntary", 60.),
            ("involuntary", 20.),
            ("user_us_per_correct", 18750.),
            ("sys_us_per_correct", 6250.),
            ("cpu_us_per_correct", 25000.),
            ("switches_per_correct", 5.),
            ("voluntary_per_correct", 3.75),
            ("involuntary_per_correct", 1.25),
        ] {
            assert_eq!(num(&server[key]).unwrap(), value, "{key}");
        }
        assert_eq!(result["headroom"]["generator_cpu_ok"], true);
        assert!(result["headroom"]["network_ok"].is_null());
        let path = dir.path().join("pair.json");
        let mut input = load(&path).unwrap();
        input["target"]["measurement"]["revision"] = json!("other");
        save(&path, &input).unwrap();
        assert!(audit(dir.path()).is_err());
    }
}

#[test]
fn process_contract_rejects_unsupported_or_ambiguous_descriptors() {
    for (key, value) in [
        ("/version", json!(2)),
        ("/revision", json!("\n")),
        ("/processes", json!([])),
        ("/processes/0/pid", json!(42)),
        ("/processes/1/pid", json!(0)),
        ("/processes/0/sha256", json!("A".repeat(64))),
        ("/processes/0/sha256", json!("f".repeat(63))),
    ] {
        let mut spec = measurement();
        *spec.pointer_mut(key).unwrap() = value;
        let mut pair = pair();
        pair.target.measurement = Some(serde_json::from_value(spec).unwrap());
        assert!(pair.limit(BASE).is_err(), "{key}");
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_host_only_replay_and_raw_counter_checks() {
    let dir = tempfile::tempdir().unwrap();
    let p = profile(2, 16);
    let result = simulate(&p, dir.path(), Fault::None).await.0.unwrap();
    let mut r = load(dir.path().join("session.json")).unwrap();
    let audit = |r: &Value| evidence::audit(dir.path(), &pair(), &p, r);
    assert!(result.get("server").is_none());
    for (key, value) in [
        ("/end/metrics/clock_ticks_per_second", json!(0)),
        ("/end/metrics/rx_bytes", json!(0)),
        ("/end/metrics/steal_pct", json!(1.0)),
        ("/drained/metrics/ticks/0", json!(-1)),
        ("/drained/metrics/busy_cores", json!(0)),
        ("/drained/metrics/tx_mbps", json!(0.01)),
    ] {
        let mut edited = r.clone();
        *edited.pointer_mut(key).unwrap() = value;
        assert!(audit(&edited).is_err(), "{key}");
    }
    let mut zeroed = r.clone();
    zeroed["drained"]["metrics"]["rx_bytes"] = json!(0);
    zeroed["drained"]["metrics"]["rx_mbps"] = json!(0);
    assert!(audit(&zeroed).is_err());
    for key in ["hello", "generator", "target"] {
        r[key]["schema"] = json!(1);
    }
    for stage in ["drained", "end"] {
        for key in ["rx_bytes", "tx_bytes", "clock_ticks_per_second"] {
            r[stage]["metrics"].as_object_mut().unwrap().remove(key);
        }
    }
    let old = audit(&r).unwrap();
    assert!(old.get("headroom").is_none() && old.get("server").is_none());
    assert_eq!(old["summary"], result["summary"]);
}

fn nic() -> Value {
    json!({"bw_in_allowance_exceeded":0,"bw_out_allowance_exceeded":0,"pps_allowance_exceeded":0,
           "conntrack_allowance_exceeded":0,"linklocal_allowance_exceeded":0})
}

async fn probe(pair: &Pair, port: u16, f: Fault) -> Result<Value> {
    let (ga, gb) = tokio::io::duplex(127);
    let (ta, tb) = tokio::io::duplex(127);
    let mut g = vec![];
    let mut t = vec![];
    let origin = Instant::now();
    let now = || Ok(BASE - 900 + origin.elapsed().as_millis() as u64);
    let p = profile(4, 16);
    let (result, driver, server) = tokio::join!(
        link::calibrate(
            pair,
            port,
            Channel::simulated(ga),
            Channel::simulated(ta),
            now
        ),
        endpoint(gb, &p, f, true, &mut g),
        endpoint(tb, &p, f, false, &mut t)
    );
    if result.is_ok() {
        driver.unwrap();
        server.unwrap();
        assert_eq!(g, ["probe"]);
        assert_eq!(t, ["listen", "probe"]);
    } else {
        assert!(t.is_empty() && g.is_empty());
    }
    result
}

#[tokio::test(start_paused = true)]
async fn probe_barriers_and_headroom_model() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = profile(4, 16);
    simulate(&p, dir.path(), Fault::None).await.0?;
    let mut trial = load(dir.path().join("session.json"))?;
    let mut hosts = pair();
    hosts.generator.sustained_mbps = Some(100);
    hosts.target.host.sustained_mbps = Some(50);
    for (port, fault) in [
        (80, Fault::None),
        (8080, Fault::None),
        (8081, Fault::SameBoot),
        (8081, Fault::OtherInstance),
        (8081, Fault::Stalled),
    ] {
        assert!(probe(&hosts, port, fault).await.is_err());
    }
    let proof = probe(&hosts, 8081, Fault::None).await?;
    let verify = |p: &Pair, v: &Value| link::verify(p, v, BASE, Some(&trial));
    verify(&hosts, &proof)?;
    for (path, value) in [
        ("/finished_ms", json!(BASE + 1)),
        ("/hello/calibration_port", json!(8080)),
        (
            "/target/host/boot",
            json!("00000000-0000-0000-0000-000000000003"),
        ),
        ("/generator/host/sha256", json!("f".repeat(64))),
        ("/samples/target/run", trial["hello"]["run"].clone()),
        ("/samples/generator/probe_until_ms", json!(BASE + 75_000)),
        ("/samples/target/probe_until_ms", json!(BASE + 75_000)),
        ("/received_ms", json!(BASE + 76_000)),
        ("/samples/generator/mbps/driver", json!([1, 2])),
        ("/samples/target/ena/pps_allowance_exceeded", json!(1)),
    ] {
        let mut bad = proof.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(verify(&hosts, &bad).is_err(), "accepted {path}");
    }
    hosts.generator.grant.allocation_id = "other".into();
    assert!(verify(&hosts, &proof).is_err());
    hosts.generator.grant.allocation_id = "alloc-1".into();

    let audit = |hosts: &Pair, r: &Value| -> Result<Value> {
        Ok(evidence::audit(dir.path(), hosts, &p, r)?["headroom"].clone())
    };
    for stage in ["drained", "end"] {
        trial[stage]["metrics"]["ena_measured"] = nic();
    }
    assert!(audit(&hosts, &trial)?["network_ok"].is_null());
    hosts.link = Some(proof);
    let good = audit(&hosts, &trial)?;
    assert_eq!(good["network_ok"], true);
    assert_eq!(good["probe_to_target_mbps"], 80.);
    assert_eq!(good["probe_to_generator_mbps"], 99.);
    assert_eq!(good["sustained_budget_mbps"], 50.);
    hosts.link.as_mut().unwrap()["samples"]["generator"]["ena"] = json!({});
    assert!(audit(&hosts, &trial)?["network_ok"].is_null());
    hosts.link.as_mut().unwrap()["samples"]["generator"]["ena"] = nic();
    for (n, expected) in [(0, json!(true)), (1, json!(false)), (2, Value::Null)] {
        for stage in ["drained", "end"] {
            let mut changed = trial.clone();
            let nic = &mut changed[stage]["metrics"]["ena_measured"];
            if n == 2 {
                nic.as_object_mut()
                    .unwrap()
                    .remove("pps_allowance_exceeded");
            } else {
                nic["pps_allowance_exceeded"] = json!(n);
            }
            assert_eq!(audit(&hosts, &changed)?["network_ok"], expected);
        }
    }
    let mut high = trial.clone();
    high["drained"]["user_us"] = json!(1_500_000);
    assert_eq!(audit(&hosts, &high)?["generator_cpu_ok"], false);
    for (load, expected) in [(21.7, true), (21.8, false), (40., false)] {
        let mut changed = trial.clone();
        changed["drained"]["metrics"]["tx_bytes"] = json!((load * 125000.) as u64);
        changed["drained"]["metrics"]["tx_mbps"] = json!(load / 1.1);
        assert_eq!(audit(&hosts, &changed)?["network_ok"], expected);
    }
    hosts.link.as_mut().unwrap()["samples"]["target"]["mbps"]["server"][1] = json!(6.4);
    assert_eq!(audit(&hosts, &trial)?["network_ok"], false);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn nominal_window_headroom_survives_drain_and_partial_budgets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = profile(4, 16);
    simulate(&p, dir.path(), Fault::None).await.0?;
    let mut trial = load(dir.path().join("session.json"))?;
    let audit = |hosts: &Pair, r: &Value| evidence::audit(dir.path(), hosts, &p, r);
    for elapsed in [1u64, 3, 6] {
        let mut run = trial.clone();
        run["generator"]["host"]["cpu"] = json!([0]);
        run["drained"]["elapsed_ns"] = json!(elapsed * 1_000_000_000);
        for key in ["drained_ms", "checkpoint_ms", "finished_ms"] {
            run[key] = json!(uint(&run["started_ms"])? + elapsed * 1000);
        }
        for stage in ["drained", "end"] {
            run[stage]["metrics"] = counters(elapsed as f64);
        }
        for used in [799_999u64, 800_000, 1_000_000] {
            run["drained"]["user_us"] = json!(used - 100_000);
            let result = audit(&pair(), &run)?;
            assert_eq!(
                result["generator_cpu_fraction"],
                used as f64 / 1e6 / elapsed as f64
            );
            assert_eq!(
                result["headroom"]["generator_active_fraction"],
                used as f64 / 1e6
            );
            assert_eq!(result["headroom"]["generator_cpu_ok"], used < 800_000);
        }
    }
    for stage in ["drained", "end"] {
        trial[stage]["metrics"]["ena_measured"] = nic();
    }
    // Both directions measure 3.2 Mbit/s. Test each budget as an
    // independent constraint against twice the combined load.
    for generator in [None, Some(10u64), Some(20)] {
        for target in [None, Some(10u64), Some(20)] {
            let mut hosts = pair();
            hosts.generator.sustained_mbps = generator;
            hosts.target.host.sustained_mbps = target;
            hosts.link = Some(probe(&hosts, 8081, Fault::None).await?);
            let expected = match (generator, target) {
                (Some(10), _) | (_, Some(10)) => json!(false),
                (Some(20), Some(20)) => json!(true),
                _ => Value::Null,
            };
            let result = audit(&hosts, &trial)?;
            assert_eq!(
                result["headroom"]["network_ok"], expected,
                "{generator:?}/{target:?}"
            );
        }
    }
    Ok(())
}

//! Real controller and codec, with deterministic, backpressured endpoint
//! streams and a virtual monotonic clock. No SSH, HTTP, cloud or real sleeps.
use super::*;
use crate::trace::{Event, Status};
use std::cell::Cell;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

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
}

fn metrics(p: &Plan) -> Value {
    json!({"seconds":p.seconds as f64 + 0.1,"busy_cores":0.8,"steal_pct":0.0,"rx_mbps":2.0,"tx_mbps":3.2,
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
    let mut ready = json!({"stage":"ready","run":h["run"],"schema":1,"role":if generator{"generator"}else{"target"},
        "host":{"instance":format!("node-{n}"),"boot":format!("00000000-0000-0000-0000-{boot:012}"),
            "arch":if generator{"x86_64"}else{"aarch64"},"sha256":"a".repeat(64),"addrs":{ip:"eth0"},
            "kernel":"linux","cpu":[0,1,2,3],"zone":"zone-a"}});
    if !generator {
        match f {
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
    }
    send(&mut io, ready).await?;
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
        send(&mut io, json!({"stage":"begin","peers":peers})).await?;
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
            json!({"stage":"end","peers":peers,"metrics":metrics(p)}),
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
    for i in 0..p.rate * p.seconds {
        let due = (1_000_000_000u64 * i) / p.rate;
        data[i as usize % p.lanes].push(Event {
            due,
            release: due + 100,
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
    record["end"]["metrics"]["seconds"] = json!(119.998);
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
            clock
        ),
        endpoint(gb, plan, f, true, &mut g),
        endpoint(tb, plan, f, false, &mut t)
    );
    if f == Fault::None {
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

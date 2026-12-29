mod arrivals;
mod diagnose;
mod http;
mod plan;
mod trace;

use crush_driver::{attach::Session, host::Window};
use http::Lane;
use plan::{MAX_RECORDS, Mode, NS, Plan, check};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot},
    time::timeout,
};
use trace::{Event, Status, Trace};

fn emit(row: Value) -> io::Result<()> {
    println!("{row}");
    io::stdout().flush()
}

fn wait(expected: &str) -> io::Result<()> {
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    check(input.trim() == expected, "missing controller barrier")
}

fn usage() -> [i64; 4] {
    let mut r = std::mem::MaybeUninit::uninit();
    // SAFETY: successful getrusage initializes the whole output structure.
    let r = unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, r.as_mut_ptr()), 0);
        r.assume_init()
    };
    // suseconds_t is i32 on macOS and i64 on Linux x86-64.
    #[allow(clippy::useless_conversion)]
    let us = |t: libc::timeval| t.tv_sec * 1_000_000 + i64::from(t.tv_usec);
    [us(r.ru_utime), us(r.ru_stime), r.ru_nvcsw, r.ru_nivcsw]
}

#[derive(Clone, Copy)]
struct Arrival {
    index: u64,
    due: u64,
    release: u64,
}

fn now(t0: Instant) -> u64 {
    t0.elapsed().as_nanos() as u64
}

async fn run_lane(
    mut lane: Lane,
    id: usize,
    plan: Arc<Plan>,
    mut rx: mpsc::Receiver<Arrival>,
    start: oneshot::Receiver<Instant>,
) -> io::Result<(Lane, Vec<Event>)> {
    let capacity = plan.mode == Mode::Capacity;
    let max = if capacity {
        MAX_RECORDS / plan.lanes
    } else {
        (plan.rate * plan.seconds).div_ceil(plan.lanes as u64) as usize
    };
    let mut events = Vec::with_capacity(max);
    let mut last = 0;
    let mut broken = false;
    let t0 = start.await.map_err(io::Error::other)?;
    loop {
        let a = if capacity {
            let release = now(t0);
            if release >= plan.duration() || broken {
                break;
            }
            check(events.len() < max, "capacity trace full, shorten window")?;
            Arrival {
                index: (id + events.len() * plan.lanes) as u64,
                due: release,
                release,
            }
        } else {
            match rx.recv().await {
                Some(a) => a,
                None => break,
            }
        };
        let mut e = Event {
            due: a.due,
            release: a.release,
            send: 0,
            end: 0,
            status: Status::Correct,
        };
        if broken {
            e.status = Status::Broken;
        } else if a.release >= plan.duration() {
            e.status = Status::Expired;
        } else if plan.mode == Mode::Bounded && a.due < last {
            e.status = Status::Busy;
        } else {
            let r = plan.route(a.index);
            lane.prepare(r, plan::Variables::arrival(a.index, plan.lanes));
            let mut written = false;
            e.send = now(t0);
            let response = timeout(
                Duration::from_secs(3),
                lane.exchange(r, a.index, &mut written),
            )
            .await;
            e.end = now(t0);
            last = e.end;
            if !matches!(response, Ok(Ok(()))) {
                e.status = if written {
                    Status::ReplyError
                } else {
                    Status::WriteError
                };
                broken = true;
                eprintln!("lane {id} request {} failed: {response:?}", a.index);
            }
        }
        events.push(e);
    }
    Ok((lane, events))
}

fn pace(t0: Instant, due: u64) {
    // One external producer. Never delay the next due time because a previous
    // socket was busy, even if many due times have already elapsed.
    while now(t0) < due {
        std::hint::spin_loop();
    }
}

async fn measure(
    plan: Arc<Plan>,
    source: Ipv4Addr,
    target: SocketAddrV4,
    output: Option<&Path>,
    session: Option<&Session>,
) -> io::Result<()> {
    plan::validate_target(source, target)?;
    // Also reject a second interface on the generator itself. This local bind
    // sends no packets. Only the remote controller can attest guest identity.
    match std::net::UdpSocket::bind((*target.ip(), 0)) {
        Err(err) if err.kind() == io::ErrorKind::AddrNotAvailable => (),
        Err(err) => return Err(err),
        Ok(_) => return Err(io::Error::other("target is a local interface")),
    }
    check(output.is_none_or(|path| !path.exists()), "trace exists")?;
    let mut lanes = Vec::new();
    let mut ports = Vec::new();
    let max_response = plan.max_response();
    for _ in 0..plan.lanes {
        let lane = Lane::open(source, target, max_response).await?;
        ports.push(lane.port()?);
        lanes.push(lane);
    }
    let until = tokio::time::Instant::now() + Duration::from_millis(plan.warmup_ms);
    let mut warming = Vec::new();
    for (id, mut lane) in lanes.into_iter().enumerate() {
        let p = plan.clone();
        warming.push(tokio::spawn(async move {
            let spacing =
                Duration::from_nanos((NS * p.lanes as u64).checked_div(p.rate).unwrap_or(0));
            let n = lane.warm(&p, id, until, spacing).await?;
            Ok::<_, io::Error>((lane, n))
        }));
    }
    let mut tasks = Vec::new();
    let mut senders = Vec::new();
    let mut barriers = Vec::new();
    let mut warm = Vec::new();
    for (i, task) in warming.into_iter().enumerate() {
        let (lane, n) = task.await??;
        warm.push(n);
        let (tx, rx) = mpsc::channel(1 + (plan.rate * plan.seconds) as usize / plan.lanes);
        let (go, ready) = oneshot::channel();
        barriers.push(go);
        senders.push(tx);
        tasks.push(tokio::spawn(run_lane(lane, i, plan.clone(), rx, ready)));
    }
    emit(json!({"stage":"warm","ports":ports,"warm_calls":warm,"plan_hash":hex(&plan.hash())}))?;
    wait("start")?;
    let counters = session
        .map(|s| Window::start(&s.device))
        .transpose()
        .map_err(io::Error::other)?;
    let base = usage();
    let t0 = Instant::now();
    for go in barriers {
        go.send(t0).map_err(|_| io::Error::other("start failed"))?;
    }
    if plan.mode != Mode::Capacity {
        for index in 0..plan.rate * plan.seconds {
            let due = plan.due(index);
            pace(t0, due);
            let release = now(t0);
            senders[index as usize % plan.lanes]
                .try_send(Arrival {
                    index,
                    due,
                    release,
                })
                .map_err(|_| io::Error::other("arrival channel closed"))?;
        }
        pace(t0, plan.duration());
    }
    drop(senders);
    let mut held = Vec::new();
    let mut data: Trace = Vec::new();
    for task in tasks {
        let (lane, events) =
            tokio::time::timeout_at((t0 + Duration::from_secs(plan.seconds + 8)).into(), task)
                .await???;
        held.push(lane);
        data.push(events);
    }
    let elapsed_ns = now(t0);
    let after = usage();
    let mut drained = json!({"stage":"drained","elapsed_ns":elapsed_ns,"user_us":after[0]-base[0],"sys_us":after[1]-base[1],
                "voluntary":after[2]-base[2],"involuntary":after[3]-base[3]});
    if let (Some(window), Some(s)) = (counters, session) {
        drained["metrics"] = window
            .stop(&s.device, &Default::default())
            .map_err(io::Error::other)?;
    }
    emit(drained)?;
    wait("close")?;
    drop(held);
    if let Some(output) = output {
        trace::write(output, &plan, &data)?;
        emit(trace::summarize(&plan, &data)?)
    } else {
        // The controller replays once off-host. Avoid a second sort, a
        // temporary trace on the guest or base64 expansion over the wire.
        trace::encode(io::stdout().lock(), &plan, &data)?.flush()
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, x| {
        write!(&mut s, "{x:02x}").unwrap();
        s
    })
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().collect();
    if args.len() == 2 && args[1] == "attach" {
        let session = Session::open(true).map_err(io::Error::other)?;
        if let Some(port) = session.hello.calibration_port {
            return crush_driver::link::attached(&session, crush_driver::link::Role::Driver, port)
                .map_err(io::Error::other);
        }
        let p: Plan = crush_driver::attach::read().map_err(io::Error::other)?;
        p.validate()?;
        return Builder::new_multi_thread()
            .worker_threads(p.workers)
            .enable_all()
            .build()?
            .block_on(measure(
                Arc::new(p),
                session.hello.source,
                session.hello.target,
                None,
                Some(&session),
            ));
    }
    check(
        args.len() >= 3,
        "usage: crush-driver check PLAN | replay|diagnose PLAN TRACE | csv PLAN TRACE [FILTER] | measure PLAN TRACE SOURCE_IP TARGET:PORT",
    )?;
    let p: Plan = serde_json::from_slice(&fs::read(&args[2])?)?;
    p.validate()?;
    match (args[1].as_str(), args.len()) {
        ("check", 3) => emit(json!({"sha256":hex(&p.hash()),"scheduled":p.rate*p.seconds})),
        ("csv", 4 | 5) => arrivals::export(
            &p,
            &trace::read(Path::new(&args[3]), &p)?,
            args.get(4).map_or("all", String::as_str),
            io::BufWriter::new(io::stdout().lock()),
        ),
        ("replay", 4) => emit(trace::summarize(
            &p,
            &trace::read(Path::new(&args[3]), &p)?,
        )?),
        ("diagnose", 4) => {
            let data = trace::read(Path::new(&args[3]), &p)?;
            let summary = trace::summarize(&p, &data)?;
            emit(
                json!({"plan_hash":hex(&p.hash()),"summary":summary,"tail":diagnose::tails(&p,&data)?}),
            )
        }
        ("measure", 6) => Builder::new_multi_thread()
            .worker_threads(p.workers)
            .enable_all()
            .build()?
            .block_on(measure(
                Arc::new(p),
                args[4].parse().map_err(io::Error::other)?,
                args[5].parse().map_err(io::Error::other)?,
                Some(Path::new(&args[3])),
                None,
            )),
        _ => Err(io::Error::other("invalid command or argument count")),
    }
}

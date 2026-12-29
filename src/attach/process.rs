//! Validate the Linux process adapter before warmup, before measurement and
//! again during replay. Only the final step divides by validated responses.
use super::*;
use crate::measurement::{MAX_TASKS, Measurement, Sample};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
thread_local! {
    static VISITS: std::cell::Cell<(usize,usize)> = const { std::cell::Cell::new((0,0)) };
}

fn owned(sample: &Sample) -> Result<BTreeMap<u64, BTreeSet<u32>>> {
    let mut owners = BTreeMap::<u64, BTreeSet<u32>>::new();
    for process in &sample.processes {
        for &inode in &process.sockets {
            #[cfg(test)]
            VISITS.with(|v| v.set((v.get().0 + 1, v.get().1)));
            ensure!(
                inode != 0
                    && owners
                        .entry(inode)
                        .or_default()
                        .insert(process.identity.pid),
                "invalid socket ownership"
            );
        }
    }
    Ok(owners)
}

fn sample(spec: &Measurement, row: &Value, ready: bool) -> Result<Sample> {
    let sample: Sample =
        serde_json::from_value(row["sample"].clone()).context("missing process measurement")?;
    ensure!(
        sample.version == spec.version
            && (1..=1_000_000).contains(&sample.hz)
            && sample.processes.len() == spec.processes.len(),
        "incompatible measurement sample"
    );
    let mut tids = BTreeSet::new();
    for (p, expected) in sample.processes.iter().zip(&spec.processes) {
        ensure!(
            p.identity.pid == expected.pid
                && p.identity.sha256 == expected.sha256
                && p.identity.inode > 0,
            "wrong server executable or PID"
        );
        ensure!(
            p.tasks
                .iter()
                .any(|t| t.tid == expected.pid && t.start_ticks == p.identity.start_ticks),
            "missing process leader"
        );
        for t in &p.tasks {
            ensure!(
                t.tid > 0
                    && tids.insert(t.tid)
                    && tids.len() <= MAX_TASKS
                    && t.start_ticks >= p.identity.start_ticks
                    && !t.cpus.is_empty(),
                "invalid process thread"
            );
        }
    }
    let required = if ready {
        let ids = list(&row["listeners"])?;
        let set = ids.iter().map(uint).collect::<Result<BTreeSet<_>>>()?;
        ensure!(
            !set.is_empty() && set.len() == ids.len(),
            "no unique listener evidence"
        );
        set
    } else {
        evidence::observed(&row["peers"])?.into_values().collect()
    };
    ensure!(
        owned(&sample)?.into_keys().eq(required),
        "server does not own every observed socket"
    );
    Ok(sample)
}

fn same_processes(before: &Sample, after: &Sample) -> Result<()> {
    ensure!(
        before.hz == after.hz
            && before
                .processes
                .iter()
                .zip(&after.processes)
                .all(|(a, b)| a.identity == b.identity
                    && a.user_ticks <= b.user_ticks
                    && a.system_ticks <= b.system_ticks),
        "server restarted, changed executable or CPU counters reset"
    );
    Ok(())
}

pub(super) fn ready(pair: &Pair, r: &Value) -> Result<()> {
    if let Some(spec) = &pair.target.measurement {
        sample(spec, &r["target"], true)?;
    }
    Ok(())
}

fn at_start(spec: &Measurement, r: &Value) -> Result<Sample> {
    let initial = sample(spec, &r["target"], true)?;
    let start = sample(spec, &r["begin"], false)?;
    same_processes(&initial, &start)?;
    Ok(start)
}

pub(super) fn begin(pair: &Pair, r: &Value) -> Result<()> {
    if let Some(spec) = &pair.target.measurement {
        at_start(spec, r)?;
    }
    Ok(())
}

// A thousand threads can all share one large mask. Count the union of their
// CPU ranges without expanding each mask once per thread.
fn cpu_count(masks: BTreeSet<&str>) -> Result<u64> {
    let mut ranges = vec![];
    for mask in masks {
        let mut previous = None;
        for part in mask.split(',') {
            let (lo, hi) = part.split_once('-').unwrap_or((part, part));
            let (lo, hi) = (lo.parse::<u32>()?, hi.parse::<u32>()?);
            ensure!(
                hi >= lo && previous.is_none_or(|p| lo > p),
                "invalid task CPU mask"
            );
            ranges.push((u64::from(lo), u64::from(hi) + 1));
            previous = Some(hi);
        }
    }
    ranges.sort_unstable();
    let (mut count, mut cursor) = (0, 0);
    for (lo, end) in ranges {
        count += end.saturating_sub(cursor.max(lo));
        cursor = cursor.max(end);
    }
    ensure!(count > 0, "missing task CPU mask");
    Ok(count)
}

fn add(sum: &mut u64, old: u64, new: u64) -> Result<()> {
    *sum = sum
        .checked_add(new.checked_sub(old).context("process counter reset")?)
        .context("counter overflow")?;
    Ok(())
}

fn delta(a: &Sample, b: &Sample, correct: u64, seconds: f64) -> Result<Value> {
    same_processes(a, b)?;
    let before = owned(a)?;
    for (inode, pids) in owned(b)? {
        ensure!(
            before.get(&inode) == Some(&pids),
            "socket changed process owner"
        );
    }
    let (mut user, mut system, mut voluntary, mut involuntary) = (0, 0, 0, 0);
    let mut masks = BTreeSet::new();
    let mut threads = 0;
    for (p, q) in a.processes.iter().zip(&b.processes) {
        add(&mut user, p.user_ticks, q.user_ticks)?;
        add(&mut system, p.system_ticks, q.system_ticks)?;
        ensure!(
            p.tasks.len() == q.tasks.len(),
            "server thread count changed"
        );
        for (t, u) in p.tasks.iter().zip(&q.tasks) {
            #[cfg(test)]
            VISITS.with(|v| v.set((v.get().0, v.get().1 + 1)));
            ensure!(
                t.tid == u.tid && t.start_ticks == u.start_ticks && t.cpus == u.cpus,
                "server thread or CPU affinity changed"
            );
            masks.insert(t.cpus.as_str());
            threads += 1;
            add(&mut voluntary, t.voluntary, u.voluntary)?;
            add(&mut involuntary, t.involuntary, u.involuntary)?;
        }
    }
    let cpus = cpu_count(masks)?;
    let micros = |ticks: u64| ticks as f64 * 1e6 / a.hz as f64;
    let (user_us, sys_us) = (micros(user), micros(system));
    let switches = voluntary
        .checked_add(involuntary)
        .context("switch count overflow")?;
    ensure!(
        user_us + sys_us <= seconds * 1e6 * cpus as f64 + micros(2 * a.processes.len() as u64),
        "server CPU exceeds assigned capacity"
    );
    let per = |n: f64| (correct != 0).then(|| n / correct as f64);
    Ok(json!({
        "clock_ticks_per_second":a.hz, "threads":threads, "assigned_cpus":cpus,
        "user_us":user_us, "sys_us":sys_us, "voluntary":voluntary, "involuntary":involuntary,
        "user_us_per_correct":per(user_us),"sys_us_per_correct":per(sys_us),
        "cpu_us_per_correct":per(user_us+sys_us),
        "voluntary_per_correct":per(voluntary as f64),"involuntary_per_correct":per(involuntary as f64),
        "switches_per_correct":per(switches as f64),
        "cpu_fraction":(user_us+sys_us)/1e6/seconds/cpus as f64
    }))
}

pub(super) fn report(pair: &Pair, r: &Value, correct: u64) -> Result<Option<Value>> {
    let Some(spec) = &pair.target.measurement else {
        for stage in ["target", "begin", "end"] {
            ensure!(
                r[stage]["sample"].is_null(),
                "unexpected server process evidence"
            );
        }
        return Ok(None);
    };
    let start = at_start(spec, r)?;
    let end = sample(spec, &r["end"], false)?;
    ensure!(
        r["end"]["metrics"]["clock_ticks_per_second"] == end.hz,
        "inconsistent target clock tick frequency"
    );
    let mut cost = delta(&start, &end, correct, num(&r["end"]["metrics"]["seconds"])?)?;
    cost["version"] = json!(spec.version);
    cost["revision"] = json!(spec.revision);
    cost["executables"] = json!(
        spec.processes
            .iter()
            .map(|p| p.sha256.as_str())
            .collect::<Vec<_>>()
    );
    Ok(Some(cost))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::{Identity, Process, Task};

    fn fixture(n: u32, scale: u64) -> Sample {
        let tasks = (1..=n)
            .map(|tid| Task {
                tid,
                start_ticks: u64::from(tid),
                cpus: if tid % 2 == 0 { "0-2,6" } else { "2-4,7" }.into(),
                voluntary: u64::from(tid) * scale,
                involuntary: scale,
            })
            .collect();
        Sample {
            version: 1,
            hz: 100,
            processes: vec![Process {
                identity: Identity {
                    pid: 1,
                    start_ticks: 1,
                    device: 1,
                    inode: 1,
                    sha256: "a".repeat(64),
                },
                user_ticks: scale * 20,
                system_ticks: scale * 10,
                sockets: (1..=u64::from(n)).collect(),
                tasks,
            }],
        }
    }

    #[test]
    fn process_cost_model_and_visit_bound() -> Result<()> {
        for n in [512, 1024, 2048] {
            let (a, b) = (fixture(n, 1), fixture(n, 2));
            VISITS.with(|v| v.set((0, 0)));
            let report = delta(&a, &b, n.into(), 1.)?;
            let (sockets, tasks) = VISITS.with(|v| v.get());
            eprintln!("size={n} socket visits={sockets} thread comparisons={tasks}");
            assert_eq!((sockets, tasks), (2 * n as usize, n as usize));
            // Independent oracle enumerates the CPU set and sums 1..n in closed form.
            assert_eq!(report["assigned_cpus"], [0, 1, 2, 3, 4, 6, 7].len());
            assert_eq!(report["voluntary"], n * (n + 1) / 2);
            assert_eq!(report["switches_per_correct"], (n as f64 + 3.) / 2.);
            assert_eq!(report["cpu_us_per_correct"], 300000. / n as f64);
            assert!(delta(&a, &b, 0, 1.)?["cpu_us_per_correct"].is_null());
        }
        Ok(())
    }
}

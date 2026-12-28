//! Read-only replay of guest checkpoints and redacted evidence of fleet teardown.
use crate::{
    check, diagnose,
    fleet::{ROLES, TYPE},
    plan::{NS, Plan},
    state::{deadline, digest, jobs, list, load, num, placement, sha, text, uint},
    trace, workers,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::Path,
};

const BASELINE_MBPS: f64 = 6250.;
const ALLOWANCES: [&str; 5] = [
    "bw_in_allowance_exceeded",
    "bw_out_allowance_exceeded",
    "pps_allowance_exceeded",
    "conntrack_allowance_exceeded",
    "linklocal_allowance_exceeded",
];

fn object(value: &Value) -> Result<&Map<String, Value>> {
    value.as_object().context("expected object")
}

pub fn identities(who: &Value, hosts: &Value, build: &Value) -> Result<()> {
    ensure!(object(hosts)?.len() == ROLES.len(), "unexpected host set");
    placement(hosts)?;
    ensure!(
        text(&who["driver"]["boot"])? != text(&who["server"]["boot"])?,
        "shared boot ID"
    );
    let mut addresses = HashSet::new();
    let cpus = json!((0..16).collect::<Vec<_>>());
    for role in ROLES {
        let att = &who[role];
        let host = &hosts[role];
        let addrs = object(&att["addrs"])?;
        ensure!(
            att["instance"] == host["id"] && addrs.contains_key(text(&host["ip"])?),
            "identity mismatch"
        );
        ensure!(
            addrs.keys().all(|ip| addresses.insert(ip)),
            "shared private address"
        );
        ensure!(
            att["cpu"] == cpus && att["server_hash"] == text(&build["server_hash"])?,
            "CPU mask or executable"
        );
    }
    ensure!(
        who["driver"]["driver_hash"] == text(&build["driver_hash"])?,
        "driver changed"
    );
    Ok(())
}

// Validate the whole witness even if an earlier counter already increased.
fn exceeded(counters: &Value) -> Result<bool> {
    let counters = object(counters)?;
    ensure!(
        ALLOWANCES.iter().all(|&key| counters.contains_key(key)),
        "missing allowance counter"
    );
    let mut any = false;
    for v in counters.values() {
        any |= uint(v)? > 0;
    }
    Ok(any)
}

fn reconcile(guest: &Value) -> Result<()> {
    let warm = object(&guest["ena_warm"])?;
    let measured = object(&guest["ena_measured"])?;
    let total = object(&guest["ena"])?;
    ensure!(
        warm.keys().eq(total.keys()) && measured.keys().eq(total.keys()),
        "inconsistent allowance keys"
    );
    for (k, value) in total {
        ensure!(
            uint(&warm[k])?.checked_add(uint(&measured[k])?) == Some(uint(value)?),
            "inconsistent allowance counters"
        );
    }
    Ok(())
}

pub fn link_budget(plan: &[Value], proof: &Value) -> Result<f64> {
    let mut maximum = 0_f64;
    let mut echo = false;
    for job in plan {
        let p = &job["profile"];
        let rate = uint(&p["rate"])? as f64;
        let routes = list(&p["routes"])?;
        echo |= routes.first().context("missing route")?["path"] == "/echo";
        for r in routes {
            let bytes = r["request"]
                .as_str()
                .context("missing request")?
                .len()
                .max(r["response"].as_str().context("missing response")?.len());
            maximum = maximum.max((bytes + 512) as f64 * rate * 8. / 1e6);
        }
    }
    ensure!(
        !plan.is_empty() && maximum * 2. < BASELINE_MBPS,
        "invalid demand or insufficient NIC reserve"
    );
    // Capacity runs have no scheduled rate. Their measured margin is reported later.
    let floor = if echo { maximum * 2. } else { 0. };
    for observer in ROLES {
        ensure!(
            !exceeded(&proof[observer]["ena"])?,
            "exceeded allowance counter"
        );
        for sender in ROLES {
            let samples = list(&proof[observer]["mbps"][sender])?;
            ensure!(samples.len() == 3, "missing bandwidth samples");
            for sample in samples {
                let v = num(sample)?;
                ensure!(floor < v && v < 1e6, "insufficient measured headroom");
            }
        }
    }
    Ok(maximum)
}

pub(crate) fn masks(layout: &Value, actual: &Value) -> Result<()> {
    let price = uint(&layout["price_workers"])?;
    ensure!(
        layout["generator_cpus"] == 8 && matches!(price, 4 | 8),
        "invalid CPU assignment"
    );
    let expected = json!({
        "server":{"http":(0..16).collect::<Vec<_>>()},
        "driver":{"driver":(0..8).collect::<Vec<_>>(), "http":(16-price..16).collect::<Vec<_>>()},
    });
    ensure!(actual == &expected, "worker affinity mismatch");
    Ok(())
}

fn sum(mut values: impl Iterator<Item = u64>) -> Result<u64> {
    values
        .try_fold(0u64, u64::checked_add)
        .context("count overflow")
}

fn counts(values: &Value, n: u64) -> Result<Vec<u64>> {
    let a = list(values)?;
    ensure!(a.len() as u64 == n, "wrong count vector length");
    a.iter().map(uint).collect()
}

/// A live trial must always stop on an allowance increase.
pub fn trial(job: &Value, row: &Value) -> Result<()> {
    ensure!(!audit_trial(job, row)?, "ENA allowance exceeded");
    Ok(())
}

// Only a valid trial can return true. A malformed witness cannot justify a stop.
fn audit_trial(job: &Value, row: &Value) -> Result<bool> {
    ensure!(
        row["id"] == text(&job["id"])? && row["digest"] == digest(job),
        "unplanned trial"
    );
    if let Some(layout) = job.get("layout") {
        masks(layout, &row["masks"])?;
    }
    let p = &job["profile"];
    let lanes = uint(&p["lanes"])?;
    let seconds = uint(&p["seconds"])?;
    let route = &p["routes"][0];
    let path = text(&route["path"])?;
    let echo = path == "/echo";
    let report = &row["report"];
    let total = &report["total"];
    let correct = uint(&total["correct"])?;
    let within = uint(&total["in_window"])?;
    let offered = uint(&total["offered"])?;
    ensure!(
        total["errors"] == 0 && correct > 0,
        "protocol fault or no validated replies"
    );
    ensure!(
        total["sent"] == correct
            && total["admitted"] == correct
            && within.checked_add(uint(&total["drained"])?) == Some(correct),
        "reply count"
    );
    ensure!(
        correct.checked_add(uint(&total["dropped"])?) == Some(offered),
        "arrival accounting"
    );
    let bytes = route["response"]
        .as_str()
        .context("missing response")?
        .len() as u64;
    ensure!(
        bytes.checked_mul(correct) == Some(uint(&total["validated_bytes"])?),
        "response bytes"
    );
    if p["mode"] != "capacity" {
        ensure!(
            uint(&p["rate"])?.checked_mul(seconds) == Some(offered),
            "scheduled count"
        );
    }
    ensure!(
        sum(counts(&total["per_second"], seconds)?.into_iter())? == within,
        "window"
    );
    let routes = object(&report["routes"])?;
    ensure!(
        routes.len() == 1 && routes.get(path) == Some(total),
        "route mix"
    );

    let warm = counts(&row["warm"]["warm_calls"], lanes)?;
    let measured = counts(&report["lane_calls"], lanes)?;
    ensure!(!warm.contains(&0), "missing warmup");
    ensure!(
        !measured.contains(&0) && sum(measured.iter().copied())? == correct,
        "missing lane"
    );
    let calls = warm
        .into_iter()
        .zip(measured)
        .map(|(a, b)| a.checked_add(b).context("lane overflow"))
        .collect::<Result<Vec<_>>>()?;
    let mut over = false;
    for role in ROLES {
        let expected: &[u64] = if role == "driver" && echo {
            &[]
        } else {
            &calls
        };
        let network = json!({
            "calls":sum(expected.iter().copied())?, "connections":expected.len(),
            "min_calls":expected.iter().min().copied().unwrap_or(0),
            "max_calls":expected.iter().max().copied().unwrap_or(0),
            "at_most_one_call":0
        });
        ensure!(
            row[role]["counts"] == network,
            "{role} connections or counts differ"
        );
        if !expected.is_empty() {
            let cost = &row[role]["cost"];
            ensure!(
                num(&cost["user_us"])? + num(&cost["sys_us"])? > 0.,
                "empty CPU window"
            );
        }
        let guest = &row[role]["guest"];
        if job["require_nic_phases"] == true
            || guest.get("ena_warm").is_some()
            || guest.get("ena_measured").is_some()
        {
            reconcile(guest)?;
        }
        if echo {
            ensure!(
                num(&guest["tx_mbps"])?.max(num(&guest["rx_mbps"])?) < BASELINE_MBPS / 2.,
                "insufficient link reserve"
            );
            over |= exceeded(&guest["ena"])?;
        }
        ensure!(
            num(&guest["seconds"])? >= seconds as f64,
            "short measurement"
        );
    }
    let elapsed = uint(&row["driver_cost"]["elapsed_ns"])?;
    ensure!(
        elapsed >= seconds.checked_mul(NS).context("duration overflow")?,
        "short load"
    );
    ensure!(
        (1..=elapsed).contains(&uint(&total["last_ns"])?),
        "last completion outside driver interval"
    );
    let ports = counts(&row["warm"]["ports"], lanes)?;
    ensure!(
        row["peers_ok"] == true && ports.iter().collect::<HashSet<_>>().len() == ports.len(),
        "socket identity"
    );
    Ok(over)
}

fn checkpoint(row: &Value) -> Result<(f64, f64)> {
    let begin = num(&row["begin"])?;
    let end = num(&row["end"])?;
    let saved = num(&row["checkpoint"])?;
    let offhost = row.get("offhost").map(num).transpose()?.unwrap_or(saved);
    ensure!(
        begin < end && end <= offhost && offhost <= saved,
        "invalid checkpoint interval"
    );
    Ok((begin, saved))
}

fn replay(folder: &Path, job: &Value, row: &Value) -> Result<Value> {
    let profile = load(folder.join("profile.json"))?;
    ensure!(profile == job["profile"], "profile mismatch");
    let plan: Plan = serde_json::from_value(profile)?;
    ensure!(
        check(&plan)?["sha256"] == row["warm"]["plan_hash"],
        "warmup mismatch"
    );
    let path = folder.join("events.gz");
    ensure!(path.metadata()?.len() == uint(&row["bytes"])?, "bad length");
    ensure!(row["sha256"] == sha(&path)?, "bad digest");
    let events = trace::read(&path, &plan)?;
    ensure!(
        trace::summarize(&plan, &events)? == row["report"],
        "replay mismatch"
    );
    Ok(diagnose::tails(&plan, &events)?)
}

fn prefix_len(folder: &Path, plan: &[Value]) -> Result<usize> {
    let mut dirs = HashSet::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            dirs.insert(path);
        }
    }
    let n = dirs.len();
    ensure!(n > 0 && n <= plan.len(), "incomplete stop");
    for job in &plan[..n] {
        ensure!(
            dirs.contains(&folder.join(text(&job["id"])?)),
            "non-contiguous checkpoint set"
        );
    }
    Ok(n)
}

// Construct exclusions from replayed inputs only. ID, SHA, scheduled and correct
// counts were verified by replay and audit_trial, including both guests' counters.
fn excluded(row: &Value, over: bool, last: bool) -> Result<Value> {
    ensure!(over == last, "wrong stop boundary");
    let mut ena = json!({});
    for role in ROLES {
        let counters = &row[role]["guest"]["ena"];
        ensure!(
            object(counters)?.len() == ALLOWANCES.len(),
            "unexpected allowance counter"
        );
        ena[role] = counters.clone();
    }
    let total = &row["report"]["total"];
    Ok(
        json!({"id":row["id"], "trace_sha256":row["sha256"], "offered":total["offered"],
        "correct":total["correct"], "ena":ena}),
    )
}

/// Audit all raw traces in plan order. Never publish excluded samples as trials.
pub fn panel(root: &Path, name: &str, slot: Option<&str>, allow_stop: bool) -> Result<Value> {
    let plan = jobs(name)?;
    let folder = root.join(name);
    let recorded = load(folder.join("plan.json"))?;
    ensure!(list(&recorded)? == plan, "panel changed");
    if crate::catalog()[name].probe {
        link_budget(&plan, &load(folder.join("bandwidth.json"))?)?;
    }
    let complete = folder.join("complete.json");
    let stopped = !complete.try_exists()?;
    let n = if stopped {
        ensure!(
            allow_stop && matches!(name, "transfer" | "transfer8"),
            "missing trials or unsupported stop"
        );
        prefix_len(&folder, &plan)?
    } else {
        ensure!(
            load(complete)? == json!({"digest":digest(&recorded),"trials":plan.len()}),
            "invalid completion record"
        );
        plan.len()
    };

    let data = load(root.join("fleet.json"))?;
    let grant = load(root.join("grant.json"))?;
    let limit = deadline(&data, &grant, slot)?.min(
        data.get("closed")
            .map(num)
            .transpose()?
            .unwrap_or(f64::INFINITY),
    );
    identities(
        &load(folder.join("hosts.json"))?,
        &data["hosts"],
        &load(root.join("build.json"))?,
    )?;
    let mut previous = num(&data["started"])?;
    let mut seen = HashSet::new();
    let mut trials = Vec::new();
    let mut samples = Vec::new();
    for (i, job) in plan[..n].iter().enumerate() {
        let id = text(&job["id"])?;
        ensure!(
            seen.insert(id)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "trial id"
        );
        let path = folder.join(id);
        let row = load(path.join("result.json"))?;
        let (begin, saved) = checkpoint(&row)?;
        ensure!(
            previous <= begin && saved <= limit,
            "overlapping or out-of-grant trials"
        );
        previous = saved;
        let tail = replay(&path, job, &row).with_context(|| format!("replay {name}/{id}"))?;
        let over = audit_trial(job, &row).with_context(|| format!("audit {name}/{id}"))?;
        if stopped {
            samples.push(excluded(&row, over, i + 1 == n)?);
        } else {
            ensure!(!over, "ENA allowance exceeded");
            trials.push(json!({"job":job, "row":row, "tail":tail}));
        }
    }
    let stop = if stopped {
        json!({"reason":"ENA allowance exceeded","planned":plan.len(),"excluded":samples})
    } else {
        Value::Null
    };
    Ok(json!({"trials":trials, "stop":stop}))
}

// Check every checkpoint store, including transport and failed attempts outside
// the reported panels. Transfer receipts may live in the panel or a trial folder.
fn storage(folder: &Path, mut used: bool) -> Result<()> {
    let log = folder.join("transfers.json");
    if log.is_file() {
        for entry in list(&load(log)?)? {
            used |= text(&entry["mode"])? == "s3";
        }
    }
    let mut receipts = Vec::new();
    let mut dirs = vec![folder.to_owned()];
    for item in fs::read_dir(folder)? {
        let path = item?.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    for dir in dirs {
        for item in fs::read_dir(dir)? {
            let entry = item?;
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(".transfer.json")
            {
                receipts.push(entry.path());
            }
        }
    }
    let path = folder.join("storage.json");
    if !used && receipts.is_empty() && !path.try_exists()? {
        return Ok(());
    }
    let record = load(path).context("missing checkpoint store closure")?;
    ensure!(record["closed"] == true, "open checkpoint store");
    if used || !receipts.is_empty() {
        let bucket = text(&record["bucket"]).context("missing checkpoint bucket")?;
        for receipt in receipts {
            ensure!(
                load(receipt)?["bucket"] == bucket,
                "checkpoint bucket mismatch"
            );
        }
    }
    Ok(())
}

fn intervals(
    root: &Path,
    panels: &[String],
    data: &Value,
    grant: &Value,
    slot: Option<&str>,
) -> Result<()> {
    let mut windows = Vec::new();
    for item in fs::read_dir(root)? {
        let folder = item?.path();
        if !folder.is_dir() {
            continue;
        }
        let name = folder
            .file_name()
            .context("missing folder name")?
            .to_string_lossy();
        if name.starts_with("elastic-") && folder.join("plan.json").is_file() {
            windows.push(workers::interval(&folder, data, grant, slot)?);
        }
        let mut used = false;
        if panels.iter().any(|p| p == &name) {
            for trial in fs::read_dir(&folder)? {
                let path = trial?.path().join("result.json");
                if path.is_file() {
                    let row = load(path)?;
                    used |= row.get("offhost").is_some();
                    windows.push(checkpoint(&row)?);
                }
            }
        }
        storage(&folder, used)?;
    }
    let mut previous = num(&data["started"])?;
    let limit = num(&data["closed"])?.min(deadline(data, grant, slot)?);
    windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (begin, saved) in windows {
        ensure!(
            previous <= begin && begin < saved && saved <= limit,
            "overlapping or out-of-grant trials across panels"
        );
        previous = saved;
    }
    Ok(())
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn valid_region(region: &str) -> bool {
    let Some((prefix, number)) = region.rsplit_once('-') else {
        return false;
    };
    digits(number)
        && prefix.as_bytes().get(2) == Some(&b'-')
        && prefix
            .split('-')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase()))
}

fn valid_kernel(kernel: &str) -> bool {
    kernel
        .strip_suffix("-aws")
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(version, build)| {
            !version.is_empty()
                && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && digits(build)
        })
}

fn frozen_inputs(root: &Path, build: &Value) -> Result<Value> {
    let frozen = load(root.join("frozen.json"))?;
    let mut inputs = json!({});
    for name in ["bundle.tar.gz", "adapter.patch", "sources.json"] {
        ensure!(
            frozen[name] == sha(root.join(name))?,
            "frozen artifact changed"
        );
        inputs[name] = frozen[name].clone();
    }
    ensure!(object(build)?.len() == 2, "unexpected build record");
    for (name, key) in [
        ("driver-linux", "driver_hash"),
        ("unslow-http", "server_hash"),
    ] {
        ensure!(
            frozen[name] == sha(root.join(name))? && build[key] == frozen[name],
            "binary digest mismatch"
        );
    }
    Ok(inputs)
}

fn rounded(value: f64) -> Result<f64> {
    Ok(format!("{value:.3}").parse()?)
}

fn preflight(folder: &Path, plan: &[Value]) -> Result<Value> {
    let proof = load(folder.join("bandwidth.json"))?;
    let demand = link_budget(plan, &proof)?;
    let mut samples = json!({});
    for observer in ROLES {
        for sender in ROLES {
            let values = list(&proof[observer]["mbps"][sender])?
                .iter()
                .map(|v| rounded(num(v)?))
                .collect::<Result<Vec<_>>>()?;
            samples[observer][sender] = json!(values);
        }
    }
    let controller = load(folder.join("controller.json"))?;
    let hash = text(&controller["sha256"])?;
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "helper digest"
    );
    Ok(
        json!({"planned_mbps_each_direction":demand, "mbps_by_observer_then_sender":samples,
        "ena_clear":true, "controller_sha256":hash}),
    )
}

/// Validate all panels (including stops) and return only aggregate facts.
/// Reservation and boot identities stay in the caller's in-memory deduplication set.
pub fn closeout(
    root: &Path,
    number: usize,
    panels: &[String],
    slot: Option<&str>,
    seen: &mut HashSet<String>,
) -> Result<Value> {
    ensure!(!panels.is_empty(), "missing pair");
    let data = load(root.join("fleet.json"))?;
    let grant = load(root.join("grant.json"))?;
    let hosts = &data["hosts"];
    let build = load(root.join("build.json"))?;
    let region = text(&data["region"])?;
    let started = num(&data["started"])?;
    let closed = num(&data["closed"])?;
    ensure!(
        data["clean"] == true
            && valid_region(region)
            && data["type"] == TYPE
            && started < closed
            && closed <= deadline(&data, &grant, slot)?,
        "no verified cleanup within allocation"
    );
    for role in ROLES {
        ensure!(
            (hosts[role]["terminated"] == true
                || hosts[role]["terminated"].as_f64().is_some_and(|t| t > 0.))
                && hosts[role]["disk_deleted"] == true,
            "live resources"
        );
    }
    let reservation = format!(
        "reservation:{}",
        json!([grant["resourceId"], grant["allocationId"]])
    );
    ensure!(
        !seen.contains(&reservation),
        "same reservation across guest pairs"
    );
    intervals(root, panels, &data, &grant, slot)?;
    let zone = text(&hosts["server"]["az"])?;
    ensure!(
        zone.strip_prefix(region)
            .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_lowercase())
            && hosts["driver"]["az"] == zone,
        "unexpected zone"
    );
    let inputs = frozen_inputs(root, &build)?;
    let catalog = crate::catalog();
    let mut boots = BTreeMap::new();
    let mut kernels = BTreeSet::new();
    let mut hashes = json!({});
    let mut preflights = json!({});
    for name in panels {
        let plan = jobs(name)?;
        let folder = root.join(name);
        let who = load(folder.join("hosts.json"))?;
        identities(&who, hosts, &build)?;
        for role in ROLES {
            let boot = text(&who[role]["boot"])?;
            ensure!(
                boots.entry(role).or_insert_with(|| boot.to_owned()) == boot,
                "guest rebooted during study"
            );
            let kernel = text(&who[role]["kernel"])?;
            ensure!(valid_kernel(kernel), "unexpected lab kernel");
            kernels.insert(kernel.to_owned());
        }
        hashes[name] = json!(catalog[name].sha256);
        if catalog[name].probe {
            preflights[name] = preflight(&folder, &plan)?;
        }
    }
    ensure!(
        boots.values().all(|b| !seen.contains(b)),
        "same boot identity across guests"
    );
    seen.insert(reservation);
    seen.extend(boots.into_values());
    Ok(json!({
        "pair":number, "type":TYPE, "same_zone":true, "kernels":kernels,
        "guest_units":2, "distinct_stable_boot_ids":true,"same_subnet":true,
        "network_and_storage_closed":true, "fleet_elapsed_s":rounded(closed-started)?,
        "inputs":inputs, "binaries":build, "panel_sha256":hashes, "preflights":preflights
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        state::save,
        trace::{Event, Status},
    };

    fn pair(root: &Path) -> Result<Value> {
        let mut frozen = json!({});
        for artifact in [
            "bundle.tar.gz",
            "adapter.patch",
            "sources.json",
            "driver-linux",
            "unslow-http",
        ] {
            let p = root.join(artifact);
            fs::write(&p, artifact)?;
            frozen[artifact] = json!(sha(p)?);
        }
        save(root.join("frozen.json"), &frozen)?;
        let build =
            json!({"driver_hash":frozen["driver-linux"], "server_hash":frozen["unslow-http"]});
        save(root.join("build.json"), &build)?;
        let mut hosts = json!({});
        let mut who = json!({});
        for (role, ip) in ROLES.into_iter().zip(["10.0.0.1", "10.0.0.2"]) {
            hosts[role] = json!({"id":role, "ip":ip, "token":role, "volume":role, "base":"image",
                "az":"us-west-1a","vpc":"private","subnet":"shared","terminated":90.5,"disk_deleted":true});
            who[role] = json!({"instance":role, "boot":format!("boot-{role}"), "kernel":"6.1-1-aws",
                "cpu":(0..16).collect::<Vec<_>>(), "addrs":{(ip):"eth0"},
                "driver_hash":build["driver_hash"],"server_hash":build["server_hash"]});
        }
        // Legacy journals have no slot_pool. Its trusted value comes from the client.
        save(
            root.join("fleet.json"),
            &json!({"hosts":hosts, "region":"us-west-1", "type":TYPE, "clean":true,
            "started":1, "closed":95, "allocation":"synthetic"}),
        )?;
        save(
            root.join("grant.json"),
            &json!({"allocationId":"synthetic","resourceId":"pool",
            "units":2,"outcome":"granted","expiresAt":100000}),
        )?;
        Ok(who)
    }

    fn clean_ena() -> Value {
        let mut ena = json!({});
        for key in ALLOWANCES {
            ena[key] = json!(0);
        }
        ena
    }

    #[test]
    fn guest_identity_and_assignment_are_bound_to_the_pair() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let who = pair(root)?;
        let fleet = load(root.join("fleet.json"))?;
        let build = load(root.join("build.json"))?;
        identities(&who, &fleet["hosts"], &build)?;
        for key in [
            "boot",
            "instance",
            "server_hash",
            "driver_hash",
            "cpu",
            "addrs",
        ] {
            let mut bad = who.clone();
            bad["driver"][key] = Value::Null;
            assert!(identities(&bad, &fleet["hosts"], &build).is_err(), "{key}");
        }
        let mut shared = who.clone();
        shared["driver"]["addrs"]["10.0.0.2"] = json!("eth1");
        assert!(identities(&shared, &fleet["hosts"], &build).is_err());
        let layout = json!({"price_workers":4, "generator_cpus":8});
        let mut actual = json!({"server":{"http":who["server"]["cpu"]},
            "driver":{"driver":[0,1,2,3,4,5,6,7],"http":[12,13,14,15]}});
        masks(&layout, &actual)?;
        actual["driver"]["http"][0] = json!(0);
        assert!(masks(&layout, &actual).is_err());
        Ok(())
    }

    fn bandwidth() -> Value {
        let proof = json!({"ena":clean_ena(), "mbps":{"driver":[2000,2100,2200],"server":[2100,2200,2300]}});
        json!({"driver":proof, "server":proof})
    }

    fn write_trial(folder: &Path, job: &Value, begin: u64) -> Result<Value> {
        let path = folder.join(text(&job["id"])?);
        fs::create_dir(&path)?;
        save(path.join("profile.json"), &job["profile"])?;
        let plan: Plan = serde_json::from_value(job["profile"].clone())?;
        let mut events = vec![vec![]; plan.lanes];
        for i in 0..plan.rate * plan.seconds {
            let due = plan.due(i);
            events[i as usize % plan.lanes].push(Event {
                due,
                release: due,
                send: due,
                end: due + 1000,
                status: Status::Correct,
            });
        }
        let trace = path.join("events.gz");
        trace::write(&trace, &plan, &events)?;
        let mut row = json!({"id":job["id"],"digest":digest(job),"begin":begin,"end":begin+10,"checkpoint":begin+11,
            "bytes":trace.metadata()?.len(),"sha256":sha(trace)?,"report":trace::summarize(&plan,&events)?,
            "warm":{"warm_calls":vec![1;plan.lanes],"ports":(1..=plan.lanes).collect::<Vec<_>>(),"plan_hash":check(&plan)?["sha256"]},
            "driver_cost":{"elapsed_ns":plan.duration()},"peers_ok":true});
        for role in ROLES {
            let mut calls: Vec<usize> = events.iter().map(|lane| lane.len() + 1).collect();
            if role == "driver" && plan.routes[0].path == "/echo" {
                calls.clear();
            }
            row[role] = json!({"guest":{"seconds":plan.seconds,"ena":clean_ena(),"ena_measured":clean_ena(),
                "ena_warm":clean_ena(),"tx_mbps":50,"rx_mbps":50},
                "cost":{"user_us":10,"sys_us":1},"counts":{"calls":calls.iter().sum::<usize>(),
                "connections":calls.len(),"min_calls":calls.iter().min().unwrap_or(&0),
                "max_calls":calls.iter().max().unwrap_or(&0),"at_most_one_call":0}});
        }
        save(path.join("result.json"), &row)?;
        Ok(row)
    }

    #[test]
    fn replay_requires_raw_and_live_witnesses() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let who = pair(root)?;
        let folder = root.join("smoke");
        fs::create_dir(&folder)?;
        save(folder.join("hosts.json"), &who)?;
        let plan = jobs("smoke")?;
        save(folder.join("plan.json"), &json!(plan))?;
        save(
            folder.join("complete.json"),
            &json!({"digest":digest(&json!(plan)), "trials":plan.len()}),
        )?;
        for (i, job) in plan.iter().enumerate() {
            let row = write_trial(&folder, job, 2 + 12 * i as u64)?;
            trial(job, &row)?;
            for (key, value) in [
                ("/warm/ports/0", json!(2)),
                ("/server/counts/calls", json!(0)),
                ("/driver/guest/seconds", json!(0)),
                ("/driver_cost/elapsed_ns", json!(1)),
                ("/report/total/validated_bytes", json!(0)),
                ("/warm/warm_calls/0", json!(0)),
                ("/peers_ok", json!(false)),
                ("/digest", json!("changed")),
            ] {
                let mut bad = row.clone();
                *bad.pointer_mut(key).unwrap() = value;
                assert!(trial(job, &bad).is_err(), "{key}");
            }
        }
        let read = || panel(root, "smoke", Some("pool"), false);
        let got = read()?;
        assert_eq!(list(&got["trials"])?.len(), plan.len());
        assert!(got["stop"].is_null() && got["trials"][0]["tail"].is_object());
        assert!(!folder.join("audit.json").exists());
        let dir = folder.join(text(&plan[0]["id"])?);
        let result = dir.join("result.json");
        let row = load(&result)?;
        let mut bad = row.clone();
        bad["report"]["total"]["goodput"] = json!(0);
        save(&result, &bad)?;
        assert!(read().is_err());
        save(&result, &row)?;
        fs::write(dir.join("events.gz"), b"corrupt")?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn stop_requires_first_increase_on_last_checkpoint() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let who = pair(root)?;
        let folder = root.join("transfer8");
        fs::create_dir(&folder)?;
        save(folder.join("hosts.json"), &who)?;
        let plan = jobs("transfer8")?;
        save(folder.join("plan.json"), &json!(plan))?;
        let mut proof = bandwidth();
        assert_eq!(link_budget(&plan, &proof)?, 792.576);
        save(folder.join("bandwidth.json"), &proof)?;
        proof["driver"]["mbps"]["server"][1] = json!(1500);
        assert!(link_budget(&plan, &proof).is_err());
        let read = || panel(root, "transfer8", Some("pool"), true);
        let job = &plan[0];
        let mut row = write_trial(&folder, job, 2)?;
        let file = folder.join(text(&job["id"])?).join("result.json");
        assert!(read().is_err());
        row["driver"]["guest"]["ena"][ALLOWANCES[0]] = json!(1);
        assert!(audit_trial(job, &row).is_err());
        row["driver"]["guest"]["ena_measured"][ALLOWANCES[0]] = json!(1);
        assert!(trial(job, &row).is_err());
        save(&file, &row)?;
        assert!(panel(root, "transfer8", Some("pool"), false).is_err());
        let got = read()?;
        assert_eq!(got["trials"], json!([]));
        assert_eq!(got["stop"]["excluded"][0]["trace_sha256"], row["sha256"]);
        let mut bad = row.clone();
        bad["server"]["guest"]["ena"] = json!({});
        assert!(audit_trial(job, &bad).is_err());
        let gap = folder.join(text(&plan[2]["id"])?);
        fs::create_dir(&gap)?;
        assert!(prefix_len(&folder, &plan).is_err());
        fs::remove_dir(gap)?;
        write_trial(&folder, &plan[1], 15)?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn closeout_validates_legacy_slot_storage_and_all_windows_before_redaction() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut who = pair(root)?;
        let panels = ["smoke".to_owned(), "busy".to_owned()];
        for p in &panels {
            fs::create_dir_all(root.join(p).join("trial"))?;
            save(root.join(p).join("hosts.json"), &who)?;
        }
        let first = root.join("smoke/trial/result.json");
        let second = root.join("busy/trial/result.json");
        save(
            &first,
            &json!({"begin":2,"end":4,"checkpoint":6,"offhost":5}),
        )?;
        save(&second, &json!({"begin":5,"end":8,"checkpoint":9}))?;
        let mut seen = HashSet::new();
        let verify = |seen: &mut HashSet<String>, slot| closeout(root, 1, &panels, slot, seen);
        let pool = Some("pool");
        assert!(verify(&mut seen, pool).is_err());
        save(
            root.join("smoke/storage.json"),
            &json!({"closed":true,"bucket":"checkpoint"}),
        )?;
        assert!(verify(&mut seen, pool).is_err());
        save(&second, &json!({"begin":6,"end":8,"checkpoint":9}))?;
        let receipt = root.join("smoke/trial/payload.transfer.json");
        save(&receipt, &json!({"bucket":"another"}))?;
        assert!(verify(&mut seen, pool).is_err());
        save(&receipt, &json!({"bucket":"checkpoint"}))?;
        assert!(verify(&mut seen, None).is_err());
        assert!(verify(&mut seen, Some("wrong")).is_err());
        assert!(seen.is_empty());
        let record = verify(&mut seen, pool)?;
        for private in ["synthetic", "boot-driver", "checkpoint", "10.0.0.1"] {
            assert!(!record.to_string().contains(private));
        }
        assert!(verify(&mut seen, pool).is_err());
        seen.clear();
        who["driver"]["boot"] = json!("rebooted");
        save(root.join("busy/hosts.json"), &who)?;
        assert!(verify(&mut seen, pool).is_err());
        save(root.join("smoke/hosts.json"), &who)?;
        fs::write(root.join("driver-linux"), "changed")?;
        assert!(verify(&mut seen, pool).is_err());
        Ok(())
    }
}

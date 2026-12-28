//! A provisional report still requires nonoverlapping reservations across all
//! panels and Lambda attempts. Closed reports get this check in audit::closeout.
use crate::state::{deadline, load, num, uint};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{fs, path::Path};

pub(super) fn native(row: &Value) -> Result<(f64, f64)> {
    let begin = num(&row["begin"])?;
    let end = num(&row["end"])?;
    let checkpoint = num(&row["checkpoint"])?;
    let offhost = row
        .get("offhost")
        .map(num)
        .transpose()?
        .unwrap_or(checkpoint);
    ensure!(
        begin < end && end <= offhost && offhost <= checkpoint,
        "invalid checkpoint interval"
    );
    Ok((begin, checkpoint))
}

fn worker(folder: &Path, limit: f64) -> Result<(f64, f64)> {
    let plan = load(folder.join("plan.json"))?;
    let profile = load(folder.join("profile.json"))?;
    ensure!(
        plan["trial"]
            .as_str()
            .is_some_and(|s| Some(s) == folder.file_name().and_then(|f| f.to_str())),
        "wrong Lambda trial"
    );
    let barrier = u128::from(uint(&plan["start_ms"])?) * 1_000_000;
    let duration = u128::from(uint(&profile["seconds"])?) * 1_000_000_000;
    ensure!(duration > 0, "empty Lambda schedule");
    let mut inferred = barrier + duration;
    let complete = folder.join("complete.json").is_file();
    if complete {
        let count = uint(&plan["count"])?;
        ensure!(count > 0, "missing worker timing");
        for i in 0..count {
            let worker = load(folder.join(format!("worker{i}.json")))?;
            let elapsed = uint(&worker["driver"]["elapsed_ns"])?;
            let last = uint(&worker["report"]["total"]["last_ns"])?;
            ensure!(
                worker["driver"]["stage"] == "drained"
                    && u128::from(elapsed) >= duration
                    && (1..=elapsed).contains(&last),
                "invalid worker drain interval"
            );
            inferred = inferred
                .max(barrier + u128::from(uint(&worker["signal_lag_ns"])?) + u128::from(elapsed));
        }
    }
    let timing = folder.join("timing.json");
    let (begin, finish) = if plan.get("begin_ns").is_some() || timing.try_exists()? {
        let record = load(timing)?;
        let finish = u128::from(uint(&record["finish_ns"])?);
        ensure!(
            record["begin_ns"] == plan["begin_ns"] && (!complete || finish >= inferred),
            "invalid Lambda controller interval"
        );
        (u128::from(uint(&record["begin_ns"])?), finish)
    } else {
        let lead = plan.get("lead_ms").map(uint).transpose()?.unwrap_or(12500);
        let lead = u128::from(lead) * 1_000_000;
        ensure!(barrier >= lead, "invalid Lambda lead");
        (barrier - lead, inferred)
    };
    ensure!(
        begin <= barrier
            && (barrier as f64) < limit * 1e9
            && begin < finish
            && finish <= (limit * 1e9) as u128,
        "Lambda outside reservation"
    );
    Ok((begin as f64 / 1e9, finish as f64 / 1e9))
}

pub(super) fn check(
    root: &Path,
    fleet: &Value,
    slot: Option<&str>,
    mut windows: Vec<(f64, f64)>,
) -> Result<()> {
    let mut limit = deadline(fleet, &load(root.join("grant.json"))?, slot)?;
    if let Some(closed) = fleet.get("closed") {
        limit = limit.min(num(closed)?);
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("elastic-")
            && entry.path().join("plan.json").is_file()
        {
            windows.push(worker(&entry.path(), limit)?);
        }
    }
    windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut previous = num(&fleet["started"])?;
    for (begin, end) in windows {
        ensure!(
            previous <= begin && begin < end && end <= limit,
            "overlapping or out-of-grant trials across panels"
        );
        previous = end;
    }
    Ok(())
}

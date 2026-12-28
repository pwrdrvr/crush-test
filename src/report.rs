//! Replay independent host pairs and publish a fresh, portable report.
use crate::state::{list, load, sha, text, uint};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

mod intervals;
mod metrics;
mod render;
mod repeats;
mod tables;
#[cfg(test)]
mod tests;

type Stops = BTreeMap<usize, BTreeMap<String, Value>>;

#[derive(clap::Args)]
pub struct Report {
    /// Fresh output directory. Existing paths are never overwritten.
    out: PathBuf,
    /// One state directory per independent host pair, in pair order.
    #[arg(required = true)]
    states: Vec<PathBuf>,
    /// Replay raw trials (always enabled, retained for compatibility).
    #[arg(long)]
    audit: bool,
    /// Require teardown and export the redacted evidence record.
    #[arg(long)]
    closed: bool,
    /// Disclose verified ENA stops and exclude the entire affected transfer panel.
    #[arg(long, requires = "closed")]
    record_stops: bool,
    /// Known memory allocation for early worker traces without this field.
    #[arg(long, value_parser = legacy_memory)]
    legacy_memory: Option<u64>,
}

fn legacy_memory(s: &str) -> Result<u64, &'static str> {
    match s {
        "2048" => Ok(2048),
        "4096" => Ok(4096),
        _ => Err("expected 2048 or 4096"),
    }
}

fn check_hash(hash: &Value) -> Result<()> {
    let s = text(hash)?;
    ensure!(
        s.len() == 64
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "invalid digest"
    );
    Ok(())
}

fn studies(root: &Path) -> Result<Vec<String>> {
    let mut names = vec![];
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.path().is_dir() && entry.path().join("plan.json").try_exists()? {
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid study name"))?;
            if !name.starts_with("elastic-") {
                names.push(name);
            }
        }
    }
    ensure!(!names.is_empty(), "no native studies in state");
    names.sort();
    let estimate = root.join("estimate.json");
    let expected = estimate.try_exists()?.then(|| load(estimate)).transpose()?;
    if let Some(e) = &expected {
        ensure!(
            e["plans"]
                .as_object()
                .is_some_and(|m| m.len() == names.len()),
            "missing or extra panels"
        );
    }
    let catalog = crate::catalog();
    for name in &names {
        let panel = catalog.get(name).context("unknown study panel")?;
        if let Some(e) = &expected {
            ensure!(e["plans"][name] == panel.sha256, "unexpected study design");
        }
    }
    Ok(names)
}

impl Report {
    pub fn run(self, client: &crate::cloud::Client) -> Result<Value> {
        self.export(client.slot())
    }

    fn export(self, slot: Option<&str>) -> Result<Value> {
        ensure!(
            !self.record_stops || self.closed,
            "--record-stops requires --closed"
        );
        ensure!(!self.out.try_exists()?, "use a fresh report directory");
        let mut rows = Vec::new();
        let mut stops = Stops::new();
        let mut machines = HashSet::new();
        let mut seen = HashSet::new();
        let mut records = vec![];
        let catalog = crate::catalog();
        for (i, root) in self.states.iter().enumerate() {
            let number = i + 1;
            let fleet = load(root.join("fleet.json"))?;
            for host in fleet["hosts"]
                .as_object()
                .context("missing hosts")?
                .values()
            {
                ensure!(
                    machines.insert(text(&host["id"])?.to_owned()),
                    "duplicate machine"
                );
            }
            let panels = studies(root)?;
            let build = load(root.join("build.json"))?;
            let start = rows.len();
            let mut windows = vec![];
            for name in &panels {
                let result = crate::audit::panel(root, name, slot, self.record_stops)
                    .with_context(|| format!("pair {number} / {name}"))?;
                if !result["stop"].is_null() {
                    ensure!(self.record_stops, "incomplete panel, no comparison allowed");
                    stops
                        .entry(number)
                        .or_default()
                        .insert(name.clone(), result["stop"].clone());
                    continue;
                }
                let probe = catalog[name]
                    .probe
                    .then(|| metrics::probe(&root.join(name)))
                    .transpose()?;
                let trials = list(&result["trials"])?;
                ensure!(!trials.is_empty(), "empty panel");
                for trial in trials {
                    if !self.closed {
                        windows.push(intervals::native(&trial["row"])?);
                    }
                    rows.push(metrics::trial(number, name, &build, probe, trial)?);
                }
            }
            ensure!(rows.len() > start, "no completed trials for pair {number}");
            if self.closed {
                let mut record = crate::audit::closeout(root, number, &panels, slot, &mut seen)?;
                ensure!(record["pair"] == number, "unexpected pair in closeout");
                record["stopped_panels"] =
                    stops.get(&number).map_or_else(|| json!({}), |s| json!(s));
                records.push(record);
            } else {
                intervals::check(root, &fleet, slot, windows)?;
            }
        }
        let mut workers = if self.closed {
            crate::workers::collect(&self.states, slot, self.legacy_memory)?
        } else {
            vec![]
        };
        for worker in &workers {
            ensure!(
                (1..=records.len() as u64).contains(&uint(&worker["pair"])?),
                "unexpected worker pair"
            );
            check_hash(&worker["trace_sha256"])?;
        }
        for record in &mut records {
            let mut hashes = workers
                .iter()
                .filter(|w| w["pair"] == record["pair"])
                .map(|w| text(&w["trace_sha256"]))
                .collect::<Result<Vec<_>>>()?;
            hashes.sort_unstable();
            record["lambda_traces"] = json!(hashes);
        }

        let arrivals = rows.iter().try_fold(0u64, |sum, r| {
            sum.checked_add(uint(&r["offered"])?)
                .context("arrival count overflow")
        })?;
        let mut pairs = tables::comparisons(&rows)?;
        let mut summary = tables::summarize(&pairs);
        publish(&self.out, |stage| {
            tables::save(&stage.join("trials.csv"), tables::TRIALS, &mut rows)?;
            tables::save(&stage.join("pairs.csv"), tables::PAIRS, &mut pairs)?;
            tables::save(
                &stage.join("summary.csv"),
                &tables::summary_columns(),
                &mut summary,
            )?;
            fs::write(stage.join("explore.html"), render::viewer(&rows, &stops)?)?;
            fs::write(stage.join("capacity.md"), render::capacity(&rows)?)?;
            fs::write(
                stage.join("repeatability.md"),
                repeats::summarize(&rows, &pairs)?,
            )?;
            if self.closed {
                if !workers.is_empty() {
                    tables::save(&stage.join("lambda.csv"), tables::LAMBDA, &mut workers)?;
                }
                let mut artifacts = json!({});
                for file in fs::read_dir(stage)? {
                    let file = file?;
                    artifacts[file.file_name().to_str().context("invalid artifact")?] =
                        json!(sha(file.path())?);
                }
                crate::state::save(
                    stage.join("evidence.json"),
                    &json!({"artifacts": artifacts, "pairs": records}),
                )?;
            }
            Ok(())
        })?;
        Ok(
            json!({"trials":rows.len(), "contrasts":pairs.len(), "arrivals":arrivals, "closed":self.closed,
            "lambda":workers.len(), "stopped_panels":stops.values().map(BTreeMap::len).sum::<usize>()}),
        )
    }
}

fn publish(out: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    write(stage.path())?;
    // Claim the destination exclusively after all checks, including render and closeout.
    fs::create_dir(out).context("use a fresh report directory")?;
    #[cfg(unix)]
    fs::rename(stage.path(), out)?;
    #[cfg(not(unix))]
    {
        // Windows cannot rename over an empty directory. Publish evidence last.
        let mut files = fs::read_dir(stage.path())?.collect::<std::io::Result<Vec<_>>>()?;
        files.sort_by_key(|f| f.file_name() == "evidence.json");
        for f in files {
            fs::hard_link(f.path(), out.join(f.file_name()))?;
        }
    }
    Ok(())
}

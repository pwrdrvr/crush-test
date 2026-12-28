//! Offline consistency checks. Only a raw audit can replay the original traces.
use crate::state::{jobs, list, num, text, uint};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

mod archive;
mod auxiliary;
mod charts;
mod evidence;
mod reports;
mod statistics;
#[cfg(test)]
mod tests;
mod trial;

#[derive(clap::Args)]
pub struct Verify {
    /// Directory containing trials.csv and the generated reports.
    #[arg(default_value = "results")]
    pub folder: PathBuf,
    /// Write a new portable ZIP after verifying a closed export.
    #[arg(long)]
    pub archive: Option<PathBuf>,
}

impl Verify {
    pub fn run(self) -> Result<Value> {
        let files = Files::read(&self.folder, self.archive.is_some())?;
        let mut rows = files.rows("trials.csv")?;
        ensure!(!rows.is_empty(), "empty export");
        let proof = evidence::check(&files, &rows)?;
        let original = rows.clone();
        trial::check(&mut rows)?;
        let pairs = statistics::check(&files, &rows)?;
        reports::check(&files, &original, &pairs, &proof)?;
        auxiliary::check(&files, &rows, &pairs, &proof)?;
        let arrivals = rows.iter().try_fold(0u64, |sum, r| {
            sum.checked_add(uint(&r["offered"])?)
                .context("arrival total overflow")
        })?;
        let mut result = json!({"verified":true,"trials":rows.len(),"offered":arrivals});
        if let Some(path) = self.archive {
            result["files"] = json!(archive::package(&files, &path)?);
            result["archive"] = json!(path);
        }
        Ok(result)
    }
}

// Keep a single snapshot so that the bytes packaged are exactly the ones checked.
#[derive(Default)]
struct Files(BTreeMap<String, String>);

impl Files {
    fn read(folder: &Path, archive: bool) -> Result<Self> {
        let mut files = Self::default();
        for entry in fs::read_dir(folder).with_context(|| format!("read {}", folder.display()))? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if (!archive && name == "README.md")
                || (!archive::NAMES.contains(&name.as_str()) && !name.ends_with("-intervals.csv"))
            {
                continue;
            }
            ensure!(
                entry.file_type()?.is_file(),
                "expected regular file, no links allowed in {name}"
            );
            files.0.insert(
                name.clone(),
                fs::read_to_string(entry.path()).with_context(|| format!("read {name}"))?,
            );
        }
        Ok(files)
    }

    fn get(&self, name: &str) -> Result<&str> {
        self.0
            .get(name)
            .map(String::as_str)
            .with_context(|| format!("missing {name}"))
    }

    fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    fn rows(&self, name: &str) -> Result<Vec<Value>> {
        let mut reader = csv::Reader::from_reader(self.get(name)?.as_bytes());
        let keys = reader.headers()?.clone();
        ensure!(
            keys.iter().all(|s| !s.is_empty())
                && keys.iter().collect::<BTreeSet<_>>().len() == keys.len(),
            "invalid headers in {name}"
        );
        reader
            .records()
            .enumerate()
            .map(|(i, record)| {
                let mut row = json!({});
                for (key, raw) in keys.iter().zip(&record?) {
                    row[key] =
                        cell(key, raw).with_context(|| format!("{name} row {} {key}", i + 2))?;
                }
                Ok(row)
            })
            .collect()
    }
}

fn hash(data: &str) -> String {
    format!("{:x}", Sha256::digest(data.as_bytes()))
}

fn valid_sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn cell(key: &str, raw: &str) -> Result<Value> {
    if matches!(
        key,
        "plan_sha256" | "trace_sha256" | "driver_hash" | "server_hash" | "sha256"
    ) {
        ensure!(valid_sha(raw), "invalid digest");
        return Ok(json!(raw));
    }
    if raw.is_empty() {
        return Ok(Value::Null);
    }
    if matches!(key, "per_second" | "even" | "odd") {
        let counts: Vec<u64> = serde_json::from_str(raw)?;
        return Ok(json!(counts));
    }
    if let Ok(n) = raw.parse::<i64>() {
        return Ok(json!(n));
    }
    if let Ok(n) = raw.parse::<f64>() {
        ensure!(n.is_finite(), "non-finite number");
        if n.fract() == 0. && n.abs() <= 9_007_199_254_740_991. {
            return Ok(json!(n as i64));
        }
        return Ok(json!(n));
    }
    Ok(json!(raw))
}

fn label<'a>(r: &'a Value, k: &str) -> Result<&'a str> {
    text(&r[k]).with_context(|| format!("invalid {k}"))
}

fn count(r: &Value, k: &str) -> Result<u64> {
    // Integer counters must be exactly representable when used in ratios.
    uint(&r[k])
        .ok()
        .filter(|&n| n <= 9_007_199_254_740_991)
        .with_context(|| format!("invalid {k}"))
}

fn number(r: &Value, k: &str) -> Result<f64> {
    num(&r[k]).with_context(|| format!("invalid {k}"))
}

fn same(a: &Value, b: &Value, fields: &str) -> Result<()> {
    for k in fields.split_whitespace() {
        ensure!(a.get(k).is_some() && a[k] == b[k], "mismatched {k}");
    }
    Ok(())
}

// Report writers can round to six decimal places or retain full precision.
fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() <= 0.000000501 + 4. * f64::EPSILON * expected.abs()
}
fn derived(r: &Value, k: &str, v: f64) -> Result<()> {
    ensure!(close(number(r, k)?, v), "incorrect derived {k}");
    Ok(())
}

fn bins(r: &Value, k: &str) -> Result<Vec<u64>> {
    list(&r[k])?
        .iter()
        .map(|x| {
            uint(x)
                .ok()
                .filter(|&n| n <= 9_007_199_254_740_991)
                .context("invalid bin")
        })
        .collect()
}

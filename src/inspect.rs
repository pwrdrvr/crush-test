//! Offline inspection. Restrict the output to measurement fields.
mod deadlines;
mod lease;

pub use deadlines::Deadlines;
pub use lease::LeaseReport;

use crate::state::{list, load, num, text, uint};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

fn folders(root: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(root)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn label(folder: &Path) -> Result<&str> {
    folder
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid panel name")
}

/// Show progress and redacted measurements for one state directory.
#[derive(clap::Args)]
pub struct Inspect {
    state: PathBuf,
}

impl Inspect {
    pub fn run(self) -> Result<()> {
        self.write(io::stdout().lock())
    }

    fn write(self, mut out: impl Write) -> Result<()> {
        for folder in folders(&self.state)? {
            let path = folder.join("plan.json");
            if !path.is_file() {
                continue;
            }
            let plan = load(path)?;
            let name = label(&folder)?;
            let status = if folder.join("complete.json").try_exists()? {
                "complete"
            } else {
                "partial"
            };
            if name.starts_with("elastic-") {
                writeln!(
                    out,
                    "Lambda {status} workers {} sources {}",
                    uint(&plan["count"])?,
                    uint(&plan["sources"])?
                )?;
                continue;
            }
            writeln!(out, "{name} {status}")?;
            writeln!(
                out,
                "trial          rps   drops  web_us  pr_us  gen_us   gen%  net%    rel   disp    p50    p99   p999   saved_s"
            )?;
            for job in list(&plan)? {
                let id = text(&job["id"])?;
                ensure!(
                    Path::new(id).file_name() == Some(id.as_ref())
                        && !id.contains(char::is_control),
                    "invalid trial id"
                );
                let result = folder.join(id).join("result.json");
                if !result.is_file() {
                    continue;
                }
                let row = load(result)?;
                let t = &row["report"]["total"];
                let n = uint(&t["correct"])? as f64;
                let latency = &t["due_validated_us"];
                let generator = &row["driver_cost"];
                let assigned = job["layout"]
                    .get("generator_cpus")
                    .map(uint)
                    .transpose()?
                    .unwrap_or(12);
                let elapsed = num(&generator["elapsed_ns"])?;
                ensure!(
                    n > 0. && elapsed > 0. && assigned > 0,
                    "invalid CPU measurement"
                );
                let cpu = |cost: &Value| -> Result<f64> {
                    Ok((num(&cost["user_us"])? + num(&cost["sys_us"])?) / n)
                };
                let web = cpu(&row["server"]["cost"])?;
                let price = cpu(&row["driver"]["cost"])?;
                let load = cpu(generator)?;
                let util = load * n / elapsed * 1000. / assigned as f64 * 100.;
                let mut peak = 0_f64;
                for role in ["server", "driver"] {
                    let guest = &row[role]["guest"];
                    peak = peak
                        .max(num(&guest["tx_mbps"])?)
                        .max(num(&guest["rx_mbps"])?);
                }
                writeln!(
                    out,
                    "{id:18} {:6.0} {:5}  {web:6.2} {price:6.2} {load:6.2} {util:4.0} {:5.2} {:6.1} {:6.1} {:6.1} {:6.1} {:6.1} {:6.1}",
                    num(&t["goodput"])?,
                    uint(&t["dropped"])?,
                    peak / 6250. * 100.,
                    num(&t["due_release_us"]["p99"])?,
                    num(&t["release_send_us"]["p99"])?,
                    num(&latency["p50"])?,
                    num(&latency["p99"])?,
                    num(&latency["p999"])?,
                    num(&row["checkpoint"])? - num(&row["end"])?,
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::save;
    use serde_json::json;

    #[test]
    fn mixed_partial_plans_redact_workers_and_use_assigned_cpus() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workers = root.path().join("elastic-private");
        let panel = root.path().join("width");
        fs::create_dir(&workers)?;
        fs::create_dir_all(panel.join("trial"))?;
        save(workers.join("plan.json"), &json!({"count":4, "sources":2}))?;
        save(
            panel.join("plan.json"),
            &json!([{"id":"trial","layout":{"generator_cpus":8}},{"id":"pending"}]),
        )?;
        let cost = json!({"user_us":7200000,"sys_us":0,"elapsed_ns":1000000000});
        let host = json!({"cost":cost,"guest":{"rx_mbps":0,"tx_mbps":625},"private":"private"});
        let t = json!({"correct":1,"dropped":0,"goodput":1,"due_validated_us":{"p50":1,"p99":1,"p999":1},
                   "due_release_us":{"p99":1},"release_send_us":{"p99":1}});
        save(
            panel.join("trial/result.json"),
            &json!({"report":{"total":t},"driver_cost":cost,
            "driver":host,"server":host,"checkpoint":3,"end":2}),
        )?;
        let mut output = Vec::new();
        Inspect {
            state: root.path().to_owned(),
        }
        .write(&mut output)?;
        let output = String::from_utf8(output)?;
        assert!(output.starts_with("Lambda partial workers 4 sources 2\nwidth partial\n"));
        assert!(!output.contains("private"));
        let line: Vec<_> = output.lines().last().unwrap().split_whitespace().collect();
        assert_eq!(&line[6..8], &["90", "10.00"]);
        Ok(())
    }
}

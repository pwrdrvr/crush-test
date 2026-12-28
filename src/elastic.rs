//! Bounded Lambda trials against an owned, private guest pair.
mod access;
mod invoke;

use crate::{
    cloud::Client,
    remote::{self, Pair},
    state::{claim, load, save, text, uint, window},
};
use access::Access;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(clap::Args)]
pub struct Elastic {
    #[arg(value_enum)]
    action: Action,
    state: PathBuf,
    /// Existing elastic trial directory name for audit or recovery.
    #[arg(long, default_value = "")]
    trial: String,
    #[command(flatten)]
    workload: Workload,
}

#[derive(Clone, clap::ValueEnum)]
enum Action {
    Build,
    Run,
    Idle,
    Recover,
    Audit,
}

#[derive(clap::Args)]
struct Workload {
    #[arg(long, default_value_t = 1)]
    sources: usize,
    #[arg(long, default_value_t = 4)]
    count: usize,
    #[arg(long, default_value_t = 8)]
    burst: u64,
    #[arg(long, default_value_t = 1000)]
    rate: u64,
    #[arg(long, default_value_t = 12500)]
    lead_ms: u64,
    #[arg(long, default_value_t = 5)]
    seconds: u64,
}

fn check_trial(trial: &str) -> Result<()> {
    ensure!(
        trial.strip_prefix("elastic-").is_some_and(
            |id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        ),
        "expected --trial elastic-…"
    );
    Ok(())
}

impl Elastic {
    pub async fn run(self, client: &Client) -> Result<Value> {
        let root = &self.state;
        let trial = &self.trial;
        match self.action {
            Action::Audit => {
                check_trial(trial)?;
                let dir = root.join(trial);
                let summary = crate::workers::replay(root, trial, client.slot())?;
                ensure!(
                    load(dir.join("complete.json"))? == json!({"verified":true})
                        && load(dir.join("summary.json"))? == summary,
                    "unverified trial or summary mismatch"
                );
                Ok(summary)
            }
            Action::Idle => {
                self.workload.check_sources(client.cfg()?.count())?;
                client.status().await
            }
            Action::Recover => {
                check_trial(trial)?;
                let _lock = claim(root)?;
                access::recover(client, root, trial).await?;
                Ok(json!({"trial":trial,"idle":true}))
            }
            Action::Build => {
                self.workload.check_sources(client.cfg()?.count())?;
                let _lock = claim(root)?;
                client.verify(root, 420.).await?;
                remote::build_layer(client, root).await
            }
            Action::Run => {
                let _lock = claim(root)?;
                self.workload.execute(client, root).await
            }
        }
    }
}

// The suite already holds the controller lock for the entire study.
pub async fn compare(client: &Client, root: &Path) -> Result<()> {
    ensure!(client.cfg()?.count() == 4, "configure four sources");
    window(
        root,
        &load(root.join("fleet.json"))?,
        client.cfg()?.pool()?,
        330.,
    )?;
    let workload = Workload {
        sources: 4,
        count: 4,
        burst: 8,
        rate: 1000,
        lead_ms: 4500,
        seconds: 5,
    };
    let mut samples = Vec::new();
    for _ in 0..4 {
        let start = Instant::now();
        let summary = workload.execute(client, root).await?;
        let seconds = start.elapsed().as_secs_f64();
        let trial = text(&summary["trial"])?;
        check_trial(trial)?;
        ensure!(
            load(root.join(trial).join("complete.json"))? == json!({"verified":true})
                && summary["correct"] == 20_000
                && uint(&summary["source_ips"])? >= 4,
            "Lambda calibration failed"
        );
        samples.push(json!({"trial":trial,"mode":"cli","seconds":seconds}));
        save(root.join("fanout-timing.json"), &json!(samples))?;
    }
    Ok(())
}

fn now_ns() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .try_into()?)
}

impl Workload {
    fn check_sources(&self, configured: usize) -> Result<()> {
        ensure!(
            (1..=4).contains(&self.sources) && self.sources <= configured,
            "source count exceeds configured pool"
        );
        Ok(())
    }

    fn profile(&self) -> Result<Value> {
        ensure!(
            (self.sources..=16).contains(&self.count)
                && matches!(self.burst, 1 | 2 | 4 | 8 | 16)
                && (3000..=20_000).contains(&self.lead_ms)
                && (1..=30).contains(&self.seconds)
                && (100..=5000).contains(&self.rate)
                && self.rate * self.seconds <= 60_000,
            "worker limits"
        );
        let mut plan: crate::plan::Plan = serde_json::from_str(crate::profile("steady")?)?;
        plan.lanes = 16;
        plan.workers = 1;
        plan.warmup_ms = 500;
        plan.rate = self.rate;
        plan.seconds = self.seconds;
        plan.burst = self.burst;
        plan.validate()?;
        Ok(serde_json::to_value(plan)?)
    }

    async fn execute(&self, client: &Client, root: &Path) -> Result<Value> {
        self.check_sources(client.cfg()?.count())?;
        let profile = self.profile()?;
        let data = client.verify(root, 180.).await?;
        let hosts = &data["hosts"];
        let trial = format!("elastic-{:.12}", Uuid::new_v4().simple().to_string());
        let access = Access::prepare(client, &data, &trial, self.sources).await?;
        let pair = Pair::connect(client, hosts).await?;
        let begin_ns = now_ns()?;
        let folder = root.join(&trial);
        fs::create_dir(&folder)?;
        save(folder.join("profile.json"), &profile)?;
        save(folder.join("access.json"), &serde_json::to_value(&access)?)?;
        let witnesses = access.witnesses(client).await?;
        save(folder.join("addresses.json"), &witnesses)?;

        let result = async {
            let (mut driver, mut server) = pair.agents().await?;
            let (d, s) = tokio::join!(
                driver.ask("hello", json!({})),
                server.ask("hello", json!({}))
            );
            let who = json!({"driver":d?,"server":s?});
            crate::audit::identities(&who, hosts, &load(root.join("build.json"))?)?;
            save(folder.join("hosts.json"), &who)?;
            window(root, &data, client.cfg()?.pool()?, 180.)?;

            access
                .run(client, async {
                    for (agent, own, peer) in [
                        (&mut driver, "driver", "server"),
                        (&mut server, "server", "driver"),
                    ] {
                        agent
                            .ask(
                                "init",
                                json!({"id":trial,"own":hosts[own]["ip"],"peer":hosts[peer]["ip"]}),
                            )
                            .await?;
                    }
                    driver.ask("serve", json!({})).await?;
                    server
                        .ask(
                            "serve",
                            json!({"route":"/fork","workers":16,"engine":"unslow","elastic":true}),
                        )
                        .await?;
                    driver.ask("start", json!({})).await?;
                    server.ask("start", json!({})).await?;
                    window(root, &data, client.cfg()?.pool()?, 180.)?;
                    let start_ms = now_ns()? / 1_000_000 + self.lead_ms;
                    let plan = json!({
                        "count":self.count, "sources":self.sources, "start_ms":start_ms,
                        "begin_ns":begin_ns, "trial":trial, "lead_ms":self.lead_ms
                    });
                    save(folder.join("plan.json"), &plan)?;
                    invoke::fanout(client, &folder, &access.sources, &plan, &profile).await?;
                    server.ask("stop", json!({})).await?;
                    driver.ask("stop", json!({})).await?;
                    let web = server.ask("quit", json!({})).await?;
                    let prices = driver.ask("quit", json!({})).await?;
                    save(
                        folder.join("connections.json"),
                        &json!({"web":web,"prices":prices}),
                    )
                })
                .await
        }
        .await;
        drop(pair);
        let timing = save(
            folder.join("timing.json"),
            &json!({"begin_ns":begin_ns,"finish_ns":now_ns()?}),
        );
        result.with_context(|| format!("trial {trial}"))?;
        timing?;
        let summary = crate::workers::replay(root, &trial, client.slot())?;
        save(folder.join("summary.json"), &summary)?;
        save(folder.join("complete.json"), &json!({"verified":true}))?;
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        command: Elastic,
    }

    #[test]
    fn limits_and_profile() -> Result<()> {
        let mut options = Cli::try_parse_from(["test", "run", "state"])?
            .command
            .workload;
        let p = options.profile()?;
        assert_eq!(
            (options.count, options.sources, options.lead_ms),
            (4, 1, 12500)
        );
        assert_eq!(p["lanes"], 16);
        assert_eq!(p["workers"], 1);
        assert_eq!(p["rate"], 1000);
        assert_eq!(p["seconds"], 5);
        assert_eq!(p["warmup_ms"], 500);
        assert_eq!(p["routes"][0]["path"], "/fork");
        assert!(Cli::try_parse_from(["test", "run", "state", "--sdk"]).is_err());
        options.sources = 4;
        assert!(options.check_sources(3).is_err());
        options.count = 3;
        assert!(options.profile().is_err());
        options.count = 16;
        options.rate = 5000;
        options.seconds = 12;
        options.profile()?;
        options.seconds += 1;
        assert!(options.profile().is_err());
        options.seconds = 1;
        options.burst = 3;
        assert!(options.profile().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn mutators_respect_controller_lock() -> Result<()> {
        let client = Client::load(None, Some("example".into()))?;
        let temp = tempfile::tempdir()?;
        let dir = temp.path().to_str().unwrap();
        let _guard = claim(temp.path())?;
        for action in ["run", "recover"] {
            let cmd =
                Cli::try_parse_from(["test", action, dir, "--trial", "elastic-example"])?.command;
            assert!(
                cmd.run(&client)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("already in use")
            );
        }
        for id in [
            "elastic-",
            "elastic-../other",
            "elastic-abc/../foo",
            "other",
            "",
        ] {
            assert!(check_trial(id).is_err());
        }
        Ok(())
    }
}

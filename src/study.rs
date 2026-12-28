//! Controller for the pinned basket fixture. All measurement stays on separate guests.
use crate::{
    Study, audit, bundle,
    checkpoint::{self, Bucket},
    cloud::Client,
    fleet,
    remote::{Agent, Pair},
    state::*,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
use uuid::Uuid;
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Finish the current journaled operation before unwinding. Do not drop a
/// launch or a signed checkpoint in flight.
pub fn handle_signals() {
    tokio::spawn(async {
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install termination handler");
            tokio::select! { _=term.recv()=>{}, _=tokio::signal::ctrl_c()=>{} }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        INTERRUPTED.store(true, Ordering::SeqCst);
        eprintln!("Stopping at the next safe boundary. Keep the controller running for cleanup.");
    });
}
fn running() -> Result<()> {
    ensure!(!INTERRUPTED.load(Ordering::SeqCst), "interrupted");
    Ok(())
}

#[derive(clap::Args)]
pub struct Suite {
    state: PathBuf,
    #[arg(required = true)]
    panels: Vec<String>,
    #[arg(long)]
    plan: bool,
    #[arg(long)]
    zone: Option<String>,
    #[arg(long, default_value_t = 0.)]
    remaining: f64,
    #[arg(long)]
    s3: bool,
    #[arg(long)]
    compare_lambda: bool,
    #[command(flatten)]
    inputs: Inputs,
}
#[derive(clap::Args)]
struct Inputs {
    #[arg(long, conflicts_with = "reuse")]
    source: Option<PathBuf>,
    #[arg(long)]
    reuse: Option<PathBuf>,
}
#[derive(clap::Args)]
pub struct Experiment {
    #[arg(value_enum)]
    action: Action,
    state: PathBuf,
    #[arg(default_value = "smoke")]
    panel: String,
    #[arg(long)]
    s3: bool,
    #[command(flatten)]
    inputs: Inputs,
}
#[derive(Clone, clap::ValueEnum)]
enum Action {
    /// Write the pinned build inputs offline to a separate scratch directory.
    Stage,
    Prepare,
    Freeze,
    Plan,
    Run,
    Audit,
    Recover,
}

fn token_matches(root: &Path, owner: &str) -> bool {
    load(root.join("fleet.json")).is_ok_and(|v| v["owner"] == owner)
}
impl Inputs {
    fn stage(&self, root: &Path) -> Result<tempfile::TempDir> {
        let tmp = tempfile::tempdir_in(root)?;
        if let Some(archive) = &self.reuse {
            bundle::reuse(archive, tmp.path(), root)?;
        } else {
            bundle::stage(
                self.source.as_deref().context("pass --source or --reuse")?,
                tmp.path(),
            )?;
        }
        for path in bundle::FROZEN.into_iter().chain([
            "frozen.json",
            "guest-linux",
            "guest.json",
            "prepare.json",
        ]) {
            ensure!(!root.join(path).exists(), "use a new build directory");
        }
        Ok(tmp)
    }
    async fn prepare(&self, client: &Client, root: &Path, tmp: tempfile::TempDir) -> Result<()> {
        running()?;
        let cached = self.reuse.is_some();
        let fleet = client
            .verify(root, if cached { 580. } else { 700. })
            .await?;
        let start = Instant::now();
        publish(tmp, root)?;
        let pair = Pair::connect(client, &fleet["hosts"]).await?;
        pair.prepare(root, cached).await?;
        save(
            root.join("prepare.json"),
            &json!({"seconds":start.elapsed().as_secs_f64(),"reused":cached}),
        )
    }
}
fn publish(tmp: tempfile::TempDir, root: &Path) -> Result<()> {
    for entry in fs::read_dir(tmp.path())? {
        let entry = entry?;
        fs::hard_link(entry.path(), root.join(entry.file_name()))?;
    }
    Ok(())
}
impl Suite {
    pub async fn run(self, client: &Client) -> Result<Value> {
        let estimate = Study {
            panels: self.panels.clone(),
            s3: self.s3,
            compare_lambda: self.compare_lambda,
            cached: self.inputs.reuse.is_some(),
        }
        .estimate(client.reserve())?;
        if self.plan {
            return Ok(estimate);
        }
        let root = &self.state;
        let _guard = claim(root)?;
        let c = client.cfg()?;
        ensure!(
            self.zone.as_ref().is_none_or(|z| z == &c.zone),
            "wrong zone"
        );
        ensure!(
            num(&estimate["schedule_estimate_s"])? < 3060.
                && self.remaining.is_finite()
                && self.remaining >= num(&estimate["reserve_usd"])?,
            "split across grants or insufficient reserve"
        );
        ensure!(
            fs2::available_space(root)? > uint(&estimate["trace_reserve_bytes"])? + 500_000_000,
            "insufficient checkpoint space"
        );
        ensure!(
            !root.join("fleet.json").exists() && self.panels.iter().all(|p| !root.join(p).exists()),
            "fresh state required"
        );
        let tmp = self.inputs.stage(root)?;
        if self.compare_lambda {
            let status = client.status().await?;
            ensure!(
                status["sources"] == 4
                    && status["ready"] == true
                    && status["runtime"] == "provided.al2023"
                    && status["memory_matches_config"] == true,
                "configure four idle native workers"
            );
        }
        save(root.join("estimate.json"), &estimate)?;
        let owner = Uuid::new_v4().to_string();
        let outcome: Result<()> = async {
            running()?;
            client.up(root, self.remaining, &owner).await?;
            self.inputs.prepare(client, root, tmp).await?;
            for name in &self.panels {
                running()?;
                execute(client, root, name, self.s3).await?;
            }
            if self.compare_lambda {
                running()?;
                client.verify(root, 330.).await?;
                crate::elastic::compare(client, root).await?;
            }
            Ok(())
        }
        .await;
        if token_matches(root, &owner) {
            if let Err(cleanup) = client.down(root, Some(&owner)).await {
                if let Err(e) = outcome {
                    eprintln!("Study stopped: {e:#}");
                }
                return Err(
                    cleanup.context("cleanup incomplete, retain the grant and recover this state")
                );
            }
        } else {
            ensure!(
                outcome.is_err(),
                "fleet ownership changed, investigate before releasing reservation"
            );
        }
        outcome?;
        Ok(json!({"clean":true,"panels":self.panels}))
    }
}

impl Experiment {
    pub async fn run(self, client: &Client) -> Result<Value> {
        let root = &self.state;
        match self.action {
            Action::Plan => return Ok(json!(jobs(&self.panel)?)),
            Action::Audit => {
                let data = audit::panel(root, &self.panel, client.slot(), false)?;
                return Ok(json!({"verified":list(&data["trials"])?.len()}));
            }
            _ => (),
        }
        let _guard = claim(root)?;
        match self.action {
            Action::Stage => publish(self.inputs.stage(root)?, root)?,
            Action::Prepare => {
                let inputs = self.inputs.stage(root)?;
                self.inputs.prepare(client, root, inputs).await?;
            }
            Action::Freeze => {
                let d = client.verify(root, 120.).await?;
                Pair::connect(client, &d["hosts"])
                    .await?
                    .freeze(root)
                    .await?;
            }
            Action::Run => execute(client, root, &self.panel, self.s3).await?,
            Action::Recover => {
                ensure!(
                    self.panel == "transport" || crate::catalog().contains_key(&self.panel),
                    "unknown panel"
                );
                let d = load(root.join("fleet.json"))?;
                fleet::environment(client, &d).await?;
                let grant = load(root.join("grant.json"))?;
                ensure!(
                    grant["resourceId"] == client.cfg()?.pool()?
                        && text(&grant["allocationId"])? == text(&d["allocation"])?,
                    "reservation mismatch"
                );
                checkpoint::recover(client, &root.join(&self.panel)).await?;
            }
            _ => unreachable!(),
        }
        Ok(json!({"complete":true}))
    }
}

async fn init(
    a: &mut Agent,
    hosts: &Value,
    name: &str,
    role: &str,
    peer: &str,
    layout: Option<&Value>,
) -> Result<()> {
    let mut args = json!({"id":name,"own":hosts[role]["ip"],"peer":hosts[peer]["ip"]});
    if let Some(v) = layout {
        args["layout"] = v.clone();
    }
    ensure!(
        a.ask("init", args).await? == json!({"ready":name}),
        "wrong trial identity"
    );
    Ok(())
}
async fn both(d: &mut Agent, s: &mut Agent, op: &str) -> Result<Value> {
    let (driver, server) = tokio::try_join!(d.ask(op, Value::Null), s.ask(op, Value::Null))?;
    Ok(json!({"driver":driver,"server":server}))
}

async fn execute(client: &Client, root: &Path, name: &str, fast: bool) -> Result<()> {
    let plan = jobs(name)?;
    let folder = root.join(name);
    let data = client.verify(root, 180.).await?;
    let hosts = &data["hosts"];
    fs::create_dir(&folder)?;
    save(folder.join("plan.json"), &json!(plan))?;
    let pair = Pair::connect(client, hosts).await?;
    let (mut driver, mut server) = pair.agents().await?;
    let who = both(&mut driver, &mut server, "hello").await?;
    audit::identities(&who, hosts, &load(root.join("build.json"))?)?;
    save(folder.join("hosts.json"), &who)?;
    let helper = load(root.join("guest.json"))?;
    ensure!(
        helper["sha256"] == sha(root.join("guest-linux"))?,
        "helper digest"
    );
    save(folder.join("controller.json"), &helper)?;
    if crate::catalog()[name].probe {
        tokio::try_join!(
            init(&mut driver, hosts, "link", "driver", "server", None),
            init(&mut server, hosts, "link", "server", "driver", None)
        )?;
        ensure!(
            server.ask("listen", Value::Null).await? == "ready",
            "listener not ready"
        );
        let evidence = both(&mut driver, &mut server, "calibrate").await?;
        save(folder.join("bandwidth.json"), &evidence)?;
        audit::link_budget(&plan, &evidence)?;
    }
    let bucket = if fast {
        Some(Bucket::open(client, &folder).await?)
    } else {
        None
    };
    let result: Result<()> = async {
        let mut run = Run {
            client,
            root,
            folder: &folder,
            pair: &pair,
            data: &data,
            driver,
            server,
            bucket: bucket.as_ref(),
        };
        for job in &plan {
            running()?;
            run.trial(job).await?;
        }
        Ok(())
    }
    .await;
    if let Some(store) = bucket
        && let Err(e) = store.close(client).await
    {
        if let Err(msg) = result {
            eprintln!("Trial failed: {msg:#}");
        }
        return Err(e.context("checkpoint store still open, run experiment recover"));
    }
    result?;
    save(
        folder.join("complete.json"),
        &json!({"digest":digest(&json!(plan)),"trials":plan.len()}),
    )
}

struct Run<'a> {
    client: &'a Client,
    root: &'a Path,
    folder: &'a Path,
    pair: &'a Pair<'a>,
    data: &'a Value,
    driver: Agent,
    server: Agent,
    bucket: Option<&'a Bucket>,
}

impl Run<'_> {
    async fn trial(&mut self, job: &Value) -> Result<()> {
        let name = text(&job["id"])?;
        let hosts = &self.data["hosts"];
        let p = &job["profile"];
        let required = num(&p["seconds"])? + num(&p["warmup_ms"])? / 1000. + 100.;
        window(self.root, self.data, self.client.cfg()?.pool()?, required)?;
        let folder = self.folder.join(name);
        let mut row = json!({"id":name,"digest":digest(job),"begin":now()});
        fs::create_dir(&folder)?;
        save(folder.join("profile.json"), p)?;
        let (d, s) = (&mut self.driver, &mut self.server);
        tokio::try_join!(
            init(d, hosts, name, "driver", "server", job.get("layout")),
            init(s, hosts, name, "server", "driver", job.get("layout"))
        )?;
        let route = &p["routes"][0];
        let echo = route["path"] == "/echo";
        d.ask("serve", json!({})).await?;
        s.ask("serve",json!({"route":route["path"],"workers":job["workers"],"engine":job["engine"],"bytes":if echo{text(&route["request"])?.len()}else{0}})).await?;
        row["warm"] = d.ask("warm", p.clone()).await?;
        ensure!(row["warm"]["stage"] == "warm", "warmup failed");
        if job.get("layout").is_some() {
            row["masks"] = both(d, s, "masks").await?;
            audit::masks(&job["layout"], &row["masks"])?;
        }
        running()?;
        window(
            self.root,
            self.data,
            self.client.cfg()?.pool()?,
            num(&p["seconds"])? + 100.,
        )?;
        for a in [&mut *d, &mut *s] {
            ensure!(
                a.ask("start", Value::Null).await? == json!({"started":true}),
                "start barrier"
            );
        }
        row["driver_cost"] = d.ask("measure", Value::Null).await?;
        ensure!(
            row["driver_cost"]["stage"] == "drained",
            "missing drain witness"
        );
        row["server"] = s.ask("stop", Value::Null).await?;
        row["driver"] = d.ask("stop", Value::Null).await?;
        d.ask("close", Value::Null).await?;
        let web = s.ask("quit", Value::Null).await?;
        let prices = d.ask("quit", Value::Null).await?;
        row["end"] = json!(now());
        row["server"]["counts"] = web["counts"].clone();
        row["driver"]["counts"] = prices["counts"].clone();
        let expected = list(&row["warm"]["ports"])?
            .iter()
            .map(|port| Ok(format!("{}:{}", text(&hosts["driver"]["ip"])?, uint(port)?)))
            .collect::<Result<BTreeSet<_>>>()?;
        let peers = |v: &Value| {
            list(&v["peers"])?
                .iter()
                .map(|p| Ok(text(p)?.parse::<std::net::SocketAddr>()?.to_string()))
                .collect::<Result<BTreeSet<_>>>()
        };
        let upstream = peers(&prices)?;
        let ip = format!("{}:", text(&hosts["server"]["ip"])?);
        row["peers_ok"] = json!(
            expected == peers(&web)?
                && upstream.len() == if echo { 0 } else { uint(&p["lanes"])? as usize }
                && upstream.iter().all(|v| v.starts_with(&ip))
        );
        let collected = d.ask("collect", Value::Null).await?;
        for field in ["sha256", "report", "diagnostics", "bytes"] {
            row[field] = collected[field].clone();
        }
        let pending = folder.join("pending.json");
        save(&pending, &row)?;
        let src = format!("crush/runs/{name}/events.gz");
        let dest = folder.join("events.gz");
        let hash = text(&row["sha256"])?;
        if let Some(bucket) = self.bucket {
            row["offhost"] = json!(
                bucket
                    .save(
                        self.client,
                        &self.pair.driver,
                        &src,
                        &dest,
                        uint(&row["bytes"])?,
                        hash
                    )
                    .await?
            );
        } else {
            self.pair.driver.pull(&src, &dest, hash).await?;
        }
        row["checkpoint"] = json!(now());
        save(folder.join("result.json"), &row)?;
        fs::remove_file(pending)?;
        audit::trial(job, &row)?;
        let total = &row["report"]["total"];
        eprintln!(
            "{name} goodput={} drops={} p99_us={}",
            total["goodput"], total["dropped"], total["due_validated_us"]["p99"]
        );
        Ok(())
    }
}

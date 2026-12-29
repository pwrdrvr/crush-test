//! Attach to reserved, independently managed endpoints. No cloud SDK,
//! source trees, application builders, firewall changes or guest teardown.
mod evidence;
mod link;
pub use link::Calibrate;
mod process;
pub mod series;
#[cfg(test)]
mod tests;
mod transport;

use crate::{check, plan::Plan, state::*, trace};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, timeout};
use transport::Channel;

const CLEANUP_MS: u64 = 30_000;
const ATTACH_MS: u64 = 90_000;

#[derive(clap::Args)]
pub struct Run {
    /// Validated portable driver profile.
    #[arg(long)]
    plan: PathBuf,
    /// Private descriptor for the reserved generator.
    #[arg(long)]
    generator: PathBuf,
    /// Private descriptor for an independently deployed listener.
    #[arg(long)]
    target: PathBuf,
    /// Same-pair bandwidth proof from calibrate.
    #[arg(long)]
    link: Option<PathBuf>,
    /// Fresh controller-side checkpoint directory.
    #[arg(long, required_unless_present = "dry_run")]
    out: Option<PathBuf>,
    /// Validate the inputs and reservations without connecting to either guest.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    resource_id: String,
    allocation_id: String,
    outcome: String,
    units: u64,
    granted_at: u64,
    expires_at: u64,
    #[serde(default)]
    deadline_at: Option<u64>,
}

impl Grant {
    fn expires(&self) -> u64 {
        self.deadline_at
            .unwrap_or(self.expires_at)
            .min(self.expires_at)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Guest {
    ssh: String,
    instance: String,
    ip: Ipv4Addr,
    #[serde(default)]
    zone: Option<String>,
    #[serde(default)]
    agent_sha256: Option<String>,
    /// Operator-supplied sustained bandwidth budget, combined directions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sustained_mbps: Option<u64>,
    whole_guest: bool,
    grant: Grant,
}

fn digest_ok(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|x| x.is_ascii_hexdigit() && !x.is_ascii_uppercase())
}

impl Guest {
    fn validate(&self, at: u64) -> Result<()> {
        ensure!(
            (1..=255).contains(&self.ssh.len())
                && self.ssh.as_bytes()[0].is_ascii_alphanumeric()
                && self
                    .ssh
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "expected SSH host alias"
        );
        ensure!(
            self.ip.is_private()
                && self.sustained_mbps.is_none_or(|mbps| mbps > 0)
                && !self.instance.trim().is_empty()
                && self.zone.as_ref().is_none_or(|z| !z.trim().is_empty())
                && self.agent_sha256.as_deref().is_none_or(digest_ok),
            "invalid guest identity"
        );
        let g = &self.grant;
        ensure!(
            self.whole_guest
                && g.outcome == "granted"
                && !g.resource_id.trim().is_empty()
                && !g.allocation_id.trim().is_empty()
                && g.granted_at > 0
                && g.granted_at <= at
                && at < g.expires(),
            "inactive or partial guest reservation"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    host: Guest,
    port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    measurement: Option<crate::measurement::Measurement>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    generator: Guest,
    target: Target,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<Value>,
}

impl Pair {
    fn read(generator: &Path, target: &Path, link: Option<&Path>) -> Result<Self> {
        Ok(Self {
            generator: serde_json::from_slice(&fs::read(generator)?)?,
            target: serde_json::from_slice(&fs::read(target)?)?,
            link: link.map(load).transpose()?,
        })
    }
    fn address(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.target.host.ip, self.target.port)
    }
    fn limit(&self, at: u64) -> Result<u64> {
        if let Some(spec) = &self.target.measurement {
            spec.validate()?;
        }
        let (a, b) = (&self.generator, &self.target.host);
        a.validate(at)?;
        b.validate(at)?;
        ensure!(
            a.ip != b.ip && a.ssh != b.ssh && a.instance != b.instance && self.target.port >= 1024,
            "require distinct guests and a private non-system port"
        );
        ensure!(
            a.zone == b.zone,
            "provide the same zone for both guests or omit both"
        );
        let (ga, gb) = (&a.grant, &b.grant);
        ensure!(
            (ga.units == 1 && gb.units == 1 && ga.allocation_id != gb.allocation_id)
                || (ga.units == 2 && ga == gb),
            "need independent whole-guest grants or a single two-guest allocation"
        );
        // Budget for attaching and collecting the trace. The endpoints stop
        // independently of the controller before either owner loses the guest.
        Ok(ga.expires().min(gb.expires()).saturating_sub(CLEANUP_MS))
    }
    fn validate(&self, plan: &Plan, at: u64) -> Result<u64> {
        plan.validate()?;
        self.reservation(plan, at)
    }
    fn reservation(&self, plan: &Plan, at: u64) -> Result<u64> {
        let until = self.limit(at)?;
        if let Some(proof) = &self.link {
            link::verify(self, proof, at, None)?;
        }
        ensure!(
            until.saturating_sub(at) > plan.warmup_ms + plan.seconds * 1000 + ATTACH_MS,
            "insufficient reservation window"
        );
        Ok(until)
    }
}

fn clock() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn preview(pair: &Pair, plan: &Plan, at: u64) -> Result<Value> {
    let until = pair.validate(plan, at)?;
    Ok(
        json!({"profile":check(plan)?,"reservation_window_ms":until-at,"zone_required":pair.generator.zone.is_some(),
        "process_measurement":pair.target.measurement.is_some(),"link_supplied":pair.link.is_some(),
        "trace_reserve_bytes":trace_bound(plan),"connected":false}),
    )
}

fn trace_bound(plan: &Plan) -> u64 {
    let count = if plan.mode == crate::plan::Mode::Capacity {
        crate::plan::MAX_RECORDS as u64
    } else {
        plan.rate * plan.seconds
    };
    65536 + 34 * count
}

/// Same offline preflight as the CLI. The MCP accepts values, never paths.
pub fn preflight(args: Value) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        plan: Plan,
        generator: Guest,
        target: Target,
        link: Option<Value>,
    }
    let Input {
        plan,
        generator,
        target,
        link,
    } = serde_json::from_value(args).context("invalid attachment descriptors")?;
    preview(
        &Pair {
            generator,
            target,
            link,
        },
        &plan,
        clock()?,
    )
}

fn fresh(path: &Path) -> Result<()> {
    let dir = fs::DirBuilder::new();
    #[cfg(unix)]
    let dir = {
        use std::os::unix::fs::DirBuilderExt;
        let mut dir = dir;
        dir.mode(0o700);
        dir
    };
    dir.create(path)
        .context("a fresh, private output directory is required")
}

impl Run {
    pub async fn run(self) -> Result<Value> {
        let trial = Trial::read(
            &self.plan,
            &self.generator,
            &self.target,
            self.link.as_deref(),
        )?;
        if self.dry_run {
            return trial.preview();
        }
        let root = self.out.context("missing output directory")?;
        trial.run(&root, std::process::Stdio::inherit).await
    }
}

struct Trial {
    pair: Pair,
    plan: Plan,
}

impl Trial {
    fn read(plan: &Path, generator: &Path, target: &Path, link: Option<&Path>) -> Result<Self> {
        Ok(Self {
            plan: serde_json::from_slice(&fs::read(plan)?)?,
            pair: Pair::read(generator, target, link)?,
        })
    }
    fn preview(&self) -> Result<Value> {
        preview(&self.pair, &self.plan, clock()?)
    }
    async fn run(&self, root: &Path, diagnostics: fn() -> std::process::Stdio) -> Result<Value> {
        self.run_pinned(root, diagnostics, series::Guard::default())
            .await
    }
    async fn run_pinned(
        &self,
        root: &Path,
        diagnostics: fn() -> std::process::Stdio,
        guard: series::Guard<'_>,
    ) -> Result<Value> {
        self.preview()?;
        fresh(root)?;
        let _lock = claim(root)?;
        save(root.join("plan.json"), &json!(self.plan))?;
        save(root.join("pair.json"), &json!(self.pair))?;
        let generator = Channel::connect(
            &self.pair.generator.ssh,
            "crush-driver attach",
            diagnostics(),
        )?;
        let target = Channel::connect(&self.pair.target.host.ssh, "crush-observer", diagnostics())?;
        execute(
            root, &self.plan, &self.pair, generator, target, clock, guard,
        )
        .await?;
        let result = evidence::audit(
            root,
            &self.pair,
            &self.plan,
            &load(root.join("session.json"))?,
        )?;
        save(root.join("result.json"), &result)?;
        Ok(result)
    }
}

/// One fixed, operator-selected trial per MCP session. Read the entire
/// authorization at startup. A durable directory claim prevents retries
/// even after a disconnect or crash. Never accept a path or host from MCP.
pub(crate) struct Preset {
    trial: Trial,
    out: PathBuf,
    claimed: std::sync::atomic::AtomicBool,
}

impl Preset {
    pub(crate) fn load(dir: PathBuf) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let link = dir.join("link.json");
        let trial = Trial::read(
            &dir.join("plan.json"),
            &dir.join("generator.json"),
            &dir.join("target.json"),
            link.try_exists()?.then_some(link.as_path()),
        )?;
        let out = dir.join("run");
        let existing = out.try_exists()?;
        if existing {
            // A previously claimed preset can only be audited. Keep
            // historical plans readable without enabling a new trial.
            trial.plan.validate_replay()?;
        } else {
            trial.plan.validate()?;
        }
        let claimed = std::sync::atomic::AtomicBool::new(existing);
        Ok(Self {
            trial,
            out,
            claimed,
        })
    }
    pub(crate) fn preview(&self) -> Result<Value> {
        let mut v = self.trial.preview()?;
        v["claimed"] = json!(
            self.claimed.load(std::sync::atomic::Ordering::Acquire) || self.out.try_exists()?
        );
        Ok(v)
    }
    fn summary(result: Value) -> Value {
        json!({"plan_hash":result["plan_hash"],"kind":result["kind"],
            "server_cpu_us_per_correct":result["server"]["cpu_us_per_correct"],
            "server_switches_per_correct":result["server"]["switches_per_correct"],
            "headroom":result["headroom"],
            "generator_cpu_fraction":result["generator_cpu_fraction"],
            "persistent_lanes":result["persistent_lanes"],"total":result["summary"]["total"]})
    }
    pub(crate) async fn run(&self, hash: &str) -> Result<Value> {
        ensure!(
            self.preview()?["profile"]["sha256"] == hash,
            "plan digest mismatch"
        );
        ensure!(
            !self.claimed.swap(true, std::sync::atomic::Ordering::AcqRel),
            "trial already claimed"
        );
        self.trial
            .run(&self.out, std::process::Stdio::null)
            .await
            .map(Self::summary)
            .context("attached run failed, inspect the private run directory")
    }
    pub(crate) fn audit(&self) -> Result<Value> {
        let result = evidence::audit(
            &self.out,
            &self.trial.pair,
            &self.trial.plan,
            &load(self.out.join("session.json"))?,
        )?;
        ensure!(
            load(self.out.join("result.json"))? == result
                && load(self.out.join("plan.json"))? == json!(self.trial.plan)
                && load(self.out.join("pair.json"))? == json!(self.trial.pair),
            "preset mismatch"
        );
        Ok(Self::summary(result))
    }
}

struct Budget<F> {
    now: F,
    wall: u64,
    last: u64,
    start: Instant,
    until: u64,
}

impl<F: Fn() -> Result<u64>> Budget<F> {
    fn mark(&mut self, required: u64) -> Result<u64> {
        let now = (self.now)()?;
        let elapsed = self.start.elapsed().as_millis() as u64;
        ensure!(
            now >= self.last
                && (now - self.wall).abs_diff(elapsed) < 2_000
                && self.until.saturating_sub(now) > required
                && (self.until - self.wall).saturating_sub(elapsed) > required,
            "clock discontinuity or reservation deadline"
        );
        self.last = now;
        Ok(now)
    }
}

async fn execute(
    root: &Path,
    plan: &Plan,
    pair: &Pair,
    mut generator: Channel,
    mut target: Channel,
    now: impl Fn() -> Result<u64>,
    guard: series::Guard<'_>,
) -> Result<()> {
    let start = Instant::now();
    let wall = now()?;
    let until = pair.validate(plan, wall)?;
    guard.reserve(plan, until, wall)?;
    let mut budget = Budget {
        now,
        wall,
        last: wall,
        start,
        until,
    };
    let id = uuid::Uuid::new_v4();
    let hello = json!({"schema":2,"run":id.to_string(),"source":pair.generator.ip,"target":pair.address(),"until_ms":until});
    let mut observer = hello.clone();
    if let Some(spec) = &pair.target.measurement {
        observer["measurement"] = json!(spec);
        target.expect_process_samples();
    }
    let mut record = json!({"hello":hello,"entered_ms":wall});
    let duration = Duration::from_millis((until - wall).min(840_000));
    timeout(duration, async {
        let (t, g) = tokio::try_join!(
            async {
                target
                    .request(&observer, 30)
                    .await
                    .context("target attachment")
            },
            async {
                generator
                    .request(&hello, 30)
                    .await
                    .context("generator attachment")
            }
        )?;
        record["target"] = t;
        record["generator"] = g;
        evidence::identities(pair, &record)?;
        guard.hosts(&record)?;
        if let Some(link) = &pair.link {
            link::verify(pair, link, wall, Some(&record))?;
        }
        process::ready(pair, &record)?;
        record["arming_ms"] = json!(budget.mark(guard.before_warm(plan))?);
        save(root.join("session.json"), &record)?;
        record["warm"] = generator
            .request(&json!(plan), 75)
            .await
            .context("warmup")?;
        evidence::warm(plan, &record)?;
        record["begin"] = target
            .command("begin", 15)
            .await
            .context("observe warmed connections")?;
        evidence::peers(pair, &record)?;
        process::begin(pair, &record)?;
        guard.affinity(&record)?;
        record["started_ms"] = json!(budget.mark(guard.before_start(plan))?);
        record["drained"] = generator
            .command("start", plan.seconds + 25)
            .await
            .context("driver drain")?;
        record["drained_ms"] = json!(budget.mark(0)?);
        // Hold all live sockets until after the final observer sample. Keep
        // the generator trace for diagnostics even when this observer fails.
        let end = target.command("end", 15).await;
        if let Ok(row) = &end {
            record["end"] = row.clone();
        }
        save(root.join("session.json"), &record)?;
        record["trace_sha256"] = json!(generator.checkpoint(root, trace_bound(plan)).await?);
        record["checkpoint_ms"] = json!(budget.mark(0)?);
        end.context("target end counters unavailable, trace retained")?;
        target.finish().await.context("target observer exit")?;
        record["finished_ms"] = json!(budget.mark(0)?);
        save(root.join("session.json"), &record)
    })
    .await
    .context("attachment timed out")??;
    Ok(())
}

/// Offline replay is the only path to a published run summary.
pub fn audit(root: &Path) -> Result<Value> {
    let (result, _, _) = audited_window(root)?;
    Ok(result)
}
fn audited_window(root: &Path) -> Result<(Value, Pair, Value)> {
    let (result, pair, session) = replay_window(root)?;
    ensure!(
        load(root.join("result.json"))? == result,
        "run result differs from replay"
    );
    Ok((result, pair, session))
}
#[cfg(test)]
fn replay(root: &Path) -> Result<Value> {
    Ok(replay_window(root)?.0)
}
fn replay_window(root: &Path) -> Result<(Value, Pair, Value)> {
    let plan: Plan = serde_json::from_slice(&fs::read(root.join("plan.json"))?)?;
    let pair: Pair = serde_json::from_slice(&fs::read(root.join("pair.json"))?)?;
    let record = load(root.join("session.json"))?;
    Ok((evidence::audit(root, &pair, &plan, &record)?, pair, record))
}

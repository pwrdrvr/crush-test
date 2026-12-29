//! The application owner deploys each arm. Each explicit run performs one
//! numbered window and stores the original evidence outside both guests.
use super::*;
use design::{Schedule, Spec, Window};
use std::{collections::BTreeSet, process::Stdio};

mod design;
mod report;

#[derive(clap::Subcommand)]
pub enum Series {
    /// Print a complete example with placeholder release hashes. Offline only.
    Example,
    /// Freeze a shuffled comparison. Without --out, only preview the order.
    Plan {
        spec: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Show the next deployment and its workload digest without contacting a guest.
    Next { state: PathBuf },
    /// Measure exactly one scheduled slot against a deployment you have prepared.
    Run {
        state: PathBuf,
        #[arg(long)]
        slot: usize,
        #[arg(long)]
        generator: PathBuf,
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        link: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Adopt a completed checkpoint after controller interruption. Never sends traffic.
    Recover {
        state: PathBuf,
        #[arg(long)]
        slot: usize,
    },
    /// Replay every trial and export a portable comparison into a fresh directory.
    Report {
        state: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

pub fn preview(input: Value) -> Result<Value> {
    Ok(serde_json::from_value::<Spec>(input)?.schedule()?.summary())
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Cursor {
    series: String,
    completed: usize,
    pair: Option<String>,
    hosts: Option<String>,
    finished_ms: u64,
    chain: String,
}

fn binding(p: &Pair) -> String {
    digest(&json!([p.generator, p.target.host, p.target.port, p.link]))
}

pub(super) fn host_hash(record: &Value) -> String {
    digest(&json!([
        record["generator"]["host"],
        record["target"]["host"]
    ]))
}

impl Cursor {
    fn first(s: &Schedule) -> Self {
        Self {
            series: s.id.clone(),
            completed: 0,
            pair: None,
            hosts: None,
            finished_ms: 0,
            chain: s.id.clone(),
        }
    }

    fn job<'a>(&self, s: &'a Schedule, slot: usize) -> Result<&'a Window> {
        let w = s.windows.get(self.completed).context("series complete")?;
        ensure!(
            self.series == s.id && w.slot == slot,
            "incorrect series or slot, check series next"
        );
        Ok(w)
    }

    fn check(&self, s: &Schedule, w: &Window, pair: &Pair, at: u64) -> Result<()> {
        s.check_pair(w, pair)?;
        ensure!(at >= self.finished_ms, "overlapping or reordered trials");
        ensure!(
            self.pair.as_ref().is_none_or(|h| h == &binding(pair)),
            "changed guest descriptors, reservations, port or calibration"
        );
        Ok(())
    }

    fn receipt(&self, w: &Window) -> Value {
        json!({"window":w,"series_sha256":self.series,"previous":self.chain})
    }

    fn record(
        &mut self,
        s: &Schedule,
        w: &Window,
        pair: &Pair,
        session: &Value,
        result: &Value,
    ) -> Result<()> {
        self.job(s, w.slot)?;
        self.check(s, w, pair, uint(&session["entered_ms"])?)?;
        let hosts = host_hash(session);
        ensure!(
            self.hosts.as_ref().is_none_or(|h| h == &hosts),
            "different boots, agent binaries or placement"
        );
        ensure!(
            result["plan_hash"] == w.plan_sha256 && result["schema"] == 2,
            "window profile or protocol mismatch"
        );
        self.chain = digest(&json!([self.receipt(w), result]));
        self.completed += 1;
        self.pair = Some(binding(pair));
        self.hosts = Some(hosts);
        self.finished_ms = uint(&session["finished_ms"])?;
        Ok(())
    }

    fn save(&self, state: &Path) -> Result<()> {
        save(state.join("cursor.json"), &json!(self))
    }

    // Check the last committed slot before accepting another deployment.
    // Replaying earlier traces is reserved for the full report.
    fn validate(&self, state: &Path, s: &Schedule) -> Result<()> {
        if self.completed == 0 {
            ensure!(self == &Self::first(s), "modified initial cursor");
            return Ok(());
        }
        let w = s
            .windows
            .get(self.completed - 1)
            .context("invalid slot count")?;
        let prev = root(state, w);
        let receipt = load(prev.join("slot.json"))?;
        let dir = prev.join("run");
        let result = load(dir.join("result.json"))?;
        let session = load(dir.join("session.json"))?;
        let pair: Pair = read(dir.join("pair.json"))?;
        ensure!(
            receipt["window"] == json!(w)
                && receipt["series_sha256"] == s.id
                && self.chain == digest(&json!([receipt, result]))
                && result["evidence_sha256"] == digest(&json!({"pair":pair,"session":session}))
                && self.pair.as_ref() == Some(&binding(&pair))
                && self.hosts.as_ref() == Some(&host_hash(&session))
                && session["finished_ms"] == self.finished_ms,
            "cursor differs from last committed window"
        );
        Ok(())
    }
}

fn read<T: serde::de::DeserializeOwned>(path: PathBuf) -> Result<T> {
    serde_json::from_slice(&fs::read(&path).with_context(|| format!("read {}", path.display()))?)
        .with_context(|| format!("parse {}", path.display()))
}

fn open(state: &Path) -> Result<(Schedule, Cursor)> {
    let s = Schedule::load(
        read(state.join("design.json"))?,
        load(state.join("order.json"))?,
    )?;
    let cursor = read::<Cursor>(state.join("cursor.json"))?;
    ensure!(
        cursor.series == s.id && cursor.completed <= s.windows.len(),
        "modified series inputs"
    );
    cursor.validate(state, &s)?;
    Ok((s, cursor))
}

fn root(state: &Path, w: &Window) -> PathBuf {
    state.join(format!("window-{:04}", w.slot))
}

// One trace replay per window. Rebuild the chain from the first slot rather
// than trusting exported summaries or a controller progress counter.
fn replay_one(
    state: &Path,
    s: &Schedule,
    cursor: &mut Cursor,
    w: &Window,
) -> Result<(String, Value)> {
    let window = root(state, w);
    ensure!(
        load(window.join("slot.json"))? == cursor.receipt(w),
        "incorrect window receipt"
    );
    let dir = window.join("run");
    let (mut result, pair, session) = audited_window(&dir)?;
    cursor.record(s, w, &pair, &session, &result)?;
    result["generator_sha256"] = session["generator"]["host"]["sha256"].clone();
    result["observer_sha256"] = session["target"]["host"]["sha256"].clone();
    Ok((text(&session["hello"]["run"])?.to_owned(), result))
}

fn export(state: &Path, out: &Path) -> Result<Value> {
    let (s, saved) = open(state)?;
    ensure!(saved.completed == s.windows.len(), "incomplete series");
    let s = s.spec.schedule()?;
    ensure!(s.id == saved.series, "order no longer matches design");
    let mut cursor = Cursor::first(&s);
    let mut runs = BTreeSet::new();
    let mut rows = Vec::with_capacity(s.windows.len());
    for w in &s.windows {
        let (run, result) = replay_one(state, &s, &mut cursor, w)?;
        ensure!(runs.insert(run), "repeated session");
        rows.push(report::row(&s, w, &result)?);
    }
    ensure!(cursor == saved, "window chain or final cursor mismatch");
    report::write(out, &s, rows, &cursor.chain)
}

impl Series {
    pub async fn run(self) -> Result<Value> {
        match self {
            Self::Example => {
                let p: Plan = serde_json::from_str(crate::profile("http")?)?;
                Ok(json!({"version":1,"profile":p,"seed":711,"repeats":4,
                "rates":[1000,2000,4000],"concurrency":[8,16,32],
                "max_release_p99_us":250,"arms":[
                    {"name":"stock","revision":"build-1","executables":["a".repeat(64)]},
                    {"name":"candidate","revision":"build-2","executables":["b".repeat(64)]}
                ]}))
            }
            Self::Plan { spec, out } => {
                let s = read::<Spec>(spec)?.schedule()?;
                if let Some(dir) = out {
                    fresh(&dir)?;
                    save(dir.join("design.json"), &json!(s.spec))?;
                    save(dir.join("order.json"), &s.summary())?;
                    Cursor::first(&s).save(&dir)?;
                }
                Ok(s.summary())
            }
            Self::Next { state } => {
                let (s, c) = open(&state)?;
                let Some(w) = s.windows.get(c.completed) else {
                    return Ok(json!({"complete":true,"count":c.completed}));
                };
                let pending = root(&state, w).try_exists()?;
                let arm = s
                    .spec
                    .arms
                    .iter()
                    .find(|a| a.name == w.arm)
                    .context("unknown arm")?;
                Ok(json!({"complete":false,"window":w,"deployment":arm,"already_started":pending}))
            }
            Self::Recover { state, slot } => {
                let _lock = claim(&state)?;
                let (s, mut c) = open(&state)?;
                let w = c.job(&s, slot)?;
                replay_one(&state, &s, &mut c, w)?;
                c.save(&state)?;
                Ok(json!({"recovered":slot,"connected":false}))
            }
            Self::Run {
                state,
                slot,
                generator,
                target,
                link,
                dry_run,
            } => {
                let _lock = if dry_run { None } else { Some(claim(&state)?) };
                let (s, mut c) = open(&state)?;
                let w = c.job(&s, slot)?;
                let path = root(&state, w);
                ensure!(
                    !path.try_exists()?,
                    "slot already attempted, preserve evidence or recover a completed run"
                );
                let pair = Pair::read(&generator, &target, link.as_deref())?;
                c.check(&s, w, &pair, clock()?)?;
                let trial = Trial {
                    pair,
                    plan: s.spec.plan(w.point),
                };
                let check = trial.preview()?;
                ensure!(
                    check["profile"]["sha256"] == w.plan_sha256,
                    "plan hash mismatch"
                );
                if dry_run {
                    return Ok(json!({"window":w,"preflight":check}));
                }
                fresh(&path)?;
                save(path.join("slot.json"), &c.receipt(w))?;
                let dir = path.join("run");
                let result = trial
                    .run_pinned(&dir, Stdio::inherit, c.hosts.as_deref())
                    .await?;
                let session = load(dir.join("session.json"))?;
                c.record(&s, w, &trial.pair, &session, &result)?;
                c.save(&state)?;
                Ok(json!({"window":w,"result":result}))
            }
            Self::Report { state, out } => export(&state, &out),
        }
    }
}

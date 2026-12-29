//! A frozen workload and balanced arm order. No application commands in the design.
use super::*;
use crate::plan::Mode;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub version: u8,
    pub profile: Plan,
    pub arms: Vec<Arm>,
    pub seed: u64,
    pub repeats: usize,
    pub max_release_p99_us: u64,
    #[serde(default)]
    pub rates: Vec<u64>,
    #[serde(default)]
    pub concurrency: Vec<usize>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arm {
    pub name: String,
    pub revision: String,
    pub executables: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Point {
    Rate(u64),
    Concurrency(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub slot: usize,
    pub block: usize,
    pub repeat: usize,
    pub arm: String,
    pub point: Point,
    pub plan_sha256: String,
}

pub struct Schedule {
    pub spec: Spec,
    pub windows: Vec<Window>,
    pub id: String,
    pub reserve: u64,
}

impl Spec {
    pub fn plan(&self, point: Point) -> Plan {
        let mut p = self.profile.clone();
        match point {
            Point::Rate(rate) => p.rate = rate,
            Point::Concurrency(n) => {
                p.mode = Mode::Capacity;
                p.lanes = n;
                p.burst = 1;
                p.rate = 0;
            }
        }
        p
    }
    fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "unsupported series version");
        self.profile.validate()?;
        let count = self.rates.len() + self.concurrency.len();
        ensure!(
            (2..=8).contains(&self.arms.len())
                && (2..=32).contains(&self.repeats)
                && (1..=32).contains(&count)
                && self.arms.len() * self.repeats * count <= 512,
            "use 2–8 arms, 2–32 repeats, 1–32 settings and at most 512 windows"
        );
        ensure!(
            (1..=10_000_000).contains(&self.max_release_p99_us),
            "invalid dispatch lag limit"
        );
        ensure!(
            self.rates.is_empty() || self.profile.mode != Mode::Capacity,
            "fixed rates require a bounded or queued base profile"
        );
        let mut names = BTreeSet::new();
        let mut revisions = BTreeSet::new();
        for arm in &self.arms {
            ensure!(
                (1..=48).contains(&arm.name.len())
                    && arm.name.as_bytes()[0].is_ascii_alphanumeric()
                    && arm
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    && names.insert(&arm.name),
                "invalid or duplicate arm label"
            );
            ensure!(
                !arm.revision.trim().is_empty()
                    && arm.revision.len() <= 256
                    && !arm.revision.chars().any(char::is_control)
                    && revisions.insert(&arm.revision),
                "use a distinct build or configuration label for each arm"
            );
            ensure!(
                (1..=64).contains(&arm.executables.len())
                    && arm.executables.iter().all(|s| digest_ok(s)),
                "list the expected executable hashes in measurement order"
            );
        }
        Ok(())
    }

    pub fn schedule(self) -> Result<Schedule> {
        self.validate()?;
        let mut points = BTreeMap::new();
        let mut bytes = 0;
        // Hash each distinct client once, regardless of repeats or number of arms.
        for point in self
            .rates
            .iter()
            .copied()
            .map(Point::Rate)
            .chain(self.concurrency.iter().copied().map(Point::Concurrency))
        {
            let p = self.plan(point);
            let hash = text(&check(&p)?["sha256"])?.to_owned();
            ensure!(
                points.insert(point, hash).is_none(),
                "duplicate sweep setting"
            );
            bytes += trace_bound(&p);
        }
        let reserve = bytes * (self.repeats * self.arms.len()) as u64;
        let mut windows = vec![];
        let mut block = 0;
        let width = self.arms.len();
        for repeat in 0..self.repeats {
            let mut order = points.keys().copied().collect::<Vec<_>>();
            order.sort_by_cached_key(|p| digest(&json!([self.seed, "setting", repeat, p])));
            for point in order {
                block += 1;
                // Permute once per cycle. Rotate across repeats so a complete
                // cycle puts each arm in each position exactly once.
                let mut arms = (0..width).collect::<Vec<_>>();
                arms.sort_by_cached_key(|i| {
                    digest(&json!([self.seed, "arm", point, repeat / width, i]))
                });
                arms.rotate_left(repeat % width);
                for i in arms {
                    windows.push(Window {
                        slot: windows.len() + 1,
                        block,
                        repeat: repeat + 1,
                        arm: self.arms[i].name.clone(),
                        point,
                        plan_sha256: points[&point].clone(),
                    });
                }
            }
        }
        let id = digest(&json!({"design":self,"windows":windows,"reserve":reserve}));
        Ok(Schedule {
            spec: self,
            windows,
            id,
            reserve,
        })
    }
}

impl Schedule {
    // Verify the frozen manifest on each invocation. Rebuilding every point
    // from a large binary profile belongs only in planning and final audit.
    pub fn load(spec: Spec, order: Value) -> Result<Self> {
        spec.validate()?;
        let windows: Vec<Window> = serde_json::from_value(order["windows"].clone())?;
        let reserve = uint(&order["trace_reserve_bytes"])?;
        let id = digest(&json!({"design":spec,"windows":windows,"reserve":reserve}));
        let s = Self {
            spec,
            windows,
            id,
            reserve,
        };
        ensure!(s.summary() == order, "modified series order");
        Ok(s)
    }

    pub fn summary(&self) -> Value {
        json!({"series_sha256":self.id,"reference":self.spec.arms[0].name,
            "trace_reserve_bytes":self.reserve,"count":self.windows.len(),
            "windows":self.windows})
    }

    pub fn check_pair(&self, w: &Window, pair: &Pair) -> Result<()> {
        ensure!(
            pair.generator.agent_sha256.is_some() && pair.target.host.agent_sha256.is_some(),
            "pin both agent_sha256 values for a series"
        );
        let arm = self
            .spec
            .arms
            .iter()
            .find(|a| a.name == w.arm)
            .context("unknown arm")?;
        let spec = pair
            .target
            .measurement
            .as_ref()
            .context("series requires process measurement")?;
        spec.validate()?;
        ensure!(
            arm.revision == spec.revision
                && spec
                    .processes
                    .iter()
                    .map(|p| &p.sha256)
                    .eq(&arm.executables),
            "server revision or executable list does not match the scheduled arm"
        );
        Ok(())
    }
}

//! Same plan validation and trace decoder as the instrumented Linux guest.
//! Do not pull the guest's OS counters or network sender into the controller.
#[path = "../bench/src/arrivals.rs"]
pub mod arrivals;
#[path = "../bench/src/diagnose.rs"]
pub mod diagnose;
#[path = "../bench/src/plan.rs"]
pub mod plan;
#[path = "../bench/src/trace.rs"]
pub mod trace;

pub mod cloud;
pub mod mcp;

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const SKILL: &str = include_str!("../skills/crush-test/SKILL.md");
pub const DOCS: &str = include_str!("../CLIENT.md");
pub const OPERATOR: &str = include_str!("../bench/GUIDE.md");
pub const REFERENCE: &str = include_str!("../bench/README.md");
pub const PROFILES: &[&str] = &["http", "mixed", "steady", "burst", "capacity"];

pub fn profile(name: &str) -> Result<&'static str> {
    Ok(match name {
        "http" => include_str!("../bench/profiles/http.json"),
        "mixed" => include_str!("../bench/profiles/mixed.json"),
        "steady" => include_str!("../bench/profiles/steady.json"),
        "burst" => include_str!("../bench/profiles/burst.json"),
        "capacity" => include_str!("../bench/profiles/capacity.json"),
        _ => anyhow::bail!("choose a profile from {}", PROFILES.join(", ")),
    })
}

pub fn check(p: &plan::Plan) -> Result<Value> {
    p.validate()?;
    let digest = p.hash().map(|n| format!("{n:02x}")).concat();
    Ok(json!({"sha256":digest,"scheduled":p.rate*p.seconds}))
}

#[derive(Deserialize)]
pub struct Panel {
    sha256: String,
    probe: bool,
    // Consecutive jobs with the same seconds, warmup ms and rate.
    windows: Vec<[u64; 4]>,
}

pub fn catalog() -> BTreeMap<String, Panel> {
    serde_json::from_str(include_str!("catalog.json")).expect("bundled fixture catalog")
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Study {
    pub panels: Vec<String>,
    #[serde(default)]
    pub s3: bool,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub compare_lambda: bool,
}

impl Study {
    pub fn estimate(&self, reserve: f64) -> Result<Value> {
        let catalog = catalog();
        ensure!(!self.panels.is_empty(), "specify at least one panel");
        let mut plans = BTreeMap::new();
        let (mut count, mut volume, mut seconds) = (0u64, 0u64, 0f64);
        for name in &self.panels {
            let panel = catalog
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("unknown panel, see panels"))?;
            ensure!(
                plans.insert(name.as_str(), &panel.sha256).is_none(),
                "repeat panel"
            );
            seconds += if panel.probe { 36.0 } else { 16.0 };
            for &[runs, duration, warmup, rate] in &panel.windows {
                let arrivals = duration * rate;
                let records = if rate == 0 { 8_000_000 } else { arrivals };
                let expected = if rate == 0 {
                    duration * 300_000
                } else {
                    arrivals
                };
                volume += runs * (records * 34 + 65536);
                count += runs;
                // Preserve the pilot study planner's order of floating point operations.
                for _ in 0..runs {
                    seconds += duration as f64 + warmup as f64 / 1000.;
                    seconds += 2. + expected as f64 * 16. / if self.s3 { 20e6 } else { 0.75e6 };
                }
            }
        }
        ensure!(
            !(plans.contains_key("duration") && plans.contains_key("quick")),
            "duration includes quick"
        );
        if self.compare_lambda {
            seconds += 160.;
            volume += 4 * 20000 * 34;
        }
        Ok(
            json!({"trials":count,"plans":plans,"elastic_trials":if self.compare_lambda{4}else{0},
            "measured_and_admin_s":seconds.ceil() as u64,
            "schedule_estimate_s":(seconds+if self.cached{285.}else{400.}).ceil() as u64,
            "trace_reserve_bytes":volume,"reserve_usd":(100.*(reserve+1.+0.12*volume as f64/1e9)).ceil()/100.}),
        )
    }
}
pub mod attach;
pub mod audit;
pub mod bundle;
pub mod checkpoint;
pub mod elastic;
pub mod fleet;
pub mod inspect;
#[path = "../bench/src/measurement.rs"]
pub mod measurement;
pub mod pool;
pub mod remote;
pub mod report;
pub mod state;
pub mod study;
pub mod verify;
pub mod workers;

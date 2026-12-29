//! Versioned process evidence shared by the Linux observer and offline reader.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_TASKS: usize = 2048;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub version: u8,
    pub revision: String,
    pub processes: Vec<Executable>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Executable {
    pub pid: u32,
    pub sha256: String,
}

impl Measurement {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && (1..=64).contains(&self.processes.len()),
            "unsupported measurement version or process count"
        );
        ensure!(
            !self.revision.trim().is_empty()
                && self.revision.len() <= 256
                && !self.revision.chars().any(char::is_control),
            "invalid revision label"
        );
        let mut pids = BTreeSet::new();
        for p in &self.processes {
            ensure!(
                (1..=i32::MAX as u32).contains(&p.pid) && pids.insert(p.pid),
                "duplicate or invalid process ID"
            );
            ensure!(
                p.sha256.len() == 64
                    && p.sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "expected lowercase executable SHA-256"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub version: u8,
    pub hz: u64,
    pub processes: Vec<Process>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    pub identity: Identity,
    pub sockets: Vec<u64>,
    pub user_ticks: u64,
    pub system_ticks: u64,
    pub tasks: Vec<Task>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub pid: u32,
    pub start_ticks: u64,
    pub device: u64,
    pub inode: u64,
    pub sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub tid: u32,
    pub start_ticks: u64,
    pub cpus: String,
    pub voluntary: u64,
    pub involuntary: u64,
}

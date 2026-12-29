//! Deterministic source archive from an exact upstream Git tree.
use crate::state::*;
use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Read, path::Path, process::Command};
const PIN: &str = "09947706ae83c5ac2abce1e4ee9b9361e810a680";
const APP: &str = "experiments/http/src/application.rs";
pub const FROZEN: [&str; 7] = [
    "bundle.tar.gz",
    "adapter.patch",
    "sources.json",
    "build.log",
    "driver-linux",
    "unslow-http",
    "build.json",
];
type Sources = BTreeMap<String, Vec<u8>>;

pub fn driver() -> Sources {
    let mut files = Sources::new();
    macro_rules! include { ($($path:literal),*)=>{$(files.insert($path.into(),include_bytes!(concat!("../bench/",$path)).to_vec());)*}; }
    include!(
        "Cargo.toml",
        "Cargo.lock",
        "src/main.rs",
        "src/trace.rs",
        "src/arrivals.rs",
        "src/diagnose.rs",
        "src/http.rs",
        "src/plan.rs",
        "src/payload.rs",
        "src/bin/bootstrap.rs",
        "src/bin/worker/mod.rs",
        "src/bin/crush-guest.rs",
        "src/lib.rs",
        "src/measurement.rs",
        "src/procfs.rs",
        "src/host.rs",
        "src/attach.rs",
        "src/bin/crush-observer.rs",
        "src/link.rs",
        "src/bin/guest/mod.rs",
        "src/bin/guest/process.rs",
        "src/bin/guest/tests.rs",
        "profiles/steady.json",
        "profiles/mixed.json",
        "profiles/http.json"
    );
    files
}

pub fn pack(files: &Sources) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o600);
        h.set_size(body.len() as u64);
        h.set_cksum();
        archive.append_data(&mut h, name, body.as_slice())?;
    }
    Ok(archive.into_inner()?.finish()?)
}

pub fn stage(repo: &Path, root: &Path) -> Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "archive",
            PIN,
            "Cargo.toml",
            "Cargo.lock",
            "src",
            "examples",
            "experiments/http/src",
            "experiments/http/Cargo.toml",
            "experiments/http/Cargo.lock",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "missing pinned Unslow revision {PIN}"
    );
    let mut files = driver();
    let mut tree = tar::Archive::new(output.stdout.as_slice());
    for entry in tree.entries()? {
        let mut file = entry?;
        if !file.header().entry_type().is_file() {
            continue;
        }
        let name = format!("unslow/{}", file.path()?.to_str().context("source path")?);
        let mut data = vec![];
        file.read_to_end(&mut data)?;
        files.insert(name, data);
    }
    let app = files
        .get_mut(&format!("unslow/{APP}"))
        .context("missing fixture")?;
    let src = std::str::from_utf8(app)?;
    let mut adapted = src.to_owned();
    for (from, to) in [
        (
            r#"TcpListener::bind(("127.0.0.1", 0))"#,
            r#"TcpListener::bind(std::env::var("CRUSH_BIND").expect("private listen address"))"#,
        ),
        (
            r#"TcpStream::connect(("127.0.0.1", port))"#,
            r#"TcpStream::connect((std::env::var("CRUSH_PRICE_IP").expect("off-host catalog"), port))"#,
        ),
        (
            "let stream=accepted.unwrap().0;",
            r#"let (stream,peer)=accepted.unwrap();
                let allowed=std::env::var("CRUSH_PEER").expect("expected client");
                assert!(allowed == "vpc-lambda" || peer.ip().to_string() == allowed);
                eprintln!("PEER {peer}");"#,
        ),
    ] {
        ensure!(
            adapted.matches(from).count() == 1,
            "unexpected fixture source"
        );
        adapted = adapted.replace(from, to);
    }
    let patch = similar::TextDiff::from_lines(src, &adapted)
        .unified_diff()
        .header(&format!("a/{APP}"), &format!("b/{APP}"))
        .to_string();
    atomic(&root.join("adapter.patch"), patch.as_bytes(), true)?;
    *app = adapted.into_bytes();
    let hashes = files
        .iter()
        .map(|(k, v)| (k, format!("{:x}", Sha256::digest(v))))
        .collect::<BTreeMap<_, _>>();
    atomic(&root.join("bundle.tar.gz"), &pack(&files)?, true)?;
    atomic(
        &root.join("sources.json"),
        &serde_json::to_vec_pretty(&json!({"unslow":PIN,"sources":hashes}))?,
        true,
    )
}
pub fn freeze(root: &Path) -> Result<Value> {
    let build = load(root.join("build.json"))?;
    let mut hashes = json!({});
    for item in FROZEN {
        hashes[item] = json!(sha(root.join(item))?);
    }
    ensure!(
        hashes["driver-linux"] == build["driver_hash"]
            && hashes["unslow-http"] == build["server_hash"],
        "binary mismatch"
    );
    Ok(hashes)
}
pub fn reuse(previous: &Path, stage: &Path, current: &Path) -> Result<()> {
    let grant = load(current.join("grant.json"))?;
    for path in ["grant.json", "fleet.json"] {
        if previous.join(path).exists() {
            let old = load(previous.join(path))?;
            ensure!(
                old["allocationId"] != grant["allocationId"]
                    && old["allocation"] != grant["allocationId"],
                "reused allocation"
            );
        }
    }
    let hashes = load(previous.join("frozen.json"))?;
    ensure!(freeze(previous)? == hashes, "changed frozen inputs");
    for item in FROZEN {
        ensure!(!stage.join(item).exists(), "previous build files exist");
        fs::copy(previous.join(item), stage.join(item))?;
    }
    ensure!(freeze(stage)? == hashes, "copied artifacts changed");
    save(stage.join("frozen.json"), &hashes)
}

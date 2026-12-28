//! Shared journal, fixture and reservation invariants.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
pub fn load(path: impl AsRef<Path>) -> Result<Value> {
    let path = path.as_ref();
    serde_json::from_slice(&fs::read(path).with_context(|| format!("read {}", path.display()))?)
        .with_context(|| format!("parse {}", path.display()))
}
pub fn text(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .context("missing nonempty string")
}
pub fn num(v: &Value) -> Result<f64> {
    v.as_f64().context("expected a number")
}
pub fn uint(v: &Value) -> Result<u64> {
    v.as_u64().context("expected unsigned integer")
}
pub fn list(v: &Value) -> Result<&[Value]> {
    Ok(v.as_array().context("expected array")?)
}
pub fn sha(path: impl AsRef<Path>) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}
pub fn digest(v: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(v).expect("JSON value"))
    )
}
pub fn atomic(path: &Path, bytes: &[u8], exclusive: bool) -> Result<()> {
    let dir = path.parent().context("missing parent")?;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    if exclusive {
        f.persist_noclobber(path)?;
    } else {
        f.persist(path)?;
    }
    #[cfg(unix)]
    fs::File::open(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })?
    .sync_all()?;
    Ok(())
}
pub fn save(path: impl AsRef<Path>, v: &Value) -> Result<()> {
    atomic(path.as_ref(), &serde_json::to_vec_pretty(v)?, false)
}
pub fn claim(root: &Path) -> Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".controller.lock"))?;
    lock.try_lock().context("state directory already in use")?;
    Ok(lock)
}
pub fn jobs(name: &str) -> Result<Vec<Value>> {
    let spec: Value = serde_json::from_str(include_str!("studies.json"))?;
    let base: Value = serde_json::from_str(crate::profile("steady")?)?;
    let mut rows = vec![];
    for entry in list(&spec["panels"][name]).context("unknown study panel")? {
        let mut row = spec["variants"][uint(&entry[0])? as usize].clone();
        let mut route = row.as_object_mut().unwrap().remove("route").unwrap();
        if route["path"] == "/echo" {
            let bytes = uint(&route["bytes"])?;
            let body: String = (0..bytes).map(|i| (33 + (i % 94) as u8) as char).collect();
            route = json!({"path":"/echo","request":body,"response":body});
        } else {
            route["request"] = base["routes"][0]["request"].clone();
            route["response"] = base["routes"][0]["response"].clone();
        }
        row["profile"]["routes"] = json!([route]);
        row["block"] = entry[1].clone();
        row["slot"] = entry[2].clone();
        row["id"] = json!(format!(
            "{}-{:02}-{}-{}",
            text(&row["series"])?,
            uint(&entry[1])?,
            uint(&entry[2])?,
            text(&row["arm"])?
        ));
        rows.push(row);
    }
    ensure!(
        digest(&json!(rows)) == crate::catalog()[name].sha256,
        "fixture drift in {name}"
    );
    Ok(rows)
}

pub fn deadline(data: &Value, grant: &Value, pool: Option<&str>) -> Result<f64> {
    let expected = data["slot_pool"]
        .as_str()
        .or(pool)
        .context("legacy reservation requires --config")?;
    ensure!(
        grant["resourceId"] == expected
            && grant["outcome"] == "granted"
            && grant["units"] == 2
            && text(&grant["allocationId"])? == text(&data["allocation"])?,
        "reservation mismatch"
    );
    let mut expiry = uint(&grant["expiresAt"])?;
    for value in [grant.get("deadlineAt"), data.get("grant_expires_ms")]
        .into_iter()
        .flatten()
    {
        expiry = expiry.min(uint(value)?);
    }
    Ok(expiry as f64 / 1000.)
}
pub fn window(root: &Path, data: &Value, pool: &str, required: f64) -> Result<()> {
    let grant = load(root.join("grant.json"))?;
    ensure!(
        grant["resourceId"] == pool
            && data["clean"] != true
            && now() + required
                < (num(&data["started"])? + 3180.).min(deadline(data, &grant, Some(pool))? - 180.),
        "reserved teardown window or invalid grant"
    );
    Ok(())
}
pub fn placement(hosts: &Value) -> Result<()> {
    let a = &hosts["server"];
    let b = &hosts["driver"];
    for k in ["id", "ip", "volume", "token"] {
        ensure!(text(&a[k])? != text(&b[k])?, "shared {k}");
    }
    for k in ["vpc", "subnet", "az", "base"] {
        ensure!(text(&a[k])? == text(&b[k])?, "different {k}");
    }
    for h in [a, b] {
        ensure!(
            text(&h["ip"])?.parse::<std::net::Ipv4Addr>()?.is_private(),
            "expected private guest IP"
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned() {
        for name in crate::catalog().keys() {
            jobs(name).unwrap();
        }
    }
    #[test]
    fn exclusive() -> Result<()> {
        let root = tempfile::tempdir()?;
        let _guard = claim(root.path())?;
        ensure!(claim(root.path()).is_err());
        let path = root.path().join("fleet.json");
        atomic(&path, b"1", true)?;
        ensure!(atomic(&path, b"2", true).is_err());
        assert_eq!(load(path)?, 1);
        Ok(())
    }
}

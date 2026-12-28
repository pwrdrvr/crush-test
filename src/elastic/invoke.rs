//! RequestResponse invokes can outlive the control-plane timeout. Never retry a burst.
use crate::{
    cloud::Client,
    state::{atomic, load, save, text, uint},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, task::JoinSet, time::timeout};

fn command(profile: &str, region: &str, function: &str, event: &Value, path: &Path) -> Command {
    let mut cmd = Command::new("aws");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .env("AWS_PROFILE", profile)
        .env("AWS_PAGER", "")
        .env("AWS_CLI_AUTO_PROMPT", "off")
        .env("AWS_MAX_ATTEMPTS", "1")
        .args([
            "--profile",
            profile,
            "--output",
            "json",
            "--no-cli-pager",
            "--region",
            region,
            "lambda",
            "invoke",
            "--function-name",
            function,
            "--invocation-type",
            "RequestResponse",
            "--cli-read-timeout",
            "115",
            "--cli-binary-format",
            "raw-in-base64-out",
            "--payload",
            &event.to_string(),
        ])
        .arg(path);
    cmd
}

fn record(dir: &Path, event: &Value, meta: &Value, mut reply: Value) -> Result<()> {
    let worker = uint(&event["worker"])?;
    ensure!(
        meta["StatusCode"] == 200 && meta.get("FunctionError").is_none(),
        "worker {worker} failed"
    );
    ensure!(
        reply["worker"] == worker && reply["trial"] == text(&event["trial"])?,
        "wrong Lambda result"
    );
    let encoded = reply
        .as_object_mut()
        .and_then(|r| r.remove("trace"))
        .context("missing trace")?;
    let raw = STANDARD.decode(text(&encoded)?)?;
    ensure!(
        reply["sha256"] == format!("{:x}", Sha256::digest(&raw)),
        "trace checksum"
    );
    atomic(&dir.join(format!("worker{worker}.gz")), &raw, true)?;
    save(dir.join(format!("worker{worker}.json")), &reply)
}

pub(super) async fn fanout(
    client: &Client,
    dir: &Path,
    sources: &[Value],
    plan: &Value,
    profile: &Value,
) -> Result<()> {
    let count = uint(&plan["count"])? as usize;
    let functions = sources
        .iter()
        .map(|s| text(&s["Function"]))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        !functions.is_empty() && (functions.len()..=16).contains(&count),
        "worker count"
    );
    let aws_profile = client.profile()?;
    let region = &client.cfg()?.region;
    // Finish every fallible local setup step before dispatching the first worker.
    let mut jobs = Vec::new();
    for i in 0..count {
        let event =
            json!({"worker":i,"start_ms":plan["start_ms"],"profile":profile,"trial":plan["trial"]});
        let reply = tempfile::NamedTempFile::new_in(dir)?;
        let mut cmd = command(
            aws_profile,
            region,
            functions[i % functions.len()],
            &event,
            reply.path(),
        );
        let folder = dir.to_owned();
        jobs.push(async move {
            let output = timeout(Duration::from_secs(125), cmd.output())
                .await
                .context("Lambda invocation timed out")??;
            ensure!(output.status.success(), "Lambda invocation failed");
            record(
                &folder,
                &event,
                &serde_json::from_slice(&output.stdout)?,
                load(reply.path())?,
            )
        });
    }
    let mut pending = JoinSet::new();
    for job in jobs {
        pending.spawn(job);
    }
    // A sibling may still be draining the fixture after another invocation fails.
    let mut result = Ok(());
    while let Some(response) = pending.join_next().await {
        result = result.and(response.map_err(anyhow::Error::from).and_then(|r| r));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_attempt_and_bounded_wait() {
        let cmd = command("example", "region", "worker", &json!({}), Path::new("out"));
        let process = cmd.as_std();
        let args = process
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>();
        assert!(args.windows(2).any(|a| a == ["--profile", "example"]));
        assert!(args.windows(2).any(|a| a == ["--region", "region"]));
        assert!(args.windows(2).any(|a| a == ["--cli-read-timeout", "115"]));
        assert!(
            process
                .get_envs()
                .any(|(k, v)| k == "AWS_MAX_ATTEMPTS" && v == Some("1".as_ref()))
        );
    }
    #[test]
    fn only_save_verified_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        let event = json!({"trial":"elastic-example","worker":3});
        let meta = json!({"StatusCode":200});
        let mut reply = event.clone();
        reply["sha256"] = json!(format!("{:x}", Sha256::digest(b"trace")));
        reply["trace"] = json!(STANDARD.encode("trace"));
        for (field, bad) in [
            ("trial", json!("other")),
            ("worker", json!(0)),
            ("trace", json!("AAAA")),
        ] {
            let mut altered = reply.clone();
            altered[field] = bad;
            assert!(record(path, &event, &meta, altered).is_err());
        }
        assert!(
            record(
                path,
                &event,
                &json!({"StatusCode":200,"FunctionError":"Unhandled"}),
                reply.clone()
            )
            .is_err()
        );
        assert!(path.read_dir()?.next().is_none());
        record(path, &event, &meta, reply)?;
        assert_eq!(std::fs::read(path.join("worker3.gz"))?, b"trace");
        assert!(load(path.join("worker3.json"))?.get("trace").is_none());
        Ok(())
    }
}

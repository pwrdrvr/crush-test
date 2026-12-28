//! Short-lived regional checkpoints. Only a single signed PUT leaves the controller.
use crate::{cloud::Client, remote::Remote, state};
use anyhow::{Context, Result, ensure};
use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{
        PercentEncodingMode, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
        UriPathNormalizationMode, sign,
    },
    sign::v4,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use uuid::Uuid;

// Disable curlrc, redirects (default), URL globbing and diagnostics. No URL in argv.
const PUT: &str = r#"status=$(curl --disable --silent --fail --globoff --proto '=https' --max-time 60 --output /dev/null --write-out '%{http_code}' --config -) && test "$status" = 200"#;

pub struct Bucket {
    name: String,
    log: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Transfer {
    bucket: String,
    key: String,
    bytes: u64,
    sha256: String,
}

fn checksum(sha: &str) -> Result<String> {
    ensure!(
        sha.len() == 64
            && sha
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid checkpoint SHA-256"
    );
    let mut digest = [0; 32];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sha[i * 2..i * 2 + 2], 16)?;
    }
    Ok(STANDARD.encode(digest))
}

async fn credentials(client: &Client) -> Result<Credentials> {
    let data = client
        .aws("configure", "export-credentials", &["--format", "process"])
        .await?;
    let token = match &data["SessionToken"] {
        Value::Null => None,
        v => Some(state::text(v)?.to_owned()),
    };
    Ok(Credentials::new(
        state::text(&data["AccessKeyId"])?,
        state::text(&data["SecretAccessKey"])?,
        token,
        None,
        "aws-cli",
    ))
}

impl Transfer {
    fn curl_config(&self, src: &str, region: &str, creds: Credentials) -> Result<String> {
        ensure!(
            !matches!(src, "" | "-" | ".")
                && !src.contains(['"', '\\'])
                && !src.contains(char::is_control),
            "invalid checkpoint source"
        );
        let domain = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        let endpoint = format!("https://{}.s3.{region}.{domain}/{}", self.bucket, self.key);
        let size = self.bytes.to_string();
        let digest = checksum(&self.sha256)?;
        let headers = [
            ("content-length", size.as_str()),
            ("if-none-match", "*"),
            ("x-amz-checksum-sha256", digest.as_str()),
            ("x-amz-server-side-encryption", "AES256"),
        ];
        let identity = creds.into();
        let mut settings = SigningSettings::default();
        settings.signature_location = SignatureLocation::QueryParams;
        settings.expires_in = Some(Duration::from_secs(180));
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()?
            .into();
        let request = SignableRequest::new(
            "PUT",
            &endpoint,
            headers.into_iter(),
            SignableBody::UnsignedPayload,
        )?;
        let (instructions, _) = sign(request, &params)?.into_parts();
        let mut http = http::Request::put(endpoint).body(())?;
        instructions.apply_to_request_http1x(&mut http);
        let mut config = format!("url = \"{}\"\nupload-file = \"{src}\"\n", http.uri());
        for (name, value) in headers {
            config.push_str(&format!("header = \"{name}: {value}\"\n"));
        }
        Ok(config)
    }
}

impl Bucket {
    pub async fn open(client: &Client, folder: &Path) -> Result<Self> {
        let region = &client.cfg()?.region;
        client.partition().await?;
        let bucket = Self {
            name: format!("crush-checkpoint-{}", Uuid::new_v4().simple()),
            log: folder.join("storage.json"),
        };
        state::atomic(
            &bucket.log,
            &serde_json::to_vec(&json!({"bucket":bucket.name,"closed":false}))?,
            true,
        )?;
        let location = format!("LocationConstraint={region}");
        let mut args = vec![
            "--bucket",
            &bucket.name,
            "--object-ownership",
            "BucketOwnerEnforced",
        ];
        if region != "us-east-1" {
            args.extend(["--create-bucket-configuration", &location]);
        }
        client.aws("s3api", "create-bucket", &args).await?;
        if let Err(error) = bucket.configure(client).await {
            bucket
                .close(client)
                .await
                .context("checkpoint setup and cleanup failed")?;
            return Err(error);
        }
        Ok(bucket)
    }

    async fn s3(&self, client: &Client, op: &str, args: &[&str]) -> Result<Value> {
        let mut params = vec![
            "--bucket",
            &self.name,
            "--expected-bucket-owner",
            &client.cfg()?.account_id,
        ];
        params.extend_from_slice(args);
        client.aws("s3api", op, &params).await
    }

    async fn configure(&self, client: &Client) -> Result<()> {
        self.s3(client, "put-public-access-block", &[
            "--public-access-block-configuration",
            "BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true",
        ]).await?;
        self.s3(client, "put-bucket-lifecycle-configuration", &[
            "--lifecycle-configuration",
            r#"{"Rules":[{"ID":"expire","Status":"Enabled","Filter":{"Prefix":""},"Expiration":{"Days":1}}]}"#,
        ]).await?;
        Ok(())
    }

    pub async fn close(&self, client: &Client) -> Result<()> {
        let record = state::load(&self.log)?;
        ensure!(record["bucket"] == self.name, "checkpoint bucket mismatch");
        if record["closed"] == true {
            return Ok(());
        }
        // S3 refuses to remove a nonempty bucket. Never force-delete pending data.
        self.s3(client, "delete-bucket", &[]).await?;
        state::save(&self.log, &json!({"bucket": self.name, "closed": true}))
    }

    pub async fn save(
        &self,
        client: &Client,
        driver: &Remote<'_>,
        src: &str,
        destination: &Path,
        size: u64,
        sha: &str,
    ) -> Result<f64> {
        let transfer = Transfer {
            bucket: self.name.clone(),
            key: format!("{}.gz", Uuid::new_v4().simple()),
            bytes: size,
            sha256: sha.to_owned(),
        };
        let config =
            transfer.curl_config(src, &client.cfg()?.region, credentials(client).await?)?;
        state::atomic(
            &destination.with_added_extension("transfer.json"),
            &serde_json::to_vec(&transfer)?,
            true,
        )?;
        driver
            .input(PUT, config.as_bytes(), 95)
            .await
            .map_err(|_| anyhow::anyhow!("checkpoint upload failed"))?;
        let uploaded = state::now();
        self.fetch(client, destination, &transfer).await?;
        Ok(uploaded)
    }

    async fn fetch(&self, client: &Client, destination: &Path, transfer: &Transfer) -> Result<()> {
        let digest = checksum(&transfer.sha256)?;
        let dir = destination
            .parent()
            .context("missing checkpoint directory")?;
        let part = tempfile::NamedTempFile::new_in(dir)?;
        let object = self
            .s3(
                client,
                "get-object",
                &[
                    "--key",
                    &transfer.key,
                    "--checksum-mode",
                    "ENABLED",
                    part.path().to_str().context("invalid checkpoint path")?,
                ],
            )
            .await?;
        ensure!(
            object["ContentLength"] == transfer.bytes && object["ChecksumSHA256"] == digest,
            "invalid checkpoint object"
        );
        let etag = state::text(&object["ETag"])?;
        ensure!(etag != "*", "invalid checkpoint ETag");
        let verify = |path: &Path| -> Result<()> {
            let meta = fs::symlink_metadata(path)?;
            ensure!(
                meta.is_file()
                    && meta.len() == transfer.bytes
                    && state::sha(path)? == transfer.sha256,
                "checkpoint mismatch"
            );
            fs::File::open(path)?.sync_all()?;
            Ok(())
        };
        verify(part.path())?;
        if destination.try_exists()? {
            verify(destination)?;
        } else {
            part.persist_noclobber(destination)?;
        }
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        self.s3(
            client,
            "delete-object",
            &["--key", &transfer.key, "--if-match", etag],
        )
        .await?;
        Ok(())
    }

    fn journals(&self, folder: &Path) -> Result<HashMap<String, (PathBuf, Transfer)>> {
        let mut pending = HashMap::new();
        let mut add = |destination: PathBuf| -> Result<()> {
            let journal = destination.with_added_extension("transfer.json");
            if journal.try_exists()? {
                ensure!(
                    fs::symlink_metadata(&journal)?.is_file(),
                    "invalid transfer journal"
                );
                let data: Transfer = serde_json::from_slice(&fs::read(journal)?)?;
                ensure!(
                    data.bucket == self.name
                        && data.key.starts_with(|c: char| c.is_ascii_alphanumeric())
                        && data
                            .key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && pending
                            .insert(data.key.clone(), (destination, data))
                            .is_none(),
                    "bucket or key mismatch"
                );
            }
            Ok(())
        };
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                add(entry.path().join("events.gz"))?;
            }
        }
        // The original transport probe used one flat transfer journal.
        if folder.file_name().is_some_and(|name| name == "transport") {
            add(folder.join("copy.gz"))?;
        }
        Ok(pending)
    }
}

/// Restore interrupted uploads without certifying any trial or panel.
pub async fn recover(client: &Client, folder: &Path) -> Result<()> {
    let log = folder.join("storage.json");
    let record = state::load(&log)?;
    let name = state::text(&record["bucket"])?;
    ensure!(
        record["closed"] == false
            && name
                .strip_prefix("crush-checkpoint-")
                .is_some_and(|s| s.len() == 32
                    && s.bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())),
        "closed or unrecognized bucket"
    );
    let bucket = Bucket {
        name: name.to_owned(),
        log,
    };
    let mut pending = bucket.journals(folder)?;
    client.cfg()?;
    client.partition().await?;
    let listing = bucket
        .s3(client, "list-objects-v2", &["--no-paginate"])
        .await?;
    ensure!(
        listing["IsTruncated"] == false,
        "incomplete listing, preserving bucket"
    );
    // A missing object can already have been retrieved. Reject unknown objects
    // and size mismatches across the entire listing before removing any of them.
    let mut restore = Vec::new();
    if let Some(contents) = listing.get("Contents") {
        for object in state::list(contents)? {
            let key = state::text(&object["Key"])?;
            let (path, data) = pending
                .remove(key)
                .context("unrecognized object, preserving bucket")?;
            ensure!(object["Size"] == data.bytes, "checkpoint size mismatch");
            checksum(&data.sha256)?;
            restore.push((path, data));
        }
    }
    for (path, data) in restore {
        bucket.fetch(client, &path, &data).await?;
    }
    bucket.close(client).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn guest_put_uses_stdin_and_requires_http_200() -> Result<()> {
        use std::{
            io::Write,
            os::unix::fs::PermissionsExt,
            process::{Command, Stdio},
        };

        let tmp = tempfile::tempdir()?;
        let curl = tmp.path().join("curl");
        fs::write(
            &curl,
            r#"#!/bin/sh
set -eu
[ "$1" = --disable ] || exit 1
case "$*" in *example.invalid*) exit 1;; *"--config -") ;; *) exit 1;; esac
read -r line
[ "$line" = 'url = "https://example.invalid/signed"' ] || exit 1
printf '%s' "$STATUS"
exit "$EXIT"
"#,
        )?;
        fs::set_permissions(curl, fs::Permissions::from_mode(0o700))?;
        for (status, exit, success) in
            [("200", "0", true), ("307", "0", false), ("200", "1", false)]
        {
            let mut child = Command::new("/bin/sh")
                .env_clear()
                .env("PATH", tmp.path())
                .env("STATUS", status)
                .env("EXIT", exit)
                .args(["-c", PUT])
                .stdin(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"url = \"https://example.invalid/signed\"\n")?;
            assert_eq!(child.wait()?.success(), success);
        }
        Ok(())
    }

    #[test]
    fn presigned_put_binds_the_file_and_required_headers() -> Result<()> {
        let transfer = Transfer {
            bucket: "example".into(),
            key: "file.gz".into(),
            bytes: 42,
            sha256: "00".repeat(32),
        };
        let creds = Credentials::new(
            "example",
            "private-key",
            Some("session/+token".into()),
            None,
            "test",
        );
        let config = transfer.curl_config("runs/events.gz", "us-west-1", creds.clone())?;
        assert!(config.starts_with("url = \"https://example.s3.us-west-1.amazonaws.com/file.gz?"));
        assert!(config.contains("X-Amz-Expires=180"));
        assert!(config.contains("X-Amz-Security-Token=session%2F%2Btoken"));
        assert!(config.contains("X-Amz-SignedHeaders=content-length%3Bhost%3Bif-none-match%3Bx-amz-checksum-sha256%3Bx-amz-server-side-encryption"));
        assert!(config.contains("X-Amz-Signature="));
        assert!(!config.contains("private-key"));
        assert!(config.contains("upload-file = \"runs/events.gz\""));
        assert!(config.contains("content-length: 42"));
        assert!(config.contains("if-none-match: *"));
        assert!(
            config.contains("x-amz-checksum-sha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        );
        assert!(config.contains("x-amz-server-side-encryption: AES256"));
        assert!(PUT.contains("--config -") && !PUT.contains("https://"));
        for path in ["-", ".", "a\nurl = bad", "a\"b", "a\\b"] {
            assert!(
                transfer
                    .curl_config(path, "us-west-1", creds.clone())
                    .is_err()
            );
        }
        assert!(checksum(&"xx".repeat(32)).is_err());
        assert!(checksum("00").is_err());
        Ok(())
    }
}

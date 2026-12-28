//! Exercise the AWS CLI boundary in a child process with only a fake aws on PATH.
#![cfg(unix)]
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use crush_test::{
    checkpoint::{Bucket, recover},
    cloud::Client,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const AWS: &str = r#"#!/bin/sh
set -eu
[ "$2" = "selected" ] && [ "$7" = "us-west-1" ] || exit 1
op=$9
shift 9
echo "$op" >> calls
case "$op" in
    get-caller-identity) echo '{"Account":"ACCOUNT","Arn":"arn:aws:iam::ACCOUNT:user/example"}'; exit 0;;
    create-bucket)
        [ -s transport/storage.json ]
        [ "$4" = BucketOwnerEnforced ]
        [ "$6" = LocationConstraint=us-west-1 ]
        exit 0;;
esac
[ "$1" = --bucket ] && [ "$3" = --expected-bucket-owner ] && [ "$4" = ACCOUNT ] || exit 1
shift 4
case "$op" in
    put-public-access-block) [ "$1" = --public-access-block-configuration ];;
    put-bucket-lifecycle-configuration) [ ! -f fail-setup ] && [ "$1" = --lifecycle-configuration ];;
    list-objects-v2) [ "$1" = --no-paginate ]; read -r listing < listing; echo "$listing";;
    get-object)
        [ "$3" = --checksum-mode ] && [ "$4" = ENABLED ] || exit 1
        if [ -f corrupt ]; then printf oops; else printf data; fi > "$5"
        echo '{"ContentLength":4,"ChecksumSHA256":"CHECKSUM","ETag":"tag"}';;
    delete-object)
        [ "$3" = --if-match ] && [ "$4" = tag ] || exit 1
        case "$2" in
            flat) [ -s transport/copy.gz ];;
            nested) [ -s transport/probe-1/events.gz ];;
            *) exit 1;;
        esac;;
    delete-bucket) [ ! -f nonempty ];;
    *) exit 1;;
esac
"#;

#[tokio::test]
async fn checkpoint_recovery() -> Result<()> {
    if env::var_os("CHECKPOINT_FAKE_CLI").is_none() {
        let tmp = tempfile::tempdir()?;
        let account = "0".repeat(12);
        let aws = tmp.path().join("aws");
        fs::write(
            &aws,
            AWS.replace("ACCOUNT", &account)
                .replace("CHECKSUM", &STANDARD.encode(Sha256::digest(b"data"))),
        )?;
        fs::set_permissions(aws, fs::Permissions::from_mode(0o700))?;
        let config = tmp.path().join("config.toml");
        fs::write(
            &config,
            format!(
                r#"
profile = "example"
region = "us-west-1"
account_id = "{account}"
zone = "us-west-1a"
vpc = "vpc-example"
subnet = "subnet-example"
"#
            ),
        )?;
        fs::set_permissions(config, fs::Permissions::from_mode(0o600))?;
        let status = Command::new(env::current_exe()?)
            .current_dir(tmp.path())
            .env_clear()
            .env("PATH", tmp.path())
            .env("CHECKPOINT_FAKE_CLI", "1")
            .args(["--exact", "checkpoint_recovery", "--nocapture"])
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    let client = Client::load(Some("./config.toml"), Some("selected".into()))?;
    let folder = Path::new("transport");
    fs::create_dir_all(folder.join("probe-1"))?;
    let log = folder.join("storage.json");
    let storage = || -> Result<Value> { Ok(serde_json::from_slice(&fs::read(&log)?)?) };
    fs::write("fail-setup", "")?;
    assert!(Bucket::open(&client, folder).await.is_err());
    assert_eq!(storage()?["closed"], true);
    fs::remove_file("fail-setup")?;
    fs::remove_file(&log)?;

    let bucket = Bucket::open(&client, folder).await?;
    fs::write("nonempty", "")?;
    assert!(bucket.close(&client).await.is_err());
    assert_eq!(storage()?["closed"], false);
    fs::remove_file("nonempty")?;
    let flat = folder.join("copy.gz");
    let nested = folder.join("probe-1/events.gz");
    let journal = |path: &Path, key: &str| -> Result<()> {
        let transfer = json!({
            "bucket":storage()?["bucket"], "key":key, "bytes":4,
            "sha256":format!("{:x}",Sha256::digest(b"data"))
        });
        fs::write(
            path.with_added_extension("transfer.json"),
            transfer.to_string(),
        )?;
        Ok(())
    };
    journal(&flat, "flat")?;
    journal(&nested, "flat")?;
    assert!(recover(&client, folder).await.is_err());
    journal(&nested, "nested")?;
    let first = json!({"Key":"flat","Size":4});
    let second = json!({"Key":"nested","Size":4});
    for listing in [
        json!({"IsTruncated":true,"Contents":[first]}),
        json!({"IsTruncated":false,"Contents":[first,{"Key":"unknown","Size":4}]}),
        json!({"IsTruncated":false,"Contents":[first,{"Key":"nested","Size":5}]}),
    ] {
        fs::write("listing", format!("{listing}\n"))?;
        assert!(recover(&client, folder).await.is_err());
    }
    assert!(!fs::read_to_string("calls")?.contains("get-object"));
    let listing = json!({"IsTruncated":false,"Contents":[first,second]});
    fs::write("listing", format!("{listing}\n"))?;
    fs::write("corrupt", "")?;
    assert!(recover(&client, folder).await.is_err());
    assert!(!flat.exists());
    fs::remove_file("corrupt")?;
    fs::write(&flat, b"oops")?;
    assert!(recover(&client, folder).await.is_err());
    assert_eq!(fs::read(&flat)?, b"oops");
    assert!(!fs::read_to_string("calls")?.contains("delete-object"));
    assert_eq!(storage()?["closed"], false);
    fs::write(&flat, b"data")?;
    recover(&client, folder).await?;
    assert_eq!(fs::read(&flat)?, b"data");
    assert_eq!(fs::read(&nested)?, b"data");
    assert_eq!(storage()?["closed"], true);
    assert!(
        fs::read_to_string("calls")?
            .ends_with("get-object\ndelete-object\nget-object\ndelete-object\ndelete-bucket\n")
    );
    assert!(recover(&client, folder).await.is_err());
    Ok(())
}

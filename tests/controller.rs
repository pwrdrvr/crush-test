use crush_test::{bundle, state::*};
use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn a_plan_does_not_need_a_launcher_or_create_state() {
    let scratch = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_crush-test"))
        .env_clear()
        .current_dir(scratch.path())
        .args(["suite", "unused", "quick", "--plan", "--compare-lambda"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(data["trials"], 32);
    assert_eq!(data["elastic_trials"], 4);
    assert!(!scratch.path().join("unused").exists());
}

#[test]
fn bundled_rust_sources_are_complete_and_stable() {
    let inputs = bundle::driver();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("bench");
    let mut pending = vec![root.join("src")];
    while let Some(dir) = pending.pop() {
        for item in fs::read_dir(dir).unwrap() {
            let file = item.unwrap().path();
            if file.is_dir() {
                pending.push(file);
            } else if file.extension().is_some_and(|ext| ext == "rs") {
                let key = file
                    .strip_prefix(&root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                assert_eq!(inputs.get(&key), Some(&fs::read(&file).unwrap()), "{key}");
            }
        }
    }
    assert_eq!(
        bundle::pack(&inputs).unwrap(),
        bundle::pack(&inputs).unwrap()
    );
}

#[test]
fn frozen_inputs_require_a_fresh_allocation_and_matching_digests() {
    let old = tempfile::tempdir().unwrap();
    let current = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let grant = json!({"allocationId":"one"});
    save(old.path().join("grant.json"), &grant).unwrap();
    save(current.path().join("grant.json"), &grant).unwrap();
    for file in bundle::FROZEN {
        fs::write(old.path().join(file), file).unwrap();
    }
    save(
        old.path().join("build.json"),
        &json!({
            "driver_hash":sha(old.path().join("driver-linux")).unwrap(),
            "server_hash":sha(old.path().join("unslow-http")).unwrap()
        }),
    )
    .unwrap();
    let hashes = bundle::freeze(old.path()).unwrap();
    save(old.path().join("frozen.json"), &hashes).unwrap();
    let copy = || bundle::reuse(old.path(), output.path(), current.path());
    assert!(copy().is_err());
    save(
        current.path().join("grant.json"),
        &json!({"allocationId":"two"}),
    )
    .unwrap();
    fs::write(old.path().join("build.log"), "tampered").unwrap();
    assert!(copy().is_err());
    fs::write(old.path().join("build.log"), "build.log").unwrap();
    copy().unwrap();
    assert_eq!(bundle::freeze(output.path()).unwrap(), hashes);
}

#[cfg(unix)]
#[test]
fn recover_partial_launch_verify_disks_and_keep_first_close() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = root.join("private.toml");
    let launcher = root.join("launcher");
    let account = "0".repeat(12);
    let path = root.join("fleet.json");
    fs::write(
        &config,
        format!(
            r#"profile="lab"
account_id="{account}"
zone="us-west-1a"
region="us-west-1"
vpc="vpc-demo"
subnet="subnet-demo"
fleet="example"
slot_pool="pair"
launcher="{}"
"#,
            launcher.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let mut fixture = json!({"account":account,"region":"us-west-1","fleet":"example","slot_pool":"pair","hosts":{
        "driver":{"base":"sg-base","name":"crush-driver","token":token},
        "server":{"base":"sg-base","name":"crush-server","terminated":1}
    }});
    let script = |file: &str, data: &str| {
        fs::write(root.join(file), data).unwrap();
        fs::set_permissions(root.join(file), fs::Permissions::from_mode(0o700)).unwrap();
    };
    script(
        "launcher",
        r#"#!/bin/sh
set -eu
[ "$AWS_REGION" = us-west-1 ] && [ "$AWS_DEFAULT_REGION" = us-west-1 ] && [ "$AWS_PROFILE" = lab ] || exit 3
[ -z "${AWS_ACCESS_KEY_ID:-}" ] || exit 4
case "$1" in
 down) [ "$4" = "$TOKEN" ] || exit 2; echo down > terminated ;;
 sg) echo sg-base ;;
 *) exit 11 ;;
esac
"#,
    );
    script("aws",&r#"#!/bin/sh
set -eu
echo "$9" >> log
case "$9" in
 get-caller-identity) echo '{"Account":"ACCOUNT","Arn":"arn:aws:iam::ACCOUNT:user/example"}' ;;
 describe-instances)
   state=running
   if [ -f terminated ]; then state=terminated; fi
   echo '{"Reservations":[{"Instances":[{"ClientToken":"'"$TOKEN"'","InstanceId":"i-driver","VpcId":"vpc-demo","State":{"Name":"'"$state"'"},"BlockDeviceMappings":[{"Ebs":{"VolumeId":"vol-driver"}}]}]}]}' ;;
 describe-volumes) echo '{"Volumes":[]}' ;;
 describe-security-groups)
   case "$*" in
   *--group-ids*) echo '{"SecurityGroups":[{"GroupId":"sg-base","VpcId":"vpc-demo","IpPermissions":[]}]}' ;;
   *) echo '{"SecurityGroups":[]}' ;;
   esac ;;
 *) exit 12 ;;
esac
"#.replace("ACCOUNT",&account));
    let down = || {
        Command::new(env!("CARGO_BIN_EXE_crush-test"))
            .env_clear()
            .current_dir(root)
            .env("PATH", root)
            .env("TOKEN", &token)
            .env("AWS_REGION", "wrong")
            .env("AWS_ACCESS_KEY_ID", "ignored")
            .arg("--config")
            .arg(&config)
            .args(["fleet", "down", "."])
            .output()
            .unwrap()
    };
    let guard = claim(root).unwrap();
    save(&path, &fixture).unwrap();
    assert!(!down().status.success());
    drop(guard);
    fixture["slot_pool"] = json!("wrong");
    save(&path, &fixture).unwrap();
    assert!(!down().status.success());
    assert!(!root.join("log").exists());
    fixture["slot_pool"] = json!("pair");
    save(&path, &fixture).unwrap();
    let partial = down();
    assert!(!partial.status.success());
    assert!(
        String::from_utf8_lossy(&partial.stderr).contains("disk witness"),
        "{partial:?}"
    );
    let mut partial = load(&path).unwrap();
    assert_eq!(partial["clean"], false);
    assert_eq!(partial["hosts"]["driver"]["volume"], "vol-driver");
    assert_eq!(partial["hosts"]["driver"]["disk_deleted"], true);
    partial["hosts"]["server"]["volume"] = json!("vol-server");
    save(&path, &partial).unwrap();
    assert!(down().status.success());
    let closed = load(&path).unwrap();
    assert_eq!(closed["clean"], true);
    assert!(down().status.success());
    assert_eq!(closed, load(path).unwrap());
    assert_eq!(
        fs::read_to_string(root.join("log"))
            .unwrap()
            .matches("describe-volumes")
            .count(),
        2
    );
}

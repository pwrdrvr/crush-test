//! Exercise the exact subprocess boundary using a disposable PATH and no AWS access.
#![cfg(unix)]
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn pinned_profile_and_region_and_redacted_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let aws = tmp.path().join("aws");
    let config = tmp.path().join("study.toml");
    let log = tmp.path().join("calls");
    let account = "0".repeat(12);
    let subnet = format!("subnet-{}", "b".repeat(8));
    let vpc = format!("vpc-{}", "a".repeat(8));
    let group = format!("sg-{}", "c".repeat(8));
    fs::write(
        &config,
        format!(
            r#"profile = "from-config"
region = "us-west-1"
account_id = "{account}"
zone = "us-west-1a"
vpc = "{vpc}"
subnet = "{subnet}"
stack = "study"
layer = "driver"
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&aws,r#"#!/bin/sh
set -eu
[ "$1" = --profile ] && [ "$2" = "$AWS_PROFILE" ] && [ "$2" = "selected" ] || exit 2
[ "$6" = --region ] && [ "$7" = "us-west-1" ] || exit 3
echo "$9" >> "$LOG"
case "$9" in
  get-caller-identity) echo '{"Account":"ACCOUNT","Arn":"arn:aws:iam::ACCOUNT:user/example"}';;
  describe-subnets) echo '{"Subnets":[{"OwnerId":"ACCOUNT","SubnetId":"SUBNET","VpcId":"VPC","State":"available","AvailabilityZone":"us-west-1a"}]}';;
  describe-stacks) echo '{"Stacks":[{"StackStatus":"UPDATE_ROLLBACK_COMPLETE","Tags":[{"Key":"Project","Value":"crush-test"}],"Outputs":[{"OutputKey":"Function","OutputValue":"study"},{"OutputKey":"WorkerGroup","OutputValue":"GROUP"}]}]}';;
  get-function-configuration) echo '{"FunctionName":"study","State":"Inactive","LastUpdateStatus":"Successful","Environment":{"Variables":{"CRUSH_TARGET":"","CRUSH_TRIAL":""}},"Runtime":"python3.13","Handler":"index.handler","Timeout":100,"Architectures":["x86_64"],"MemorySize":4096,"Layers":[{"Arn":"arn:aws:lambda:us-west-1:ACCOUNT:layer:driver:3"}],"VpcConfig":{"VpcId":"VPC","SubnetIds":["SUBNET"],"SecurityGroupIds":["GROUP"]}}';;
  describe-security-groups) echo '{"SecurityGroups":[{"GroupId":"GROUP","VpcId":"VPC","IpPermissions":[],"IpPermissionsEgress":[{"IpProtocol":"tcp","FromPort":1,"ToPort":1,"IpRanges":[{"CidrIp":"127.0.0.1/32"}],"Ipv6Ranges":[],"PrefixListIds":[],"UserIdGroupPairs":[]}]}]}';;
  get-layer-version-by-arn) echo '{"LayerVersionArn":"arn:aws:lambda:us-west-1:ACCOUNT:layer:driver:3","CompatibleArchitectures":["x86_64"],"CompatibleRuntimes":["python3.13"],"Content":{"CodeSha256":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}';;
  *) exit 4;;
esac
"#.replace("ACCOUNT",&account).replace("SUBNET",&subnet).replace("VPC",&vpc).replace("GROUP",&group)).unwrap();
    fs::set_permissions(&aws, fs::Permissions::from_mode(0o700)).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_crush-test"));
    c.env_clear()
        .env("PATH", tmp.path())
        .env("LOG", &log)
        .env("AWS_PROFILE", "inherited")
        .env("AWS_REGION", "us-east-1")
        .arg("--config")
        .arg(&config)
        .args(["pool", "status", "--aws-profile", "selected"]);
    let output = c.output().unwrap();
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ready"], false);
    assert_eq!(value["layer_version"], 3);
    assert_eq!(value["inactive_sources"], 1);
    assert_eq!(value["memory_matches_config"], true);
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 6);
    assert!(!value.to_string().contains("arn:"));

    let script = fs::read_to_string(&aws).unwrap();
    fs::write(&aws, script.replace("layer:driver:3", "layer:other:3")).unwrap();
    assert!(!c.output().unwrap().status.success());
    fs::write(&log, "").unwrap();
    fs::write(&aws, script.replace(&account, &"1".repeat(12))).unwrap();
    let bad = c.output().unwrap();
    assert!(!bad.status.success());
    assert_eq!(fs::read_to_string(&log).unwrap(), "get-caller-identity\n");
    fs::write(&aws, "#!/bin/sh\necho private-detail >&2\nexit 1\n").unwrap();
    let bad = c.output().unwrap();
    assert!(!bad.status.success());
    assert!(!String::from_utf8_lossy(&bad.stderr).contains("private-detail"));
    assert!(bad.stdout.is_empty());
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(String::from_utf8_lossy(&c.output().unwrap().stderr).contains("owner-only"));
}

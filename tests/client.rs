use crush_test::{DOCS, SKILL, Study, catalog, profile};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

fn cli() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_crush-test"));
    c.env_remove("AWS_PROFILE").env("PATH", "");
    c
}

fn exchange(command: &mut Command, requests: &[(&str, Value)]) -> Vec<Value> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut replies = vec![];
    for (id,(method,params)) in std::iter::once(&("initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"client-tests","version":"1"}}))).chain(requests).enumerate(){
        writeln!(input,"{}",json!({"jsonrpc":"2.0","method":method,"params":params,"id":id})).unwrap();
        let mut line=String::new();
        output.read_line(&mut line).unwrap();
        let response:Value=serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"],id);
        replies.push(response);
        if id==0{writeln!(input,"{}",json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap();}
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    assert_eq!(output.lines().count(), 0);
    replies
}

#[test]
fn offline_stdio_serves_the_complete_skill_and_runs_without_a_path() {
    let folder = tempfile::tempdir().unwrap();
    let uri = "skill://crush-test/SKILL.md";
    let plan: Value = serde_json::from_str(profile("steady").unwrap()).unwrap();
    let replies = exchange(
        cli().current_dir(folder.path()).arg("mcp"),
        &[
            ("skills/list", json!({})),
            ("skills/get", json!({"uri":uri})),
            ("resources/list", json!({})),
            ("resources/read", json!({"uri":uri})),
            (
                "resources/read",
                json!({"uri":"skill://crush-test/references/client.md"}),
            ),
            ("resources/read", json!({"uri":"file:///etc/hosts"})),
            ("prompts/list", json!({})),
            ("prompts/get", json!({"name":"crush-test"})),
            ("tools/list", json!({})),
            ("tools/call", json!({"name":"crush_test_skill"})),
            (
                "tools/call",
                json!({"name":"crush_test_profile","arguments":{"name":"steady"}}),
            ),
            (
                "tools/call",
                json!({"name":"crush_test_check","arguments":{"plan":plan}}),
            ),
            (
                "tools/call",
                json!({"name":"crush_test_plan","arguments":{"panels":["quick"]}}),
            ),
            (
                "tools/call",
                json!({"name":"crush_test_check","arguments":{"plan":{}}}),
            ),
            ("tools/call", json!({"name":"crush_test_identity"})),
            (
                "tools/call",
                json!({"name":"crush_test_skill","arguments":{"path":"references/client.md"}}),
            ),
            (
                "tools/call",
                json!({"name":"crush_test_skill","arguments":{"path":"references/operator.md"}}),
            ),
            (
                "resources/read",
                json!({"uri":"skill://crush-test/references/measurement.md"}),
            ),
            (
                "tools/call",
                json!({"name":"crush_test_skill","arguments":{"path":"../private.toml"}}),
            ),
        ],
    );
    let r = |i: usize| &replies[i]["result"];
    assert_eq!(r(0)["serverInfo"]["name"], "crush-test");
    assert_eq!(r(1)["skills"][0]["uri"], uri);
    assert_eq!(r(2)["skill"], r(1)["skills"][0]);
    assert_eq!(r(3)["resources"].as_array().unwrap().len(), 4);
    assert_eq!(r(4)["contents"][0]["text"], SKILL);
    assert_eq!(r(5)["contents"][0]["text"], DOCS);
    assert!(replies[6]["error"].is_object());
    assert_eq!(r(7)["prompts"][0]["name"], "crush-test");
    assert_eq!(r(8)["messages"][0]["content"]["text"], SKILL);
    assert_eq!(r(9)["tools"].as_array().unwrap().len(), 7);
    assert_eq!(r(10)["structuredContent"]["markdown"], SKILL);
    assert_eq!(r(11)["structuredContent"], plan);
    assert_eq!(r(12)["structuredContent"]["scheduled"], 100000);
    assert_eq!(r(13)["structuredContent"]["trials"], 32);
    assert_eq!(r(14)["isError"], true);
    assert!(replies[15]["error"].is_object());
    assert_eq!(r(16)["structuredContent"]["markdown"], DOCS);
    assert_eq!(r(17)["structuredContent"]["markdown"], crush_test::OPERATOR);
    assert_eq!(r(18)["contents"][0]["text"], crush_test::REFERENCE);
    assert_eq!(r(19)["isError"], true);
    assert!(folder.path().read_dir().unwrap().next().is_none());
}

#[test]
fn explicit_aws_flag_enables_discovery_without_per_call_profile_selection() {
    let result = exchange(
        cli().env("AWS_PROFILE", "inherited").args([
            "mcp",
            "--allow-aws",
            "--aws-profile",
            "chosen",
        ]),
        &[
            ("tools/list", json!({})),
            (
                "tools/call",
                json!({"name":"crush_test_identity","arguments":{"profile":"other"}}),
            ),
            ("tools/call", json!({"name":"crush_test_doctor"})),
        ],
    );
    assert_eq!(result[1]["result"]["tools"].as_array().unwrap().len(), 8);
    assert!(result[2]["error"].is_object());
    assert_eq!(
        result[3]["result"]["structuredContent"]["aws_profile_source"],
        "flag"
    );
    assert!(!format!("{result:?}").contains("chosen"));
    let status = cli().args(["mcp", "--allow-aws"]).output().unwrap();
    assert!(!status.status.success() && status.stdout.is_empty());
    let output = cli()
        .env("AWS_PROFILE", "lab")
        .arg("doctor")
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["aws_profile_source"],
        "environment"
    );
}

#[test]
fn pinned_estimates_and_validation() {
    for panel in catalog().into_keys() {
        let s = Study {
            panels: vec![panel],
            ..Study::default()
        };
        assert!(s.estimate(2.5).unwrap()["trials"].as_u64().unwrap() > 0);
    }
    for bad in ["quick", "duration", "missing"] {
        assert!(
            Study {
                panels: vec!["quick".into(), bad.into()],
                ..Study::default()
            }
            .estimate(2.5)
            .is_err()
        );
    }
    let quick = cli().args(["plan", "quick"]).output().unwrap();
    let v: Value = serde_json::from_slice(&quick.stdout).unwrap();
    assert_eq!(
        v,
        json!({"elastic_trials":0,"measured_and_admin_s":1094,"plans":{"quick":"074b1b91e45063bd117b845e3c50c17388ab46bf29147f1463e8c3c4ba9d05d5"},"reserve_usd":3.62,"schedule_estimate_s":1494,"trace_reserve_bytes":954097152,"trials":32})
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile with spaces.json");
    for name in crush_test::PROFILES {
        let generated = cli().args(["profile", name]).output().unwrap();
        assert_eq!(generated.stdout, profile(name).unwrap().as_bytes());
        fs::write(&path, generated.stdout).unwrap();
        let output = cli().arg("check").arg(&path).output().unwrap();
        assert!(output.status.success());
    }
    fs::write(&path, "{}").unwrap();
    assert!(
        !cli()
            .arg("check")
            .arg(&path)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn frozen_profile_digests_are_unchanged() {
    for (name, digest) in [
        (
            "steady",
            "9561723d405c84dee9a3a74cbf56bc06266ce721055043b21dccfff433b092db",
        ),
        (
            "burst",
            "8f08ca2bdfa6bd07b8fef138ebc225fc92d0bb3516a8a4233f5800eebcac3242",
        ),
        (
            "capacity",
            "db0f589a226bbd646bdd8b7514e961cbb0f37831e708ffe74d683136d712a651",
        ),
    ] {
        let plan = serde_json::from_str(profile(name).unwrap()).unwrap();
        assert_eq!(crush_test::check(&plan).unwrap()["sha256"], digest);
    }
}

#[test]
fn historical_duplicate_paths_replay_but_cannot_start_new_work() {
    use crush_test::{
        plan::Plan,
        trace::{self, Event, Status},
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut input = json!({
        "mode":"queued","lanes":1,"workers":1,"seconds":1,"warmup_ms":0,"rate":2,"burst":1,
        "deadline_us":5000,"routes":[{"path":"/echo","request":"a","response":"ok"},
            {"path":"/echo","request":"b","response":"yes"}],"seed":0
    });
    let p: Plan = serde_json::from_value(input.clone()).unwrap();
    let sha = "52af34eb9a9ec79e9e5951f610c350c20f1ae033c34ba37733688392702afc9c";
    assert_eq!(p.hash_hex(), sha);
    assert!(p.validate().is_err());
    p.validate_replay().unwrap();
    let call = |args: &[&str]| cli().args(args).current_dir(root).output().unwrap();
    fs::write(root.join("p"), serde_json::to_vec(&input).unwrap()).unwrap();
    assert!(!call(&["check", "p"]).status.success());
    let events = [0, 500_000_000].map(|due| Event {
        due,
        release: due + 10,
        send: due + 20,
        end: due + 100,
        status: Status::Correct,
    });
    trace::write(&root.join("trace"), &p, &vec![events.into()]).unwrap();
    let read = |args: &[&str]| {
        let result = call(args);
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let summary = read(&["replay", "p", "trace"]);
    assert_eq!(summary["routes"]["/echo"], summary["total"]);
    assert_eq!(summary["total"]["validated_bytes"], 5);
    let diagnosis = read(&["diagnose", "p", "trace"]);
    assert_eq!(diagnosis["plan_hash"], sha);
    assert_eq!(diagnosis["summary"], summary);
    let csv = call(&["csv", "p", "trace", "all"]);
    assert!(csv.status.success());
    assert_eq!(
        String::from_utf8(csv.stdout)
            .unwrap()
            .matches(",/echo,")
            .count(),
        2
    );
    // Extended profiles with ambiguous keys are never grandfathered.
    input["routes"][0]["method"] = json!("POST");
    let modern: Plan = serde_json::from_value(input).unwrap();
    assert!(modern.validate_replay().is_err());
}

#[test]
fn attached_cli_and_mcp_preflight_share_checks_without_a_network_or_path() {
    let folder = tempfile::tempdir().unwrap();
    let plan: Value = serde_json::from_str(profile("steady").unwrap()).unwrap();
    let host = |id: &str, ip: &str| {
        json!({
            "ssh":id,"instance":id,"ip":ip,"whole_guest":true,
            "grant":{"allocationId":"two-guests","resourceId":"example","outcome":"granted",
                "units":2,"grantedAt":1,"expiresAt":4_000_000_000_000u64}
        })
    };
    let generator = host("generator-a", "10.0.0.1");
    let mut target = json!({"host":host("target-b","10.0.0.2"),"port":9876});
    let check = |target: &Value, verb: &str| {
        for (name, object) in [
            ("plan", &plan),
            ("generator", &generator),
            ("target", target),
        ] {
            fs::write(
                folder.path().join(name),
                serde_json::to_vec(object).unwrap(),
            )
            .unwrap();
        }
        let mut cmd = cli();
        cmd.current_dir(folder.path()).args([
            "run",
            "--plan",
            "plan",
            "--generator",
            "generator",
            "--target",
            "target",
        ]);
        if verb == "run" {
            cmd.args(["--out", "should-not-exist"]);
        } else {
            cmd.arg("--dry-run");
        }
        cmd.output().unwrap()
    };
    let dry = check(&target, "dry");
    assert!(dry.status.success(), "{dry:?}");
    let result: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(result["connected"], false);
    assert!(!result.to_string().contains("10.0."));
    let call = |target: &Value| {
        (
            "tools/call",
            json!({"name":"crush_test_preflight",
        "arguments":{"generator":generator,"target":target,"plan":plan}}),
        )
    };
    let valid = call(&target);
    assert_eq!(result["process_measurement"], false);
    target["measurement"] = json!({"version":1,"revision":"fixture","processes":[
        {"pid":41,"sha256":"a".repeat(64)}]});
    let measured = check(&target, "dry");
    assert!(measured.status.success(), "{measured:?}");
    let measured: Value = serde_json::from_slice(&measured.stdout).unwrap();
    assert_eq!(measured["process_measurement"], true);
    let measured = call(&target);
    let calibration = cli()
        .current_dir(folder.path())
        .args([
            "calibrate",
            "--generator",
            "generator",
            "--target",
            "target",
            "--port",
            "9001",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(calibration.status.success(), "{calibration:?}");
    let calibration: Value = serde_json::from_slice(&calibration.stdout).unwrap();
    assert_eq!(calibration["connected"], false);
    assert_eq!(calibration["calibration_payload_bytes"], 776 * 1024 * 1024);
    for unsupported in ["deadline_at", "deadline", "deadlineMs"] {
        let mut typo = target.clone();
        typo["host"]["grant"][unsupported] = json!(1);
        assert!(
            !check(&typo, "dry").status.success(),
            "ignored {unsupported}"
        );
    }
    target["host"]["ip"] = generator["ip"].clone();
    let replies = exchange(
        cli().current_dir(folder.path()).arg("mcp"),
        &[valid, call(&target), measured],
    );
    assert_eq!(
        replies[1]["result"]["structuredContent"]["profile"],
        result["profile"]
    );
    assert_eq!(replies[2]["result"]["isError"], true);
    assert_eq!(
        replies[3]["result"]["structuredContent"]["process_measurement"],
        true
    );
    assert!(!check(&target, "run").status.success());
    assert_eq!(folder.path().read_dir().unwrap().count(), 3);
}

#[test]
fn opt_in_stdio_is_bound_to_one_trial_and_refuses_overrides() {
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path();
    let plan: Value = serde_json::from_str(profile("steady").unwrap()).unwrap();
    let host = |n| {
        json!({"ssh":format!("node-{n}"),"ip":format!("10.2.0.{n}"),"instance":format!("vm-{n}"),
        "whole_guest":true,"grant":{"allocationId":format!("receipt-{n}"),"resourceId":"example",
            "grantedAt":1,"expiresAt":4_000_000_000_000u64,"units":1,"outcome":"granted"}})
    };
    for (file, value) in [
        ("generator.json", host(1)),
        ("target.json", json!({"host":host(2),"port":8000})),
        ("plan.json", plan),
    ] {
        fs::write(dir.join(file), serde_json::to_vec(&value).unwrap()).unwrap();
    }
    let replies = exchange(
        cli().args(["mcp", "--allow-run"]).arg(dir),
        &[
            ("tools/list", json!({})),
            ("tools/call", json!({"name":"crush_test_ready"})),
            (
                "tools/call",
                json!({"name":"crush_test_run","arguments":{"plan_hash":"bad","target":"somewhere"}}),
            ),
            (
                "tools/call",
                json!({"name":"crush_test_run","arguments":{"plan_hash":"bad"}}),
            ),
            ("tools/call", json!({"name":"crush_test_audit_run"})),
        ],
    );
    let run = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "crush_test_run")
        .unwrap();
    assert_eq!(run["annotations"]["readOnlyHint"], false);
    assert_eq!(run["annotations"]["destructiveHint"], true);
    assert_eq!(replies[2]["result"]["structuredContent"]["claimed"], false);
    assert!(replies[3]["error"].is_object());
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(replies[5]["result"]["isError"], true);
    assert!(!json!(replies).to_string().contains("receipt-1"));
    assert!(!dir.join("run").exists());
}

// The real subprocess path, with a closed PATH containing only a reporting
// stand-in. A refused handshake must consume the one-shot claim without
// any load, recovery command, deployment or resource management.
#[cfg(unix)]
#[test]
fn one_shot_mcp_stops_at_refused_ssh_handshake_and_cannot_restart() {
    use std::os::unix::fs::PermissionsExt;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let p: crush_test::plan::Plan = serde_json::from_str(profile("steady").unwrap()).unwrap();
    let digest = crush_test::check(&p).unwrap()["sha256"].clone();
    let host = |n| {
        json!({"ssh":format!("node-{n}"),"ip":format!("10.2.0.{n}"),"instance":format!("vm-{n}"),
        "whole_guest":true,"grant":{"allocationId":format!("receipt-{n}"),"resourceId":"example",
            "grantedAt":1,"expiresAt":4_000_000_000_000u64,"units":1,"outcome":"granted"}})
    };
    for (file, value) in [
        ("generator.json", host(1)),
        ("target.json", json!({"host":host(2),"port":8000})),
        ("plan.json", json!(p)),
    ] {
        fs::write(root.join(file), serde_json::to_vec(&value).unwrap()).unwrap();
    }
    let ssh = root.join("ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
set -eu
IFS= read -r hello
echo "$*" >> invocations
echo "private diagnostic: $*" >&2
echo '{}'
"#,
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let run = || {
        (
            "tools/call",
            json!({"name":"crush_test_run","arguments":{"plan_hash":digest}}),
        )
    };
    let attempt = || {
        exchange(
            cli()
                .env("PATH", root)
                .current_dir(root)
                .stderr(
                    fs::OpenOptions::new()
                        .append(true)
                        .create(true)
                        .open(root.join("mcp.log"))
                        .unwrap(),
                )
                .args(["mcp", "--allow-run", "."]),
            &[
                run(),
                run(),
                ("tools/call", json!({"name":"crush_test_ready"})),
            ],
        )
    };
    let replies = attempt();
    assert_eq!(replies[1]["result"]["isError"], true);
    assert_eq!(replies[2]["result"]["isError"], true);
    assert_eq!(replies[3]["result"]["structuredContent"]["claimed"], true);
    let log = fs::read_to_string(root.join("invocations")).unwrap();
    assert_eq!(log.lines().count(), 2);
    assert!(
        log.contains("-- node-1 crush-driver attach") && log.contains("-- node-2 crush-observer")
    );
    assert_eq!(log.matches("StrictHostKeyChecking=yes").count(), 2);
    assert!(
        !fs::read_to_string(root.join("mcp.log"))
            .unwrap()
            .contains("node-")
    );
    assert_eq!(attempt()[1]["result"]["isError"], true);
    assert_eq!(log, fs::read_to_string(root.join("invocations")).unwrap());
    assert!(!root.join("run/result.json").exists());
}

#[test]
fn series_preview_matches_stdio_and_refuses_the_wrong_arm_offline() {
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path();
    let command = |args: &[&str]| {
        cli()
            .current_dir(dir)
            .arg("series")
            .args(args)
            .output()
            .unwrap()
    };
    let output = |args: &[&str]| {
        let out = command(args);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let spec = output(&["example"]);
    fs::write(dir.join("spec"), serde_json::to_vec(&spec).unwrap()).unwrap();
    let planned = output(&["plan", "spec", "--out", "study"]);
    assert_eq!(planned["count"], 48);
    let mcp = exchange(
        cli().arg("mcp").current_dir(dir),
        &[(
            "tools/call",
            json!({"name":"crush_test_series_plan","arguments":{"spec":spec}}),
        )],
    );
    assert_eq!(mcp[1]["result"]["structuredContent"], planned);
    let next = output(&["next", "study"]);
    let arm = &next["deployment"];
    let guest = |id| {
        json!({"ssh":format!("host-{id}"),"instance":format!("host-{id}"),
        "ip":format!("10.0.0.{id}"),"whole_guest":true,"agent_sha256":"e".repeat(64),
        "grant":{"outcome":"granted","resourceId":"pool","units":1,
            "allocationId":format!("guest-{id}"),"grantedAt":1,"expiresAt":4_000_000_000_000u64}})
    };
    let mut target = json!({"host":guest(2),"port":8080,"measurement":{"version":1,"revision":arm["revision"],
        "processes":[{"pid":7,"sha256":arm["executables"][0]}]}});
    let dry = [
        "run",
        "study",
        "--slot",
        "1",
        "--generator",
        "driver",
        "--target",
        "target",
        "--dry-run",
    ];
    let write =
        |name: &str, v: &Value| fs::write(dir.join(name), serde_json::to_vec(v).unwrap()).unwrap();
    write("driver", &guest(1));
    write("target", &target);
    let preview = output(&dry);
    assert_eq!(preview["preflight"]["connected"], false);
    assert_eq!(preview["minimum_reservation_ms"], 48 * 17_000 + 120_001);
    assert_eq!(
        preview["minimum_reservation_ms"],
        next["minimum_reservation_ms"]
    );
    let short = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 180_000;
    for key in ["expiresAt", "deadlineAt"] {
        for own in ["driver", "target"] {
            let mut d = guest(1);
            let mut t = target.clone();
            if own == "driver" {
                d["grant"][key] = json!(short);
            } else {
                t["host"]["grant"][key] = json!(short);
            }
            write("driver", &d);
            write("target", &t);
            for args in [&dry[..], &dry[..dry.len() - 1]] {
                let rejected = command(args);
                assert!(!rejected.status.success());
                assert!(String::from_utf8_lossy(&rejected.stderr).contains("remaining series"));
                assert!(!dir.join("study/window-0001").exists());
            }
        }
    }
    write("driver", &guest(1));
    target["measurement"]["revision"] = json!("not-this-deployment");
    write("target", &target);
    assert!(!command(&dry).status.success());
    assert!(!dir.join("study/window-0001").exists());
    let mut order = planned;
    order["windows"][0]["point"] = json!({"rate":1});
    write("study/order.json", &order);
    assert!(!command(&["next", "study"]).status.success());
}

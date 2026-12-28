use super::*;
use std::path::Path;

fn host() -> Value {
    json!({"addrs":{"10.0.0.1":"test-dev","10.0.0.3":"other-dev"}})
}

fn init() -> Value {
    json!({"id":"link","own":"10.0.0.1","peer":"10.0.0.2"})
}

fn args(cmd: &Command) -> Vec<&str> {
    cmd.get_args().map(|s| s.to_str().unwrap()).collect()
}

#[test]
fn rejects_local_interfaces_public_peers_and_bad_paths() {
    for (key, value) in [
        ("peer", "10.0.0.1"),
        ("peer", "10.0.0.3"),
        ("peer", "8.8.8.8"),
        ("own", "10.0.0.2"),
        ("id", "../other"),
        ("id", ""),
    ] {
        let mut arg = init();
        arg[key] = json!(value);
        let config: Config = serde_json::from_value(arg).unwrap();
        assert!(config.validate(&host()).is_err());
    }
}

#[test]
fn cpu_layout_and_taskset_masks() -> Result<()> {
    for (generator, price, gen_mask, price_mask) in [
        (12, 4, "0-11", "12-15"),
        (8, 4, "0-7", "12-15"),
        (8, 8, "0-7", "8-15"),
        (12, 8, "", ""),
    ] {
        let mut arg = init();
        arg["layout"] = json!({"generator_cpus":generator,"price_workers":price});
        let cfg: Config = serde_json::from_value(arg)?;
        if gen_mask.is_empty() {
            assert!(cfg.validate(&host()).is_err());
            continue;
        }
        cfg.validate(&host())?;
        let (cmd, port, owner) = cfg.http_command(Role::Driver, &json!({}))?;
        assert_eq!(port, PRICE_PORT);
        assert!(!owner);
        assert_eq!(
            args(&cmd),
            [
                "-c",
                price_mask,
                HTTP,
                "tokio",
                &price.to_string(),
                "serve",
                "prices",
                "0",
                "0",
                "0",
                "0"
            ]
        );
        assert_eq!(
            args(&cfg.driver_command(Path::new("runs/t"))),
            [
                "-c",
                gen_mask,
                DRIVER,
                "measure",
                "runs/t/profile.json",
                "runs/t/events.gz",
                "10.0.0.1",
                "10.0.0.2:17831"
            ]
        );
    }
    Ok(())
}

#[test]
fn application_ports_and_elastic_peer() -> Result<()> {
    let cfg: Config = serde_json::from_value(init())?;
    for (route, size, downstream) in [
        ("echo", 8192, "0"),
        ("echo", 65536, "0"),
        ("quote", 0, "17832"),
        ("fork", 0, "17832"),
    ] {
        let mut arg = json!({"route":format!("/{route}"),"bytes":size,"engine":"unslow","workers":16,"elastic":true});
        let (cmd, port, owner) = cfg.http_command(Role::Server, &arg)?;
        assert_eq!(port, WEB_PORT);
        assert!(owner);
        assert_eq!(
            args(&cmd),
            [
                "-c",
                "0-15",
                HTTP,
                "unslow",
                "16",
                "serve",
                route,
                &size.to_string(),
                downstream,
                "0",
                "0"
            ]
        );
        let env: std::collections::BTreeMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap()))
            .collect();
        assert_eq!(env["CRUSH_BIND"], "10.0.0.1:17831");
        assert_eq!(env["CRUSH_PEER"], "vpc-lambda");
        assert_eq!(env["CRUSH_PRICE_IP"], "10.0.0.2");
        arg["bytes"] = json!(32);
        assert!(cfg.http_command(Role::Server, &arg).is_err());
    }
    Ok(())
}

#[test]
fn json_lines_allows_repeated_link_and_recovers_from_errors() -> Result<()> {
    let mut input = Vec::new();
    for request in [
        json!({"op":"hello"}),
        json!({"op":"init","arg":init()}),
        json!({"op":"init","arg":init()}),
        json!({"op":"listen"}),
        json!({"op":"listen"}),
        json!({"op":"abort"}),
    ] {
        writeln!(input, "{request}")?;
    }
    input.extend_from_slice(b"invalid\n{\"op\":\"masks\"}\n");
    let mut output = Vec::new();
    tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(session(Role::Driver, host(), input.as_slice(), &mut output))?;
    let rows = output
        .as_slice()
        .lines()
        .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
        .collect::<Vec<Value>>();
    assert_eq!(rows.len(), 8);
    assert_eq!(rows[0]["ok"], host());
    assert_eq!(rows[1]["ok"], json!({"ready":"link"}));
    assert_eq!(rows[1], rows[2]);
    assert_eq!(rows[3]["error"], "wrong role");
    assert_eq!(rows[4]["error"], "invalid phase");
    assert_eq!(rows[5]["ok"], json!({"aborted":true}));
    assert!(rows[6]["error"].is_string());
    assert_eq!(rows[7]["ok"], json!({}));
    Ok(())
}

#[test]
fn drain_close_quit_then_collect_verified_trace() -> Result<()> {
    let mut trial = Trial::init(Role::Driver, &host(), init())?;
    let dir = PathBuf::from(format!("guest-{}-collect", std::process::id()));
    fs::create_dir(&dir)?;
    trial.path = dir.clone();
    let stub = |name: &str, script: &str| {
        let mut cmd = Command::new("sh");
        cmd.current_dir(&dir).args(["-ec", script]);
        Process::spawn(cmd, dir.join(name))
    };
    trial.driver = Some(stub(
        "driver.err",
        r#"
        read word
        test "$word" = start
        echo '{"stage":"drained"}'
        read word
        test "$word" = close
        printf abc > events.gz
        echo 'lane 1 request 2 failed: timeout' >&2
        echo '{"total":3}'
    "#,
    )?);
    trial.http = Some(stub(
        "http.err",
        r#"
        read word
        test "$word" = quit
        echo 'PEER 10.0.0.2:1234' >&2
        echo '{"connections":1}'
    "#,
    )?);
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let mut act = |op: &str| runtime.block_on(trial.act(op, Value::Null));
    assert_eq!(act("measure")?, json!({"stage":"drained"}));
    assert_eq!(act("close")?, json!({"closing":true}));
    assert_eq!(
        act("quit")?,
        json!({"counts":{"connections":1},"peers":["10.0.0.2:1234"]})
    );
    assert_eq!(
        act("collect")?,
        json!({
            "report":{"total":3}, "diagnostics":["lane 1 request 2 failed: timeout"],
            "bytes":3, "sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        })
    );
    fs::remove_dir_all(dir)?;
    Ok(())
}

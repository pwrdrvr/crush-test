use super::*;
use std::cell::Cell;

#[test]
fn partial_setup_keeps_every_receipt_for_cleanup() {
    let receipt = |id: &str| {
        Ok(Rule {
            group: "sg-server".into(),
            direction: "ingress",
            id: id.into(),
        })
    };
    let mut rules = vec![];
    let batch = vec![
        receipt("sgr-one"),
        Err(anyhow::anyhow!("grant failed")),
        receipt("sgr-three"),
    ];
    assert!(retain_grants(&mut rules, batch).is_err());
    assert_eq!(
        rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["sgr-one", "sgr-three"]
    );
}

fn fixtures() -> Result<(Config, Access, Value)> {
    let c: Config = toml::from_str(
        r#"
        account_id = "example"
        profile = "study"
        region = "region"
        zone = "region-a"
        vpc = "vpc-example"
        subnet = "subnet-example"
        stack = "worker"
        sources = 2
    "#,
    )?;
    let access = Access {
        trial: "elastic-example".into(),
        owner: "example".into(),
        target: "10.0.0.1".into(),
        server: "sg-server".into(),
        layer: format!("{}1", layer_prefix(&c, "aws")),
        memory_mb: 4096,
        sources: vec![
            json!({"Function":"worker","WorkerGroup":"sg-one"}),
            json!({"Function":"worker-2","WorkerGroup":"sg-two"}),
        ],
    };
    let fleet = json!({"owner":"example","hosts":{"server":{
        "ip":access.target,"sg":access.server,"subnet":c.subnet,"az":c.zone,"vpc":c.vpc
    }}});
    Ok((c, access, fleet))
}

#[test]
fn owner_and_configured_sources() -> Result<()> {
    let (c, mut access, data) = fixtures()?;
    let trial = "elastic-example";
    access.validate(&c, &data, trial, "aws")?;
    assert!(access.validate(&c, &data, "elastic-other", "aws").is_err());
    assert!(access.validate(&c, &data, trial, "other").is_err());
    for (field, value) in [
        ("Function", "unrelated"),
        ("WorkerGroup", "sg-one"),
        ("WorkerGroup", "sg-server"),
    ] {
        let mut altered = access.sources.clone();
        altered[1][field] = json!(value);
        std::mem::swap(&mut altered, &mut access.sources);
        assert!(access.validate(&c, &data, trial, "aws").is_err());
        access.sources = altered;
    }
    access.owner = "other".into();
    assert!(access.validate(&c, &data, trial, "aws").is_err());
    Ok(())
}

#[test]
fn rust_only_and_revision_preconditions() -> Result<()> {
    let (c, access, _) = fixtures()?;
    let status = json!({"sources":2,"runtime":RUNTIME,"ready":true,"idle":true,
        "memory_mb":4096,"memory_matches_config":true});
    ready(&status, &c)?;
    for (key, bad) in [
        ("runtime", json!("legacy")),
        ("idle", json!(false)),
        ("ready", json!(false)),
    ] {
        let mut altered = status.clone();
        altered[key] = bad;
        assert!(ready(&altered, &c).is_err());
    }
    let info = &access.sources[0];
    let f = json!({"FunctionName":"worker","Runtime":RUNTIME,"Handler":"bootstrap",
        "State":"Active","LastUpdateStatus":"Successful","Timeout":100,
        "Architectures":["x86_64"],"VpcConfig":{"VpcId":c.vpc,"SubnetIds":[c.subnet],
        "SecurityGroupIds":["sg-one"]},"Layers":[{"Arn":access.layer}],"MemorySize":4096,
        "Environment":idle()});
    access.check_worker(&c, info, &f, true)?;
    for (key, bad) in [
        ("Layers", json!([{"Arn":"other"}])),
        ("MemorySize", json!(2048)),
        ("Handler", json!("other")),
        ("Runtime", json!("legacy")),
        ("State", json!("Inactive")),
        ("LastUpdateStatus", json!("InProgress")),
        ("Environment", access.armed()),
    ] {
        let mut altered = f.clone();
        altered[key] = bad;
        assert!(access.check_worker(&c, info, &altered, true).is_err());
    }
    let mut active = f;
    active["Environment"] = access.armed();
    access.check_worker(&c, info, &active, false)?;
    for field in ["CRUSH_TRIAL", "CRUSH_TARGET"] {
        let mut other = active.clone();
        other["Environment"]["Variables"][field] = json!("unrelated");
        assert!(access.check_worker(&c, info, &other, false).is_err());
    }
    Ok(())
}

#[test]
fn shared_ingress_and_exact_recovery_rules() -> Result<()> {
    let (_, access, _) = fixtures()?;
    let rule = |peer: &str| {
        json!({
            "GroupId":"sg-server","IsEgress":false,"IpProtocol":"tcp","FromPort":PORT,"ToPort":PORT,
            "Description":"elastic-example","SecurityGroupRuleId":format!("sgr-{peer}"),
            "ReferencedGroupInfo":{"GroupId":format!("sg-{peer}")}
        })
    };
    let mut rows = json!({"SecurityGroupRules":[rule("one"),rule("two"),rule("other")]});
    assert!(
        access
            .collect_rules("sg-server", &rows, &mut vec![])
            .is_err()
    );
    rows["SecurityGroupRules"][2]["Description"] = json!("unrelated");
    let mut rules = vec![];
    access.collect_rules("sg-server", &rows, &mut rules)?;
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[1].id, "sgr-two");
    assert_eq!(rules[1].direction, "ingress");
    rows["NextToken"] = json!("more");
    assert!(
        access
            .collect_rules("sg-server", &rows, &mut vec![])
            .is_err()
    );
    let mut egress = json!({"SecurityGroupRules":[rule("server")]});
    egress["SecurityGroupRules"][0]["GroupId"] = json!("sg-one");
    assert!(
        access
            .collect_rules("sg-one", &egress, &mut vec![])
            .is_err()
    );
    egress["SecurityGroupRules"][0]["IsEgress"] = json!(true);
    access.collect_rules("sg-one", &egress, &mut rules)?;
    assert_eq!(rules[2].direction, "egress");
    egress["SecurityGroupRules"][0]["FromPort"] = json!(1);
    assert!(
        access
            .collect_rules("sg-one", &egress, &mut vec![])
            .is_err()
    );
    Ok(())
}

#[test]
fn dedicated_eni_per_group() -> Result<()> {
    let (_, access, _) = fixtures()?;
    let nic = |group: &str, ip: &str| {
        json!({"InterfaceType":"lambda","Groups":[{"GroupId":group}],
        "PrivateIpAddresses":[{"PrivateIpAddress":ip}]})
    };
    let mut rows = json!({"NetworkInterfaces":[nic("sg-one","10.0.0.2"),nic("sg-two","10.0.0.3")]});
    assert_eq!(
        access.addresses(&rows)?,
        json!([["10.0.0.2"], ["10.0.0.3"]])
    );
    rows["NetworkInterfaces"][1]["InterfaceType"] = json!("interface");
    assert!(access.addresses(&rows).is_err());
    Ok(())
}

#[tokio::test]
async fn wait_for_every_source_even_after_an_error() {
    let calls = Cell::new(0);
    let result = together(&[json!(0), json!(1), json!(2), json!(3)], async |i| {
        ensure!(i != 0, "first source failed");
        tokio::task::yield_now().await;
        calls.set(calls.get() + 1);
        Ok(())
    })
    .await;
    assert!(result.is_err());
    assert_eq!(calls.get(), 3);
}

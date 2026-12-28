use super::*;
use clap::Parser;

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    report: Report,
}

#[test]
fn arguments_require_states_and_closed_stops() {
    assert!(Cli::try_parse_from(["report", "out"]).is_err());
    assert!(Cli::try_parse_from(["report", "out", "a", "--record-stops"]).is_err());
    assert!(Cli::try_parse_from(["report", "out", "a", "--legacy-memory", "1024"]).is_err());
    let args = Cli::try_parse_from([
        "report",
        "out",
        "a",
        "b",
        "--closed",
        "--audit",
        "--record-stops",
        "--legacy-memory",
        "2048",
    ])
    .unwrap()
    .report;
    assert_eq!(args.states.len(), 2);
    assert_eq!(args.legacy_memory, Some(2048));
}

#[test]
fn staging_does_not_publish_partial_files_or_replace_prior_exports() -> Result<()> {
    let root = tempfile::tempdir()?;
    let out = root.path().join("report");
    let write = |dir: &Path| -> Result<()> {
        fs::write(dir.join("trials.csv"), "new")?;
        Ok(())
    };
    assert!(
        publish(&out, |dir| {
            write(dir)?;
            anyhow::bail!("render failed")
        })
        .is_err()
    );
    assert_eq!(fs::read_dir(root.path())?.count(), 0);
    publish(&out, write)?;
    fs::write(out.join("trials.csv"), "prior")?;
    assert!(publish(&out, write).is_err());
    assert_eq!(fs::read_to_string(out.join("trials.csv"))?, "prior");
    Ok(())
}

#[test]
fn comparison_requires_unique_arms_and_matching_inputs() -> Result<()> {
    let a = json!({
        "pair":1,"panel":"demo","series":"demo","block":0,"arm":"T","rate":1,
        "network_checked":1,"clean_fixed":1,"plan_sha256":"plan","server_hash":"server","driver_hash":"driver",
        "web_cpu_us":20,"price_cpu_us":0,"gen_cpu_us":1,"web_switches":2,"goodput":1,
        "latency_p50_us":1,"latency_p95_us":2,"latency_p99_us":3,"latency_p999_us":4
    });
    let mut b = a.clone();
    b["arm"] = json!("U");
    b["web_cpu_us"] = json!(15);
    let mut rows = vec![a.clone(), b.clone()];
    for key in ["plan_sha256", "driver_hash", "server_hash", "arm"] {
        rows[1][key] = if key == "arm" {
            json!("T")
        } else {
            json!("other")
        };
        assert!(tables::comparisons(&rows).is_err());
        rows[1] = b.clone();
    }
    let mut c = a;
    c["block"] = json!(1);
    b["block"] = json!(1);
    b["web_cpu_us"] = json!(25);
    b["clean_fixed"] = json!(0);
    b["network_checked"] = json!(0);
    rows.extend([c, b]);
    let pairs = tables::comparisons(&rows)?;
    assert!(pairs[0]["price_cpu_us_change_pct"].is_null());
    let summary = tables::summarize(&pairs);
    assert_eq!(summary[0]["all_web_cpu_us_median_pct"], 0.);
    assert_eq!(summary[0]["clean_web_cpu_us_median_pct"], -25.);
    assert_eq!(summary[0]["clean_web_cpu_us_lower_blocks"], 1);
    assert_eq!(summary[0]["network_checked_blocks"], 1);
    Ok(())
}

#[test]
fn boundary_checks_and_repeat_direction() -> Result<()> {
    let mut row = json!({"rate":100, "goodput":99,"goodput_cv_pct":3,"gen_pct":79.99,"price_pct":79.99,"nic_pct":49.99,"network_checked":1,"errors":0,"dropped":0,"probe_margin":2.01});
    assert!(render::flags(&row)?.is_empty());
    row["probe_margin"] = json!(2);
    assert_eq!(render::flags(&row)?, ["link"]);
    row["probe_margin"] = Value::Null;
    row["price_pct"] = json!(80);
    row["nic_pct"] = json!(50);
    assert_eq!(render::flags(&row)?, ["price", "NIC", "no probe"]);
    assert!(repeats::agreement(-1., -3.));
    assert!(!repeats::agreement(-1., 1.));
    assert!(!repeats::agreement(1., 3.01));
    assert!(!repeats::agreement(0., 0.));
    Ok(())
}

#[test]
fn open_export_checks_cross_panel_windows() -> Result<()> {
    let root = tempfile::tempdir()?;
    let fleet = json!({"allocation":"a","slot_pool":"slots","started":1,"closed":10});
    fs::write(root.path().join("grant.json"), json!({"allocationId":"a","resourceId":"slots","outcome":"granted","units":2,"expiresAt":9000}).to_string())?;
    let check = |windows| intervals::check(root.path(), &fleet, None, windows);
    check(vec![(3., 9.), (1., 3.)])?;
    assert!(check(vec![(1., 3.), (2., 4.)]).is_err());
    assert!(check(vec![(3., 10.)]).is_err());
    assert!(intervals::native(&json!({"begin":1,"end":2,"offhost":4,"checkpoint":3})).is_err());
    Ok(())
}

fn published(name: &str, columns: &str) -> Result<Vec<Value>> {
    let mut reader = csv::Reader::from_path(Path::new("bench/results").join(name))?;
    let header = reader.headers()?.clone();
    assert!(header.iter().eq(columns.split_whitespace()));
    reader
        .records()
        .map(|record| {
            let mut row = json!({});
            for (key, s) in header.iter().zip(record?.iter()) {
                row[key] = if s.is_empty() {
                    Value::Null
                } else if key == "per_second" {
                    serde_json::from_str(s)?
                } else if let Ok(i) = s.parse::<u64>() {
                    json!(i)
                } else if let Ok(n) = s.parse::<f64>() {
                    json!(n)
                } else {
                    json!(s)
                };
            }
            Ok(row)
        })
        .collect()
}

#[test]
fn published_schemas_viewer_and_analyses() -> Result<()> {
    let folder = Path::new("bench/results");
    let trials = published("trials.csv", tables::TRIALS)?;
    let pairs = published("pairs.csv", tables::PAIRS)?;
    let summary = published("summary.csv", &tables::summary_columns())?;
    assert_eq!(tables::comparisons(&trials)?.len(), pairs.len());
    assert_eq!(tables::summarize(&pairs).len(), summary.len());
    let evidence = load(folder.join("evidence.json"))?;
    let mut stops = Stops::new();
    for record in list(&evidence["pairs"])? {
        stops.insert(
            uint(&record["pair"])? as usize,
            serde_json::from_value(record["stopped_panels"].clone())?,
        );
    }
    for (file, content) in [
        ("capacity.md", render::capacity(&trials)?),
        ("repeatability.md", repeats::summarize(&trials, &pairs)?),
        ("explore.html", render::viewer(&trials, &stops)?),
    ] {
        ensure!(
            fs::read_to_string(folder.join(file))? == content,
            "published {file} differs"
        );
    }
    let tmp = tempfile::tempdir()?;
    let mut workers = published("lambda.csv", tables::LAMBDA)?;
    let path = tmp.path().join("lambda.csv");
    tables::save(&path, tables::LAMBDA, &mut workers)?;
    assert_eq!(sha(path)?, evidence["artifacts"]["lambda.csv"]);
    for (key, bad) in [
        ("panel", json!("</script>")),
        ("web_cpu_us", json!("NaN")),
        ("per_second", json!([true])),
    ] {
        let mut row = trials[0].clone();
        row[key] = bad;
        assert!(render::viewer(&[row], &stops).is_err());
    }
    Ok(())
}

#[test]
fn trial_uses_guest_layout_and_checks_counts() -> Result<()> {
    let hash = "a".repeat(64);
    let costs = json!({"user_us":2_000_000,"sys_us":0,"voluntary":1,"involuntary":3,"elapsed_ns":2_000_000_000u64});
    let guest = json!({"cost":costs,"guest":{"seconds":2,"rx_mbps":625,"tx_mbps":0,"steal_pct":0,"ena":{}}});
    let mut total = json!({
        "correct":4,"offered":4,"sent":4,"admitted":4,"in_window":4,"drained":0,
        "errors":0,"dropped":0,"busy":0,"expired":0,"broken":0,"late_starts":0,
        "deadline_misses":1,"validated_bytes":4,"goodput":2.,"per_second":[1,3]
    });
    for phase in [
        "due_release_us",
        "release_send_us",
        "send_validated_us",
        "due_validated_us",
    ] {
        total[phase] = json!({"p50":1,"p95":2,"p99":3,"p999":4,"max":5});
    }
    let mut trial = json!({
        "job":{"series":"test","arm":"T","engine":"tokio","workers":16,"block":0,"slot":0,
            "layout":{"generator_cpus":8,"price_workers":4},
            "profile":{"routes":[{"path":"/fork","request":"q","response":"r"}],
                "mode":"queued","rate":2,"workers":4,"burst":1,"lanes":1,"seconds":2,"warmup_ms":500,"deadline_us":5000}},
        "row":{"report":{"total":total,"lane_calls":[4]},"server":guest,"driver":guest,
            "begin":1,"end":4,"checkpoint":5,"driver_cost":costs,"warm":{"warm_calls":[1],"plan_hash":hash},"bytes":12,"sha256":hash},
        "tail":{"sample":1,"waited_for_lane":1,"release_ns":10,"prior_response_ns":1000,"ready_to_send_ns":10,
            "send_to_verified_ns":1000,"per_lane":[1],"per_second":[0,1],"late_send_drain_ns":0}
    });
    let build = json!({"server_hash":hash,"driver_hash":hash});
    let row = metrics::trial(1, "test", &build, Some(2500.), &trial)?;
    for (key, value) in [
        ("gen_pct", 12.5),
        ("price_pct", 25.),
        ("web_pct", 6.25),
        ("web_switches", 1.),
        ("probe_margin", 4.),
        ("on_time_pct", 75.),
        ("goodput_cv_pct", 50.),
        ("tail_waited_pct", 100.),
    ] {
        assert_eq!(row[key], value, "{key}");
    }
    assert_eq!(row["network_checked"], 0);
    trial["row"]["report"]["total"]["per_second"] = json!([1, 2]);
    assert!(metrics::trial(1, "test", &build, None, &trial).is_err());
    Ok(())
}

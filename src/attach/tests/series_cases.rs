//! Compare the real scheduler, checkpoint adoption and report to a simple
//! enumeration of the expected cross-product. The transport is in-memory.
use super::super::series::{Series, preview};
use super::*;
use std::collections::BTreeSet;

fn design() -> Value {
    let mut p: Plan = serde_json::from_str(crate::profile("mixed").unwrap()).unwrap();
    p.rate = 12;
    p.lanes = 4;
    p.seconds = 10;
    p.burst = 2;
    let arms = ["stock", "candidate"].map(|arm| {
        json!({"name":arm,
        "revision":format!("private-build-{arm}"),"executables":["b".repeat(64),"c".repeat(64)]})
    });
    json!({"version":1,"profile":p,"arms":arms,"rates":[12],"concurrency":[4],
        "repeats":2,"max_release_p99_us":50,"seed":19})
}

#[test]
fn balanced_schedule_matches_cartesian_model() -> Result<()> {
    let mut input = design();
    input["arms"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"single",
        "revision":"single-worker","executables":["a".repeat(64)]}));
    input["repeats"] = json!(3);
    for width in [2, 4, 8] {
        input["rates"] = json!((1..=width).map(|v| v * 12).collect::<Vec<_>>());
        input["concurrency"] = json!((1..=width).collect::<Vec<_>>());
        let schedule = preview(input.clone())?;
        assert_eq!(preview(input.clone())?, schedule);
        let mut positions = BTreeSet::new();
        let windows = list(&schedule["windows"])?;
        let (blocks, tail) = windows.as_chunks::<3>();
        assert!(tail.is_empty());
        for (block, chunk) in blocks.iter().enumerate() {
            let first = &chunk[0];
            let arms = chunk
                .iter()
                .map(|w| text(&w["arm"]))
                .collect::<Result<BTreeSet<_>>>()?;
            assert_eq!(arms, BTreeSet::from(["stock", "candidate", "single"]));
            for (pos, w) in chunk.iter().enumerate() {
                assert_eq!(w["slot"], block * 3 + pos + 1);
                assert_eq!(w["block"], block + 1);
                assert_eq!(w["point"], first["point"]);
                assert_eq!(w["plan_sha256"], first["plan_sha256"]);
                assert!(positions.insert((w["point"].to_string(), w["arm"].to_string(), pos)));
            }
        }
        assert_eq!(positions.len(), width * 2 * 3 * 3);
        assert_eq!(windows.len(), positions.len());
        eprintln!(
            "points={} windows={} schedule bytes={}",
            width * 2,
            windows.len(),
            schedule.to_string().len()
        );
    }
    for (key, val) in [
        ("repeats", json!(1)),
        ("concurrency", json!([0])),
        ("rates", json!([10, 10])),
        ("rates", json!([0])),
        ("max_release_p99_us", json!(0)),
        ("repeats", json!(32)),
    ] {
        let mut bad = input.clone();
        bad[key] = val;
        assert!(preview(bad).is_err(), "{key}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn interrupted_paired_windows_replay_to_an_anonymous_report() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("private");
    let spec = tmp.path().join("design");
    let input = design();
    save(&spec, &input)?;
    let order = Series::Plan {
        spec,
        out: Some(state.clone()),
    }
    .run()
    .await?;
    let mut pair = pair();
    for guest in [&mut pair.generator, &mut pair.target.host] {
        guest.agent_sha256 = Some("a".repeat(64));
        guest.sustained_mbps = Some(100);
    }
    pair.link = Some(probe(&pair, 8081, Fault::None).await?);
    for w in list(&order["windows"])? {
        let slot = uint(&w["slot"])? as usize;
        let next = Series::Next {
            state: state.clone(),
        }
        .run()
        .await?;
        assert_eq!(next["window"], *w);
        assert_eq!(
            next["minimum_reservation_ms"],
            (9 - slot) * 12_000 + 120_001
        );
        assert_eq!(next["already_started"], false);
        let mut p: Plan = serde_json::from_value(input["profile"].clone())?;
        if let Some(n) = w["point"]["concurrency"].as_u64() {
            p.mode = crate::plan::Mode::Capacity;
            p.lanes = n as usize;
            p.burst = 1;
            p.rate = 0;
        }
        let window = state.join(format!("window-{slot:04}"));
        let run = window.join("run");
        fs::create_dir_all(&run)?;
        let cursor = load(state.join("cursor.json"))?;
        save(
            window.join("slot.json"),
            &json!({"series_sha256":order["series_sha256"],
            "window":w,"previous":cursor["chain"]}),
        )?;
        simulate(&p, &run, Fault::Process(Change::Stable)).await.0?;
        let mut measurement = measurement();
        measurement["revision"] = next["deployment"]["revision"].clone();
        pair.target.measurement = Some(serde_json::from_value(measurement)?);
        save(run.join("pair.json"), &json!(pair))?;
        let mut record = load(run.join("session.json"))?;
        for k in [
            "entered_ms",
            "arming_ms",
            "started_ms",
            "drained_ms",
            "checkpoint_ms",
            "finished_ms",
        ] {
            record[k] = json!(uint(&record[k])? + slot as u64 * 11_000);
        }
        for stage in ["drained", "end"] {
            record[stage]["metrics"]["ena_measured"] = nic();
        }
        // Keep one unfavorable matched window and its pair in the export.
        if w["arm"] == "stock" && w["repeat"] == 1 && !w["point"]["rate"].is_null() {
            record["end"]["metrics"]["ena_measured"]["pps_allowance_exceeded"] = json!(1);
        }
        let publish = |record: &Value| -> Result<()> {
            save(run.join("session.json"), record)?;
            save(
                run.join("result.json"),
                &evidence::audit(&run, &pair, &p, record)?,
            )
        };
        let adopt = || {
            Series::Recover {
                state: state.clone(),
                slot,
            }
            .run()
        };
        if slot == 2 {
            // A slow setup can leave enough time for this trial alone.
            for phase in ["arming_ms", "started_ms"] {
                let mut delayed = record.clone();
                for key in [
                    phase,
                    "started_ms",
                    "drained_ms",
                    "checkpoint_ms",
                    "finished_ms",
                ] {
                    delayed[key] = json!(uint(&record[key])? + 90_000);
                }
                publish(&delayed)?;
                assert!(
                    adopt()
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("reservation")
                );
                assert_eq!(load(state.join("cursor.json"))?, cursor);
            }
            // Each isolated run is legitimate, but neither a smaller set
            // nor a different four-CPU set belongs in this series.
            for masks in [["0", "0"], ["4-6", "6-7"], ["0-3", "0-3"]] {
                let mut changed = record.clone();
                for stage in ["target", "begin", "end"] {
                    for (i, mask) in masks.iter().enumerate() {
                        for task in changed[stage]["sample"]["processes"][i]["tasks"]
                            .as_array_mut()
                            .unwrap()
                        {
                            task["cpus"] = json!(mask);
                        }
                    }
                }
                publish(&changed)?;
                assert!(
                    adopt()
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("CPU allocation")
                );
                assert_eq!(load(state.join("cursor.json"))?, cursor);
            }
            let mut changed = record.clone();
            changed["generator"]["host"]["cpu"] = json!([0, 1]);
            // The changed affinity already conflicts with the same-pair
            // calibration. Recovery must not adopt the partial edit either.
            assert!(publish(&changed).is_err());
            assert!(adopt().await.is_err());
            let mut overlap = record.clone();
            overlap["entered_ms"] = json!(BASE);
            publish(&overlap)?;
            assert!(adopt().await.is_err());
            assert_eq!(load(state.join("cursor.json"))?, cursor);
        }
        if slot == 3 {
            // Different textual representations of a contiguous range
            // have exactly the same effective CPU affinity.
            for stage in ["begin", "end"] {
                for task in record[stage]["sample"]["processes"][0]["tasks"]
                    .as_array_mut()
                    .unwrap()
                {
                    task["cpus"] = json!("0,1-2");
                }
            }
        }
        publish(&record)?;
        assert!(
            Series::Recover {
                state: state.clone(),
                slot: slot + 1
            }
            .run()
            .await
            .is_err()
        );
        adopt().await?;
        assert!(adopt().await.is_err());
    }
    let next = Series::Next {
        state: state.clone(),
    }
    .run()
    .await?;
    assert_eq!(next["complete"], true);
    let out = tmp.path().join("export");
    let summary = Series::Report {
        state: state.clone(),
        out: out.clone(),
    }
    .run()
    .await?;
    assert_eq!(summary["windows"], 8);
    assert_eq!(summary["comparisons"], 4);
    assert_eq!(summary["eligible_comparisons"], 3);
    assert_eq!(list(&summary["best_sustained"])?.len(), 3);
    let data = load(out.join("report.json"))?;
    for contrast in list(&data["comparisons"])? {
        let latency = contrast["eligible"] == true && contrast["point"]["rate"].is_number();
        assert_eq!(contrast["p99_pct"].is_number(), latency);
    }
    let csv = fs::read_to_string(out.join("observations.csv"))?;
    assert_eq!(csv.lines().count(), 1 + 8 * 4);
    for path in fs::read_dir(&out)? {
        let data = fs::read_to_string(path?.path())?;
        for secret in [
            "private-build",
            "guest-1",
            "alloc-1",
            "node-1",
            "/echo",
            "service.example",
            "AP+A",
        ] {
            assert!(!data.contains(secret), "private value in export");
        }
    }
    let receipt = state.join("window-0003/slot.json");
    let mut bad = load(&receipt)?;
    bad["previous"] = Value::Null;
    save(&receipt, &bad)?;
    let rejected = tmp.path().join("rejected");
    assert!(
        Series::Report {
            state,
            out: rejected.clone()
        }
        .run()
        .await
        .is_err()
    );
    assert!(!rejected.exists());
    Ok(())
}

use super::*;

fn published() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bench/results")
}

#[test]
fn published_export() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("portable.zip");
    let result = Verify {
        folder: published(),
        archive: Some(target.clone()),
    }
    .run()
    .unwrap();
    assert_eq!(result["trials"], 450);
    assert_eq!(result["offered"], 870_996_647);
    assert!(target.is_file());
}

fn copy_export() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for name in archive::NAMES {
        let path = published().join(name);
        if path.is_file() {
            fs::copy(path, tmp.path().join(name)).unwrap();
        }
    }
    tmp
}

// Refresh the manifest to exercise the semantic checks behind the file digests.
fn modify_csv(folder: &Path, name: &str, key: &str, value: &str) {
    let mut reader = csv::Reader::from_path(published().join(name)).unwrap();
    let mut header = reader.headers().unwrap().clone();
    let index = header.iter().position(|s| s == key).unwrap();
    let mut writer = csv::Writer::from_writer(vec![]);
    header = header
        .iter()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    writer.write_record(&header).unwrap();
    for (i, record) in reader.records().enumerate() {
        let record = record.unwrap();
        let mut cells = record.iter().collect::<Vec<_>>();
        if i == 0 {
            cells[index] = value;
        }
        writer.write_record(cells.into_iter().rev()).unwrap();
    }
    let bytes = writer.into_inner().unwrap();
    fs::write(folder.join(name), &bytes).unwrap();
    let path = folder.join("evidence.json");
    let mut bundle = crate::state::load(&path).unwrap();
    bundle["artifacts"][name] = json!(hash(std::str::from_utf8(&bytes).unwrap()));
    fs::write(path, serde_json::to_vec(&bundle).unwrap()).unwrap();
}

#[test]
fn rehashed_export_rejects_bad_calculations_and_foreign_workers() {
    let tmp = copy_export();
    let folder = tmp.path();
    for (name, key, value, reason) in [
        (
            "trials.csv",
            "web_cpu_us",
            "0",
            "incorrect derived web_cpu_us",
        ),
        ("pairs.csv", "goodput_change_pct", "99", "stale pairs.csv"),
        (
            "summary.csv",
            "all_web_cpu_us_median_pct",
            "99",
            "stale summary.csv",
        ),
        ("lambda.csv", "pair", "2", "unknown Lambda guest pair"),
        (
            "lambda.csv",
            "trace_sha256",
            &"0".repeat(64),
            "Lambda traces differ",
        ),
    ] {
        modify_csv(folder, name, key, value);
        let err = Verify {
            folder: folder.into(),
            archive: None,
        }
        .run()
        .unwrap_err();
        assert!(format!("{err:#}").contains(reason), "{err:#}");
        for restore in [name, "evidence.json"] {
            fs::copy(published().join(restore), folder.join(restore)).unwrap();
        }
    }
}

#[test]
fn column_order_and_numeric_rendering_do_not_change_results() {
    let tmp = copy_export();
    let folder = tmp.path();
    modify_csv(folder, "pairs.csv", "goodput_change_pct", "0.0000270");
    modify_csv(folder, "trials.csv", "rate", "1.25e5");
    Verify {
        folder: folder.into(),
        archive: None,
    }
    .run()
    .unwrap();
}

#[test]
fn rejects_changed_stop_boundary_and_insufficient_probe() {
    let mut files = Files::read(&published(), false).unwrap();
    let rows = files.rows("trials.csv").unwrap();
    let mut bundle: Value = serde_json::from_str(files.get("evidence.json").unwrap()).unwrap();
    let stop = &mut bundle["pairs"][2]["stopped_panels"]["transfer"]["excluded"];
    stop.as_array_mut().unwrap().pop();
    files.0.insert("evidence.json".into(), bundle.to_string());
    assert!(
        evidence::check(&files, &rows)
            .err()
            .unwrap()
            .to_string()
            .contains("stop boundary")
    );
    let mut bundle = crate::state::load(published().join("evidence.json")).unwrap();
    bundle["pairs"][2]["preflights"]["transfer"]["mbps_by_observer_then_sender"]["driver"]["server"]
        [0] = json!(1);
    files.0.insert("evidence.json".into(), bundle.to_string());
    assert!(
        evidence::check(&files, &rows)
            .err()
            .unwrap()
            .to_string()
            .contains("insufficient")
    );
}

#[test]
fn archive_requires_closure_filters_identifiers_and_never_overwrites() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("portable.zip");
    let mut files = Files::default();
    files.0.insert("fleet.json".into(), "private".into());
    assert!(archive::package(&files, &target).is_err());
    files.0.insert("evidence.json".into(), "{}".into());
    for secret in [
        "192.0.2.1",
        "sg-abcdef01234567890",
        "arn:aws:",
        "123456789012",
        "X-Amz-Signature=",
    ] {
        files.0.insert("trials.csv".into(), secret.into());
        assert!(archive::package(&files, &target).is_err());
        assert!(!target.exists());
    }
    files.0.insert("trials.csv".into(), "sample".into());
    files
        .0
        .insert("README.md".into(), "[guide](../README.md#section)".into());
    assert_eq!(archive::package(&files, &target).unwrap(), 3);
    assert!(archive::package(&files, &target).is_err());
    let mut zip = zip::ZipArchive::new(fs::File::open(target).unwrap()).unwrap();
    assert!(zip.by_name("fleet.json").is_err());
    let mut readme = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("README.md").unwrap(), &mut readme).unwrap();
    assert_eq!(readme, "guide in \x60bench/README.md\x60");
}

#[cfg(unix)]
#[test]
fn rejects_links() {
    let tmp = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        published().join("trials.csv"),
        tmp.path().join("trials.csv"),
    )
    .unwrap();
    assert!(Files::read(tmp.path(), true).is_err());
}

#[test]
fn lambda_table_requires_replay_evidence() {
    let mut files = Files::read(&published(), false).unwrap();
    let rows = files.rows("trials.csv").unwrap();
    let proof = evidence::check(&files, &rows).unwrap();
    assert!(evidence::workers(&files, &evidence::Proof::default()).is_err());
    files.0.remove("lambda.csv");
    assert!(evidence::workers(&files, &proof).is_err());
}

#[test]
fn viewer_and_auxiliary_tables_must_match_trials() {
    let mut files = Files::read(&published(), false).unwrap();
    let rows = files.rows("trials.csv").unwrap();
    let proof = evidence::check(&files, &rows).unwrap();
    let pairs = files.rows("pairs.csv").unwrap();
    let html = files.0.get_mut("explore.html").unwrap();
    *html = html.replacen("[\"busy\",\"busy\"", "[\"busy\",\"other\"", 1);
    assert!(reports::check(&files, &rows, &pairs, &proof).is_err());
    let deadlines = files.0.get_mut("deadlines.csv").unwrap();
    deadlines.truncate(deadlines.rfind('\n').unwrap());
    deadlines.truncate(deadlines.rfind('\n').unwrap());
    assert!(
        auxiliary::check(&files, &rows, &pairs, &proof)
            .unwrap_err()
            .to_string()
            .contains("missing scheduled deadlines")
    );
}

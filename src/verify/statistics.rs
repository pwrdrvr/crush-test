use super::*;

const METRICS: [&str; 9] = [
    "web_cpu_us",
    "web_switches",
    "goodput",
    "latency_p50_us",
    "latency_p95_us",
    "latency_p99_us",
    "latency_p999_us",
    "price_cpu_us",
    "gen_cpu_us",
];
const ARMS: [(&str, &str); 8] = [
    ("T", "U"),
    ("TI", "UI"),
    ("T", "AA"),
    ("U", "UU"),
    ("T", "T1"),
    ("TP4", "UP4"),
    ("TP4", "T"),
    ("UP4", "U"),
];

pub(super) fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    values[(values.len() - 1) / 2].midpoint(values[mid])
}

fn key(r: &Value, fields: &str) -> Vec<String> {
    fields
        .split_whitespace()
        .map(|k| r[k].to_string())
        .collect()
}

pub(super) fn compare(
    name: &str,
    actual: &[Value],
    expected: &[Value],
    fields: &str,
) -> Result<()> {
    ensure!(actual.len() == expected.len(), "stale {name} row count");
    let mut index: BTreeMap<_, _> = actual.iter().map(|r| (key(r, fields), r)).collect();
    for expected in expected {
        let actual = index
            .remove(&key(expected, fields))
            .with_context(|| format!("stale {name} row identity"))?;
        ensure!(
            actual.as_object().unwrap().len() == expected.as_object().unwrap().len(),
            "wrong {name} columns"
        );
        for (k, v) in expected.as_object().unwrap() {
            let matches = if v.is_f64() {
                actual[k]
                    .as_f64()
                    .is_some_and(|x| close(x, v.as_f64().unwrap()))
            } else {
                actual.get(k) == Some(v)
            };
            ensure!(matches, "stale {name} {k} for {}", expected["series"]);
        }
    }
    Ok(())
}

pub(super) fn check(files: &Files, rows: &[Value]) -> Result<Vec<Value>> {
    let mut blocks = BTreeMap::<_, BTreeMap<_, _>>::new();
    for r in rows {
        let arms = blocks.entry(key(r, "pair panel series block")).or_default();
        ensure!(arms.insert(label(r, "arm")?, r).is_none(), "duplicate arm");
    }
    let mut pairs = vec![];
    for arms in blocks.values() {
        for (a, b) in ARMS {
            let (Some(x), Some(y)) = (arms.get(a), arms.get(b)) else {
                continue;
            };
            same(x, y, "plan_sha256 server_hash driver_hash")?;
            let mut r = json!({"pair":x["pair"],"panel":x["panel"],"series":x["series"],"block":x["block"],"baseline":a,"candidate":b});
            for k in METRICS {
                let base = number(x, k)?;
                let candidate = number(y, k)?;
                r[format!("{k}_change_pct")] = if base == 0. {
                    Value::Null
                } else {
                    json!(100. * (candidate / base - 1.))
                };
            }
            r["both_network_checked"] =
                json!(count(x, "network_checked")?.min(count(y, "network_checked")?));
            r["both_clean_fixed"] = if x["rate"] == 0 {
                Value::Null
            } else {
                json!(count(x, "clean_fixed")?.min(count(y, "clean_fixed")?))
            };
            pairs.push(r);
        }
    }
    let actual = files.rows("pairs.csv")?;
    compare(
        "pairs.csv",
        &actual,
        &pairs,
        "pair panel series block baseline candidate",
    )?;
    let fields = "pair panel series baseline candidate";
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for p in &pairs {
        groups.entry(key(p, fields)).or_default().push(p)
    }
    let mut summaries = vec![];
    for group in groups.values() {
        let mut r = json!({});
        for k in fields.split_whitespace() {
            r[k] = group[0][k].clone()
        }
        r["blocks"] = json!(group.len());
        r["network_checked_blocks"] = json!(
            group
                .iter()
                .filter(|v| v["both_network_checked"] == 1)
                .count()
        );
        let clean: Vec<_> = group
            .iter()
            .copied()
            .filter(|v| v["both_clean_fixed"] == 1)
            .collect();
        r["clean_blocks"] = if group[0]["both_clean_fixed"].is_null() {
            Value::Null
        } else {
            json!(clean.len())
        };
        for (set, selected) in [("all", group), ("clean", &clean)] {
            // Price and generator costs appear only in the individual contrasts.
            for metric in &METRICS[..7] {
                let col = format!("{metric}_change_pct");
                let mut vals: Vec<_> = selected.iter().filter_map(|v| v[&col].as_f64()).collect();
                let summary = if vals.is_empty() {
                    [Value::Null, Value::Null, Value::Null, Value::Null]
                } else {
                    [
                        json!(median(&mut vals)),
                        json!(vals.first()),
                        json!(vals.last()),
                        json!(vals.iter().filter(|&&v| v < 0.).count()),
                    ]
                };
                for (suffix, value) in ["median_pct", "min_pct", "max_pct", "lower_blocks"]
                    .into_iter()
                    .zip(summary)
                {
                    r[format!("{set}_{metric}_{suffix}")] = value;
                }
            }
        }
        summaries.push(r);
    }
    compare(
        "summary.csv",
        &files.rows("summary.csv")?,
        &summaries,
        fields,
    )?;
    Ok(actual)
}

pub(super) fn history(files: &Files, rows: &[Value]) -> Result<()> {
    let mut original = BTreeSet::new();
    for seed in [261227337, 261227338] {
        for route in ["/fork", "/quote"] {
            for rate in [50000, 125000] {
                original.insert((format!("intel-oha-{seed}"), route.to_owned(), rate));
            }
        }
    }
    let mut recent = vec![];
    for r in files.rows("historical.csv")? {
        let name = label(&r, "series")?;
        if name.starts_with("offhost-") {
            recent.push(r)
        } else {
            ensure!(
                original.remove(&(
                    name.to_owned(),
                    label(&r, "route")?.to_owned(),
                    count(&r, "rate")?
                )),
                "wrong historical set"
            );
        }
    }
    ensure!(original.is_empty(), "missing historical set");
    let mut groups = BTreeMap::<_, BTreeMap<_, _>>::new();
    for r in rows {
        let panel = label(r, "panel")?;
        let arm = label(r, "arm")?;
        if !matches!(panel, "medium" | "busy" | "confirm")
            || !matches!(arm, "T" | "U" | "TI" | "UI")
        {
            continue;
        }
        ensure!(r["correct"] == r["offered"], "incomplete pilot");
        let series = format!("offhost-{}-{panel}", r["pair"]);
        let group = groups
            .entry((series, count(r, "rate")?, label(r, "route")?))
            .or_default();
        let web = number(r, "web_cpu_us")?;
        let values = [
            web,
            web + number(r, "price_cpu_us")? + number(r, "gen_cpu_us")?,
            number(r, "latency_p99_us")?,
            number(r, "latency_p999_us")?,
        ];
        ensure!(
            group
                .insert((count(r, "block")?, &arm[..1]), (r, values))
                .is_none(),
            "duplicate historical trial"
        );
    }
    let mut expected = vec![];
    for ((series, rate, route), g) in groups {
        ensure!(
            g.len() == 16 && (0..8).all(|i| g.contains_key(&(i, "U")) && g.contains_key(&(i, "T"))),
            "incomplete series"
        );
        let mut r = json!({"series":series,"rate":rate,"route":route,"blocks":8});
        for (k, field) in [("replies_per_trial", "correct"), ("measured_s", "seconds")] {
            let mut values = g
                .values()
                .map(|(t, _)| number(t, field))
                .collect::<Result<Vec<_>>>()?;
            r[k] = json!(median(&mut values));
        }
        for (j, name) in ["web_cpu", "combined_cpu", "p99", "p999"]
            .iter()
            .enumerate()
        {
            let mut changes = vec![];
            for i in 0..8 {
                let base = g[&(i, "T")].1[j];
                ensure!(base > 0., "invalid historical baseline");
                changes.push(100. * (g[&(i, "U")].1[j] / base - 1.));
            }
            let center = median(&mut changes);
            r[format!("{name}_change_pct")] = json!(center);
            r[format!("{name}_lower")] = json!(changes.iter().filter(|&&v| v < 0.).count());
            r[format!("{name}_mad_pp")] = json!(mad(changes, center));
            for arm in ["T", "U"] {
                let mut values = (0..8).map(|i| g[&(i, arm)].1[j]).collect::<Vec<_>>();
                let mid = median(&mut values);
                ensure!(mid > 0., "invalid historical median");
                r[format!("{name}_{arm}_relative_mad_pct")] = json!(mad(values, mid) * 100. / mid);
            }
        }
        expected.push(r);
    }
    compare("historical.csv", &recent, &expected, "series rate route")
}

fn mad(mut values: Vec<f64>, center: f64) -> f64 {
    for v in &mut values {
        *v = (*v - center).abs()
    }
    median(&mut values)
}

//! Validate data, allowing the renderer to change prose, layout and column order.
use super::*;
use statistics::median;

const CAPACITY: [&str; 5] = ["pressure", "headroom", "upstream", "width", "sustained"];
const CONTROLS: [&str; 4] = ["control", "confirm", "quick", "duration"];

fn flags(r: &Value) -> Result<Vec<&'static str>> {
    let mut issues = Vec::new();
    for (issue, failed) in [
        (
            "delivery",
            r["errors"] != 0
                || r["dropped"] != 0
                || number(r, "goodput")? < 0.99 * number(r, "rate")?,
        ),
        ("variation", number(r, "goodput_cv_pct")? > 3.),
        ("driver", number(r, "gen_pct")? >= 80.),
        ("price", number(r, "price_pct")? >= 80.),
        ("NIC", number(r, "nic_pct")? >= 50.),
        ("ENA", r["network_checked"] == 0),
        ("no probe", r["probe_margin"].is_null()),
        ("link", r["probe_margin"].as_f64().is_some_and(|v| v <= 2.)),
    ] {
        if failed {
            issues.push(issue)
        }
    }
    Ok(issues)
}

pub(super) fn check(
    files: &Files,
    rows: &[Value],
    pairs: &[Value],
    proof: &evidence::Proof,
) -> Result<()> {
    viewer(files.get("explore.html")?, rows, proof).context("stale explore.html")?;
    let capacity = files.get("capacity.md")?;
    let repeat = files.get("repeatability.md")?;
    ensure!(
        !capacity.trim().is_empty() && !repeat.trim().is_empty(),
        "empty Markdown report"
    );
    if capacity.contains("Checks to review") {
        capacity_table(capacity, rows).context("stale capacity.md")?;
    }
    if repeat.contains("Unslow A/A %") {
        controls_table(repeat, rows, pairs).context("stale repeatability.md")?;
    }
    Ok(())
}

fn viewer(html: &str, rows: &[Value], proof: &evidence::Proof) -> Result<()> {
    for (pair, panel, done, total) in &proof.stops {
        ensure!(
            html.contains(panel)
                && html.contains(&pair.to_string())
                && html.contains(&done.to_string())
                && html.contains(&total.to_string())
                && html.contains("ENA"),
            "missing transfer exclusion"
        );
    }
    let data = html
        .split("<script")
        .skip(1)
        .filter_map(|s| s.split_once('>'))
        .find(|(tag, _)| tag.contains("application/json") || tag.contains("id=\"data\""))
        .and_then(|(_, body)| body.split_once("</script>"))
        .context("missing embedded trial data")?
        .0;
    let data: Value = serde_json::from_str(data)?;
    let (header, records) = if data[0].is_array() && data[1].is_array() {
        (&data[0], list(&data[1])?)
    } else if data.is_object() {
        (&data["fields"], list(&data["rows"])?)
    } else {
        (&Value::Null, list(&data)?)
    };
    ensure!(records.len() == rows.len(), "viewer row count");
    let mut keys = vec![];
    if !header.is_null() {
        for k in list(header)? {
            keys.push(text(k)?);
        }
        ensure!(
            keys.iter().collect::<BTreeSet<_>>().len() == keys.len(),
            "duplicate viewer column"
        );
    }
    for (record, r) in records.iter().zip(rows) {
        let mut view = json!({});
        if record.is_array() {
            let cells = list(record)?;
            ensure!(cells.len() == keys.len(), "viewer row width");
            for (&k, v) in keys.iter().zip(cells) {
                view[k] = v.clone()
            }
        } else {
            view = record.clone()
        }
        if let Some(raw) = view["per_second"].as_str() {
            view["per_second"] = serde_json::from_str(raw)?;
        }
        same(&view, r, "panel series arm per_second")?;
        for field in ["pair", "block", "correct", "offered"] {
            ensure!(
                number(&view, field)? == number(r, field)?,
                "wrong viewer {field}"
            );
        }
        let capacity = CAPACITY.contains(&label(r, "panel")?);
        if capacity && view.get("checks").is_some() {
            ensure!(view["checks"] == json!(flags(r)?), "wrong capacity checks");
        } else {
            ensure!(view["checks"].is_null(), "unexpected capacity checks")
        }
        for (k, v) in view.as_object().context("invalid viewer row")? {
            if k == "checks" {
                continue;
            }
            let actual = r.get(k).context("unknown viewer column")?;
            if let Some(n) = actual.as_f64() {
                ensure!(close(num(v)?, n), "bad viewer {k}");
            } else {
                ensure!(v == actual, "bad viewer {k}")
            }
        }
        for k in [
            "goodput",
            "web_cpu_us",
            "latency_p99_us",
            "latency_p999_us",
            "tail_n",
            "tail_mean_release_us",
            "tail_mean_prior_response_us",
            "tail_mean_ready_to_send_us",
            "tail_mean_send_to_verified_us",
            "tail_waited_pct",
        ] {
            number(r, k)?;
        }
    }
    Ok(())
}

// Compare the established table formats independently of the surrounding text.
fn normalized_cell(cell: &str) -> String {
    cell.replace(',', "")
        .split_whitespace()
        .flat_map(|part| part.split_inclusive(['/', '%', '×']))
        .map(|token| {
            let bare = token.trim_end_matches(['/', '%', '×']);
            if let Ok(n) = bare.parse::<f64>() {
                format!("{n}{}", &token[bare.len()..])
            } else {
                token.to_owned()
            }
        })
        .collect()
}
fn compare_rows(md: &str, expected: Vec<String>) -> Result<()> {
    let headers = if md.contains("Checks to review") {
        "Lanes|Offered/s|D / P|Runtime|Correct/s|p99 / p99.9|Misses|CV %|D / P CPU %|NIC %|Link|Pass|Checks to review"
    } else {
        "Pair / experiment|Offered/s|Warm + measured s|Valid windows|Wall s|Unslow CPU|Lower CPU|p99 / p99.9|Tokio A/A %|Unslow A/A %"
    };
    let mut order = vec![];
    let mut actual = vec![];
    for line in md.lines().map(str::trim).filter(|s| s.starts_with('|')) {
        let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
        if cells.contains(&"Offered/s") {
            order = headers
                .split('|')
                .map(|h| {
                    cells
                        .iter()
                        .position(|&k| k == h)
                        .context("missing report column")
                })
                .collect::<Result<Vec<_>>>()?;
        } else if !order.is_empty()
            && !cells
                .iter()
                .all(|cell| cell.trim_matches(['-', ':']).is_empty())
        {
            ensure!(
                cells.len() == order.len() && order.iter().all(|&i| i < cells.len()),
                "wrong report width"
            );
            actual.push(
                order
                    .iter()
                    .map(|&i| normalized_cell(cells[i]))
                    .collect::<Vec<_>>(),
            );
        }
    }
    actual.sort();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|s| {
            s.trim_end_matches('|')
                .split('|')
                .map(normalized_cell)
                .collect::<Vec<_>>()
        })
        .collect();
    expected.sort();
    ensure!(
        expected == actual,
        "report rows disagree with trial measurements"
    );
    Ok(())
}

fn capacity_table(md: &str, rows: &[Value]) -> Result<()> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for r in rows {
        let panel = label(r, "panel")?;
        if CAPACITY.contains(&panel) {
            let engine = if label(r, "arm")?.starts_with('T') {
                "Tokio"
            } else {
                "Unslow"
            };
            groups
                .entry((
                    count(r, "pair")?,
                    panel,
                    count(r, "lanes")?,
                    count(r, "rate")?,
                    count(r, "driver_workers")?,
                    count(r, "price_workers")?,
                    engine,
                ))
                .or_default()
                .push(r);
        }
    }
    let mut expected = vec![];
    for ((_, _, lanes, rate, driver, price, engine), group) in groups {
        let mut reasons = BTreeSet::new();
        let mut passed = 0;
        let mut misses = 0;
        let mut margin = f64::INFINITY;
        for r in &group {
            let issues = flags(r)?;
            passed += usize::from(issues.is_empty());
            reasons.extend(issues);
            misses += count(r, "deadline_misses")?;
            margin = margin.min(r["probe_margin"].as_f64().unwrap_or(0.));
        }
        let demand = if rate == 0 {
            "Closed".into()
        } else {
            rate.to_string()
        };
        let issues = if reasons.is_empty() {
            "—".into()
        } else {
            reasons.into_iter().collect::<Vec<_>>().join(", ")
        };
        let link = if margin > 0. {
            format!("{margin:.2}×")
        } else {
            "—".into()
        };
        let values = |k: &str| {
            group
                .iter()
                .map(|r| number(r, k))
                .collect::<Result<Vec<_>>>()
        };
        let mid = |k: &str| -> Result<f64> { Ok(median(&mut values(k)?)) };
        let high = |k: &str| -> Result<f64> { Ok(values(k)?.into_iter().fold(0., f64::max)) };
        expected.push(format!("{lanes}|{demand}|{driver}/{price}|{engine}|{:.0}|{:.0}/{:.0}|{misses}|{:.2}|{:.1}/{:.1}|{:.1}|{link}|{passed}/{}|{issues}|",
            mid("goodput")?,mid("latency_p99_us")?,mid("latency_p999_us")?,high("goodput_cv_pct")?,high("gen_pct")?,high("price_pct")?,high("nic_pct")?,group.len()));
    }
    compare_rows(md, expected)
}

fn controls_table(md: &str, rows: &[Value], pairs: &[Value]) -> Result<()> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for r in rows {
        let panel = label(r, "panel")?;
        if CONTROLS.contains(&panel) {
            groups
                .entry((count(r, "pair")?, panel, label(r, "series")?))
                .or_default()
                .push(r);
        }
    }
    let mut expected = vec![];
    for ((pair, panel, series), group) in groups {
        let r = group[0];
        let mut valid = 0;
        let mut wall = 0.;
        for t in &group {
            valid += usize::from(
                t["clean_fixed"] == 1
                    && t["network_checked"] == 1
                    && number(t, "gen_pct")? < 80.
                    && number(t, "price_pct")? < 80.
                    && number(t, "nic_pct")? < 50.,
            );
            wall += number(t, "trial_s")?;
        }
        let mut wins = 0;
        let mut effects = vec![];
        for (a, b) in [("T", "U"), ("T", "AA"), ("U", "UU")] {
            let selected: Vec<_> = pairs
                .iter()
                .filter(|p| {
                    p["pair"] == pair
                        && p["panel"] == panel
                        && p["series"] == series
                        && p["baseline"] == a
                        && p["candidate"] == b
                })
                .collect();
            if b == "U" {
                ensure!(selected.len() * 4 == group.len(), "unmatched repeat blocks")
            }
            if selected.is_empty() {
                effects.push("—".into());
                continue;
            }
            let mut result = vec![];
            for metric in [
                "web_cpu_us_change_pct",
                "latency_p99_us_change_pct",
                "latency_p999_us_change_pct",
            ] {
                let mut values = selected
                    .iter()
                    .map(|p| number(p, metric))
                    .collect::<Result<Vec<_>>>()?;
                if b == "U" {
                    if result.is_empty() {
                        wins = values.iter().filter(|&&x| x < 0.).count();
                    }
                    result.push(format!("{:+.2}%", median(&mut values)));
                } else {
                    for v in &mut values {
                        *v = v.abs()
                    }
                    result.push(format!("{:.2}", median(&mut values)));
                }
            }
            if b == "U" {
                effects.push(format!(
                    "{}|{wins}/{}|{}/{}",
                    result[0],
                    selected.len(),
                    result[1],
                    result[2]
                ));
            } else {
                effects.push(result.join("/"));
            }
        }
        expected.push(format!(
            "{pair}/{panel}|{}|{}+{}|{valid}/{}|{wall:.1}|{}|",
            r["rate"],
            number(r, "warmup_ms")? / 1000.,
            r["seconds"],
            group.len(),
            effects.join("|")
        ));
    }
    compare_rows(md, expected)
}

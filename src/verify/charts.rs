//! Check data labels and plotted samples independently of the SVG styling.
use super::*;

fn chart<'a>(files: &'a Files, name: &str) -> Result<&'a str> {
    let svg = files.get(name)?;
    ensure!(
        svg.contains("<svg") && svg.trim_end().ends_with("</svg>"),
        "invalid {name}"
    );
    Ok(svg)
}

pub(super) fn rates(files: &Files, pairs: &[Value]) -> Result<()> {
    let svg = chart(files, "crossover.svg")?.replace(',', "");
    let mut titles = svg
        .split("<title>")
        .skip(1)
        .filter_map(|s| s.split_once("</title>").map(|x| x.0));
    for col in ["web_cpu_us_change_pct", "latency_p99_us_change_pct"] {
        for rate in (62500..=125000).step_by(12500) {
            let series = format!("knee{rate}");
            let mut values = vec![];
            for p in pairs.iter().filter(|p| {
                p["pair"] == 3
                    && p["panel"] == "knee"
                    && p["series"] == series
                    && p["baseline"] == "T"
                    && p["candidate"] == "U"
            }) {
                ensure!(
                    p["both_clean_fixed"] == 1 && p["both_network_checked"] == 1,
                    "unclean rate series"
                );
                values.push(number(p, col)?);
            }
            ensure!(values.len() == 4, "incomplete rate series");
            let median = statistics::median(&mut values);
            let title = format!(
                "{rate}/s · median {median:+.2}% · range {:+.2} to {:+.2}%",
                values[0], values[3]
            );
            ensure!(titles.next() == Some(&title), "stale crossover.svg");
        }
    }
    ensure!(titles.next().is_none(), "extra crossover series");
    Ok(())
}

pub(super) fn lanes(files: &Files, rows: &[Value]) -> Result<()> {
    let svg = chart(files, "lane-spread.svg")?.replace(',', "");
    let mut titles = svg
        .split("<title>")
        .skip(1)
        .filter_map(|s| s.split_once("</title>").map(|x| x.0));
    for arm in ["T", "U"] {
        for block in 0..4 {
            let r = rows
                .iter()
                .find(|r| {
                    r["pair"] == 4
                        && r["panel"] == "upstream"
                        && r["arm"] == arm
                        && r["block"] == block
                })
                .context("missing chart lane trial")?;
            let odd = bins(r, "odd")?;
            ensure!(
                odd.len() == 12 && r["odd_lanes"] == 128,
                "wrong lane profile"
            );
            for n in odd {
                ensure!(
                    titles.next() == Some(format!("{n} replies").as_str()),
                    "stale lane-spread.svg"
                );
            }
            ensure!(
                svg.contains(&format!(">{:.1}%<", number(r, "odd_dip_pct")?))
                    && svg.contains(&format!(">{} / 128<", r["odd_lanes_slower"])),
                "stale lane label"
            );
        }
    }
    ensure!(titles.next().is_none(), "extra lane data");
    Ok(())
}

pub(super) fn queue(files: &Files, groups: &BTreeMap<&str, Vec<&Value>>) -> Result<()> {
    let svg = chart(files, "backlog.svg")?;
    let mut blocks = Vec::new();
    for group in groups.values().filter(|g| g[0]["arm"] == "U") {
        let misses = group
            .iter()
            .map(|r| count(r, "misses_due_ms"))
            .sum::<Result<u64>>()?;
        blocks.push((std::cmp::Reverse(misses), count(group[0], "block")?, group));
    }
    ensure!(blocks.len() == 4, "missing paired windows");
    blocks.sort_by_key(|b| (b.0, b.1));
    let mut plots = svg
        .split("points=\"")
        .skip(1)
        .filter_map(|s| s.split_once('"').map(|x| x.0));
    for (column, (_, block, group)) in blocks.into_iter().take(2).enumerate() {
        ensure!(
            group.len() == 121
                && group[60]["relative_ms"] == 0
                && svg.contains(&format!("Block {} ", block + 1)),
            "wrong backlog window"
        );
        for (field, filled) in [
            ("awaiting_send", true),
            ("in_flight", true),
            ("outstanding", false),
            ("correct_ms", false),
        ] {
            let points = plots
                .next()
                .context("missing backlog plot")?
                .split_whitespace()
                .collect::<Vec<_>>();
            ensure!(
                points.len() == 121 + 2 * usize::from(filled),
                "incomplete backlog plot"
            );
            for (i, s) in group.iter().enumerate() {
                let (x, y) = points[i + usize::from(filled)]
                    .split_once(',')
                    .context("bad plot coordinates")?;
                let amount = number(s, field)?
                    + if field == "awaiting_send" {
                        number(s, "in_flight")?
                    } else {
                        0.
                    };
                let expected = if field == "correct_ms" {
                    549. - amount * 0.236
                } else {
                    373. - amount * 0.085
                };
                ensure!(
                    s["offered_ms"] == 250
                        && (x.parse::<f64>()?
                            - (86. + column as f64 * 540. + i as f64 * 454. / 120.))
                            .abs()
                            <= 0.00501
                        && (y.parse::<f64>()? - expected).abs() <= 0.05001,
                    "stale backlog.svg"
                );
            }
        }
    }
    ensure!(plots.next().is_none(), "extra backlog data");
    Ok(())
}

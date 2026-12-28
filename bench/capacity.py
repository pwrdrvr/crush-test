"""Show all capacity samples and failures of the pilot's descriptive thresholds."""

import csv
import sys
from collections import defaultdict
from pathlib import Path
from statistics import median

PANELS = {
    "pressure": "Connection sweep",
    "headroom": "Generator workers",
    "upstream": "Price service workers",
    "width": "Extended connection sweep",
    "sustained": "Matched fixed rates",
}


def flags(row):
    """A clean window is necessary but not sufficient to demonstrate a ceiling."""
    failures = []
    if row["errors"] or row["dropped"] or row["goodput"] < 0.99 * row["rate"]:
        failures.append("delivery")
    if row["goodput_cv_pct"] > 3:
        failures.append("variation")
    if row["gen_pct"] >= 80:
        failures.append("driver")
    if row["price_pct"] >= 80:
        failures.append("price")
    if row["nic_pct"] >= 50:
        failures.append("NIC")
    if not row["network_checked"]:
        failures.append("ENA")
    if row["probe_margin"] is None:
        failures.append("no probe")
    elif row["probe_margin"] <= 2:
        failures.append("link")
    return failures


def summarize_file(path):
    keys = (
        "goodput",
        "errors",
        "dropped",
        "rate",
        "goodput_cv_pct",
        "gen_pct",
        "price_pct",
        "nic_pct",
        "network_checked",
        "probe_margin",
        "correct",
        "deadline_misses",
        "latency_p99_us",
        "latency_p999_us",
    )
    panels = defaultdict(lambda: defaultdict(list))
    with path.open(newline="") as f:
        for r in csv.DictReader(f):
            if r["panel"] not in PANELS:
                continue
            panel = panels[int(r["pair"]), r["panel"]]
            arm = {"T": "Tokio", "U": "Unslow", "TP4": "Tokio", "UP4": "Unslow"}[r["arm"]]
            group = (
                int(r["lanes"]),
                int(r["rate"]),
                int(r["driver_workers"]),
                int(r["price_workers"]),
                arm,
            )
            panel[group].append({k: float(r[k]) if r[k] else None for k in keys})
    parts = [
        "# Sustained goodput checks",
        "Rates are medians of validated replies per measured second, excluding drain. Each row keeps all trials at one setting. Latencies are trial medians in µs. Misses are counts of correct replies later than 5 ms across those trials.",
        "Each passing window had no errors or drops, delivered at least 99% of scheduled demand if applicable, and stayed at or below 3% variation in one-second goodput (population standard deviation divided by mean). The driver and price service each needed under 80% of their assigned CPUs. The busiest NIC direction had to stay below half of baseline, all ENA allowance counters had to stay clear, and the slowest measured calibration had to exceed twice the busiest observed direction. A missing probe makes that margin unknown.",
        "The table shows the maximum CV, CPU and NIC percentages and minimum bandwidth multiple across each row. D and P denote driver and price worker counts. For closed loop, read latency from lane availability. Fixed rates measure from intended arrival. Check for further gains with more lanes and generator workers before concluding that a server plateau exists.",
    ]
    for pair, panel in sorted(panels, key=lambda x: (x[0], list(PANELS).index(x[1]))):
        parts.append(f"## Pair {pair} · {PANELS[panel]}")
        lines = [
            "| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |",
            "| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
        ]
        for (lanes, rate, driver, price, arm), group in sorted(panels[pair, panel].items()):

            def med(k, group=group):
                return median(r[k] for r in group)

            def high(k, group=group):
                return max(r[k] for r in group)

            issues = [flags(r) for r in group]
            review = ", ".join(sorted({f for z in issues for f in z})) or "—"
            ok = sum(not z for z in issues)
            margin = min(r["probe_margin"] or 0 for r in group)
            link = f"{margin:.2f}×" if margin else "—"
            demand = f"{rate:,}" if rate else "Closed"
            lines.append(
                f"| {lanes} | {demand} | {driver} / {price} | {arm} | {med('goodput'):,.0f} | "
                f"{med('latency_p99_us'):,.0f} / {med('latency_p999_us'):,.0f} | "
                f"{sum(int(r['deadline_misses']) for r in group):,} | {high('goodput_cv_pct'):.2f} | "
                f"{high('gen_pct'):.1f} / {high('price_pct'):.1f} | {high('nic_pct'):.1f} | "
                f"{link} | {ok}/{len(group)} | {review} |"
            )
        parts.append("\n".join(lines))
    if not panels:
        parts.append("This export has no pressure or high-rate panel.")
    return "\n\n".join(parts) + "\n"


if __name__ == "__main__":
    print(summarize_file(Path(sys.argv[1]) / "trials.csv"), end="")

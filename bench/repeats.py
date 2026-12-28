"""Compare measurement time and within-block variation on repeated controls."""

import csv
from collections import defaultdict
from statistics import median

from cloud.fleet import require

PANELS = {"control", "confirm", "quick", "duration"}


def agreement(a, b):
    return a * b > 0 and abs(a - b) <= 2


def healthy(row):
    return (
        int(row["clean_fixed"]) == 1
        and int(row["network_checked"]) == 1
        and int(row["errors"]) == 0
        and max(float(row[k]) for k in ("gen_pct", "price_pct")) < 80
        and float(row["nic_pct"]) < 50
    )


def summarize_repeats(folder):
    totals = defaultdict(list)
    contrasts = defaultdict(lambda: defaultdict(list))
    for name in ("trials", "pairs"):
        with (folder / (name + ".csv")).open(newline="") as f:
            for row in csv.DictReader(f):
                if row["panel"] not in PANELS:
                    continue
                key = (int(row["pair"]), row["panel"], row["series"])
                if name == "trials":
                    totals[key].append(row)
                else:
                    contrasts[key][row["baseline"], row["candidate"]].append(row)
    sections = [
        "# Repeated controls and time per comparison",
        "Use the median change within matched blocks for the CPU effect. A/A columns give the median **absolute** percentage change between two runs of the same executable and schedule in that block, for server CPU, arrival p99 and p99.9 respectively. Do not pool requests across blocks.",
        "A healthy window has zero drops and errors, at least 99% of offered work completed in the window, clear ENA counters, under 80% of assigned CPUs for the driver and price processes and under 50% of baseline bandwidth. These checks qualify a fixed-rate screen. Capacity requires additional tests.",
    ]
    if not totals:
        return "\n\n".join(sections + ["No repeated controls in this export."]) + "\n"
    lines = [
        "| Pair / experiment | Offered/s | Warm + measured s | Valid windows | Wall s | Unslow CPU | Lower CPU | p99 / p99.9 | Tokio A/A % | Unslow A/A % |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    duration = defaultdict(dict)
    for key, trials in sorted(totals.items()):
        pair, panel, _ = key
        rate, seconds, warm = [int(trials[0][k]) for k in ("rate", "seconds", "warmup_ms")]
        group = contrasts[key]
        diffs = ("web_cpu_us_change_pct", "latency_p99_us_change_pct", "latency_p999_us_change_pct")

        def repeat(arm, other, group=group, diffs=diffs):
            rows = group.get((arm, other))
            if not rows:
                return "—"
            values = [median(abs(float(r[k])) for r in rows) for k in diffs]
            return " / ".join(f"{v:.2f}" for v in values)

        effect = group["T", "U"]
        require(len(effect) * 4 == len(trials), "unmatched repeat blocks")
        cpu, p99, p999 = [median(float(r[k]) for r in effect) for k in diffs]
        wins = sum(float(r[diffs[0]]) < 0 for r in effect)
        valid = sum(healthy(r) for r in trials)
        wall = sum(float(r["trial_s"]) for r in trials)
        lines.append(
            f"| {pair} / {panel} | {rate:,} | {warm / 1000:g} + {seconds} | {valid}/{len(trials)} | "
            f"{wall:.1f} | {cpu:+.2f}% | {wins}/{len(effect)} | {p99:+.2f}% / {p999:+.2f}% | "
            f"{repeat('T', 'AA')} | {repeat('U', 'UU')} |"
        )
        if panel == "duration":
            duration[pair][rate, seconds] = (cpu, wall, valid == len(trials))
    sections.extend(
        [
            "\n".join(lines),
            "Wall time sums trial setup, warmup, measurement, drain and checkpoint time across all four arms. It excludes fleet launch, shared setup, the gaps between trials and teardown. The control panel replaces the Unslow repeat with a one-worker stock arm.",
            "For a 5% p99 or 10% p99.9 regression threshold, a same-binary difference of that size is a warning to collect more evidence. A smaller median difference alone does not prove adequate precision.",
        ]
    )
    for pair, data in duration.items():
        sections.append(f"## Pair {pair} · Can the shorter protocol screen CPU changes?")
        sections.append(
            "The chosen screen requires healthy windows, the same direction and an absolute difference of at most two percentage points between the short and long median CPU effects at each rate. Warmup and measurement duration change together. Four blocks per rate and duration cannot prove equivalence."
        )
        for rate in (50000, 125000):
            short, _, a = data[rate, 10]
            long, _, b = data[rate, 30]
            result = "Passed" if a and b and agreement(short, long) else "Inconclusive"
            sections.append(
                f"**{rate:,}/s · {result}.** Short {short:+.2f}%, long {long:+.2f}%. The gap was {abs(short - long):.2f} percentage points."
            )
        quick, full = [sum(data[rate, sec][1] for rate in (50000, 125000)) for sec in (10, 30)]
        sections.append(
            f"The same 32 trials took {quick:.1f} s in the short protocol and {full:.1f} s in the long protocol. The longer protocol used {full / quick:.2f}× the trial time."
        )
    return "\n\n".join(sections) + "\n"

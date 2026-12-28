"""Render the pilot's fixed-rate /fork contrast from a verified pairs.csv."""

import argparse
import csv
from collections import defaultdict
from itertools import pairwise
from pathlib import Path
from statistics import median

from cloud.fleet import require


def chart(pairs, pair=3):
    by_rate = defaultdict(list)
    with pairs.open(newline="") as file:
        for row in csv.DictReader(file):
            if (int(row["pair"]), row["panel"], row["baseline"], row["candidate"]) == (
                pair,
                "knee",
                "T",
                "U",
            ):
                require(
                    row["both_clean_fixed"] == row["both_network_checked"] == "1",
                    "unclean rate series",
                )
                by_rate[int(row["series"].removeprefix("knee"))].append(row)
    rates = sorted(by_rate)
    require(rates == list(range(62500, 125001, 12500)), "incomplete rate series")
    require(
        all(sorted(int(r["block"]) for r in rows) == [0, 1, 2, 3] for rows in by_rate.values()),
        "incomplete blocks",
    )
    ink = "#173544"
    dim = "#506675"
    teal = "#006b58"
    orange = "#a74321"
    lines = [
        '<svg xmlns="http://www.w3.org/2000/svg" width="1130" height="527" viewBox="0 0 1130 527" role="img" aria-labelledby="title desc">',
        '<title id="title">Server CPU and p99 changes across offered rates</title>',
        '<desc id="desc">Unslow relative to stock Tokio in matched blocks at six offered rates. The dots are median changes. Whiskers span the observed block range.</desc>',
        '<rect width="1130" height="527" fill="#f7f9f7" rx="14"/>',
        '<g font-family="system-ui, -apple-system, Segoe UI, sans-serif" style="font-variant-numeric:tabular-nums">',
    ]
    add = lines.append

    def text(x, y, label, size=14, color=dim, weight=440, align="start"):
        add(
            f'<text x="{x}" y="{y}" fill="{color}" font-size="{size}" font-weight="{weight}" text-anchor="{align}">{label}</text>'
        )

    def segment(x1, y1, x2, y2, color, width=1):
        add(
            f'<line x1="{x1}" y1="{y1:.2f}" x2="{x2}" y2="{y2:.2f}" stroke="{color}" stroke-width="{width}"/>'
        )

    text(30, 36, "CRUSH TEST     /     OFF-HOST HTTP", 13, teal, 710)
    text(30, 74, "How Unslow compares with stock Tokio as demand rises", 28, ink, 680)
    text(
        30,
        103,
        f"Guest pair {pair}   ·   POST /fork   ·   128 persistent lanes   ·   16 server workers   ·   4 matched blocks per rate",
        16,
    )
    for index, (column, title, ticks) in enumerate(
        (
            ("web_cpu_us", "Server CPU per correct reply", [-25, -20, -15, -10, -5, 0, 5, 10]),
            (
                "latency_p99_us",
                "Scheduled arrival to validated reply, p99",
                [-100, -80, -60, -40, -20, 0, 20],
            ),
        )
    ):
        origin = 26 + index * 551
        left = origin + 76
        add(
            f'<rect x="{origin}" y="127" width="526" height="342" rx="10" fill="white" stroke="#d6e0db"/>'
        )
        text(origin + 19, 158, title, 18, ink, 660)

        def y(value, ticks=ticks):
            return 404 - (value - ticks[0]) * 209 / (ticks[-1] - ticks[0])

        for tick in ticks:
            segment(
                left - 8,
                y(tick),
                left + 422,
                y(tick),
                "#80948f" if not tick else "#e3ebe6",
                1.6 if not tick else 1,
            )
            text(left - 15, y(tick) + 4, f"{tick}%", 12, dim, 520, "end")
        points = []
        for i, rate in enumerate(rates):
            vals = [float(r[column + "_change_pct"]) for r in by_rate[rate]]
            require(min(vals) >= ticks[0] and max(vals) <= ticks[-1], "extend chart axis")
            points.append((left + 12 + i * 79, min(vals), median(vals), max(vals), rate))
        for (a, _, v, _, _), (b, _, w, _, _) in pairwise(points):
            segment(a, y(v), b, y(w), "#91a9a3", 2)
        for x, low, v, high, rate in points:
            color = teal if v < 0 else orange
            add(
                f"<g><title>{rate:,}/s · median {v:+.2f}% · range {low:+.2f} to {high:+.2f}%</title>"
            )
            segment(x, y(low), x, y(high), color, 2)
            for z in [low, high]:
                segment(x - 5, y(z), x + 5, y(z), color, 2)
            add(
                f'<circle cx="{x}" cy="{y(v):.2f}" r="5.8" fill="{color}" stroke="white" stroke-width="1.5"/></g>'
            )
            above = v > 0 or y(low) > 382
            position = y(high) - 10 if above else y(low) + 20
            add(
                f'<rect x="{x - 26}" y="{position - 12:.2f}" width="52" height="15" rx="4" fill="white"/>'
            )
            text(x, position, f"{v:+.1f}%", 14, color, 690, "middle")
            text(x, 430, f"{rate / 1000:g}k", 13, dim, 520, "middle")
        text(left + 210, 455, "Intended requests per second", 13, dim, 520, "middle")
    text(
        30,
        503,
        "Dots show paired medians. Whiskers span all four blocks. Lower values favor Unslow. The two panels use different scales.",
        15,
    )
    add("</g></svg>")
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("export", type=Path)
    parser.add_argument("--pair", type=int, default=3)
    args = parser.parse_args()
    (args.export / "crossover.svg").write_text(chart(args.export / "pairs.csv", args.pair))

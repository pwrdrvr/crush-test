"""Visualize the held-out half of the eight-price-worker upstream check."""

import csv
import json
import sys
from pathlib import Path

from cloud.fleet import require


def chart(source, pair=4):
    with source.open(newline="") as f:
        rows = [
            r
            for r in csv.DictReader(f)
            if int(r["pair"]) == pair and r["panel"] == "upstream" and r["arm"] in ("T", "U")
        ]
    rows.sort(key=lambda r: (r["arm"], int(r["block"])))
    require(
        [(r["arm"], int(r["block"])) for r in rows]
        == [(a, i) for a in ("T", "U") for i in range(4)],
        "need all eight trials",
    )
    head = "#193747"
    dim = "#496071"
    teal = "#006853"
    rust = "#b24926"
    lines = [
        '<svg xmlns="http://www.w3.org/2000/svg" width="1130" height="590" viewBox="0 0 1130 590" role="img" aria-labelledby="title desc">',
        '<title id="title">Does a slow second on 128 lanes show up on the other 128?</title>',
        '<desc id="desc">Select a fast and a slow second on even lanes. The table shows throughput on the odd lanes. Compare the highlighted cells on each row.</desc>',
        '<rect width="1130" height="590" rx="14" fill="#f7f9f7"/>',
        '<g font-family="system-ui, -apple-system, Segoe UI, sans-serif" style="font-variant-numeric:tabular-nums">',
    ]
    add = lines.append

    def text(x, y, val, size=14, color=dim, bold=460, align="start"):
        add(
            f'<text x="{x}" y="{y}" fill="{color}" font-size="{size}" font-weight="{bold}" text-anchor="{align}">{val}</text>'
        )

    def mark(x, y, fast):
        sign = 1 if fast else -1
        add(f'<path d="M{x - 4} {y + 3 * sign}h8l-4 {-6 * sign}z" fill="white"/>')

    text(32, 40, "Do slow seconds show up on other connections?", 26, head, 700)
    text(
        32,
        70,
        "Use the 128 even lanes to select two seconds per row. Read only the other 128 lanes below.",
        16,
    )
    text(32, 101, "Odd lanes · thousands of validated replies per second", 15, head, 630)
    for x, color, label in [(635, teal, "Fast on even lanes"), (856, rust, "Slow on even lanes")]:
        add(f'<rect x="{x}" y="87" width="18" height="14" rx="3" fill="{color}"/>')
        mark(x + 9, 94, color == teal)
        text(x + 27, 100, label, 14, color, 630)
    text(32, 140, "Block", 14, dim, 630)
    for sec in range(12):
        text(161 + sec * 60, 140, f"{sec + 1}s", 13, dim, 600, "middle")
    text(921, 140, "Rate dip", 14, dim, 630, "middle")
    text(1030, 140, "Fewer replies", 14, dim, 630, "middle")
    for idx, r in enumerate(rows):
        y = 154 + idx * 39 + (31 if idx >= 4 else 0)
        if idx == 4:
            add('<path d="M32 323H1098" stroke="#becfca"/>')
        odd = json.loads(r["odd"])
        fast, slow = int(r["fast_second"]) - 1, int(r["slow_second"]) - 1
        require(len(odd) == 12 and int(r["odd_lanes"]) == 128, "wrong lane profile")
        engine = "Tokio" if idx < 4 else "Unslow"
        text(32, y + 22, f"{engine} {idx % 4 + 1}", 15, head, 590)
        for sec, total in enumerate(odd):
            selected = sec in (fast, slow)
            stroke = teal if sec == fast else rust if sec == slow else "none"
            x = 161 + sec * 60
            fall = max(0, min(1, (1 - total / max(odd)) / 0.25))
            color = "#" + "".join(
                f"{round(a + (b - a) * fall):02x}" for a, b in zip((222, 240, 234), (245, 199, 153))
            )
            add(
                f'<rect x="{x - 27}" y="{y}" width="54" height="33" rx="4" fill="{stroke if selected else color}"><title>{total:,} replies</title></rect>'
            )
            if selected:
                mark(x - 17, y + 17, sec == fast)
            text(
                x + (4 if selected else 0),
                y + 22,
                f"{total / 1000:.0f}",
                14,
                "white" if selected else head,
                700 if selected else 470,
                "middle",
            )
        text(921, y + 22, f"{float(r['odd_dip_pct']):.1f}%", 16, head, 650, "middle")
        text(1030, y + 22, f"{int(r['odd_lanes_slower'])} / 128", 15, head, 540, "middle")
    text(
        32,
        527,
        "Rate dip compares the highlighted seconds using unrounded counts. The last column counts odd lanes that slowed.",
        14,
    )
    text(
        32,
        551,
        "Lighter cells show the decline from each row’s maximum. Each row is a separate trial with its own clock.",
        14,
    )
    text(
        32,
        575,
        "256 connections  ·  8 generator workers  ·  8 price workers  ·  12 measured seconds  ·  4 matched blocks",
        13,
        teal,
        630,
    )
    return "\n".join(lines + ["</g></svg>", ""])


if __name__ == "__main__":
    p = Path(sys.argv[1])
    (p / "lane-spread.svg").write_text(chart(p / "lane-spread.csv"))

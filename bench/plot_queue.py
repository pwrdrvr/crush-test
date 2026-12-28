"""Show windows with clustered deadline misses from the audited 250k/s comparison."""

import csv
import sys
from collections import defaultdict
from pathlib import Path

from cloud.fleet import require


def chart(source):
    rows = defaultdict(list)
    with source.open(newline="") as f:
        for r in csv.DictReader(f):
            if r["arm"] == "U":
                rows[int(r["block"])].append(r)
    require(sorted(rows) == [0, 1, 2, 3], "missing paired windows")
    blocks = sorted(
        rows, key=lambda i: sum(int(r["misses_due_ms"]) for r in rows[i]), reverse=True
    )[:2]
    out = [
        '<svg xmlns="http://www.w3.org/2000/svg" width="1130" height="674" viewBox="0 0 1130 674" role="img" aria-labelledby="title desc">',
        '<title id="title">Millisecond backlogs during steady traffic on Unslow</title>',
        '<desc id="desc">Two windows with the most late arrivals around their peaks. As validation falls behind 250 scheduled requests per millisecond, all connections fill and work queues before dispatch. The backlog drains after validation recovers.</desc>',
        '<rect width="1130" height="674" rx="14" fill="#f7f9f7"/>',
        '<g font-family="system-ui, -apple-system, Segoe UI, sans-serif">',
    ]
    add = out.append
    ink, dim, green, orange = "#193747", "#4d6471", "#00735f", "#d1783e"

    def text(x, y, label, size=14, color=dim, weight=460, align="start"):
        add(
            f'<text x="{x}" y="{y}" fill="{color}" font-weight="{weight}" text-anchor="{align}" font-size="{size}">{label}</text>'
        )

    def line(x, y, x2, y2, c="#d2dbda", width=1, dash="none"):
        add(
            f'<line x1="{x}" y1="{y}" x2="{x2}" y2="{y2}" stroke="{c}" stroke-width="{width}" stroke-dasharray="{dash}"/>'
        )

    text(32, 40, "A queue builds and clears in under a tenth of a second", 26, ink, 700)
    text(
        32,
        69,
        "Unslow at 250,000/s on 512 lanes. Each column is centered on that trial’s largest sampled backlog.",
        16,
    )
    for x, c, title in [
        (32, green, "Write to validation"),
        (276, orange, "Released, awaiting write"),
        (574, ink, "Total outstanding, including producer wait"),
    ]:
        add(f'<rect x="{x}" y="90" width="18" height="12" rx="2" fill="{c}"/>')
        text(x + 27, 102, title, 15, ink)
    for col, block in enumerate(blocks):
        sample = rows[block]
        peak = sample[60]
        require(
            [int(r["relative_ms"]) for r in sample] == list(range(-60, 61))
            and all(
                0 <= int(r["outstanding"]) <= 2250
                and int(r["offered_ms"]) == 250
                and int(r["correct_ms"]) <= 550
                for r in sample
            ),
            "unexpected plot range",
        )
        x0 = 86 + col * 540
        width = 454

        def x(i, base=x0, width=width):
            return round(base + i * width / 120, 2)

        def values(k, group=sample):
            return [int(r[k]) for r in group]

        text(
            x0,
            143,
            f"Block {block + 1}   ·   {int(peak['end_ms']) / 1000:.3f} s into measurement",
            17,
            ink,
            650,
        )
        text(
            x0,
            171,
            f"{int(peak['outstanding']):,} due and unfinished, including {int(peak['awaiting_send']):,} awaiting write",
            14,
        )
        for v in (0, 500, 1000, 1500, 2000):
            y = 373 - v * 0.085
            line(x0, y, x0 + width, y)
            text(x0 - 10, y + 4, f"{v:,}", 13, dim, 470, "end")

        def upper(series):
            return " ".join(f"{x(i)},{373 - v * 0.085:.1f}" for i, v in enumerate(series))

        active = values("in_flight")
        released = [n + a for n, a in zip(values("awaiting_send"), active, strict=True)]
        for series, c in [(released, orange), (active, green)]:
            pts = upper(series)
            add(f'<polygon points="{x0},373 {pts} {x0 + width},373" fill="{c}"/>')
        add(
            f'<polyline points="{upper(values("outstanding"))}" stroke="{ink}" fill="none" stroke-width="1.8" stroke-linejoin="round"/>'
        )
        text(x0, 406, "Replies validated per millisecond", 15, ink, 630)
        for v in (0, 250, 500):
            y = 549 - v * 0.236
            line(
                x0,
                y,
                x0 + width,
                y,
                "#bdd0cc" if v != 250 else orange,
                1 if v != 250 else 2,
                "none" if v != 250 else "6 5",
            )
            text(x0 - 10, y + 4, str(v), 13, dim, 470, "end")
        pts = " ".join(f"{x(i)},{549 - v * 0.236:.1f}" for i, v in enumerate(values("correct_ms")))
        add(
            f'<polyline points="{pts}" fill="none" stroke="{ink}" stroke-width="1.8" stroke-linejoin="round"/>'
        )
        for idx in range(0, 121, 20):
            label = str(idx - 60) if idx <= 60 else f"+{idx - 60}"
            text(x(idx), 571, label, 13, dim, 470, "middle")
        text(x0 + width / 2, 595, "Milliseconds from peak backlog", 14, dim, 470, "middle")
    text(
        32,
        626,
        "The dashed line is steady demand of 250 arrivals/ms. The producer had at most seven unreleased arrivals at the sampled instants.",
        14,
    )
    text(
        32,
        650,
        "Shown are the two Unslow trials with the most late arrivals around their peaks. The CSV includes all eight peak intervals.",
        14,
    )
    return "\n".join(out + ["</g></svg>", ""])


if __name__ == "__main__":
    folder = Path(sys.argv[1])
    (folder / "backlog.svg").write_text(chart(folder / "backlog.csv"))

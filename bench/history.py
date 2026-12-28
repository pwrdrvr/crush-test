"""Recalculate the same within-block descriptive statistics from the archived Intel service run.

Reads two small, hash-pinned records from a local clone. Runs no service or client.
The two series use different designs. Keep them separate.
"""

import csv
import gzip
import hashlib
import json
import statistics
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

from cloud.fleet import require
from report import save

REVISION = "3a7e332d26b342b9b99065d994093556e3572120"
SOURCES = {
    261227337: "5efae80f51ad88223e12e99cd7cacad7f72908351a60607de60e51d141ba1473",
    261227338: "924009a1e923f02d4b1936af0a210747464957ba008e1d63f4c64641cbd7b130",
}


def historical(clone):
    for seed, expected in SOURCES.items():
        path = f"experiments/http/wide/results/intel-service/service-{seed}.jsonl.gz"
        src = subprocess.check_output(
            ["git", "-C", clone, "cat-file", "blob", f"{REVISION}:{path}"]
        )
        require(hashlib.sha256(src).hexdigest() == expected, "unexpected Intel archive")
        for line in gzip.decompress(src).splitlines():
            row = json.loads(line)
            s, request = row["spec"], row["load"]
            if s["arm"] not in ("T", "U") or s["qps"] not in (50_000, 125_000):
                continue
            n = s["jobs"]
            require(
                s["seed"] == seed
                and s["client"] == "oha"
                and s["workers"] == 16
                and s["lanes"] == 128,
                "old treatment",
            )
            require(
                request["jobs"] == row["web"]["calls"] == row["catalog"]["calls"] == n
                and not request["errors"]
                and request["status"] == 200,
                "old counts",
            )
            web, price, gen = [
                (p["user_us"] + p["sys_us"]) / n
                for p in (row["web"], row["catalog"], request["costs"])
            ]
            yield (
                f"intel-oha-{seed}",
                s["qps"],
                "/" + s["route"],
                s["block"],
                s["arm"],
                (
                    n,
                    request["elapsed_ns"] / 1e9,
                    web,
                    web + price + gen,
                    request["p99_ns"] / 1000,
                    request["p999_ns"] / 1000,
                ),
            )


def current(folder):
    with (folder / "trials.csv").open(newline="") as f:
        for r in csv.DictReader(f):
            if r["panel"] not in {"medium", "busy", "confirm"} or r["arm"] not in (
                "T",
                "U",
                "TI",
                "UI",
            ):
                continue
            n = int(r["correct"])
            require(n == int(r["offered"]) and int(r["errors"]) == 0, "incomplete pilot")
            web, price, gen = [
                (int(r[k + "_user_us"]) + int(r[k + "_sys_us"])) / n
                for k in ("web", "price", "gen")
            ]
            yield (
                f"offhost-{r['pair']}-{r['panel']}",
                int(r["rate"]),
                r["route"],
                int(r["block"]),
                r["arm"][0],
                (
                    n,
                    int(r["seconds"]),
                    web,
                    web + price + gen,
                    float(r["latency_p99_us"]),
                    float(r["latency_p999_us"]),
                ),
            )


def aggregate(rows):
    groups = defaultdict(dict)
    for series, rate, route, block, arm, v in rows:
        cells = groups[rate, route, series]
        require((block, arm) not in cells, "duplicate trial")
        cells[block, arm] = v
    for (rate, route, series), cells in sorted(groups.items()):
        require(
            set(cells) == {(block, arm) for block in range(8) for arm in ("T", "U")},
            "incomplete series",
        )
        out = {
            "series": series,
            "rate": rate,
            "route": route,
            "blocks": 8,
            "replies_per_trial": statistics.median(c[0] for c in cells.values()),
            "measured_s": statistics.median(c[1] for c in cells.values()),
        }
        for j, name in enumerate(("web_cpu", "combined_cpu", "p99", "p999"), 2):
            values = [100 * (cells[k, "U"][j] / cells[k, "T"][j] - 1) for k in range(8)]
            center = statistics.median(values)
            out[name + "_change_pct"] = center
            out[name + "_mad_pp"] = statistics.median(abs(v - center) for v in values)
            out[name + "_lower"] = sum(v < 0 for v in values)
            for arm in ("T", "U"):
                samples = [cells[k, arm][j] for k in range(8)]
                middle = statistics.median(samples)
                out[f"{name}_{arm}_relative_mad_pct"] = (
                    statistics.median(abs(s - middle) for s in samples) * 100 / middle
                )
        yield out


if __name__ == "__main__":
    checkout, folder = Path(sys.argv[1]), Path(sys.argv[2])
    data = list(aggregate([*historical(checkout), *current(folder)]))
    save(folder / "historical.csv", data)

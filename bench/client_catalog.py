"""Export pinned fixture costs for the portable client. Development only."""

import json
from pathlib import Path

from experiment import PROBED, jobs
from unslow.plan import digest

PANELS = [
    "bounded",
    "busy",
    "checkpoint",
    "confirm",
    "control",
    "duration",
    "headroom",
    "knee",
    "lanes",
    "light",
    "medium",
    "pressure",
    "pulse",
    "quick",
    "screen",
    "smoke",
    "sustained",
    "transfer",
    "transfer8",
    "upstream",
    "width",
]


def catalog():
    result = {}
    for name in PANELS:
        plan = jobs(name)
        groups = []
        for job in plan:
            p = job["profile"]
            window = [p["seconds"], p["warmup_ms"], p["rate"]]
            if groups and groups[-1][1:] == window:
                groups[-1][0] += 1
            else:
                groups.append([1, *window])
        result[name] = {"sha256": digest(plan), "probe": name in PROBED, "windows": groups}
    return json.dumps(result, sort_keys=True, separators=(",", ":")) + "\n"


if __name__ == "__main__":
    (Path(__file__).resolve().parents[1] / "src/catalog.json").write_text(catalog())

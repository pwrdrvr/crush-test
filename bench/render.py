"""Render a self-contained, offline view from the same columns as trials.csv."""

import csv
import html
import json
import math
import re
import sys
from pathlib import Path

from capacity import PANELS, flags

# Keep operational identifiers, timestamps and credentials out of the artifact.
LABELS = ["panel", "series", "arm", "route", "mode"]
FIELDS = (
    LABELS
    + ["per_second"]
    + [
        "pair",
        "block",
        "workers",
        "lanes",
        "driver_workers",
        "generator_cpus",
        "price_workers",
        "rate",
        "burst",
        "seconds",
        "warmup_ms",
        "response_bytes",
        "offered",
        "admitted",
        "sent",
        "correct",
        "errors",
        "dropped",
        "busy",
        "expired",
        "broken",
        "deadline_misses",
        "late_starts",
        "drained",
        "goodput",
        "goodput_cv_pct",
        "web_cpu_us",
        "web_switches",
        "web_user_us",
        "web_sys_us",
        "latency_p50_us",
        "latency_p95_us",
        "latency_p99_us",
        "latency_p999_us",
        "release_p99_us",
        "dispatch_p99_us",
        "http_p99_us",
        "gen_pct",
        "price_pct",
        "nic_pct",
        "network_checked",
        "probe_margin",
        "tail_n",
        "tail_mean_release_us",
        "tail_mean_prior_response_us",
        "tail_mean_ready_to_send_us",
        "tail_mean_send_to_verified_us",
        "tail_waited_pct",
    ]
)


def render(source, output, stops=None):
    rows = []
    with source.open(newline="") as f:
        for row in csv.DictReader(f):
            values = []
            for key in FIELDS:
                raw = row[key]
                if key == "per_second":
                    counts = json.loads(raw)
                    if not (
                        isinstance(counts, list)
                        and len(counts) == int(row["seconds"])
                        and all(type(v) is int and v >= 0 for v in counts)
                        and sum(counts) == int(row["in_window"])
                    ):
                        raise ValueError("invalid per-second goodput")
                    values.append(counts)
                elif key == "probe_margin" and not raw:
                    values.append(None)
                elif key in LABELS:
                    if not re.fullmatch(r"[A-Za-z0-9_./-]{1,80}", raw):
                        raise ValueError("invalid label")
                    values.append(raw)
                else:
                    v = float(raw)
                    if not math.isfinite(v):
                        raise ValueError("invalid metric")
                    values.append(int(v) if v.is_integer() else v)
            metrics = dict(zip(FIELDS, values, strict=True))
            values.append(flags(metrics) if row["panel"] in PANELS else None)
            rows.append(values)
    if not rows:
        raise ValueError("no results")
    template = Path(__file__).with_name("explore.html").read_text()
    payload = json.dumps([FIELDS + ["checks"], rows], separators=(",", ":")).replace("<", r"\u003c")
    messages = []
    for i, entries in sorted((stops or {}).items()):
        for name, stop in sorted(entries.items()):
            messages.append(
                html.escape(
                    f"Pair {i} / {name} stopped after {len(stop['excluded'])} of {stop['planned']} windows. "
                    f"{stop['reason']}. The entire panel is excluded. See evidence.json."
                )
            )
    warning = '<p class="note warn">' + "<br>".join(messages) + "</p>" if messages else ""
    output.write_text(template.replace("<!--STOPS-->", warning).replace("<!--TRIALS-->", payload))


if __name__ == "__main__":
    render(Path(sys.argv[1]), Path(sys.argv[2]))

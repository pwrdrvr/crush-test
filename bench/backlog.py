"""Zoom in on transient queues hidden by one-second goodput bins."""

import argparse
import gzip
import hashlib
import json
import struct
from pathlib import Path

from cloud.fleet import require
from experiment import jobs
from report import export, save
from stability import EVENT

MS = 1_000_000
KEYS = ("pair", "panel", "series", "block", "arm", "trace_sha256")
COUNTERS = (
    "offered_ms",
    "released_ms",
    "dropped_ms",
    "sent_ms",
    "correct_ms",
    "misses_due_ms",
    "awaiting_release",
    "awaiting_send",
    "in_flight",
    "outstanding",
)


def timeline(path, row):
    """Each millisecond is half-open. The queue sample is just before its right edge."""
    require(row["rate"] and not row["errors"], "need an audited scheduled run")
    with path.open("rb") as raw:
        require(
            hashlib.file_digest(raw, "sha256").hexdigest() == row["trace_sha256"], "changed trace"
        )
    length = row["seconds"] * 1000
    # One extra bin for all post-window events. Do not mix drain into the window.
    bins = [[0] * 6 for _ in range(length + 1)]
    remaining = row["offered"]
    budget = row["deadline_us"] * 1000
    with gzip.open(path, "rb") as f:
        require(f.read(36) == b"CT01" + bytes.fromhex(row["plan_sha256"]), "wrong trace")
        for _ in range(row["lanes"]):
            (n,) = struct.unpack("<Q", f.read(8))
            require(0 < n <= remaining, "bad count")
            remaining -= n
            data = f.read(n * EVENT.size)
            require(len(data) == n * EVENT.size, "truncated trace")
            for due, release, send, end, status in EVENT.iter_unpack(data):
                offered = bins[due // MS]
                offered[0] += 1
                ready = bins[min(release // MS, length)]
                ready[1] += 1
                if status == 0:
                    bins[min(send // MS, length)][3] += 1
                    bins[min(end // MS, length)][4] += 1
                    offered[5] += int(end - due > budget)
                else:
                    require(status in (1, 2, 3), "unexpected error")
                    ready[2] += 1
        require(not remaining and not f.read(1), "bad length")
    totals = [sum(x) for x in zip(*bins, strict=True)]
    require(
        totals
        == [
            row[k] for k in ("offered", "offered", "dropped", "sent", "correct", "deadline_misses")
        ],
        "event counts",
    )
    require(
        bins[-1][4] == row["drained"]
        and [sum(b[4] for b in bins[j : j + 1000]) for j in range(0, length, 1000)]
        == json.loads(row["per_second"]),
        "completion bins",
    )
    waking = queued = active = 0
    for i, (due, release, drop, send, end, late) in enumerate(bins):
        waking += due - release
        queued += release - drop - send
        active += send - end
        require(min(waking, queued, active) >= 0 and active <= row["lanes"], "impossible queue")
        if i == length:
            require(not (waking or queued or active), "pending after drain")
            break
        yield {
            "end_ms": i + 1,
            "offered_ms": due,
            "released_ms": release,
            "dropped_ms": drop,
            "sent_ms": send,
            "correct_ms": end,
            "misses_due_ms": late,
            "awaiting_release": waking,
            "awaiting_send": queued,
            "in_flight": active,
            "outstanding": waking + queued + active,
        }


def zoom(rows, trial):
    peak = max(range(len(rows)), key=lambda i: rows[i]["outstanding"])
    keys = {k: trial[k] for k in KEYS}
    for i in range(max(peak - 60, 0), min(peak + 61, len(rows))):
        yield {**keys, "relative_ms": i - peak, **rows[i]}


def check_zoom(trial, samples):
    """Verify the published excerpt's boundaries and conservation of every request."""
    require(samples and trial["rate"] and not trial["errors"], "invalid backlog trial")
    peak = max(samples, key=lambda x: x["outstanding"])
    center = peak["end_ms"]
    expected = range(max(1, center - 60), min(trial["seconds"] * 1000, center + 60) + 1)
    require([s["end_ms"] for s in samples] == list(expected), "incomplete backlog excerpt")
    require(sum(s["misses_due_ms"] for s in samples) <= trial["deadline_misses"], "excess misses")
    prev = None
    for s in samples:
        require(all(s[k] == trial[k] for k in KEYS), "wrong backlog trial")
        require(
            s["relative_ms"] == s["end_ms"] - center
            and all(type(s[k]) is int and s[k] >= 0 for k in COUNTERS)
            and s["misses_due_ms"] <= s["offered_ms"]
            and s["dropped_ms"] <= s["released_ms"]
            and s["in_flight"] <= trial["lanes"]
            and s["outstanding"] == s["awaiting_release"] + s["awaiting_send"] + s["in_flight"],
            "impossible backlog sample",
        )
        if prev is not None or s["end_ms"] == 1:
            p = prev or dict.fromkeys(COUNTERS, 0)
            require(
                s["awaiting_release"] == p["awaiting_release"] + s["offered_ms"] - s["released_ms"]
                and s["awaiting_send"]
                == p["awaiting_send"] + s["released_ms"] - s["dropped_ms"] - s["sent_ms"]
                and s["in_flight"] == p["in_flight"] + s["sent_ms"] - s["correct_ms"],
                "inconsistent backlog flow",
            )
        prev = s


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("state", type=Path)
    cli.add_argument("panel")
    cli.add_argument("out", type=Path)
    cli.add_argument("--pair", type=int, default=1)
    cli.add_argument("--rate", type=int, required=True)
    a = cli.parse_args()
    out = []
    for job, trial in zip(jobs(a.panel), export(a.state, a.panel, a.pair), strict=True):
        if trial["rate"] == a.rate:
            path = a.state / a.panel / job["id"] / "events.gz"
            excerpt = list(zoom(list(timeline(path, trial)), trial))
            check_zoom(trial, excerpt)
            out.extend(excerpt)
    require(out, "no matching trials")
    save(a.out, out)


if __name__ == "__main__":
    main()

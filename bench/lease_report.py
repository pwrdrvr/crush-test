"""Offline companion for Tokio's split_service.py and PROBE_ARRIVALS CSV."""

import argparse
import csv
import hashlib
import io
import json
from array import array
from collections import Counter, defaultdict
from itertools import chain
from pathlib import Path

from cloud.fleet import require

PHASES = ("due_release", "release_send", "due_send", "send_validated", "due_validated")
RANKS = (500, 950, 990, 999, 1000)


def quantiles(samples):
    ordered = sorted(samples)
    if not ordered:
        return None
    values = [ordered[(len(ordered) * q - 1) // 1000] for q in RANKS]
    return dict(zip(("p50", "p95", "p99", "p999", "max"), values, strict=True))


def read_window(fixture, window, raw, deadline_us=5000):
    """Require the original controller's placement, completion, and lease checks first."""
    require(type(deadline_us) is int and deadline_us > 0, "deadline must be positive")
    job = window["job"]
    run_id = window["id"]
    require(run_id and hashlib.sha256(raw).hexdigest() == window["trace_sha256"], "trace identity")
    fixture.reservations(job, window["hosts"], window["start"], window["end"], released=True)
    with io.TextIOWrapper(io.BytesIO(raw), newline="") as f:
        checked = fixture.audit(job, run_id, window["reports"], f)
    nominal = checked["offered"] * 10**9 // job["rate"]
    counts = defaultdict(Counter)
    samples = defaultdict(lambda: {k: array("Q") for k in PHASES})
    budget = deadline_us * 1000
    with io.TextIOWrapper(io.BytesIO(raw), newline="") as f:
        reader = csv.reader(f)
        require(
            next(reader)
            == ["index", "lane", "due_ns", "release_ns", "decision_ns", "end_ns", "status"],
            "trace schema",
        )
        for _, lane, due, release, decision, end, status in reader:
            name = fixture.route(job, int(lane))
            due, release, decision, end = map(int, (due, release, decision, end))
            bucket = counts[name]
            phases = samples[name]
            bucket["offered"] += 1
            phases["due_release"].append(release - due)
            if status == "drop":
                # The fixture records the admission decision even on a drop.
                # No first write or validated reply exists in that case.
                bucket["dropped"] += 1
                continue
            require(status == "ok", "unexpected non-validated event")
            bucket["correct"] += 1
            bucket["in_window"] += end < nominal
            bucket["late_starts"] += decision - due > budget
            bucket["deadline_misses"] += end - due > budget
            phases["release_send"].append(decision - release)
            phases["due_send"].append(decision - due)
            phases["send_validated"].append(end - decision)
            phases["due_validated"].append(end - due)

    def result(routes):
        c = sum((counts[r] for r in routes), Counter())
        n = c["correct"]
        return {
            "offered": c["offered"],
            "admitted": n,
            "sent": n,
            "correct": n,
            "errors": 0,
            "dropped": c["dropped"],
            "late_starts": c["late_starts"],
            "deadline_misses": c["deadline_misses"],
            "on_time": n - c["deadline_misses"],
            "in_window": c["in_window"],
            "drained": n - c["in_window"],
            "in_window_per_s": c["in_window"] * 10**9 / nominal,
            **{
                k + "_ns": quantiles(chain.from_iterable(samples[r][k] for r in routes))
                for k in PHASES
            },
        }

    routes = {name: result([name]) for name in counts}
    total = next(iter(routes.values())) if len(routes) == 1 else result(list(routes))
    for name, r in routes.items():
        require(
            r["correct"] == checked["route_good"].get(name, 0)
            and r["dropped"] == checked["route_skips"].get(name, 0),
            "changed route accounting",
        )
    require(
        total["in_window"] == checked["in_window"]
        and total["correct"] == checked["good"]
        and total["dropped"] == checked["dropped"]
        and total["offered"] == checked["offered"],
        "changed trial accounting",
    )
    for key, original in (
        ("due_release", "release"),
        ("due_send", "lag"),
        ("send_validated", "after_dispatch"),
        ("due_validated", "latency"),
    ):
        require(list(total[key + "_ns"].values()) == checked[original + "_ns"], "clock mismatch")
    return {
        "trace_sha256": window["trace_sha256"],
        "deadline_us": deadline_us,
        "nominal_ns": nominal,
        "routes": routes,
        "total": total,
        "process": {
            k: checked[k]
            for k in (
                "cpu_ms_success",
                "user_us",
                "sys_us",
                "voluntary",
                "involuntary",
                "driver_cpu_ms",
                "driver_cores",
            )
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("window", type=Path, help="private trial, host and process records")
    parser.add_argument("trace", type=Path, help="original PROBE_ARRIVALS file")
    parser.add_argument("--deadline-us", type=int, default=5000)
    args = parser.parse_args()
    try:
        import split_service
    except ModuleNotFoundError as e:
        parser.error(f"set PYTHONPATH to the matching Tokio benches/scheduler checkout ({e})")
    window = json.loads(args.window.read_bytes())
    print(
        json.dumps(
            read_window(split_service, window, args.trace.read_bytes(), args.deadline_us),
            indent=2,
            allow_nan=False,
        )
    )


if __name__ == "__main__":
    main()

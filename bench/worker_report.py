"""Portable summaries of successful private Lambda trials. No AWS access."""

import argparse
import gzip
import struct
from pathlib import Path

from cloud.fleet import load, require
from elastic import replay
from unslow.plan import digest


def observations(state, folder):
    summary = replay(state, folder.name)
    require(
        load(folder / "summary.json") == summary and load(folder / "complete.json")["verified"],
        "Lambda summary changed",
    )
    plan = load(folder / "plan.json")
    p = load(folder / "profile.json")
    access = load(folder / "access.json")
    releases = []
    dispatches = []
    sends = []
    first = []
    for i in range(plan["count"]):
        with gzip.open(folder / f"worker{i}.gz") as f:
            f.read(36)
            first_send = None
            for _ in range(p["lanes"]):
                (size,) = struct.unpack("<Q", f.read(8))
                for due, release, send, _, status in struct.iter_unpack(
                    "<QQQQB", f.read(size * 33)
                ):
                    require(status == 0, "unsuccessful work")
                    releases.append(release - due)
                    dispatches.append(send - release)
                    sends.append(send - due)
                    first_send = send if first_send is None else min(first_send, send)
            first.append(first_send / 1000)
    row = {
        "trace_sha256": digest(
            [load(folder / f"worker{i}.json")["sha256"] for i in range(plan["count"])]
        ),
        "memory_mb": access.get("memory_mb"),
        "workers": plan["count"],
        "rate_each": p["rate"],
        "burst_each": p["burst"],
        "duration_s": p["seconds"],
        "lead_ms": plan.get("lead_ms", 12500),
        "min_ready_margin_ms": min(summary["warm_lead_ms"]),
        "max_barrier_lag_us": max(summary["signal_lag_us"]),
        "max_first_send_us": max(first),
    }
    row.update(
        {
            k: summary[k]
            for k in (
                "source_groups",
                "source_ips",
                "source_ports",
                "lanes",
                "scheduled",
                "correct",
                "deadline_misses",
            )
        }
    )
    for name, data in (("release", releases), ("dispatch", dispatches), ("due_send", sends)):
        data.sort()
        for label, fraction in (
            ("p50", 500),
            ("p95", 950),
            ("p99", 990),
            ("p999", 999),
            ("max", 1000),
        ):
            row[f"{name}_{label}_us"] = data[(len(data) * fraction + 999) // 1000 - 1] / 1000
    row.update({f"latency_{k}_us": v for k, v in summary["latency_us"].items()})
    return row


def collect(states, legacy_memory=None):
    """Build the table only from workers replayed against these exact guest pairs."""
    rows = []
    incomplete = 0
    seen = set()
    for pair, state in enumerate(states, 1):
        require((state / "fleet.json").exists(), "missing pair")
        timings = state / "fanout-timing.json"
        timing = {}
        if timings.exists():
            for order, sample in enumerate(load(timings), 1):
                require(
                    sample["trial"] not in timing
                    and sample["mode"] in {"cli", "sdk"}
                    and sample["seconds"] > 0,
                    "invalid timing record",
                )
                timing[sample["trial"]] = {
                    "order": order,
                    "mode": sample["mode"],
                    "controller_s": sample["seconds"],
                }
        for f in sorted(state.glob("elastic-*")):
            require(f.name not in seen, "duplicate trial")
            seen.add(f.name)
            if not (f / "complete.json").exists():
                incomplete += 1
                continue
            row = observations(state, f)
            if row["memory_mb"] is None and legacy_memory:
                row["memory_mb"] = legacy_memory
            stamp = timing.pop(f.name, {"order": None, "mode": None, "controller_s": None})
            rows.append({"pair": pair, **stamp, **row})
        require(not timing, "missing timed trial")
    return sorted(
        rows,
        key=lambda r: (
            r["pair"],
            r["order"] or 0,
            r["memory_mb"] or 0,
            r["workers"],
            r["burst_each"],
        ),
    ), incomplete


def main():
    from report import save

    a = argparse.ArgumentParser(description=__doc__)
    a.add_argument("state", type=Path)
    a.add_argument("path", type=Path)
    a.add_argument(
        "--also",
        type=Path,
        action="append",
        default=[],
        help="append another pair in order, including pairs with no Lambda trials",
    )
    a.add_argument(
        "--legacy-memory",
        type=int,
        choices=(2048, 4096),
        help="known configuration for trials predating the memory field",
    )
    args = a.parse_args()
    rows, incomplete = collect([args.state, *args.also], args.legacy_memory)
    require(rows, "no verified Lambda trial")
    save(args.path, rows)
    print(f"Complete trials {len(rows)}, incomplete attempts {incomplete}")


if __name__ == "__main__":
    main()

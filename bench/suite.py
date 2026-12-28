"""Run one finite set of panels on exactly one pair. Independent offline replay follows teardown."""

import argparse
import importlib.util
import json
import math
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pool
from cloud import fleet, remote
from cloud.fleet import load, require, write_json
from experiment import PROBED, execute, jobs
from unslow.plan import digest


def estimate(panels, cached, fast, compare_lambda=False):
    require(panels and len(set(panels)) == len(panels), "supply unique panels")
    require(not {"quick", "duration"} <= set(panels), "duration already contains the quick trials")
    count = 0
    duration = 0
    volume = 0
    for name in panels:
        plan = jobs(name)
        duration += 16  # verification, session setup and closure per panel
        if name in PROBED:
            duration += 20
        for job in plan:
            p = job["profile"]
            records = p["rate"] * p["seconds"] or 8_000_000
            volume += records * 34 + 65_536  # uncompressed, plus gzip and lane header margin
            count += 1
            duration += p["seconds"] + p["warmup_ms"] / 1000
            # Pilot allowances, separate from the hard cutoff inside experiment.execute.
            expected = p["rate"] * p["seconds"] or p["seconds"] * 300_000
            duration += 2 + expected * 16 / (20e6 if fast else 0.75e6)
    if compare_lambda:
        duration += 160
        volume += 4 * 20000 * 34
    return {
        "trials": count,
        "elastic_trials": 4 if compare_lambda else 0,
        "measured_and_admin_s": math.ceil(duration),
        "schedule_estimate_s": math.ceil(duration + (285 if cached else 400)),
        "trace_reserve_bytes": volume,
        "reserve_usd": math.ceil(100 * (fleet.PAIR_RESERVE + 1 + 0.12 * volume / 1e9)) / 100,
        "plans": {name: digest(jobs(name)) for name in panels},
    }


def compare_control_paths(state):
    """Time the same Lambda workload through each control path, including cleanup."""
    samples = []
    binary = Path(__file__).with_name("elastic.py")
    for mode in ("cli", "sdk", "sdk", "cli"):
        start = time.monotonic()
        result = subprocess.run(
            [
                sys.executable,
                binary,
                "run",
                state,
                "--count",
                "4",
                "--sources",
                "4",
                "--rate",
                "1000",
                "--burst",
                "8",
                "--lead-ms",
                "4500",
                "--seconds",
                "5",
                *(["--sdk"] if mode == "sdk" else []),
            ],
            stdout=subprocess.PIPE,
            check=True,
            text=True,
        )
        duration = time.monotonic() - start
        summary = json.loads(result.stdout)
        trial = summary["trial"]
        require(
            load(state / trial / "complete.json") == {"verified": True}
            and summary["correct"] == 20000
            and summary["source_ips"] >= 4,
            "Lambda calibration",
        )
        samples.append({"trial": trial, "mode": mode, "seconds": duration})
        write_json(state / "fanout-timing.json", samples)
        print("Lambda wall seconds", mode, round(duration, 2), flush=True)


def suite(a):
    estimate_row = estimate(a.panels, bool(a.reuse), a.s3, a.compare_lambda)
    print(json.dumps(estimate_row, sort_keys=True), flush=True)
    if a.plan:
        return
    with fleet.claim(a.state) as owner:
        run_claimed(a, estimate_row, owner)


def run_claimed(a, estimate_row, owner):
    state = a.state
    require(not (state / "fleet.json").exists(), "use a new directory with only the grant")
    require(estimate_row["schedule_estimate_s"] < 51 * 60, "split panels across grants")
    require(math.isfinite(a.remaining) and a.remaining >= estimate_row["reserve_usd"], "budget")
    require(
        shutil.disk_usage(state).free > estimate_row["trace_reserve_bytes"] + 500_000_000,
        "insufficient checkpoint space",
    )
    if a.compare_lambda:
        require(os.environ.get("CRUSH_SOURCES") == "4", "configure four sources")
    if a.s3 or a.compare_lambda:
        require(importlib.util.find_spec("boto3") is not None, "install boto3")
    try:
        # Keep a failed preflight retryable with the same still-valid receipt.
        with tempfile.TemporaryDirectory(dir=state) as staging:
            if a.reuse:
                require((a.reuse / "frozen.json").is_file(), "no frozen build")
                fleet.independent_build(state, a.reuse)
                remote.check_archive(a.reuse)
            else:
                require(a.source and a.source.is_dir(), "pass --source or --reuse")
                remote.stage(a.source, Path(staging))
            if a.compare_lambda:
                status = pool.reconcile()
                require(
                    status["memory_matches_config"],
                    "worker memory differs from configuration",
                )
                require(status["ready"], "inactive workers, run pool wake before launching guests")
            for item in Path(staging).iterdir():
                require(not (state / item.name).exists(), "use a fresh build directory")
            write_json(state / "estimate.json", estimate_row)
            fleet.up(state, a.zone, a.remaining, owner)
            for item in Path(staging).iterdir():
                item.rename(state / item.name)
        hosts = fleet.verify(state, required=120 if a.reuse else 640)["hosts"]
        start = time.monotonic()
        with remote.sessions(hosts) as pair:
            if a.reuse:
                remote.reuse(state, pair, a.reuse)
            else:
                remote.prepare(state, pair)
        write_json(
            state / "prepare.json", {"seconds": time.monotonic() - start, "reused": bool(a.reuse)}
        )
        for panel in a.panels:
            execute(state, panel, jobs(panel), a.s3)
        if a.compare_lambda:
            fleet.verify(state, required=330)
            compare_control_paths(state)
    finally:
        journal = state / "fleet.json"
        if journal.is_file() and load(journal).get("owner") == owner:
            fleet.down(state, owner)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("state", type=Path)
    parser.add_argument("panels", nargs="+")
    parser.add_argument("--plan", action="store_true", help="only estimate, without AWS access")
    parser.add_argument("--zone", default=os.environ.get("CRUSH_ZONE"))
    parser.add_argument("--remaining", type=float, default=0)
    parser.add_argument("--s3", action="store_true")
    parser.add_argument(
        "--compare-lambda",
        action="store_true",
        help="also time four bounded invocations of the existing four-source pool",
    )
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--source", type=Path)
    source.add_argument("--reuse", type=Path)
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, lambda sig, frame: sys.exit(128 + sig))
    suite(args)


if __name__ == "__main__":
    os.umask(0o077)
    main()

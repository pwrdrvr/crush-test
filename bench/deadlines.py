"""Locate the point where a correct reply first exceeded the scheduled deadline."""

import argparse
import csv
import hashlib
import io
import subprocess
from collections import Counter
from pathlib import Path

from cloud.fleet import require
from experiment import ROOT, jobs
from report import export, save

PHASES = ("producer_ns", "prior_reply_ns", "ready_to_send_ns", "exchange_ns")
TOTAL_MS = tuple(k.removesuffix("_ns") + "_total_ms" for k in PHASES)
CROSSED = ("before_release", "waiting_for_lane", "dispatch", "after_write")


def chains(records, budget):
    """Link late replies only when the preceding completion actually blocked a lane.

    Each exchange lasting longer than the *entire* budget starts a new chain.
    Count subsequent misses with shorter exchanges until the lane catches up,
    the previous reply was on time, or another over-budget exchange starts.
    """
    active = {}
    starts, ends, lanes = [], [], set()
    longest = linked = linked_starts = 0
    for _, lane, prior, send, end, late_start in sorted(records):
        last, length = active.pop(lane, (None, 0))
        if end - send > budget:
            starts.append(send)
            ends.append(end)
            lanes.add(lane)
            length = 1
        elif length and last == prior:
            length += 1
            linked += 1
            linked_starts += int(late_start)
        else:
            continue
        active[lane] = (end, length)
        longest = max(longest, length)
    return {
        "slow_exchange_lanes": len(lanes),
        "slow_send_span_ns": max(starts) - min(starts) if starts else 0,
        "slow_end_span_ns": max(ends) - min(ends) if ends else 0,
        "linked_misses": linked,
        "linked_late_starts": linked_starts,
        "longest_chain": longest,
    }


def summarize(sample, arrivals):
    result = {
        k: sample[k]
        for k in (
            "pair",
            "panel",
            "series",
            "block",
            "arm",
            "route",
            "trace_sha256",
            "deadline_us",
            "deadline_misses",
        )
    }
    budget = sample["deadline_us"] * 1000
    per_second = Counter()
    totals = Counter()
    selected = set()
    events = []
    records = []
    for r in arrivals:
        index = int(r["index"])
        require(index not in selected and 0 <= index < sample["offered"], "bad arrival identity")
        selected.add(index)
        due = int(r["due_ns"])
        events.append((due, int(r["lane"])))
        phases = [int(r[k]) for k in PHASES]
        require(
            r["route"] == sample["route"]
            and r["status"] == "correct"
            and r["deadline_miss"] == "1"
            and min(phases) >= 0
            and sum(phases) > budget
            and due + phases[0] == int(r["release_ns"])
            and due + sum(phases[:3]) == int(r["send_ns"])
            and due + sum(phases) == int(r["end_ns"]),
            "bad deadline record",
        )
        per_second[due // 1_000_000_000] += 1
        elapsed = 0
        for key, stage, span in zip(PHASES, CROSSED, phases, strict=True):
            totals[key] += span
            if elapsed <= budget < elapsed + span:
                totals[stage] += 1
            elapsed += span
        totals["waited"] += int(phases[1] > 0)
        totals["exchange_over_budget"] += int(phases[3] > budget)
        # The driver computes prior_reply_ns = max(0, previous_end - release).
        # Matching previous_end avoids inferring links just from adjacent late rows.
        prior = int(r["release_ns"]) + phases[1] if phases[1] else None
        send, end = int(r["send_ns"]), int(r["end_ns"])
        records.append((index, int(r["lane"]), prior, send, end, send - due > budget))
    require(
        sum(totals[k] for k in CROSSED) == len(selected) == sample["deadline_misses"]
        and sum(totals[k] for k in CROSSED[:3]) == sample["late_starts"],
        "inconsistent deadline or late-start counts",
    )
    events.sort()
    # Smallest inclusive interval in planned time covering at least 99% of
    # this trial's misses. Choose the earliest interval on ties.
    n = (len(events) * 99 + 99) // 100
    require(n > 0, "no deadline misses")
    span, first = min((events[i + n - 1][0] - events[i][0], i) for i in range(len(events) - n + 1))
    start = events[first][0]
    lanes = {lane for due, lane in events if start <= due <= start + span}
    return (
        result
        | {k: totals[k] for k in (*CROSSED, "waited", "exchange_over_budget")}
        # Use milliseconds for accumulated waits. Keep nanosecond precision
        # with a fixed six-digit fraction, even for large totals.
        | {
            label: f"{totals[k] // 1_000_000}.{totals[k] % 1_000_000:06d}"
            for k, label in zip(PHASES, TOTAL_MS, strict=True)
        }
        | chains(records, budget)
        | {
            "most_in_one_second": max(per_second.values()),
            "start_99_ns": start,
            "span_99_ns": span,
            "lanes_in_span": len(lanes),
        }
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("states", type=Path, nargs="+")
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/crush-driver")
    args = parser.parse_args()
    rows = []
    for pair, state in enumerate(args.states, 1):
        for receipt in sorted(state.glob("*/audit.json")):
            panel = receipt.parent.name
            for job, trial in zip(jobs(panel), export(state, panel, pair), strict=True):
                if not trial["rate"] or not trial["deadline_misses"]:
                    continue
                folder = receipt.parent / job["id"]
                trace = folder / "events.gz"
                with trace.open("rb") as f:
                    require(
                        hashlib.file_digest(f, "sha256").hexdigest() == trial["trace_sha256"],
                        "changed trace",
                    )
                csv_rows = subprocess.check_output(
                    [args.binary, "csv", folder / "profile.json", trace, "deadlines"], text=True
                )
                rows.append(summarize(trial, csv.DictReader(io.StringIO(csv_rows))))
    require(rows, "no scheduled windows had late replies")
    save(args.out, rows)
    print(
        f"Reconciled {sum(r['deadline_misses'] for r in rows):,} late replies across {len(rows)} scheduled windows."
    )


if __name__ == "__main__":
    main()

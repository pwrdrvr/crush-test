"""Compare disjoint parts of an audited run, grouping arrivals by due time."""

import argparse
import gzip
import hashlib
import struct
from pathlib import Path

from cloud.fleet import require
from experiment import jobs
from report import export, save

EVENT = struct.Struct("<QQQQB")
NS = 1_000_000_000


def slices(source, row, seconds):
    """Attribute a late or drained reply to the interval that offered it."""
    require(
        0 < seconds <= row["seconds"] // 2 and row["seconds"] % seconds == 0,
        "use two or more equal intervals",
    )
    with source.open("rb") as data:
        require(
            hashlib.file_digest(data, "sha256").hexdigest() == row["trace_sha256"], "changed trace"
        )
    groups = [[] for _ in range(row["seconds"] // seconds)]
    counts = [0] * len(groups)
    width = seconds * NS
    with gzip.open(source, "rb") as f:
        require(f.read(36) == b"CT01" + bytes.fromhex(row["plan_sha256"]), "wrong trace")
        for _ in range(row["lanes"]):
            (size,) = struct.unpack("<Q", f.read(8))
            require(0 < size <= row["offered"] - sum(counts), "invalid lane size")
            data = f.read(size * EVENT.size)
            require(len(data) == size * EVENT.size, "truncated trace")
            for due, _, _, end, status in EVENT.iter_unpack(data):
                group = due // width
                counts[group] += 1
                if status == 0:
                    groups[group].append(end - due)
        require(
            f.read(1) == b""
            and sum(counts) == row["offered"]
            and sum(map(len, groups)) == row["correct"],
            "incomplete trace",
        )
    key = {k: row[k] for k in ("panel", "series", "block", "arm", "trace_sha256")}

    def offered_through(j):
        # A whole burst belongs to the interval in which its first request is due.
        burst = row["burst"]
        return min(row["offered"], ((j * seconds * row["rate"] + burst - 1) // burst) * burst)

    for i, elapsed in enumerate(groups):
        if row["rate"]:
            require(counts[i] == offered_through(i + 1) - offered_through(i), "schedule mismatch")
        elapsed.sort()
        n = len(elapsed)
        result = {
            **key,
            "due_from_s": i * seconds,
            "due_to_s": (i + 1) * seconds,
            "offered": counts[i],
            "correct": n,
        }
        for name, q in (("p50", 500), ("p95", 950), ("p99", 990), ("p999", 999)):
            result[name + "_us"] = elapsed[(n * q + 999) // 1000 - 1] / 1000 if n else None
        yield result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("state", type=Path)
    p.add_argument("panel")
    p.add_argument("out", type=Path)
    p.add_argument("--seconds", type=int, default=10)
    a = p.parse_args()
    rows = []
    for job, row in zip(jobs(a.panel), export(a.state, a.panel, 1), strict=True):
        data = a.state / a.panel / job["id"] / "events.gz"
        rows.extend(slices(data, row, a.seconds))
    save(a.out, rows)
    print(
        f"Verified and divided {sum(i['offered'] for i in rows):,} arrivals into {len(rows)} intervals"
    )


if __name__ == "__main__":
    main()

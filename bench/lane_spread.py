"""Check whether slow seconds show up on many connections in a closed-loop run."""

import argparse
import gzip
import hashlib
import json
import struct
from bisect import bisect_left
from pathlib import Path
from statistics import median, pstdev

from cloud.fleet import require
from experiment import jobs
from report import export, save
from stability import EVENT, NS

STAMP = struct.Struct("<Q")


def bin_completions(path, row):
    """Use the strictly serialized lane order already checked by the full native audit."""
    require(
        row["mode"] == "capacity" and row["offered"] == row["correct"], "need complete closed loop"
    )
    with path.open("rb") as stream:
        require(
            hashlib.file_digest(stream, "sha256").hexdigest() == row["trace_sha256"],
            "changed trace",
        )
    n = row["offered"]
    counts = []
    with gzip.open(path, "rb") as f:
        require(f.read(36) == b"CT01" + bytes.fromhex(row["plan_sha256"]), "wrong trace")
        for _ in range(row["lanes"]):
            (size,) = STAMP.unpack(f.read(8))
            require(0 < size <= n, "invalid lane")
            n -= size
            lane = f.read(size * EVENT.size)
            require(len(lane) == size * EVENT.size, "truncated lane")

            # Binary search the byte-validation time field. A reply on a second
            # boundary goes into the following bin. Omit drain completions.
            def stamp(i, data=lane):
                return STAMP.unpack_from(data, i * EVENT.size + 24)[0]

            values = []
            start = 0
            for sec in range(1, row["seconds"] + 1):
                stop = bisect_left(range(size), sec * NS, lo=start, key=stamp)
                values.append(stop - start)
                start = stop
            counts.append(values)
        require(n == 0 and not f.read(1), "wrong total")
    require(
        [sum(col) for col in zip(*counts, strict=True)] == json.loads(row["per_second"]),
        "bin mismatch",
    )
    return counts


def summarize(counts):
    require(len(counts) >= 2 and len(counts) % 2 == 0, "use an even lane count")
    even, odd = [[sum(col) for col in zip(*counts[k::2], strict=True)] for k in (0, 1)]
    # Choose both seconds on even lanes only. Ask whether odd ones share the dip.
    slow = min(range(len(even)), key=even.__getitem__)
    fast = max(range(len(even)), key=even.__getitem__)
    require(min(even) > 0 and min(odd) > 0 and fast != slow, "no usable range")
    return {
        "even": json.dumps(even, separators=(",", ":")),
        "odd": json.dumps(odd, separators=(",", ":")),
        "slow_second": slow + 1,
        "fast_second": fast + 1,
        "even_dip_pct": 100 * (1 - even[slow] / even[fast]),
        "odd_dip_pct": 100 * (1 - odd[slow] / odd[fast]),
        "odd_lanes_slower": sum(row[slow] < row[fast] for row in counts[1::2]),
        "odd_lanes": len(counts) // 2,
        "odd_median_cv_pct": median(
            pstdev(row) * 100 * len(row) / sum(row) for row in counts[1::2]
        ),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("states", type=Path, nargs="+")
    a = parser.parse_args()
    rows = []
    for idx, state in enumerate(a.states, 1):
        for panel in ("pressure", "headroom", "upstream", "width"):
            if not (state / panel / "audit.json").is_file():
                continue
            for job, row in zip(jobs(panel), export(state, panel, idx), strict=True):
                path = state / panel / job["id"] / "events.gz"
                data = summarize(bin_completions(path, row))
                keys = {
                    k: row[k] for k in ("pair", "panel", "series", "block", "arm", "trace_sha256")
                }
                rows.append({**keys, **data})
    require(rows, "no audited pressure trials")
    save(a.out, rows)
    print(
        f"Reconciled all per-lane bins and compared both halves of {len(rows)} closed-loop trials."
    )


if __name__ == "__main__":
    main()

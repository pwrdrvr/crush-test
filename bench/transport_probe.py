"""Compare checkpoint transports with the exact same compressed bytes at three sizes."""

import os
import sys
from pathlib import Path
from time import perf_counter

from cloud import fleet, remote
from cloud.checkpoint import Bucket


def probe(state, repeats=3):
    folder = state / "transport"
    folder.mkdir()
    plan = fleet.load(state / "screen/plan.json")
    selected = [j["id"] for j in plan if j["slot"] == 0]
    times = []
    with remote.sessions(fleet.verify(state)["hosts"]) as pair, Bucket(folder) as b:
        driver = pair["driver"]
        for i in range(repeats):
            for name in selected:
                row = fleet.load(state / "screen" / name / "result.json")
                src = f"crush/runs/{name}/events.gz"
                for use_s3 in [False, True] if i % 2 == 0 else [True, False]:
                    # A later transfer must never overwrite an earlier recovery journal.
                    attempt = folder / f"probe-{len(times)}"
                    attempt.mkdir()
                    tmp = attempt / "events.gz"
                    start = perf_counter()
                    if use_s3:
                        b.save(driver, src, tmp, row["bytes"], row["sha256"])
                    else:
                        driver.pull(src, tmp, row["sha256"])
                    elapsed = perf_counter() - start
                    entry = {
                        "index": i,
                        "source": name,
                        "sha256": row["sha256"],
                        "size": row["bytes"],
                        "mode": "s3" if use_s3 else "ssm",
                        "seconds": elapsed,
                    }
                    print(entry, flush=True)
                    times.append(entry)
                    fleet.write_json(folder / "transfers.json", times)
                    tmp.unlink()


if __name__ == "__main__":
    os.umask(0o077)
    probe(Path(sys.argv[1]))

"""Quick status using only redacted measurement fields."""

import argparse
from pathlib import Path

from cloud.fleet import load


def inspect(root):
    for folder in sorted(root.iterdir()):
        if not (folder / "plan.json").is_file():
            continue
        plan = load(folder / "plan.json")
        status = "complete" if (folder / "complete.json").exists() else "partial"
        if folder.name.startswith("elastic-"):
            print("Lambda", status, "workers", plan["count"], "sources", plan["sources"])
            continue
        print(folder.name, status)
        print(
            "trial          rps   drops  web_us  pr_us  gen_us   gen%  net%    rel   disp    p50    p99   p999   saved_s"
        )
        for job in plan:
            result = folder / job["id"] / "result.json"
            if not result.is_file():
                continue
            row = load(result)
            t = row["report"]["total"]
            n = t["correct"]
            latency = t["due_validated_us"]
            web, pr, gen = row["server"]["cost"], row["driver"]["cost"], row["driver_cost"]
            cpus = [(group["user_us"] + group["sys_us"]) / n for group in (web, pr, gen)]
            assigned = job.get("layout", {}).get("generator_cpus", 12)
            util = cpus[2] * n / gen["elapsed_ns"] * 1000 / assigned * 100
            net = (
                max(
                    row[k]["guest"][d] for k in ("server", "driver") for d in ("tx_mbps", "rx_mbps")
                )
                / 6250
                * 100
            )
            print(
                f"{job['id']:18} {t['goodput']:6.0f} {t['dropped']:5} ",
                " ".join(f"{x:6.2f}" for x in cpus),
                f"{util:4.0f} {net:5.2f}",
                " ".join(
                    f"{x:6.1f}"
                    for x in [
                        t["due_release_us"]["p99"],
                        t["release_send_us"]["p99"],
                        latency["p50"],
                        latency["p99"],
                        latency["p999"],
                        row["checkpoint"] - row["end"],
                    ]
                ),
            )


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("state", type=Path)
    inspect(ap.parse_args().state)

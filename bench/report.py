"""Export a portable per-trial table and paired effects from independently replayed evidence."""

import argparse
import csv
import json
import math
import statistics
import tempfile
from collections import defaultdict
from pathlib import Path

from capacity import summarize_file
from cloud.fleet import load, require
from evidence import record, stopped_transfer, trial_intervals
from experiment import PROBED, ROOT, audit, audit_trial, identities, jobs, link_budget
from render import render
from repeats import summarize_repeats
from unslow.plan import digest
from worker_report import collect

# Machine-specific to the pinned c7a.4xlarge pair. Verify with describe-instance-types.
BASELINE_MBPS = 6250
ENA = {"bw_in", "bw_out", "pps", "conntrack", "linklocal"}


def process(data, n, label, out):
    for k in ("user_us", "sys_us", "voluntary", "involuntary"):
        require(type(data[k]) is int and data[k] >= 0, "invalid counter")
        out[f"{label}_{k}"] = data[k]
    out[f"{label}_cpu_us"] = (data["user_us"] + data["sys_us"]) / n
    out[f"{label}_switches"] = (data["voluntary"] + data["involuntary"]) / n


def metrics(row, job, tail):
    t = row["report"]["total"]
    p = job["profile"]
    n = t["correct"]
    out = {k: job[k] for k in ("series", "block", "slot", "arm", "engine", "workers")}
    out["route"] = p["routes"][0]["path"]
    out["request_bytes"] = len(p["routes"][0]["request"].encode())
    out["response_bytes"] = len(p["routes"][0]["response"].encode())
    out.update(
        {k: p[k] for k in ("mode", "rate", "burst", "lanes", "seconds", "warmup_ms", "deadline_us")}
    )
    out["driver_workers"] = p["workers"]
    layout = job.get("layout", {"generator_cpus": 12, "price_workers": 4})
    out.update(layout)
    for k in (
        "offered",
        "admitted",
        "sent",
        "correct",
        "validated_bytes",
        "errors",
        "dropped",
        "busy",
        "expired",
        "broken",
        "late_starts",
        "deadline_misses",
        "in_window",
        "drained",
        "goodput",
    ):
        out[k] = t[k]
    out["on_time"] = n - t["deadline_misses"]
    out["on_time_pct"] = 100 * out["on_time"] / t["offered"]
    out["per_second"] = json.dumps(t["per_second"], separators=(",", ":"))
    out["goodput_cv_pct"] = statistics.pstdev(t["per_second"]) * 100 / t["goodput"]
    out["min_rps"] = min(t["per_second"])
    out["max_rps"] = max(t["per_second"])
    out["warm_calls"] = sum(row["warm"]["warm_calls"])
    out["min_lane"] = min(row["report"]["lane_calls"])
    out["max_lane"] = max(row["report"]["lane_calls"])
    for source, label in (
        ("due_release_us", "release"),
        ("release_send_us", "dispatch"),
        ("send_validated_us", "http"),
        ("due_validated_us", "latency"),
    ):
        for k in ("p50", "p95", "p99", "p999", "max"):
            out[f"{label}_{k}_us"] = t[source][k]
    process(row["server"]["cost"], n, "web", out)
    process(row["driver"]["cost"], n, "price", out)
    process(row["driver_cost"], n, "gen", out)
    seconds = row["driver_cost"]["elapsed_ns"] / 1e9
    out["gen_elapsed_s"] = seconds
    out["gen_pct"] = out["gen_cpu_us"] * n / 1e6 / seconds / out["generator_cpus"] * 100
    out["price_pct"] = (
        out["price_cpu_us"]
        * n
        / 1e6
        / row["driver"]["guest"]["seconds"]
        / out["price_workers"]
        * 100
    )
    out["web_pct"] = out["web_cpu_us"] * n / 1e6 / row["server"]["guest"]["seconds"] / 16 * 100
    out["nic_pct"] = 0
    complete = True
    for host in ("server", "driver"):
        g = row[host]["guest"]
        out[f"{host}_window_s"] = g["seconds"]
        for field in ("rx_mbps", "tx_mbps", "steal_pct"):
            out[f"{host}_{field}"] = g[field]
        out["nic_pct"] = max(out["nic_pct"], max(g["rx_mbps"], g["tx_mbps"]) * 100 / BASELINE_MBPS)
        ena = g["ena"]
        complete &= all(k + "_allowance_exceeded" in ena for k in ENA) and all(
            x == 0 for x in ena.values()
        )
        out[f"{host}_ena_exceeded"] = sum(ena.values()) if ena else None
    out["network_checked"] = int(complete)
    out["clean_fixed"] = (
        int(t["dropped"] == t["errors"] == 0 and t["goodput"] >= p["rate"] * 0.99)
        if p["rate"]
        else None
    )
    out["tail_n"] = tail["sample"]
    out["tail_waited_pct"] = 100 * tail["waited_for_lane"] / tail["sample"]
    for key in ("release", "prior_response", "ready_to_send", "send_to_verified"):
        out["tail_mean_" + key + "_us"] = tail[key + "_ns"] / 1000 / tail["sample"]
    out["tail_max_second_pct"] = max(tail["per_second"]) * 100 / tail["sample"]
    out["tail_max_lane_pct"] = max(tail["per_lane"]) * 100 / tail["sample"]
    out["after_window_send_us"] = tail["late_send_drain_ns"] / 1000
    out["trial_s"] = row["checkpoint"] - row["begin"]
    out["checkpoint_s"] = row["checkpoint"] - row["end"]
    out["trace_bytes"] = row["bytes"]
    out["trace_sha256"] = row["sha256"]
    out["plan_sha256"] = row["warm"]["plan_hash"]
    return out


def export(state, panel, pair):
    folder = state / panel
    data = load(state / "fleet.json")
    build = load(state / "build.json")
    identities(load(folder / "hosts.json"), data["hosts"], build)
    plan = load(folder / "plan.json")
    minimum = None
    if panel in PROBED:
        bandwidth = load(folder / "bandwidth.json")
        link_budget(plan, bandwidth)
        minimum = min(
            v
            for observer in ("driver", "server")
            for sender in ("driver", "server")
            for v in bandwidth[observer]["mbps"][sender]
        )
    audit = load(folder / "audit.json")
    require(
        plan == jobs(panel) and digest(plan) == audit["plan_sha256"] and build == audit["build"],
        "stale audit",
    )
    require(
        load(folder / "complete.json") == {"digest": digest(plan), "trials": len(plan)},
        "incomplete",
    )
    for job in plan:
        row = load(folder / job["id"] / "result.json")
        audit_trial(job, row)
        audited = audit["trials"][job["id"]]
        require(digest(row) == audited["input_sha256"], "result changed since replay")
        out = metrics(row, job, audited["tail"])
        out["probe_min_mbps"] = minimum
        out["probe_margin"] = (
            minimum / (BASELINE_MBPS * out["nic_pct"] / 100) if minimum and out["nic_pct"] else None
        )
        yield {"pair": pair, "panel": panel, **out, **build}


def comparisons(rows):
    groups = defaultdict(dict)
    for row in rows:
        key = tuple(row[k] for k in ("pair", "panel", "series", "block"))
        arms = groups[key]
        require(row["arm"] not in arms, "duplicate arm")
        arms[row["arm"]] = row
    for key, arms in groups.items():
        for a, b in [
            ("T", "U"),
            ("TI", "UI"),
            ("T", "AA"),
            ("U", "UU"),
            ("T", "T1"),
            ("TP4", "UP4"),
            ("TP4", "T"),
            ("UP4", "U"),
        ]:
            if a not in arms or b not in arms:
                continue
            x, y = arms[a], arms[b]
            for k in ("plan_sha256", "server_hash", "driver_hash"):
                require(x[k] == y[k], "unmatched profiles or binaries")
            out = {
                "pair": key[0],
                "panel": key[1],
                "series": key[2],
                "block": key[3],
                "baseline": a,
                "candidate": b,
            }
            for k in (
                "web_cpu_us",
                "price_cpu_us",
                "gen_cpu_us",
                "web_switches",
                "goodput",
                "latency_p50_us",
                "latency_p95_us",
                "latency_p99_us",
                "latency_p999_us",
            ):
                out[k + "_change_pct"] = 100 * (y[k] / x[k] - 1) if x[k] else None
            out["both_network_checked"] = min(x["network_checked"], y["network_checked"])
            out["both_clean_fixed"] = min(x["clean_fixed"], y["clean_fixed"]) if x["rate"] else None
            yield out


def summarize(pairs):
    """Keep each host pair and each setting separate. A block is one observation."""
    groups = defaultdict(list)
    fields = ("pair", "panel", "series", "baseline", "candidate")
    for row in pairs:
        groups[tuple(row[k] for k in fields)].append(row)
    for key, group in groups.items():
        clean = [row for row in group if row["both_clean_fixed"]]
        output = dict(zip(fields, key, strict=True))
        output["blocks"] = len(group)
        output["clean_blocks"] = len(clean) if group[0]["both_clean_fixed"] is not None else None
        output["network_checked_blocks"] = sum(row["both_network_checked"] for row in group)
        for label, selected in (("all", group), ("clean", clean)):
            for k in (
                "web_cpu_us",
                "web_switches",
                "goodput",
                "latency_p50_us",
                "latency_p95_us",
                "latency_p99_us",
                "latency_p999_us",
            ):
                col = k + "_change_pct"
                vals = [row[col] for row in selected if row[col] is not None]
                prefix = f"{label}_{k}"
                output[prefix + "_median_pct"] = statistics.median(vals) if vals else None
                output[prefix + "_min_pct"] = min(vals, default=None)
                output[prefix + "_max_pct"] = max(vals, default=None)
                output[prefix + "_lower_blocks"] = sum(v < 0 for v in vals) if vals else None
        yield output


def save(path, data):
    with path.open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=list(data[0]), lineterminator="\n")
        writer.writeheader()
        for row in data:
            require(
                all(not isinstance(v, float) or math.isfinite(v) for v in row.values()),
                "non-finite",
            )
            writer.writerow({k: round(v, 6) if isinstance(v, float) else v for k, v in row.items()})


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out", type=Path)
    parser.add_argument("states", type=Path, nargs="+", help="one folder per independent host pair")
    parser.add_argument("--audit", action="store_true", help="first replay each raw EC2 trial")
    parser.add_argument(
        "--record-stops",
        action="store_true",
        help="with --closed, replay and disclose transfer panels halted by ENA without including their results",
    )
    parser.add_argument(
        "--closed",
        action="store_true",
        help="require teardown and export the redacted evidence record",
    )
    parser.add_argument(
        "--legacy-memory",
        type=int,
        choices=(2048, 4096),
        help="known allocation for early worker traces without a memory field",
    )
    parser.add_argument("--binary", default=ROOT / "target/release/crush-driver", type=Path)
    a = parser.parse_args()
    require(not a.record_stops or a.closed, "--record-stops requires --closed")
    rows = []
    stops = defaultdict(dict)
    distinct = set()
    for i, state in enumerate(a.states, 1):
        hosts = load(state / "fleet.json")["hosts"]
        for host in hosts.values():
            require(host["id"] not in distinct, "duplicate machine")
            distinct.add(host["id"])
        panels = {
            p.parent.name
            for p in state.glob("*/plan.json")
            if not p.parent.name.startswith("elastic-")
        }
        require(panels, "no native studies in state")
        if not a.closed:
            trial_intervals(
                state, panels, load(state / "fleet.json"), load(state / "grant.json"), closed=False
            )
        if (state / "estimate.json").exists():
            expected = load(state / "estimate.json")["plans"]
            require(set(expected) == panels, "missing or extra panels")
            for panel in panels:
                require(expected[panel] == digest(jobs(panel)), "unexpected study design")
        for panel in sorted(panels):
            if not (state / panel / "complete.json").exists():
                require(
                    a.record_stops, f"pair {i} {panel}: incomplete panel, no comparison allowed"
                )
                stop = stopped_transfer(state, panel, a.binary)
                stops[i][panel] = stop
                print(
                    f"EXCLUDED pair {i} {panel}: {len(stop['excluded'])}/{stop['planned']} attempts, {stop['reason']}"
                )
                continue
            if a.audit:
                audit(state, panel, a.binary)
            rows.extend(export(state, panel, i))
    require(rows, "no completed trials")
    pairs = list(comparisons(rows))
    a.out.mkdir(parents=True, exist_ok=True)
    require(
        a.closed or not (a.out / "evidence.json").exists(),
        "use --closed for an existing final export",
    )
    # Leave any prior good export untouched if rendering or closeout fails.
    # A crash during promotion is detected by checking the last file, evidence.json.
    with tempfile.TemporaryDirectory(dir=a.out) as tmp:
        stage = Path(tmp)
        save(stage / "trials.csv", rows)
        save(stage / "pairs.csv", pairs)
        save(stage / "summary.csv", list(summarize(pairs)))
        render(stage / "trials.csv", stage / "explore.html", stops)
        (stage / "capacity.md").write_text(summarize_file(stage / "trials.csv"))
        (stage / "repeatability.md").write_text(summarize_repeats(stage))
        if a.closed:
            workers, _ = collect(a.states, a.legacy_memory)
            if workers:
                save(stage / "lambda.csv", workers)
            record(stage, a.states, rows, stops, workers)
        require(
            not (a.out / "lambda.csv").exists() or (stage / "lambda.csv").is_file(),
            "stale Lambda table, use a fresh export directory",
        )
        for path in sorted(stage.iterdir(), key=lambda p: p.name == "evidence.json"):
            path.replace(a.out / path.name)
    print(
        f"{len(rows)} trials, {len(pairs)} contrasts, {sum(x['offered'] for x in rows):,} arrivals"
    )


if __name__ == "__main__":
    main()

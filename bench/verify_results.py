"""Check an offline export. Only experiment.py audit verifies underlying raw evidence."""

import argparse
import csv
import hashlib
import json
import math
import re
import statistics
import tempfile
import zipfile
from collections import defaultdict
from pathlib import Path

from backlog import check_zoom
from capacity import summarize_file
from cloud.fleet import load, require
from deadlines import CROSSED, TOTAL_MS
from evidence import artifacts, check_stop
from experiment import PROBED, TRANSFERS, jobs
from history import SOURCES, aggregate, current
from plot_lanes import chart as lane_chart
from plot_queue import chart as queue_chart
from plot_rates import chart
from render import render
from repeats import summarize_repeats
from report import comparisons, save, summarize
from unslow.plan import digest


def profile_sha(profile):
    """Reproduce the native serialization of these fixed fixtures in struct field order."""
    fields = [
        "mode",
        "lanes",
        "workers",
        "seconds",
        "warmup_ms",
        "rate",
        "burst",
        "deadline_us",
        "routes",
        "seed",
    ]
    ordered = {k: profile[k] for k in fields}
    blob = json.dumps(ordered, separators=(",", ":"), ensure_ascii=False).encode()
    return hashlib.sha256(blob).hexdigest()


def rows_from(path):
    with path.open(newline="") as f:
        for row in csv.DictReader(f):
            for k, v in row.items():
                if k in ("plan_sha256", "trace_sha256", "driver_hash", "server_hash"):
                    require(re.fullmatch("[a-f0-9]{64}", v), f"bad {k}")
                elif not v:
                    row[k] = None
                elif re.fullmatch(r"-?[0-9]+", v):
                    row[k] = int(v)
                elif re.fullmatch(r"-?[0-9][0-9.eE+-]*", v):
                    row[k] = float(v)
                    require(math.isfinite(row[k]), "invalid number")
            yield row


def derived(r, k, expected):
    require(round(expected, 6) == r[k], f"bad {k} in {r['series']} block {r['block']}")
    # Recover the unrounded input to paired percentage calculations.
    r[k] = expected


def check_trial(r, job):
    p = job["profile"]
    layout = job.get("layout", {"generator_cpus": 12, "price_workers": 4})
    require(all(r[k] == v for k, v in layout.items()), "unexpected CPU layout")
    route = p["routes"][0]
    for key in ("series", "block", "slot", "arm", "engine", "workers"):
        require(r[key] == job[key], f"bad order or treatment {key}")
    for key in ("rate", "seconds", "mode", "lanes", "burst", "warmup_ms", "deadline_us"):
        require(r[key] == p[key], f"unexpected workload {key}")
    require(
        r["driver_workers"] == p["workers"]
        and r["route"] == route["path"]
        and r["request_bytes"] == len(route["request"].encode())
        and r["response_bytes"] == len(route["response"].encode())
        and r["plan_sha256"] == profile_sha(p),
        "profile changed",
    )
    n = r["correct"]
    require(r["admitted"] == r["sent"] == n > 0 and r["errors"] == 0, "reply accounting")
    require(
        n == r["in_window"] + r["drained"] and r["validated_bytes"] == r["response_bytes"] * n,
        "incorrect drain or byte count",
    )
    require(
        r["offered"] == n + r["dropped"] and r["dropped"] == r["busy"] + r["expired"] + r["broken"],
        "drop accounting",
    )
    require(0 <= r["late_starts"] <= r["deadline_misses"] <= n, "late counts")
    derived(r, "on_time", n - r["deadline_misses"])
    derived(r, "on_time_pct", 100 * r["on_time"] / r["offered"])
    counts = json.loads(r["per_second"])
    require(
        len(counts) == p["seconds"]
        and sum(counts) == r["in_window"]
        and min(counts) == r["min_rps"]
        and max(counts) == r["max_rps"],
        "per-second accounting",
    )
    derived(r, "goodput", r["in_window"] / p["seconds"])
    derived(r, "goodput_cv_pct", statistics.pstdev(counts) * 100 / r["goodput"])
    if p["rate"]:
        require(p["rate"] * p["seconds"] == r["offered"], "offered schedule")
        derived(r, "clean_fixed", int(not r["dropped"] and r["goodput"] >= 0.99 * p["rate"]))
    else:
        require(r["clean_fixed"] is None, "closed-loop eligibility")
    if r["network_checked"]:
        require(r["driver_ena_exceeded"] == r["server_ena_exceeded"] == 0, "network limits")
    for k in ("gen", "web", "price"):
        derived(r, k + "_cpu_us", (r[k + "_user_us"] + r[k + "_sys_us"]) / n)
        derived(r, k + "_switches", (r[k + "_voluntary"] + r[k + "_involuntary"]) / n)
    for role, cpus, elapsed in (
        ("gen", r["generator_cpus"], r["gen_elapsed_s"]),
        ("price", r["price_workers"], r["driver_window_s"]),
        ("web", 16, r["server_window_s"]),
    ):
        expected = r[role + "_cpu_us"] * n / 1e6 / elapsed / cpus * 100
        require(math.isclose(expected, r[role + "_pct"], abs_tol=0.0001), "bad CPU utilization")
    for k in ("latency", "release", "dispatch", "http"):
        q = [r[f"{k}_{rank}_us"] for rank in ("p50", "p95", "p99", "p999", "max")]
        require(q == sorted(q) and min(q) >= 0, "percentile order")


def auxiliary(folder, rows, worker_traces):
    """Check optional published analyses against the main trial identities."""
    by_digest = {r["trace_sha256"]: r for r in rows}
    require(len(by_digest) == len(rows), "reused trial trace")
    if (folder / "deadlines.csv").exists():
        expected = {k for k, r in by_digest.items() if r["rate"] and r["deadline_misses"]}
        for d in rows_from(folder / "deadlines.csv"):
            sha = d["trace_sha256"]
            require(sha in expected, "unmatched late replies")
            expected.remove(sha)
            r = by_digest[sha]
            n = r["deadline_misses"]
            slow = d["exchange_over_budget"]
            linked = d["linked_misses"]
            longest = d["longest_chain"]
            require(
                all(
                    r[k] == d[k]
                    for k in (
                        "pair",
                        "panel",
                        "series",
                        "block",
                        "arm",
                        "route",
                        "deadline_us",
                        "deadline_misses",
                    )
                )
                and all(d[k] >= 0 for k in (*CROSSED, *TOTAL_MS))
                and sum(d[k] for k in CROSSED) == n
                and n - d["after_write"] == r["late_starts"]
                and sum(round(d[k] * 1_000_000) for k in TOTAL_MS) > n * r["deadline_us"] * 1000
                and 0 < d["most_in_one_second"] <= n
                and 0
                <= d["start_99_ns"]
                <= d["start_99_ns"] + d["span_99_ns"]
                < r["seconds"] * 1_000_000_000
                and 0 < d["lanes_in_span"] <= min(n, r["lanes"])
                and d["waiting_for_lane"] <= d["waited"] <= n
                and 0 <= slow <= n
                and (slow > 0) == (r["http_max_us"] > r["deadline_us"])
                and int(bool(slow)) <= d["slow_exchange_lanes"] <= min(slow, r["lanes"])
                and min(d["slow_send_span_ns"], d["slow_end_span_ns"]) >= 0
                and (slow >= 2 or d["slow_send_span_ns"] == d["slow_end_span_ns"] == 0)
                and 0 <= d["linked_late_starts"] <= min(linked, r["late_starts"])
                and linked <= min(n - slow, d["waited"])
                and (
                    longest == linked == 0
                    if not slow
                    else 1 <= longest <= linked + 1 and linked <= slow * (longest - 1)
                ),
                "deadline decomposition",
            )
        require(not expected, "missing scheduled deadlines")
    queue = folder / "backlog.csv"
    if queue.is_file():
        samples = defaultdict(list)
        for item in rows_from(queue):
            samples[item["trace_sha256"]].append(item)
        require(samples and samples.keys() <= by_digest.keys(), "unmatched queue trace")
        selected = {
            (by_digest[k]["pair"], by_digest[k]["panel"], by_digest[k]["rate"]) for k in samples
        }
        expected = {
            k for k, r in by_digest.items() if (r["pair"], r["panel"], r["rate"]) in selected
        }
        require(samples.keys() == expected, "missing queue trace")
        for sha, excerpt in samples.items():
            check_zoom(by_digest[sha], excerpt)
    if (folder / "backlog.svg").exists():
        require(
            queue.is_file() and (folder / "backlog.svg").read_text() == queue_chart(queue),
            "stale backlog chart",
        )
    spread = folder / "lane-spread.csv"
    if spread.exists():
        seen = set()
        for sample in rows_from(spread):
            sha = sample["trace_sha256"]
            r = by_digest[sha]
            require(
                sha not in seen
                and r["mode"] == "capacity"
                and all(sample[k] == r[k] for k in ("pair", "panel", "series", "block", "arm")),
                "wrong lane trial",
            )
            seen.add(sha)
            even, odd = [json.loads(sample[k]) for k in ("even", "odd")]
            require(
                len(even) == len(odd) == r["seconds"]
                and all(type(v) is int and v > 0 for v in even + odd)
                and [a + b for a, b in zip(even, odd, strict=True)] == json.loads(r["per_second"]),
                "lane bins disagree with window",
            )
            lo, hi = even.index(min(even)), even.index(max(even))
            require(
                sample["fast_second"] == hi + 1
                and sample["slow_second"] == lo + 1
                and 0 <= sample["odd_lanes_slower"] <= sample["odd_lanes"] == r["lanes"] // 2,
                "invalid lane selection",
            )
            for key, bins in (("even_dip_pct", even), ("odd_dip_pct", odd)):
                derived(sample, key, 100 * (1 - bins[lo] / bins[hi]))
        require(
            seen and seen == {k for k, r in by_digest.items() if r["mode"] == "capacity"},
            "missing pressure traces",
        )
    if (folder / "lane-spread.svg").exists():
        require((folder / "lane-spread.svg").read_text() == lane_chart(spread), "stale lane chart")
    if (folder / "historical.csv").is_file():
        history = list(rows_from(folder / "historical.csv"))
        original = [r for r in history if r["series"].startswith("intel-oha-")]
        recent = [r for r in history if r["series"].startswith("offhost-")]
        require(
            len(history) == len(recent) + len(original)
            and len(original) == 4 * len(SOURCES)
            and {(r["series"], r["route"], r["rate"]) for r in original}
            == {
                (f"intel-oha-{seed}", route, rate)
                for seed in SOURCES
                for route in ("/fork", "/quote")
                for rate in (50000, 125000)
            },
            "wrong historical set",
        )
        require(
            recent
            == [
                {k: round(v, 6) if isinstance(v, float) else v for k, v in r.items()}
                for r in aggregate(current(folder))
            ],
            "off-host history differs from trials",
        )
    if (folder / "crossover.svg").exists():
        require(
            (folder / "crossover.svg").read_text() == chart(folder / "pairs.csv"), "stale chart"
        )
    for path in folder.glob("*-intervals.csv"):
        parts = defaultdict(list)
        for piece in rows_from(path):
            parts[piece["trace_sha256"]].append(piece)
        require(parts, "empty interval study")
        for key, pieces in parts.items():
            r = by_digest[key]
            last = 0
            for piece in pieces:
                require(
                    all(piece[k] == r[k] for k in ("panel", "series", "block", "arm")),
                    "wrong interval trial",
                )
                require(
                    piece["due_from_s"] == last < piece["due_to_s"],
                    "overlapping or missing interval",
                )
                last = piece["due_to_s"]
            for field in ("offered", "correct"):
                require(sum(x[field] for x in pieces) == r[field], "interval count mismatch")
            require(last == r["seconds"], "incomplete interval coverage")
            for q in ("p50_us", "p95_us", "p99_us", "p999_us"):
                bounds = [x[q] for x in pieces if x["correct"]]
                require(
                    min(bounds) <= r["latency_" + q] <= max(bounds),
                    "impossible interval distribution",
                )
    if (folder / "transport.csv").is_file():
        timings = defaultdict(list)
        for t in rows_from(folder / "transport.csv"):
            require(
                by_digest[t["sha256"]]["trace_bytes"] == t["size"] and t["seconds"] > 0,
                "wrong transfer",
            )
            timings[t["sha256"], t["index"]].append(t["mode"])
        require(
            timings and all(sorted(modes) == ["s3", "ssm"] for modes in timings.values()),
            "missing transport",
        )
    check_worker_table(folder, {r["pair"] for r in rows}, worker_traces)


def check_worker_table(folder, pairs, worker_traces):
    path = folder / "lambda.csv"
    require(path.is_file() == bool(worker_traces), "missing or unbound Lambda table")
    if path.is_file():
        observed = defaultdict(list)
        for l in rows_from(path):
            require(l["pair"] in pairs and l["pair"] in worker_traces, "unknown Lambda guest pair")
            require("trace_sha256" in l, "missing worker trace digest")
            observed[l["pair"]].append(l["trace_sha256"])
            require(
                l["correct"] == l["scheduled"] == l["workers"] * l["rate_each"] * l["duration_s"]
                and 0 <= l["deadline_misses"] <= l["correct"]
                and l["min_ready_margin_ms"] > 0
                and l["source_ips"] >= l["source_groups"]
                and l["lanes"] == 16 * l["workers"]
                and 0 < l["source_ports"] <= l["lanes"],
                "inconsistent Lambda trial",
            )
            require(
                l["mode"] is None
                or (
                    l["mode"] in ("cli", "sdk")
                    and l["controller_s"] > l["duration_s"] + l["lead_ms"] / 1000
                ),
                "inconsistent worker timing",
            )
        require(
            {i: sorted(traces) for i, traces in observed.items()} == worker_traces,
            "Lambda traces differ from verified workers",
        )


def verify(folder):
    trials = folder / "trials.csv"
    rows = list(rows_from(trials))
    require(rows, "empty export")
    groups = defaultdict(list)
    stops = {}
    hashes = defaultdict(set)
    worker_traces = {}
    for r in rows:
        groups[r["pair"], r["panel"]].append(r)
        hashes[r["pair"]].add((r["driver_hash"], r["server_hash"]))
    require(all(len(s) == 1 for s in hashes.values()), "multiple builds on a guest pair")
    if (folder / "evidence.json").exists():
        bundle = load(folder / "evidence.json")
        require(bundle["artifacts"] == artifacts(folder), "artifact digest mismatch")
        require([x["pair"] for x in bundle["pairs"]] == sorted(hashes), "wrong guest pairs")
        for proof in bundle["pairs"]:
            pair = proof["pair"]
            if proof.get("lambda_traces"):
                worker_traces[pair] = proof["lambda_traces"]
            stops[pair] = proof.get("stopped_panels", {})
            valid = {p for i, p in groups if i == pair}
            require(valid.isdisjoint(stops[pair]), "excluded transfer in analysis")
            for panel, stop in stops[pair].items():
                check_stop(panel, stop)
            planned = valid.union(stops[pair])
            require(
                proof["guest_units"] == 2
                and proof["distinct_stable_boot_ids"]
                and proof["same_zone"] is True
                and proof["same_subnet"]
                and proof["network_and_storage_closed"],
                "missing grant, placement or cleanup check",
            )
            require(
                (proof["binaries"]["driver_hash"], proof["binaries"]["server_hash"])
                in hashes[pair],
                "wrong published build",
            )
            require(
                proof["panel_sha256"] == {p: digest(jobs(p)) for p in planned},
                "panel manifest mismatch",
            )
            expected = planned & PROBED
            require(set(proof["preflights"]) == expected, "missing link calibration")
            for panel, link in proof["preflights"].items():
                minimum = math.inf
                for observer in ("driver", "server"):
                    for sender in ("driver", "server"):
                        rates = link["mbps_by_observer_then_sender"][observer][sender]
                        minimum = min(minimum, *rates)
                        require(
                            link["ena_clear"]
                            and len(rates) == 3
                            and min(rates)
                            > (
                                2 * link["planned_mbps_each_direction"] if panel in TRANSFERS else 0
                            ),
                            "insufficient measured bandwidth",
                        )
                for row in groups.get((pair, panel), []):
                    observed = max(
                        row[role + "_" + k + "_mbps"]
                        for role in ("server", "driver")
                        for k in ("rx", "tx")
                    )
                    require(
                        math.isclose(minimum, row["probe_min_mbps"], abs_tol=0.00051)
                        and math.isclose(
                            row["probe_min_mbps"] / observed, row["probe_margin"], abs_tol=0.0001
                        ),
                        "probe margin",
                    )
    for (_, panel), records in groups.items():
        plan = jobs(panel)
        require(len(plan) == len(records), "partial panel")
        for r, job in zip(records, plan, strict=True):
            check_trial(r, job)
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        pairs = list(comparisons(rows))
        save(work / "pairs.csv", pairs)
        save(work / "summary.csv", list(summarize(pairs)))
        render(trials, work / "explore.html", stops)
        (work / "capacity.md").write_text(summarize_file(trials))
        require(
            (folder / "repeatability.md").read_text() == summarize_repeats(folder),
            "stale repeatability.md",
        )
        for name in ("pairs.csv", "summary.csv", "explore.html", "capacity.md"):
            require((folder / name).read_bytes() == (work / name).read_bytes(), f"stale {name}")
    auxiliary(folder, rows, worker_traces)
    return len(rows), sum(r["offered"] for r in rows)


def package(folder, target):
    """Package a verified closed export. Never traverse a raw run directory."""
    require((folder / "evidence.json").is_file(), "packaging requires a closed export")
    names = (
        "README.md",
        "explore.html",
        "trials.csv",
        "pairs.csv",
        "summary.csv",
        "capacity.md",
        "repeatability.md",
        "evidence.json",
        "crossover.svg",
        "lane-spread.csv",
        "lane-spread.svg",
        "backlog.csv",
        "backlog.svg",
        "historical.csv",
        "deadlines.csv",
        "lambda.csv",
        "transport.csv",
        "busy-intervals.csv",
        "medium-intervals.csv",
    )
    private = re.compile(
        r"(?<![\w.-])(?:\d{1,3}\.){3}\d{1,3}(?![\w.-])|\b(?:i|vol|sg|subnet|vpc)-[0-9a-f]{8,17}\b|"
        r"arn:aws:|/Users/|/home/|\b\d{12}\b|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|X-Amz-Signature="
    )
    files = {}
    for name in names:
        source = folder / name
        if not source.is_file():
            continue
        require(not source.is_symlink(), f"unexpected link in {name}")
        raw = source.read_bytes()
        require(not private.search(raw.decode("utf-8")), f"check {name} for private identifiers")
        if name == "README.md":
            raw = re.sub(rb"\[([^]]+)\]\(\.\./README\.md[^)]*\)", rb"\1 in `bench/README.md`", raw)
        files[name] = raw
    index = "".join(f"{hashlib.sha256(v).hexdigest()}  {k}\n" for k, v in files.items())
    with zipfile.ZipFile(target, "x") as archive:
        for key, value in {**files, "SHA256SUMS": index.encode()}.items():
            item = zipfile.ZipInfo(key)
            item.external_attr = 0o100644 << 16
            archive.writestr(item, value, compress_type=zipfile.ZIP_DEFLATED)
    with zipfile.ZipFile(target) as archive:
        require(archive.testzip() is None, "bad archive")
    print(f"Packaged {len(files)} files in {target.name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, nargs="?", default=Path("results"))
    parser.add_argument(
        "--archive", type=Path, help="write a new ZIP with only the portable results"
    )
    args = parser.parse_args()
    n, total = verify(args.folder)
    print(f"Verified trial tables, paired statistics and viewer for {n} trials, {total:,} arrivals")
    if args.archive:
        package(args.folder, args.archive)

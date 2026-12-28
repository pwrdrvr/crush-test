"""Run the pinned basket benchmark against the current pair, or audit its evidence offline."""

import argparse
import contextlib
import hashlib
import json
import os
import re
import select
import subprocess
import sys
import time
from pathlib import Path

from cloud import fleet
from cloud.checkpoint import Bucket, recover
from cloud.fleet import load, parallel, require, write_json
from cloud.remote import freeze, prepare, reuse, sessions
from unslow.plan import ROOT, digest, orders, series

TRANSFERS = {"transfer": 128, "transfer8": 8}
PROBED = {*TRANSFERS, "upstream", "width", "sustained"}
ALLOWANCES = {
    k + "_allowance_exceeded" for k in ("bw_in", "bw_out", "pps", "conntrack", "linklocal")
}


def split_capacity(panel):
    """Reserve eight generator CPUs and vary price, concurrency, or demand separately."""
    if panel == "upstream":
        plan = series(
            "price",
            ["T", "U", "TP4", "UP4"],
            4,
            7205,
            rate=0,
            workers=8,
            lanes=256,
            seconds=12,
            warmup_ms=8000,
        )
    elif panel == "width":
        plan = [
            job
            for n, workers in ((384, 8), (512, 8), (512, 6))
            for job in series(
                f"wide{n}w{workers}",
                ["T", "U"],
                4,
                7205,
                rate=0,
                workers=workers,
                lanes=n,
                seconds=12,
                warmup_ms=8000,
            )
        ]
    elif panel == "sustained":
        plan = [
            job
            for rate in (160000, 200000, 225000, 250000)
            for job in series(
                f"fixed{rate}",
                ["T", "U"],
                4,
                284 + rate,
                rate=rate,
                workers=6,
                lanes=512,
                seconds=18,
                warmup_ms=8000,
            )
        ]
    else:
        raise ValueError(panel)
    for job in plan:
        job["layout"] = {
            "generator_cpus": 8,
            "price_workers": 4 if job["arm"] in ("TP4", "UP4") else 8,
        }
    return plan


def window_study(quick):
    """Balance rate and protocol positions, using identical orders across durations."""
    settings = {}
    arms = ["T", "U", "AA", "UU"]
    for rate in (50_000, 125_000):
        for seconds, warm in [(10, 3000), (30, 10_000)]:
            name = f"r{rate}s{seconds}"
            settings[name] = series(
                name,
                arms,
                4,
                7200 + rate,
                rate=rate,
                seconds=seconds,
                warmup_ms=warm,
            )
    return [
        row
        for block, order in enumerate(orders(list(settings), 4, 2125))
        for key in order
        for row in settings[key]
        if row["block"] == block and (not quick or row["profile"]["seconds"] == 10)
    ]


def jobs(panel):
    if panel in {"quick", "duration"}:
        return window_study(quick=panel == "quick")
    if panel in {"upstream", "width", "sustained"}:
        return split_capacity(panel)
    if panel in TRANSFERS:
        trials = []
        for size in (8192, 65536):
            # A fixed printable body with many distinct byte values. The service
            # streams the incoming body back, independently of the order oracle.
            body = "".join(chr(33 + i % 94) for i in range(size))
            label = f"echo{size}" if panel == "transfer" else f"echo8x{size}"
            group = series(
                label,
                ["T", "U"],
                4,
                777,
                rate=1500,
                lanes=TRANSFERS[panel],
                seconds=8,
                warmup_ms=2500,
            )
            for job in group:
                job["profile"]["routes"] = [{"path": "/echo", "request": body, "response": body}]
                if panel == "transfer8":
                    job["require_nic_phases"] = True
            trials.extend(group)
        return trials
    if panel == "smoke":
        return series(panel, ["T", "U"], 1, 101, rate=1000, seconds=3, warmup_ms=1000)
    if panel == "checkpoint":
        return series(
            panel, ["T", "U", "TI", "UI"], 1, 50102, rate=50000, seconds=5, warmup_ms=2000
        )
    if panel == "screen":
        return [
            job
            for rate in (10000, 50000, 125000)
            for job in series(
                f"rate{rate}",
                ["T", "U", "TI", "UI"],
                1,
                102 + rate,
                rate=rate,
                seconds=5,
                warmup_ms=2000,
            )
        ]
    if panel == "pressure":
        return [
            job
            for n in (16, 32, 64, 128, 256)
            for job in series(
                f"pressure{n}", ["T", "U"], 2, 100 + n, rate=0, lanes=n, seconds=12, warmup_ms=3000
            )
        ]
    if panel == "pulse":
        return [
            job
            for b in (1, 32)
            for job in series(
                f"pulse{b}", ["T", "U"], 4, 124, rate=10000, seconds=10, burst=b, warmup_ms=3000
            )
        ]
    if panel == "control":
        return series(panel, ["T", "AA", "T1", "U"], 4, 568, rate=10000, seconds=10, warmup_ms=3000)
    if panel == "confirm":
        # Balanced short replication with independent repeats of each executable.
        return series(
            panel, ["T", "AA", "U", "UU"], 8, 2691, rate=125000, seconds=10, warmup_ms=3000
        )
    if panel in ("bounded", "lanes"):
        return [
            job
            for n in (64, 128, 256)
            for job in series(
                f"{panel}{n}",
                ["T", "U"],
                4,
                225 + n,
                rate=125000,
                lanes=n,
                seconds=10,
                warmup_ms=3000,
                mode="bounded" if panel == "bounded" else "queued",
            )
        ]
    if panel == "headroom":
        # Hold the server, driver binary and lanes fixed. Vary only generator workers.
        return [
            job
            for workers in (4, 8, 11)
            for job in series(
                f"workers{workers}",
                ["T", "U"],
                4,
                7205,
                rate=0,
                workers=workers,
                lanes=256,
                seconds=15,
                warmup_ms=5000,
            )
        ]
    if panel == "knee":
        return [
            job
            for rate in (62500, 75000, 87500, 100000, 112500, 125000)
            for job in series(
                f"knee{rate}",
                ["T", "U"],
                4,
                55 + rate,
                rate=rate,
                seconds=10,
                warmup_ms=3000,
            )
        ]
    if panel in ("light", "medium", "busy"):
        rate = {"light": 10000, "medium": 50000, "busy": 125000}[panel]
        return series(
            panel, ["T", "U", "TI", "UI"], 8, 250 + rate, rate=rate, seconds=30, warmup_ms=10000
        )
    raise ValueError(panel)


class Agent:
    def __init__(self, remote, extended=False):
        if extended:
            src = ROOT / "cloud/guest.py"
            remote.push(src, "crush/cloud/extended.py")
            require(
                remote.call("sha256sum crush/cloud/extended.py").split()[0]
                == hashlib.sha256(src.read_bytes()).hexdigest(),
                "staged controller mismatch",
            )
        self.p = remote.agent(extended=extended)
        self.remote = remote

    def ask(self, op, arg=None):
        self.p.stdin.write(json.dumps({"op": op, "arg": arg}).encode() + b"\n")
        self.p.stdin.flush()
        require(select.select([self.p.stdout], [], [], 180)[0], "guest unresponsive")
        line = self.p.stdout.readline()
        require(line, f"{self.remote.role} agent stopped during {op}")
        res = json.loads(line)
        if "error" in res:
            raise RuntimeError(f"{self.remote.role} {op} {res['error']}")
        return res["ok"]

    def close(self):
        self.p.stdin.close()
        try:
            self.p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.p.kill()
            self.p.wait()
        self.p.stdout.close()


def identities(who, hosts, build):
    fleet.placement(hosts)
    require(
        all(who[x]["boot"] for x in fleet.ROLES) and who["driver"]["boot"] != who["server"]["boot"],
        "missing or shared boot ID",
    )
    for role, host in hosts.items():
        att = who[role]
        require(att["instance"] == host["id"] and host["ip"] in att["addrs"], "identity mismatch")
        require(
            att["cpu"] == list(range(16)) and att["server_hash"] == build["server_hash"],
            "CPU mask or executable",
        )
    require(who["driver"]["driver_hash"] == build["driver_hash"], "driver changed")
    require(
        set(who["driver"]["addrs"]).isdisjoint(who["server"]["addrs"]), "shared private address"
    )


def link_budget(plan, evidence):
    maximum = max(
        (max(len(r["request"].encode()), len(r["response"].encode())) + 512)
        * job["profile"]["rate"]
        * 8
        / 1e6
        for job in plan
        for r in job["profile"]["routes"]
    )
    require(maximum * 2 < 6250, "demand exceeds half the NIC baseline")
    # A capacity window has no known offered rate. Record its independent
    # calibration now, then check the margin against observed NIC traffic.
    floor = (
        maximum * 2 if any(job["profile"]["routes"][0]["path"] == "/echo" for job in plan) else 0
    )
    for role in fleet.ROLES:
        validate_nic(evidence[role]["ena"])
        for sender in fleet.ROLES:
            samples = evidence[role]["mbps"][sender]
            require(
                len(samples) == 3 and all(floor < v < 1_000_000 for v in samples),
                "insufficient measured headroom",
            )
    return maximum


class AllowanceExceeded(ValueError):
    """A measured increase is distinct from an absent or invalid witness."""


def validate_nic(counters):
    require(
        ALLOWANCES <= counters.keys() and all(type(v) is int and v >= 0 for v in counters.values()),
        "missing or invalid allowance counter",
    )
    if any(counters.values()):
        raise AllowanceExceeded("exceeded allowance counter")


def reconcile_nic(guest):
    before, measured, total = (guest[k] for k in ("ena_warm", "ena_measured", "ena"))
    require(
        before.keys() == measured.keys() == total.keys()
        and all(
            before[key] >= 0 and measured[key] >= 0 and before[key] + measured[key] == val
            for key, val in total.items()
        ),
        "inconsistent allowance counters",
    )


def calibrate(agents, hosts, folder, plan):
    for role, peer in (("driver", "server"), ("server", "driver")):
        require(
            agents[role].ask(
                "init", {"id": "link", "own": hosts[role]["ip"], "peer": hosts[peer]["ip"]}
            )
            == {"ready": "link"},
            "wrong calibration",
        )
    require(agents["server"].ask("listen") == "ready", "calibration listener")
    evidence = parallel(lambda role: agents[role].ask("calibrate"))
    write_json(folder / "bandwidth.json", evidence)
    demand = link_budget(plan, evidence)
    print("Measured bandwidth in both directions, fixed demand estimate Mbit/s", round(demand, 2))


def audit_trial(job, row):
    p = job["profile"]
    n = p["lanes"]
    require(row["id"] == job["id"] and row["digest"] == digest(job), "unplanned trial")
    if "layout" in job:
        verify_masks(job["layout"], row["masks"])
    total = row["report"]["total"]
    warm = row["warm"]["warm_calls"]
    require(len(warm) == n and min(warm) > 0, "missing warmup")
    require(total["errors"] == 0 and total["correct"] > 0, "protocol fault or no validated replies")
    require(
        total["sent"]
        == total["admitted"]
        == total["correct"]
        == total["in_window"] + total["drained"],
        "reply count",
    )
    require(total["correct"] + total["dropped"] == total["offered"], "arrival accounting")
    require(
        total["validated_bytes"] == len(p["routes"][0]["response"].encode()) * total["correct"],
        "response bytes",
    )
    if p["mode"] != "capacity":
        require(total["offered"] == p["rate"] * p["seconds"], "scheduled count")
    require(
        sum(total["per_second"]) == total["in_window"] and len(total["per_second"]) == p["seconds"],
        "window",
    )
    require(
        set(row["report"]["routes"]) == {p["routes"][0]["path"]}
        and list(row["report"]["routes"].values()) == [total],
        "route mix",
    )
    lane_calls = row["report"]["lane_calls"]
    require(sum(lane_calls) == total["correct"] and min(lane_calls) > 0, "missing lane")
    calls = [a + b for a, b in zip(warm, lane_calls, strict=True)]
    echo = p["routes"][0]["path"] == "/echo"
    for role in fleet.ROLES:
        network = row[role]["counts"]
        expected = [] if role == "driver" and echo else calls
        require(
            network
            == {
                "calls": sum(expected),
                "connections": len(expected),
                "min_calls": min(expected, default=0),
                "max_calls": max(expected, default=0),
                "at_most_one_call": 0,
            },
            f"{role} connections or counts differ",
        )
        if expected:
            require(
                row[role]["cost"]["user_us"] + row[role]["cost"]["sys_us"] > 0, "empty CPU window"
            )
        g = row[role]["guest"]
        if job.get("require_nic_phases") or "ena_warm" in g or "ena_measured" in g:
            reconcile_nic(g)
        if echo:
            require(max(g["tx_mbps"], g["rx_mbps"]) < 6250 / 2, "insufficient link reserve")
        require(row[role]["guest"]["seconds"] >= p["seconds"], "short measurement")
    elapsed = row["driver_cost"]["elapsed_ns"]
    require(elapsed >= p["seconds"] * 10**9, "short load")
    require(0 < total["last_ns"] <= elapsed, "last completion outside driver interval")
    require(
        row["peers_ok"] and len(row["warm"]["ports"]) == len(set(row["warm"]["ports"])) == n,
        "socket identity",
    )
    if echo:
        for role in fleet.ROLES:
            validate_nic(row[role]["guest"]["ena"])


def verify_masks(layout, masks):
    price = layout["price_workers"]
    require(layout["generator_cpus"] == 8 and price in (4, 8), "invalid CPU assignment")
    require(
        masks
        == {
            "server": {"http": list(range(16))},
            "driver": {"driver": list(range(8)), "http": list(range(16 - price, 16))},
        },
        "worker affinity mismatch",
    )


def trial(root, job, pair, agents, hosts, bucket=None):
    start = time.time()
    d, s = agents["driver"], agents["server"]
    name = job["id"]
    require(re.fullmatch("[a-zA-Z0-9_-]+", name), "trial path")
    folder = root / name
    folder.mkdir()
    p = job["profile"]
    write_json(folder / "profile.json", p)
    row = {"id": name, "digest": digest(job), "begin": start}

    def init(role):
        other = "server" if role == "driver" else "driver"
        message = {"id": name, "own": hosts[role]["ip"], "peer": hosts[other]["ip"]}
        if "layout" in job:
            message["layout"] = job["layout"]
        reply = agents[role].ask("init", message)
        require(reply == {"ready": name}, "wrong trial")

    parallel(init)
    d.ask("serve", {})
    s.ask(
        "serve",
        {
            "route": p["routes"][0]["path"],
            "workers": job["workers"],
            "engine": job["engine"],
            "bytes": len(p["routes"][0]["request"].encode())
            if p["routes"][0]["path"] == "/echo"
            else 0,
        },
    )
    row["warm"] = d.ask("warm", p)
    require(row["warm"]["stage"] == "warm", "driver setup")
    if "layout" in job:
        row["masks"] = parallel(lambda role: agents[role].ask("masks"))
        verify_masks(job["layout"], row["masks"])
    for x in (d, s):
        require(x.ask("start") == {"started": True}, "start barrier")
    row["driver_cost"] = d.ask("measure")
    require(row["driver_cost"]["stage"] == "drained", "load did not drain")
    row["server"] = s.ask("stop")
    row["driver"] = d.ask("stop")
    d.ask("close")
    for role in ("server", "driver"):
        row[role].update(agents[role].ask("quit"))
    row["end"] = time.time()
    web = set(row["server"].pop("peers"))
    catalog = set(row["driver"].pop("peers"))
    row["peers_ok"] = (
        web == {f"{hosts['driver']['ip']}:{port}" for port in row["warm"]["ports"]}
        and len(catalog) == (0 if p["routes"][0]["path"] == "/echo" else p["lanes"])
        and all(x.split(":")[0] == hosts["server"]["ip"] for x in catalog)
    )
    row.update(d.ask("collect"))
    write_json(folder / "pending.json", row)
    src = f"crush/runs/{name}/events.gz"
    if bucket:
        row["offhost"] = bucket.save(
            pair["driver"], src, folder / "events.gz", row["bytes"], row["sha256"]
        )
    else:
        pair["driver"].pull(src, folder / "events.gz", row["sha256"])
    row["checkpoint"] = time.time()
    write_json(folder / "result.json", row)
    (folder / "pending.json").unlink()
    audit_trial(job, row)
    return row


def execute(state, panel, plan, fast=False):
    data = fleet.verify(state, required=180)
    hosts = data["hosts"]
    folder = state / panel
    folder.mkdir()
    write_json(folder / "plan.json", plan)
    with sessions(hosts) as pair, contextlib.ExitStack() as stack:
        a = {}
        for k, v in pair.items():
            a[k] = Agent(v, extended=panel in PROBED)
            stack.callback(a[k].close)
        who = parallel(lambda role: a[role].ask("hello"))
        identities(who, hosts, load(state / "build.json"))
        write_json(folder / "hosts.json", who)
        if panel in PROBED:
            write_json(
                folder / "controller.json",
                {"sha256": hashlib.sha256((ROOT / "cloud/guest.py").read_bytes()).hexdigest()},
            )
            calibrate(a, hosts, folder, plan)
        bucket = stack.enter_context(Bucket(folder)) if fast else None
        for job in plan:
            p = job["profile"]
            fleet.check_window(state, data, p["seconds"] + p["warmup_ms"] / 1000 + 100)
            row = trial(folder, job, pair, a, hosts, bucket)
            t = row["report"]["total"]
            cost = row["server"]["cost"]
            print(
                job["id"],
                "goodput",
                round(t["goodput"]),
                "drop",
                t["dropped"],
                "cpu_us",
                round((cost["user_us"] + cost["sys_us"]) / t["correct"], 2),
                "p99_us",
                t["due_validated_us"]["p99"],
                "p999_us",
                t["due_validated_us"]["p999"],
                "dispatch_us",
                t["due_release_us"]["p99"],
                t["release_send_us"]["p99"],
                "checkpoint_s",
                round(row["checkpoint"] - row["end"], 2),
                flush=True,
            )
        write_json(folder / "complete.json", {"digest": digest(plan), "trials": len(plan)})


def audit(state, panel, binary):
    folder = state / panel
    plan = load(folder / "plan.json")
    require(plan == jobs(panel), "panel changed")
    if panel in PROBED:
        link_budget(plan, load(folder / "bandwidth.json"))
    require(
        load(folder / "complete.json") == {"digest": digest(plan), "trials": len(plan)},
        "missing trials",
    )
    tails = {}
    for job, row, replay in replay_raw(state, folder, plan, binary):
        audit_trial(job, row)
        tails[job["id"]] = {"input_sha256": digest(row), "tail": replay["tail"]}
    write_json(
        folder / "audit.json",
        {"plan_sha256": digest(plan), "build": load(state / "build.json"), "trials": tails},
    )
    print("Verified", len(plan), "trials including all raw events")


def replay_raw(state, folder, plan, binary):
    """Check individual inputs and raw traces, without certifying a panel complete."""
    data = load(state / "fleet.json")
    build = load(state / "build.json")
    grant = load(state / "grant.json")
    require(
        fleet.reservation_matches(data, grant),
        "wrong lab allocation",
    )
    identities(load(folder / "hosts.json"), data["hosts"], build)
    previous = data["started"]
    end = min(fleet.expiration(grant, data) / 1000, data.get("closed", float("inf")))
    seen = set()
    for job in plan:
        name = job["id"]
        require(name not in seen and re.fullmatch("[a-zA-Z0-9_-]+", name), "trial id")
        seen.add(name)
        path = folder / name
        row = load(path / "result.json")
        require(
            previous
            <= row["begin"]
            < row["end"]
            <= row.get("offhost", row["checkpoint"])
            <= row["checkpoint"]
            <= end,
            "overlapping or out-of-grant trials",
        )
        previous = row["checkpoint"]
        require(load(path / "profile.json") == job["profile"], "profile mismatch")
        require((path / "events.gz").stat().st_size == row["bytes"], "bad length")
        with (path / "events.gz").open("rb") as f:
            require(hashlib.file_digest(f, "sha256").hexdigest() == row["sha256"], "bad digest")
        result = json.loads(
            subprocess.check_output([binary, "diagnose", path / "profile.json", path / "events.gz"])
        )
        require(result["plan_hash"] == row["warm"]["plan_hash"], "warmup mismatch")
        require(result["summary"] == row["report"], "replay mismatch")
        yield job, row, result


def recover_checkpoint(state, panel):
    if panel != "transport":
        jobs(panel)
    data = load(state / "fleet.json")
    fleet.environment(data)
    grant = load(state / "grant.json")
    require(
        fleet.reservation_id(grant) == (fleet.SLOT_POOL, data["allocation"]),
        "different reservation",
    )
    recover(state / panel)


def main():
    os.umask(0o077)
    cmd = argparse.ArgumentParser()
    cmd.add_argument("action", choices=["prepare", "freeze", "plan", "run", "audit", "recover"])
    cmd.add_argument("state", type=Path)
    cmd.add_argument("panel", nargs="?", default="smoke")
    cmd.add_argument("--s3", action="store_true")
    inputs = cmd.add_mutually_exclusive_group()
    inputs.add_argument("--source", type=Path)
    inputs.add_argument("--reuse", type=Path)
    cmd.add_argument("--binary", default=ROOT / "target/release/crush-driver", type=Path)
    a = cmd.parse_args()
    if a.action in ("prepare", "freeze"):
        data = fleet.verify(a.state, required=640 if a.source else 120)
        start = time.monotonic()
        with sessions(data["hosts"]) as pair:
            if a.action == "freeze":
                freeze(a.state, pair["driver"])
            elif a.reuse:
                fleet.independent_build(a.state, a.reuse)
                reuse(a.state, pair, a.reuse)
            elif a.source:
                prepare(a.state, pair, a.source)
            else:
                cmd.error("prepare requires --reuse or --source")
        write_json(
            a.state / (a.action + ".json"),
            {"seconds": time.monotonic() - start, "reused": bool(a.reuse)},
        )
    elif a.action == "recover":
        recover_checkpoint(a.state, a.panel)
    elif a.action == "audit":
        audit(a.state, a.panel, a.binary)
    elif a.action == "plan":
        print(json.dumps(jobs(a.panel), indent=2))
    else:
        execute(a.state, a.panel, jobs(a.panel), a.s3)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as exc:
        print(exc.stderr, file=sys.stderr)
        raise

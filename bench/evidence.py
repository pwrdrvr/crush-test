"""Small, redacted record of the checks performed on a closed set of lab runs."""

import hashlib
import re
from pathlib import Path

import elastic
from cloud import fleet
from cloud.fleet import ROLES, TYPE, load, require, reservation_matches, write_json
from experiment import (
    ALLOWANCES,
    PROBED,
    TRANSFERS,
    AllowanceExceeded,
    audit_trial,
    identities,
    jobs,
    link_budget,
    replay_raw,
)
from unslow.plan import digest


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def artifacts(folder):
    return {
        k: sha(folder / k)
        for k in (
            "trials.csv",
            "pairs.csv",
            "summary.csv",
            "explore.html",
            "capacity.md",
            "repeatability.md",
            *(["lambda.csv"] if (folder / "lambda.csv").exists() else []),
        )
    }


def check_storage(folder, used):
    transfers = list(folder.glob("*/*.transfer.json")) + list(folder.glob("*.transfer.json"))
    log = folder / "transfers.json"
    if log.is_file():
        used |= any(r["mode"] == "s3" for r in load(log))
    path = folder / "storage.json"
    if not (used or transfers or path.exists()):
        return
    require(path.is_file(), "missing checkpoint store closure")
    record = load(path)
    require(record["closed"] is True, "open checkpoint store")
    if used or transfers:
        require(record.get("bucket"), "missing checkpoint bucket")
    for transfer in transfers:
        require(load(transfer)["bucket"] == record["bucket"], "checkpoint bucket mismatch")


def trial_intervals(state, panels, data, grant, *, closed=True):
    intervals = []
    for folder in state.iterdir():
        if not folder.is_dir():
            continue
        used = False
        if folder.name.startswith("elastic-") and (folder / "plan.json").is_file():
            intervals.append(elastic.trial_interval(folder, data, grant))
        if folder.name in panels:
            for result in folder.glob("*/result.json"):
                row = load(result)
                used |= "offhost" in row
                require(
                    row["begin"]
                    < row["end"]
                    <= row.get("offhost", row["checkpoint"])
                    <= row["checkpoint"],
                    "invalid checkpoint interval",
                )
                intervals.append((row["begin"], row["checkpoint"]))
        if closed:
            check_storage(folder, used)
    previous = data["started"]
    limit = min(data.get("closed", float("inf")), fleet.expiration(grant, data) / 1000)
    for begin, checkpoint in sorted(intervals):
        require(
            previous <= begin < checkpoint <= limit,
            "overlapping or out-of-grant trials across panels",
        )
        previous = checkpoint


def closeout(state, number, panels, seen):
    """Return aggregate facts only. No receipt, host ID, tag, address, or bucket name."""
    data, grant = load(state / "fleet.json"), load(state / "grant.json")
    hosts = data["hosts"]
    build = load(state / "build.json")
    require(
        data["clean"]
        and re.fullmatch(r"[a-z]{2}(-[a-z]+)+-[0-9]+", data["region"])
        and data["type"] == TYPE
        and data["started"] < data["closed"] <= fleet.expiration(grant, data) / 1000
        and reservation_matches(data, grant),
        "no verified cleanup within allocation",
    )
    require(all(h["disk_deleted"] and h["terminated"] for h in hosts.values()), "live resources")
    allocation = fleet.reservation_id(grant)
    require(allocation not in seen, "same reservation across guest pairs")
    seen.add(allocation)
    trial_intervals(state, panels, data, grant)
    zone = hosts["server"]["az"]
    require(
        re.fullmatch(data["region"] + "[a-z]", zone) and hosts["driver"]["az"] == zone,
        "unexpected zone",
    )
    frozen = load(state / "frozen.json")
    for name in ("bundle.tar.gz", "adapter.patch", "sources.json", "driver-linux", "unslow-http"):
        require(sha(state / name) == frozen[name], "frozen artifact changed")
    require(
        set(build) == {"driver_hash", "server_hash"}
        and build["driver_hash"] == frozen["driver-linux"]
        and build["server_hash"] == frozen["unslow-http"],
        "binary digest mismatch",
    )
    inputs = {k: frozen[k] for k in ("bundle.tar.gz", "adapter.patch", "sources.json")}
    by_role = {k: set() for k in ROLES}
    kernels = set()
    plan_hashes = {}
    for panel in panels:
        who = load(state / panel / "hosts.json")
        identities(who, hosts, build)
        for r in ROLES:
            by_role[r].add(who[r]["boot"])
            kernels.add(who[r]["kernel"])
        plan_hashes[panel] = digest(jobs(panel))
    require(all(len(v) == 1 for v in by_role.values()), "guest rebooted during study")
    require(all(re.fullmatch(r"[0-9.]+-[0-9]+-aws", k) for k in kernels), "unexpected lab kernel")
    for role in ROLES:
        boot = next(iter(by_role[role]))
        require(boot not in seen, "same boot identity across guests")
        seen.add(boot)
    record = {
        "pair": number,
        "type": TYPE,
        "same_zone": True,
        "kernels": sorted(kernels),
        "guest_units": 2,
        "distinct_stable_boot_ids": True,
        "same_subnet": True,
        "network_and_storage_closed": True,
        "fleet_elapsed_s": round(data["closed"] - data["started"], 3),
        "inputs": inputs,
        "binaries": build,
        "panel_sha256": plan_hashes,
    }
    record["preflights"] = {}
    for panel in sorted(PROBED.intersection(panels)):
        proof = load(state / panel / "bandwidth.json")
        demand = link_budget(jobs(panel), proof)
        record["preflights"][panel] = {
            "planned_mbps_each_direction": demand,
            "mbps_by_observer_then_sender": {
                observer: {
                    sender: [round(x, 3) for x in proof[observer]["mbps"][sender]]
                    for sender in ROLES
                }
                for observer in ROLES
            },
            "ena_clear": True,
            "controller_sha256": load(state / panel / "controller.json")["sha256"],
        }
        require(
            re.fullmatch("[a-f0-9]{64}", record["preflights"][panel]["controller_sha256"]),
            "helper digest",
        )
    return record


def check_stop(panel, stop):
    """Only a contiguous prefix ending on a proven ENA increase can be excluded."""
    require(panel in TRANSFERS and stop["reason"] == "ENA allowance exceeded", "unknown stop")
    plan = jobs(panel)
    traces = stop["excluded"]
    require(len(plan) == stop["planned"] and 0 < len(traces) <= len(plan), "incomplete stop")
    for num, sample in enumerate(traces):
        job = plan[num]
        p = job["profile"]
        require(
            sample["id"] == job["id"]
            and re.fullmatch("[a-f0-9]{64}", sample["trace_sha256"])
            and sample["offered"] == p["rate"] * p["seconds"]
            and 0 < sample["correct"] <= sample["offered"]
            and set(sample["ena"]) == set(ROLES),
            "invalid excluded trial",
        )
        for counters in sample["ena"].values():
            require(
                counters.keys() == ALLOWANCES
                and all(type(v) is int and v >= 0 for v in counters.values()),
                "invalid ENA evidence",
            )
        exceeded = any(any(counts.values()) for counts in sample["ena"].values())
        require(exceeded == (num == len(traces) - 1), "wrong stop boundary")
    return len(traces)


def stopped_transfer(state, panel, binary):
    folder = state / panel
    require(panel in TRANSFERS and not (folder / "complete.json").exists(), "unsupported stop")
    plan = jobs(panel)
    require(load(folder / "plan.json") == plan, "changed transfer plan")
    dirs = {p.name for p in folder.iterdir() if p.is_dir()}
    prefix = plan[: len(dirs)]
    require(dirs == {j["id"] for j in prefix}, "non-contiguous checkpoint set")
    samples = []
    for job, row, _ in replay_raw(state, folder, prefix, binary):
        try:
            audit_trial(job, row)
        except AllowanceExceeded:
            require(job == prefix[-1], "trials after first exceeded allowance")
        samples.append(
            {
                "id": job["id"],
                "trace_sha256": row["sha256"],
                "offered": row["report"]["total"]["offered"],
                "correct": row["report"]["total"]["correct"],
                "ena": {role: row[role]["guest"]["ena"] for role in ROLES},
            }
        )
    stop = {"reason": "ENA allowance exceeded", "planned": len(plan), "excluded": samples}
    check_stop(panel, stop)
    return stop


def record(folder: Path, states, rows, stops=None, worker_rows=()):
    seen = set()
    pairs = []
    for i, state in enumerate(states, 1):
        panels = sorted({r["panel"] for r in rows if r["pair"] == i})
        require(panels, "missing pair")
        excluded = (stops or {}).get(i, {})
        require(set(panels).isdisjoint(excluded), "excluded transfer in comparisons")
        pair = closeout(state, i, panels + sorted(excluded), seen)
        pair["stopped_panels"] = excluded
        pair["lambda_traces"] = sorted(r["trace_sha256"] for r in worker_rows if r["pair"] == i)
        pairs.append(pair)
    write_json(folder / "evidence.json", {"artifacts": artifacts(folder), "pairs": pairs})

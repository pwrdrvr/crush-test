"""Exercise the optional Lambda pool with the private Unslow fixture."""

import argparse
import base64
import concurrent.futures
import contextlib
import gzip
import hashlib
import json
import os
import struct
import subprocess
import time
import uuid
from pathlib import Path

from cloud import control, deploy, fleet, remote
from cloud.control import request
from cloud.fleet import require, write_json
from experiment import Agent, identities
from unslow.plan import profile


def update(info, expected, trial="", target="", signature=None):
    env = {"Variables": {"CRUSH_TRIAL": trial, "CRUSH_TARGET": target}}
    function = info["Function"]
    current = deploy.config(info)
    if trial:
        require(
            current["State"] == "Active" and deploy.signature(current) == signature,
            "worker changed before arming",
        )
    actual = current["Environment"]["Variables"]
    if actual == env["Variables"]:
        return
    require(actual["CRUSH_TRIAL"] == expected, "different active trial")
    request(
        "lambda",
        "update-function-configuration",
        FunctionName=function,
        RevisionId=current["RevisionId"],
        Environment=env,
    )
    for _ in range(45):
        fn = deploy.config(info)
        if fn["LastUpdateStatus"] == "Successful" and fn["Environment"] == env:
            return
        require(fn["LastUpdateStatus"] != "Failed", "Lambda update failed")
        time.sleep(2)
    raise TimeoutError("Lambda update timed out")


@contextlib.contextmanager
def access(info, server, trial, signature):
    fn = deploy.idle(info)
    require(
        fn["State"] == "Active" and deploy.signature(fn) == signature,
        "worker changed before access",
    )
    with contextlib.ExitStack() as cleanup:
        for direction, sg, other in [
            ("ingress", server["sg"], info["WorkerGroup"]),
            ("egress", info["WorkerGroup"], server["sg"]),
        ]:
            perm = {
                "IpProtocol": "tcp",
                "FromPort": 17831,
                "ToPort": 17831,
                "UserIdGroupPairs": [{"GroupId": other, "Description": trial}],
            }
            rule = request(
                "ec2",
                "authorize-security-group-" + direction,
                GroupId=sg,
                IpPermissions=[perm],
            )["SecurityGroupRules"][0]
            cleanup.callback(
                request,
                "ec2",
                "revoke-security-group-" + direction,
                GroupId=sg,
                SecurityGroupRuleIds=[rule["SecurityGroupRuleId"]],
            )
        cleanup.callback(update, info, trial)
        update(info, "", trial, server["ip"], signature)
        yield
    deploy.idle(info)


@contextlib.contextmanager
def access_pool(sources, server, trial, signature):
    """Each worker owns its cleanup. Wait for every setup even if one fails."""
    managers = [contextlib.ExitStack() for _ in sources]
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            armed = [
                pool.submit(manager.enter_context, access(info, server, trial, signature))
                for manager, info in zip(managers, sources, strict=True)
            ]
            concurrent.futures.wait(armed)
            for fut in armed:
                fut.result()
        yield
    finally:
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            closed = [pool.submit(manager.close) for manager in managers]
            concurrent.futures.wait(closed)
            for fut in closed:
                fut.result()


def recover(state, trial):
    """Only close a trial recorded in this controller's journal."""
    require(trial.startswith("elastic-") and trial.replace("-", "").isalnum(), "trial name")
    owned = fleet.load(state / "fleet.json")
    fleet.environment(owned)
    server = owned["hosts"]["server"]
    fleet.network(server)
    journal = fleet.load(state / trial / "access.json")
    require(journal["trial"] == trial and journal["server"] == server["sg"], "trial mismatch")
    sources = journal["sources"]
    groups = {source["WorkerGroup"] for source in sources}
    require(0 < len(sources) == len(groups) <= 4 and server["sg"] not in groups, "invalid sources")
    for info in sources:
        require(deploy.outputs(info["Function"]) == info, "stack changed")

    # Every ingress on the shared server carries the same description. Validate
    # the complete journal first, then disarm all workers and revoke exact rule IDs.
    pending = []
    for group in [server["sg"], *sorted(groups)]:
        egress = group != server["sg"]
        peers = {server["sg"]} if egress else groups
        rules = request(
            "ec2",
            "describe-security-group-rules",
            Filters=[{"Name": "group-id", "Values": [group]}],
        )
        require(not rules.get("NextToken"), "incomplete rule list")
        for rule in rules["SecurityGroupRules"]:
            if rule.get("Description") != trial:
                continue
            require(
                rule.get("GroupId", group) == group
                and rule["IsEgress"] == egress
                and rule["IpProtocol"] == "tcp"
                and rule["FromPort"] == rule["ToPort"] == 17831
                and rule.get("ReferencedGroupInfo", {}).get("GroupId") in peers,
                "unrecognized access",
            )
            pending.append((group, "egress" if egress else "ingress", rule["SecurityGroupRuleId"]))
    for info in sources:
        update(info, trial)
    for group, direction, rule_id in pending:
        request(
            "ec2",
            "revoke-security-group-" + direction,
            GroupId=group,
            SecurityGroupRuleIds=[rule_id],
        )
    for info in sources:
        deploy.idle(info)


def source_witnesses(sources, server):
    """Cross-check observed addresses with each dedicated worker group's ENIs."""
    addresses = []
    rows = request(
        "ec2",
        "describe-network-interfaces",
        Filters=[
            {"Name": "group-id", "Values": [info["WorkerGroup"] for info in sources]},
            {"Name": "subnet-id", "Values": [server["subnet"]]},
        ],
    )
    for info in sources:
        group = info["WorkerGroup"]
        ips = {
            a["PrivateIpAddress"]
            for nic in rows["NetworkInterfaces"]
            if nic["InterfaceType"] == "lambda" and [x["GroupId"] for x in nic["Groups"]] == [group]
            for a in nic["PrivateIpAddresses"]
        }
        require(ips and server["ip"] not in ips, "missing Lambda ENI")
        addresses.append(sorted(ips))
    return addresses


def send(function, folder, event):
    i = event["worker"]
    path = folder / f"worker{i}.json"
    meta = control.invoke(function, path, event)
    reply = fleet.load(path)
    require("FunctionError" not in meta and meta["StatusCode"] == 200, str(reply)[:300])
    require(reply["worker"] == i and reply["trial"] == event["trial"], "wrong Lambda result")
    raw = base64.b64decode(reply.pop("trace"), validate=True)
    require(hashlib.sha256(raw).hexdigest() == reply["sha256"], "trace checksum")
    trace = folder / f"worker{i}.gz"
    trace.write_bytes(raw)
    write_json(path, reply)
    return reply


def fanout(state, pair, hosts, sources, signature, count, burst, rate, seconds, lead_ms=12500):
    begin_ns = time.time_ns()
    trial = "elastic-" + uuid.uuid4().hex[:12]
    p = profile(rate, lanes=16, seconds=seconds, workers=1, burst=burst, warmup_ms=500)
    folder = state / trial
    folder.mkdir()
    write_json(folder / "profile.json", p)
    access_data = {"trial": trial, "sources": sources, "server": hosts["server"]["sg"]}
    access_data.update(memory_mb=signature[1], layer=signature[0])
    write_json(folder / "access.json", access_data)
    witnesses = source_witnesses(sources, hosts["server"])
    write_json(folder / "addresses.json", witnesses)
    try:
        with contextlib.ExitStack() as stack:
            agents = {k: Agent(v) for k, v in pair.items()}
            for x in agents.values():
                stack.callback(x.close)
            who = fleet.parallel(lambda role: agents[role].ask("hello"))
            identities(who, hosts, fleet.load(state / "build.json"))
            write_json(folder / "hosts.json", who)
            stack.enter_context(access_pool(sources, hosts["server"], trial, signature))
            for role, peer in (("driver", "server"), ("server", "driver")):
                agents[role].ask(
                    "init", {"id": trial, "own": hosts[role]["ip"], "peer": hosts[peer]["ip"]}
                )
            d, s = agents["driver"], agents["server"]
            d.ask("serve", {})
            s.ask("serve", {"route": "/fork", "workers": 16, "engine": "unslow", "elastic": True})
            for x in (d, s):
                x.ask("start")
            start = time.time_ns() // 1_000_000 + lead_ms
            write_json(
                folder / "plan.json",
                {
                    "count": count,
                    "sources": len(sources),
                    "start_ms": start,
                    "begin_ns": begin_ns,
                    "trial": trial,
                    "lead_ms": lead_ms,
                },
            )
            with concurrent.futures.ThreadPoolExecutor(max_workers=count) as pool:
                list(
                    pool.map(
                        lambda i: send(
                            sources[i % len(sources)]["Function"],
                            folder,
                            {"worker": i, "start_ms": start, "profile": p, "trial": trial},
                        ),
                        range(count),
                    )
                )
            for x in (s, d):
                x.ask("stop")
            web = s.ask("quit")
            prices = d.ask("quit")
            write_json(folder / "connections.json", {"web": web, "prices": prices})
    finally:
        write_json(folder / "timing.json", {"begin_ns": begin_ns, "finish_ns": time.time_ns()})
    summary = replay(state, trial)
    write_json(folder / "summary.json", summary)
    print(json.dumps(summary), flush=True)
    write_json(folder / "complete.json", {"verified": True})


def trial_interval(folder, data, grant, results=None):
    """Bound a Lambda window using controller timestamps and worker drain evidence."""
    require(fleet.reservation_matches(data, grant), "wrong Lambda reservation")
    plan = fleet.load(folder / "plan.json")
    profile_data = fleet.load(folder / "profile.json")
    require(plan["trial"] == folder.name, "wrong Lambda trial")
    barrier = plan["start_ms"] * 1_000_000
    length = profile_data["seconds"] * 10**9
    require(type(barrier) is int and type(length) is int and length > 0, "Lambda schedule")
    if results is None and (folder / "complete.json").is_file():
        results = [fleet.load(folder / f"worker{i}.json") for i in range(plan["count"])]
    inferred = barrier + length
    if results is not None:
        require(len(results) == plan["count"] > 0, "missing worker timing")
        for worker in results:
            driver = worker["driver"]
            elapsed = driver["elapsed_ns"]
            lag = worker["signal_lag_ns"]
            require(
                driver["stage"] == "drained"
                and type(lag) is int
                and lag >= 0
                and type(elapsed) is int
                and elapsed >= length
                and 0 < worker["report"]["total"]["last_ns"] <= elapsed,
                "invalid worker drain interval",
            )
            inferred = max(inferred, barrier + lag + elapsed)
    # Older runs retain the barrier and monotonic driver intervals but no
    # controller envelope. Do not synthesize a successful trial for a failed attempt.
    begin = barrier - plan.get("lead_ms", 12500) * 1_000_000
    finish = inferred
    if "begin_ns" in plan or (folder / "timing.json").exists():
        timing = fleet.load(folder / "timing.json")
        begin, finish = timing["begin_ns"], timing["finish_ns"]
        require(
            begin == plan["begin_ns"]
            and type(begin) is int
            and type(finish) is int
            and begin < finish,
            "invalid Lambda controller timestamps",
        )
        if results is not None:
            require(inferred <= finish, "worker outlived the controller interval")
    deadline = fleet.expiration(grant, data) * 1_000_000
    if "closed" in data:
        deadline = min(deadline, int(data["closed"] * 10**9))
    require(
        int(data["started"] * 10**9) <= begin <= barrier < deadline and begin < finish <= deadline,
        "Lambda trial outside fleet or reservation lifetime",
    )
    return begin / 10**9, finish / 10**9


def replay(state, trial):
    require(trial.startswith("elastic-") and trial.replace("-", "").isalnum(), "trial name")
    folder = state / trial
    data = fleet.load(state / "fleet.json")
    grant = fleet.load(state / "grant.json")
    require(fleet.reservation_matches(data, grant), "wrong Lambda reservation")
    hosts = data["hosts"]
    identities(fleet.load(folder / "hosts.json"), hosts, fleet.load(state / "build.json"))
    p = fleet.load(folder / "profile.json")
    plan = fleet.load(folder / "plan.json")
    access_data = fleet.load(folder / "access.json")
    sources = access_data["sources"]
    require(
        access_data["trial"] == plan["trial"] == trial
        and plan["sources"] == len(sources)
        and access_data["server"] == hosts["server"]["sg"],
        "trial identity",
    )
    count = plan["count"]
    require(len(sources) <= count <= 16, "worker count")
    rate, seconds, burst = p["rate"], p["seconds"], p["burst"]
    require(
        p == profile(rate, lanes=16, seconds=seconds, workers=1, burst=burst, warmup_ms=500),
        "worker profile mismatch",
    )
    results = [fleet.load(folder / f"worker{i}.json") for i in range(count)]
    trial_interval(folder, data, grant, results)
    peers = fleet.load(folder / "connections.json")
    web, prices = peers["web"], peers["prices"]
    witnesses = fleet.load(folder / "addresses.json")
    require(len(witnesses) == len(sources), "missing source groups")
    lanes = count * p["lanes"]
    require(len(set(web["peers"])) == lanes, "duplicate source sockets")
    require(
        all(x.split(":")[0] == hosts["server"]["ip"] for x in prices["peers"]),
        "price peer mismatch",
    )
    correct = sum(r["report"]["total"]["correct"] for r in results)
    warm = sum(sum(r["ready"]["warm_calls"]) for r in results)
    require(correct == count * rate * seconds, "incomplete load")
    for x in [web, prices]:
        require(
            x["counts"]["connections"] == lanes
            and x["counts"]["calls"] == correct + warm
            and x["counts"]["at_most_one_call"] == 0,
            "unexpected connection churn",
        )
    durations = []
    for i, r in enumerate(results):
        require(
            r["trial"] == trial
            and r["worker"] == i
            and len(set(r["ready"]["ports"])) == p["lanes"]
            and len(r["ready"]["warm_calls"]) == p["lanes"]
            and min(r["ready"]["warm_calls"]) > 0
            and r["warm_lead_ns"] > 0
            and r["signal_lag_ns"] >= 0,
            "worker identity or readiness",
        )
        trace = folder / f"worker{i}.gz"
        require(hashlib.sha256(trace.read_bytes()).hexdigest() == r["sha256"], "worker digest")
        evidence = json.loads(
            subprocess.check_output(
                [
                    Path(__file__).parent / "target/release/crush-driver",
                    "diagnose",
                    folder / "profile.json",
                    folder / f"worker{i}.gz",
                ]
            )
        )
        require(
            evidence["summary"] == r["report"] and evidence["plan_hash"] == r["ready"]["plan_hash"],
            "offline Lambda replay",
        )
        # Merge the observed durations, without mixing worker clock epochs.
        with gzip.open(trace) as f:
            f.read(36)
            for _ in range(p["lanes"]):
                (size,) = struct.unpack("<Q", f.read(8))
                for due, _, _, end, status in struct.iter_unpack("<QQQQB", f.read(size * 33)):
                    require(status == 0, "unsuccessful work")
                    durations.append(end - due)
    durations.sort()
    require(len(durations) == correct, "missing duration")
    summary = {
        "trial": trial,
        "workers": count,
        "source_groups": len(sources),
        "burst": burst,
        "scheduled": count * rate * seconds,
        "correct": correct,
        "latency_us": {
            f"p{key}": durations[(correct * fraction + 999) // 1000 - 1] / 1000
            for key, fraction in [(50, 500), (95, 950), (99, 990), (999, 999)]
        },
        "deadline_misses": sum(r["report"]["total"]["deadline_misses"] for r in results),
        "lanes": lanes,
        "source_ips": len({x.split(":")[0] for x in web["peers"]}),
        "source_ports": len({x.split(":")[1] for x in web["peers"]}),
        "signal_lag_us": [round(r["signal_lag_ns"] / 1000, 2) for r in results],
        "warm_lead_ms": [round(r["warm_lead_ns"] / 1e6, 2) for r in results],
    }
    actual = {x.split(":")[0] for x in web["peers"]}
    require(
        actual <= set().union(*witnesses) and all(actual.intersection(x) for x in witnesses),
        "unexpected source ENIs",
    )
    require(summary["source_ips"] >= len(sources), "wanted more distinct source addresses")
    return summary


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "action",
        choices=["build", "run", "idle", "recover", "audit"],
    )
    parser.add_argument("--trial", default="")
    parser.add_argument(
        "--sdk",
        action="store_true",
        help="Use persistent boto3 connections for a run or idle check",
    )
    parser.add_argument("state", type=Path)
    parser.add_argument("--sources", type=int, default=1, choices=range(1, 5))
    parser.add_argument("--count", type=int, default=4, choices=range(1, 17))
    parser.add_argument("--burst", type=int, default=8, choices=(1, 2, 4, 8, 16))
    parser.add_argument("--rate", type=int, default=1000)
    parser.add_argument("--lead-ms", type=int, default=12500)
    parser.add_argument("--seconds", type=int, default=5)
    args = parser.parse_args()
    state = args.state
    if args.action == "audit":
        summary = replay(state, args.trial)
        require(
            fleet.load(state / args.trial / "complete.json") == {"verified": True}
            and fleet.load(state / args.trial / "summary.json") == summary,
            "summary mismatch",
        )
        print(json.dumps(summary))
        return
    if args.sdk:
        require(args.action in ("run", "idle", "recover"), "SDK mode is for worker operations")
        control.enable_sdk()
    if args.action == "recover":
        recover(state, args.trial)
        return
    if args.action == "idle":
        fleet.account()
        for stack in deploy.names(args.sources):
            fn = deploy.idle(deploy.outputs(stack))
            print(fn["FunctionName"], fn["State"], "no target or service egress")
        return
    require(
        args.sources <= int(os.getenv("CRUSH_SOURCES", "1")), "source count exceeds configured pool"
    )
    hosts = fleet.verify(state, required=420 if args.action == "build" else 180)["hosts"]
    if args.action == "build":
        with remote.sessions(hosts) as pair:
            deploy.compile_layer(state, pair["driver"])
    else:
        require(
            args.sources <= args.count
            and 3000 <= args.lead_ms <= 20000
            and 1 <= args.seconds <= 30
            and 100 <= args.rate <= 5000
            and args.rate * args.seconds <= 60000,
            "worker limits",
        )
        sources, signature = deploy.sources_for(hosts["server"], args.sources)
        with remote.sessions(hosts) as pair:
            fanout(
                state,
                pair,
                hosts,
                sources,
                signature,
                args.count,
                args.burst,
                args.rate,
                args.seconds,
                args.lead_ms,
            )


if __name__ == "__main__":
    os.umask(0o077)
    main()

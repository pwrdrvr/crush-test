"""Use two independently reserved guests through an operator-supplied launcher. No writes to the shared security group."""

import argparse
import concurrent.futures
import contextlib
import fcntl
import ipaddress
import json
import math
import os
import re
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

REGION = os.environ.get("CRUSH_REGION", "")
ALIAS = os.environ.get("CRUSH_FLEET", "")
TYPE = "c7a.4xlarge"
ROLES = ("driver", "server")
SLOT_POOL = os.environ.get("CRUSH_SLOT_POOL", "")
# Conservative for two c7a.4xlarge guests, disks, public IPv4s and guard delay.
PAIR_RESERVE = float(os.environ.get("CRUSH_PAIR_RESERVE_USD", "2.50"))


def require(condition, message):
    if not condition:
        raise ValueError(message)


def write_json(path, row, *, exclusive=False):
    temp = path.with_suffix(".tmp")
    with temp.open("w") as f:
        json.dump(row, f, indent=2)
        f.flush()
        os.fsync(f.fileno())
    if exclusive:
        try:
            # Claim the launch journal without replacing a racing writer.
            os.link(temp, path)
        finally:
            temp.unlink()
    else:
        temp.replace(path)


def load(path):
    return json.loads(path.read_text())


def run(*args, **kwargs):
    return subprocess.run(args, text=True, check=True, capture_output=True, **kwargs).stdout.strip()


def aws(service, operation, *args, region=REGION):
    return json.loads(
        run(
            "aws",
            "--region",
            region,
            "--output",
            "json",
            "--no-cli-pager",
            service,
            operation,
            *args,
            timeout=90,
        )
        or "{}"
    )


def identity():
    value = os.environ.get("CRUSH_ACCOUNT_ID", "")
    require(re.fullmatch(r"[a-z]{2}(-[a-z]+)+-[0-9]+", REGION), "set CRUSH_REGION")
    require(re.fullmatch(r"[0-9]{12}", value), "set CRUSH_ACCOUNT_ID")
    require(os.environ.get("AWS_PROFILE"), "set AWS_PROFILE")
    caller = aws("sts", "get-caller-identity")
    require(value == caller["Account"], "account mismatch")
    arn = caller.get("Arn", "").split(":", 5)
    require(
        len(arn) == 6
        and arn[0] == "arn"
        and re.fullmatch("aws(?:-[a-z0-9]+)*", arn[1])
        and arn[4] == value,
        "invalid caller ARN",
    )
    return value, arn[1]


def account():
    return identity()[0]


def parallel(func, roles=ROLES):
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as workers:
        return dict(zip(roles, workers.map(func, roles), strict=True))


def placement(hosts):
    require(set(hosts) == set(ROLES), "missing peer")
    for field in ("id", "ip", "volume", "token"):
        require(len({h[field] for h in hosts.values()}) == 2, "shared " + field)
    for field in ("az", "subnet", "vpc", "base"):
        require(len({h[field] for h in hosts.values()}) == 1, "different " + field)
    for h in hosts.values():
        ip = ipaddress.IPv4Address(h["ip"])
        require(
            any(
                ip in ipaddress.IPv4Network(x)
                for x in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
            ),
            "address",
        )


def launcher(*args):
    path = Path(os.environ.get("CRUSH_LAUNCHER", ""))
    require(path.is_absolute() and os.access(path, os.X_OK), "set executable CRUSH_LAUNCHER")
    require(ALIAS and not ALIAS.startswith("-") and SLOT_POOL, "set fleet and reservation pool")
    return run(path, *args)


def reservation_matches(data, grant):
    """Offline archives carry the pool name. Legacy archives need an explicit configured pool."""
    expected = data.get("slot_pool", SLOT_POOL)
    return bool(
        expected
        and grant["resourceId"] == expected
        and grant["outcome"] == "granted"
        and grant["units"] == 2
        and grant["allocationId"]
        and grant["allocationId"] == data["allocation"]
    )


def network(host):
    for key in ("vpc", "subnet", "az"):
        env = "CRUSH_" + ("ZONE" if key == "az" else key.upper())
        if os.environ.get(env):
            require(host[key] == os.environ[env], "different configured " + key)


def find(token):
    rows = aws("ec2", "describe-instances", "--filters", f"Name=client-token,Values={token}")[
        "Reservations"
    ]
    matches = [i for r in rows for i in r["Instances"]]
    require(len(matches) <= 1, "ambiguous token")
    return matches[0] if matches else None


def verify_instance(item, host):
    require(
        item and item["ClientToken"] == host["token"] and item["State"]["Name"] == "running",
        "not running",
    )
    require(
        item["InstanceType"] == TYPE and item["Placement"]["AvailabilityZone"] == host["az"],
        "type or AZ",
    )
    require(
        "InstanceLifecycle" not in item and len(item["BlockDeviceMappings"]) == 1,
        "unexpected lifecycle",
    )
    require(item["BlockDeviceMappings"][0]["Ebs"]["DeleteOnTermination"], "disk lifecycle")
    require(item["MetadataOptions"]["HttpTokens"] == "required", "metadata config")
    return {
        "id": item["InstanceId"],
        "ip": item["PrivateIpAddress"],
        "vpc": item["VpcId"],
        "subnet": item["SubnetId"],
        "volume": item["BlockDeviceMappings"][0]["Ebs"]["VolumeId"],
        "launch": item["LaunchTime"],
    }


def create_group(name, vpc, port, source):
    # Scope the only ingress rule to the one private address of the other guest.
    sg = aws(
        "ec2",
        "create-security-group",
        "--group-name",
        name,
        "--description",
        "Crush Test temporary peer",
        "--vpc-id",
        vpc,
        "--tag-specifications",
        f"ResourceType=security-group,Tags=[{{Key=CrushTest,Value={name}}}]",
    )["GroupId"]
    # The lab base group already provides the managed guest's egress. This
    # temporary group should add only one peer-specific inbound permission.
    egress = aws("ec2", "describe-security-groups", "--group-ids", sg)["SecurityGroups"][0][
        "IpPermissionsEgress"
    ]
    if egress:
        aws(
            "ec2",
            "revoke-security-group-egress",
            "--group-id",
            sg,
            "--ip-permissions",
            json.dumps(egress),
        )
    aws(
        "ec2",
        "authorize-security-group-ingress",
        "--group-id",
        sg,
        "--protocol",
        "tcp",
        "--port",
        str(port),
        "--cidr",
        source + "/32",
    )
    return sg


def shared_clean(sg):
    groups = aws("ec2", "describe-security-groups", "--group-ids", sg)["SecurityGroups"]
    require(len(groups) == 1 and not groups[0]["IpPermissions"], "shared ingress changed")


def peer_rules(group, host, peer, port):
    rules = group["IpPermissions"]
    require(
        group["GroupName"] == host["name"]
        and group["VpcId"] == host["vpc"]
        and {"Key": "CrushTest", "Value": host["name"]} in group["Tags"],
        "group ownership",
    )
    require(len(rules) == 1, "unexpected peer rules")
    rule = rules[0]
    require(
        rule["IpProtocol"] == "tcp"
        and rule["FromPort"] == rule["ToPort"] == port
        and rule["IpRanges"] == [{"CidrIp": peer["ip"] + "/32"}]
        and not any(rule[k] for k in ("Ipv6Ranges", "PrefixListIds", "UserIdGroupPairs")),
        "unexpected peer access",
    )
    if host.get("ingress_only"):
        require(not group["IpPermissionsEgress"], "unexpected egress")


def preflight(az):
    account()
    require(az and re.fullmatch(REGION + "[a-z]", az), "provide zone within configured region")
    require(az == os.environ.get("CRUSH_ZONE", az), "zone differs from configuration")
    require(
        az
        in [
            line.split()[0]
            for line in launcher("zones", REGION).splitlines()
            if "proposed" not in line and line.strip()
        ],
        "unavailable fleet AZ",
    )
    require(
        aws(
            "ec2",
            "describe-instance-type-offerings",
            "--location-type",
            "availability-zone",
            "--filters",
            "Name=location,Values=" + az,
            "Name=instance-type,Values=" + TYPE,
        )["InstanceTypeOfferings"],
        "offering",
    )
    quota = aws(
        "service-quotas", "get-service-quota", "--service-code", "ec2", "--quota-code", "L-1216C47A"
    )["Quota"]["Value"]
    data = aws(
        "ec2", "describe-instances", "--filters", "Name=instance-state-name,Values=pending,running"
    )
    used = sum(
        i["CpuOptions"]["CoreCount"] * i["CpuOptions"]["ThreadsPerCore"]
        for r in data["Reservations"]
        for i in r["Instances"]
        if "InstanceLifecycle" not in i
    )
    require(quota - used >= 32, "insufficient on-demand quota")
    base = launcher("sg", ALIAS)
    shared_clean(base)
    return base


@contextlib.contextmanager
def claim(root):
    """Serialize local launch through cleanup, including standalone fleet commands."""
    descriptor = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise ValueError("state directory is in use") from exc
        yield uuid.uuid4().hex
    finally:
        os.close(descriptor)


def environment(data):
    """Check deployment identity for recovery as well as live work, even after expiry."""
    require(data["account"] == account() and data["region"] == REGION, "wrong account or region")
    require(
        ALIAS
        and SLOT_POOL
        and data.get("fleet", ALIAS) == ALIAS
        and data.get("slot_pool", SLOT_POOL) == SLOT_POOL,
        "different fleet",
    )


def expiration(grant, data=None):
    # Never extend a recorded deadline by editing or refreshing a local receipt.
    dates = [grant["expiresAt"]]
    if "deadlineAt" in grant:
        dates.append(grant["deadlineAt"])
    if data and "grant_expires_ms" in data:
        dates.append(data["grant_expires_ms"])
    require(all(type(v) is int and v > 0 for v in dates), "invalid reservation deadline")
    return min(dates)


def reservation_id(grant):
    return grant["resourceId"], grant["allocationId"]


def independent_build(root, previous):
    current = load(root / "grant.json")
    if (previous / "grant.json").exists():
        old = reservation_id(load(previous / "grant.json"))
        require(old != reservation_id(current), "reused reservation")
    if (previous / "fleet.json").exists():
        info = load(previous / "fleet.json")
        old = info.get("slot_pool", current["resourceId"]), info["allocation"]
        require(old != reservation_id(current), "reused reservation")


def launch_grant(root):
    grant = load(root / "grant.json")
    require(
        grant["outcome"] == "granted"
        and SLOT_POOL
        and grant["resourceId"] == SLOT_POOL
        and grant["units"] == 2
        and grant["allocationId"]
        and expiration(grant) >= time.time() * 1000 + 3600000,
        "need live two-unit grant with cleanup time",
    )
    return grant


def check_window(root, data, required):
    grant = load(root / "grant.json")
    require(grant["resourceId"] == SLOT_POOL and reservation_matches(data, grant), "allocation")
    cutoff = min(data["started"] + 53 * 60, expiration(grant, data) / 1000 - 180)
    require(time.time() + required < cutoff, "reserved teardown window")


def up(root, az, remaining, owner=None):
    if owner is None:
        with claim(root) as token:
            return up(root, az, remaining, token)
    require(
        math.isfinite(remaining) and PAIR_RESERVE >= 2.50 and remaining >= PAIR_RESERVE + 1,
        "insufficient budget reserve",
    )
    require(not (root / "fleet.json").exists(), "use a fresh state directory")
    grant = launch_grant(root)
    base = preflight(az)
    approved = account()
    require(launch_grant(root) == grant, "grant changed during preflight")
    prefix = "crush-" + uuid.uuid4().hex[:16]
    hosts = {
        role: {"token": str(uuid.uuid4()), "az": az, "base": base, "name": prefix + "-" + role}
        for role in ROLES
    }
    state = {
        "hosts": hosts,
        "account": approved,
        "owner": owner,
        "grant_expires_ms": expiration(grant),
        "region": REGION,
        "type": TYPE,
        "started": time.time(),
        "allocation": grant["allocationId"],
        "slot_pool": SLOT_POOL,
        "fleet": ALIAS,
        "reserve": PAIR_RESERVE,
    }
    write_json(root / "fleet.json", state, exclusive=True)

    def launch(role):
        h = hosts[role]
        args = ["--client-token", h["token"]]
        print("Launching", role, TYPE, az, flush=True)
        launcher("up", ALIAS, *args, "--type", TYPE, "--az", az)
        h.update(verify_instance(find(h["token"]), h))
        require(launcher("id", ALIAS, *args) == h["id"], "unexpected instance")
        require(
            [s["GroupId"] for s in find(h["token"])["SecurityGroups"]] == [base],
            "unexpected groups",
        )
        print("SSM ready", role, flush=True)

    try:
        parallel(launch)
        placement(hosts)
        network(hosts["server"])
        write_json(root / "fleet.json", state)
        for role, peer, port in (("server", "driver", 17831), ("driver", "server", 17832)):
            h = hosts[role]
            h["sg"] = create_group(h["name"], h["vpc"], port, hosts[peer]["ip"])
            h["ingress_only"] = True
            write_json(root / "fleet.json", state)
            aws(
                "ec2",
                "modify-instance-attribute",
                "--instance-id",
                h["id"],
                "--groups",
                base,
                h["sg"],
            )
        verify(root)
    except BaseException:
        write_json(root / "fleet.json", state)
        raise


def verify(root, required=60):
    data = load(root / "fleet.json")
    environment(data)
    require(not data.get("clean"), "closed fleet")
    check_window(root, data, required)
    hosts = data["hosts"]
    placement(hosts)
    network(hosts["server"])
    shared_clean(hosts["driver"]["base"])
    groups = aws(
        "ec2", "describe-security-groups", "--group-ids", *(h["sg"] for h in hosts.values())
    )
    by_id = {g["GroupId"]: g for g in groups["SecurityGroups"]}
    for role, peer, port in (("server", "driver", 17831), ("driver", "server", 17832)):
        h = hosts[role]
        peer_rules(by_id[h["sg"]], h, hosts[peer], port)
    for h in hosts.values():
        item = find(h["token"])
        require(all(h[key] == val for key, val in verify_instance(item, h).items()), "host changed")
        require(
            {s["GroupId"] for s in item["SecurityGroups"]} == {h["base"], h["sg"]},
            "unexpected security groups",
        )
    return data


def down(root, owner=None):
    if owner is None:
        with claim(root):
            return _down(root)
    return _down(root, owner)


def _down(root, owner=None):
    journal = root / "fleet.json"
    state = load(journal)
    require(owner is None or state.get("owner") == owner, "different launch owner")
    environment(state)
    hosts = state["hosts"]
    require(set(hosts) == set(ROLES), "missing guest")
    if state.get("clean"):
        if state.get("closed") and all(
            h.get("terminated") and h.get("disk_deleted") for h in hosts.values()
        ):
            return
        state.pop("closed", None)
        state["clean"] = False
        write_json(journal, state)
    lock = threading.Lock()

    def persist(host, **fields):
        with lock:
            host.update(fields)
            write_json(journal, state)

    def terminate(role):
        h = hosts[role]
        if not h.get("terminated"):
            item = find(h["token"])
            require(item, "no host found, reconcile launch token manually")
            require(
                item["InstanceId"] == h.get("id", item["InstanceId"]), "token ownership mismatch"
            )
            disks = [
                m["Ebs"]["VolumeId"] for m in item.get("BlockDeviceMappings", []) if "Ebs" in m
            ]
            fields = {"id": item["InstanceId"]}
            if disks:
                require(
                    len(disks) == 1 and disks[0] == h.get("volume", disks[0]), "unexpected disk"
                )
                fields["volume"] = disks[0]
            # Persist any recovered disk ID before termination can remove the mapping.
            persist(h, **fields)
            if item["State"]["Name"] not in ("shutting-down", "terminated"):
                launcher("down", ALIAS, "--client-token", h["token"])
            for _ in range(40):
                if item and item["State"]["Name"] == "terminated":
                    break
                item = find(h["token"])
                if item:
                    require(item["InstanceId"] == h["id"], "token ownership mismatch")
                    if item["State"]["Name"] == "terminated":
                        break
                time.sleep(3)
            require(item and item["State"]["Name"] == "terminated", "termination unknown")
            persist(h, terminated=time.time())
        # Retry this independently of the EC2 instance record's retention.
        if not h.get("disk_deleted"):
            require(h.get("volume"), "disk identity unknown, reconcile launch token manually")
            for _ in range(24):
                if not aws(
                    "ec2", "describe-volumes", "--filters", "Name=volume-id,Values=" + h["volume"]
                )["Volumes"]:
                    persist(h, disk_deleted=True)
                    break
                time.sleep(3)
            require(h.get("disk_deleted"), "disk still exists")
        print("Verified termination", role, flush=True)

    parallel(terminate)
    require(
        all(h.get("terminated") and h.get("disk_deleted") for h in hosts.values()),
        "missing disk or termination witness",
    )
    for h in hosts.values():
        args = [
            "--filters",
            "Name=tag:CrushTest,Values=" + h["name"],
            "Name=group-name,Values=" + h["name"],
        ]
        for sg in aws("ec2", "describe-security-groups", *args)["SecurityGroups"]:
            require(h.get("sg", sg["GroupId"]) == sg["GroupId"], "group ownership")
            aws("ec2", "delete-security-group", "--group-id", sg["GroupId"])
        require(
            not aws("ec2", "describe-security-groups", *args)["SecurityGroups"], "leftover group"
        )
    shared_clean(hosts["driver"]["base"])
    state.update(clean=True, closed=time.time())
    write_json(root / "fleet.json", state)
    print(
        "Private rules removed, shared ingress empty. Elapsed seconds",
        round(state["closed"] - state["started"]),
    )


if __name__ == "__main__":
    os.umask(0o077)
    a = argparse.ArgumentParser()
    a.add_argument("action", choices=["up", "down", "verify", "preflight"])
    a.add_argument("state", type=Path)
    a.add_argument("--zone", default=os.environ.get("CRUSH_ZONE"))
    a.add_argument("--remaining", type=float, default=0)
    args = a.parse_args()
    try:
        if args.action == "up":
            up(args.state, args.zone, args.remaining)
        elif args.action == "preflight":
            preflight(args.zone)
            print("Account, AZ, quota and shared group OK")
        elif args.action == "verify":
            verify(args.state)
        else:
            down(args.state)
    except subprocess.CalledProcessError as exc:
        print(exc.stderr, file=sys.stderr)
        sys.exit(1)

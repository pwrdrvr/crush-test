"""JSON-lines control process, run as an unprivileged user inside the SSM session."""

import hashlib
import ipaddress
import json
import os
import re
import resource
import select
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DRIVER = ROOT / "target/release/crush-driver"
HTTP = ROOT / "unslow/experiments/http/target/release/unslow-http"


def require(test, reason):
    if not test:
        raise ValueError(reason)


def reserve_descriptors():
    """A basket server holds one downstream socket per incoming connection."""
    limit = resource.RLIMIT_NOFILE
    soft, hard = resource.getrlimit(limit)
    if soft != resource.RLIM_INFINITY and soft < 2048:
        require(hard == resource.RLIM_INFINITY or hard >= 2048, "insufficient descriptor limit")
        # This helper and its children only. Never change the hard limit.
        resource.setrlimit(limit, (2048, hard))


def cpu_mask(child):
    """Capture all child threads before the counters start."""
    pid = child.p.pid
    masks = {
        tuple(sorted(os.sched_getaffinity(int(task.name))))
        for task in Path(f"/proc/{pid}/task").iterdir()
    }
    require(len(masks) == 1 and child.p.poll() is None, "inconsistent CPU affinities")
    return list(masks.pop())


def sha(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def identity():
    cpu = sorted(os.sched_getaffinity(0))
    boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    instance = Path("/var/lib/cloud/data/instance-id").read_text().strip()
    addresses = subprocess.check_output(["ip", "-j", "-4", "addr", "show", "scope", "global"])
    addrs = {a["local"]: dev["ifname"] for dev in json.loads(addresses) for a in dev["addr_info"]}
    return {
        "cpu": cpu,
        "boot": boot,
        "instance": instance,
        "addrs": addrs,
        "server_hash": sha(HTTP),
        "driver_hash": sha(DRIVER) if DRIVER.is_file() else None,
        "kernel": os.uname().release,
    }


def nic_stats(dev):
    try:
        stats = subprocess.check_output(
            ["ethtool", "-S", dev], text=True, stderr=subprocess.DEVNULL
        )
    except (OSError, subprocess.CalledProcessError):
        return {}
    return {key: int(val) for key, val in re.findall(r"(\w+_allowance_exceeded):\s*(\d+)", stats)}


def nic_delta(before, after):
    return {k: after[k] - v for k, v in before.items() if k in after}


def snapshot(dev):
    fields = Path("/proc/stat").read_text().splitlines()[0].split()[1:9]
    rx, tx = [
        int((Path("/sys/class/net") / dev / "statistics" / (dir_ + "_bytes")).read_text())
        for dir_ in ("rx", "tx")
    ]
    return {"ns": time.monotonic_ns(), "ticks": list(map(int, fields)), "rx": rx, "tx": tx}


def delta(before, after, counters):
    ticks = [a - b for a, b in zip(after["ticks"], before["ticks"], strict=True)]
    elapsed = (after["ns"] - before["ns"]) / 1e9
    require(elapsed > 0 and sum(ticks) > 0, "guest counter window")
    return {
        "seconds": elapsed,
        "busy_cores": sum(ticks[i] for i in (0, 1, 2, 5, 6)) / os.sysconf("SC_CLK_TCK") / elapsed,
        "steal_pct": 100 * ticks[7] / sum(ticks),
        "ticks": ticks,
        "rx_mbps": (after["rx"] - before["rx"]) * 8 / elapsed / 1e6,
        "tx_mbps": (after["tx"] - before["tx"]) * 8 / elapsed / 1e6,
        "ena": counters,
    }


def link_probe(stream, role):
    """Three bounded, byte-verified samples per direction on the same private path."""
    stream.settimeout(10)
    stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    payload = bytearray(bytes(range(256)) * 1024)
    received = bytearray(len(payload))
    rates = {"driver": [], "server": []}
    for sample, count in enumerate((16, 512, 512, 512)):
        for sender in ("driver", "server"):
            start = time.monotonic_ns()
            for i in range(count):
                payload[:8] = (i + sample * 1024).to_bytes(8, "little")
                if sender == role:
                    stream.sendall(payload)
                else:
                    view = memoryview(received)
                    while view:
                        n = stream.recv_into(view)
                        require(n > 0, "short calibration stream")
                        view = view[n:]
                    require(payload == received, "bad calibration data")
            if sender == role:
                require(stream.recv(1) == b"+", "missing calibration ack")
            else:
                stream.sendall(b"+")
            ns = time.monotonic_ns() - start
            if sample:
                rates[sender].append(count * len(payload) * 8000 / ns)
    return rates


class Process:
    def __init__(self, cpus, args, env, err):
        self.err = err
        with err.open("xb") as out:
            self.p = subprocess.Popen(
                ["taskset", "-c", cpus, *map(str, args)],
                env={**os.environ, **env},
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=out,
                bufsize=0,
            )

    def read(self, word=None, timeout=160):
        if word:
            self.p.stdin.write((word + "\n").encode())
        require(select.select([self.p.stdout], [], [], timeout)[0], "child timed out")
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError(f"process stopped: {self.err.read_text()[-1500:]}")
        return json.loads(line)

    def finish(self, driver=False):
        require(self.p.wait(timeout=15) == 0, "child exit")
        self.p.stdout.close()
        self.p.stdin.close()
        lines = self.err.read_text().splitlines()
        if driver and all(re.fullmatch(r"lane \d+ request \d+ failed: .*", line) for line in lines):
            return lines
        if any(not line.startswith("PEER ") for line in lines):
            raise ValueError(f"unexpected child stderr {lines[-3:]}")
        return [line[5:] for line in lines]

    def abort(self):
        if self.p.poll() is None:
            self.p.kill()
        self.p.wait()


class Node:
    def __init__(self, role):
        self.role = role
        self.host = identity()
        self.children = {}
        self.listener = None
        self.generator_cpus = 12
        self.price_workers = 4

    def clean(self):
        if self.listener is not None:
            self.listener.close()
            self.listener = None
        for job in self.children.values():
            job.abort()
        self.children.clear()

    def act(self, op, arg):
        if op == "hello":
            return self.host
        if op == "init":
            self.clean()
            layout = arg.get("layout", {"generator_cpus": 12, "price_workers": 4})
            self.generator_cpus = layout["generator_cpus"]
            self.price_workers = layout["price_workers"]
            require(
                (self.generator_cpus, self.price_workers) in {(12, 4), (8, 4), (8, 8)}, "CPU layout"
            )
            if "layout" in arg and self.role == "server":
                reserve_descriptors()
            self.trial = arg["id"]
            require(re.fullmatch(r"[a-zA-Z0-9_-]{1,80}", self.trial), "trial ID")
            self.path = ROOT / "runs" / self.trial
            # A repeated bandwidth calibration keeps no guest files.
            if self.trial != "link":
                self.path.mkdir(parents=True)
            self.own = arg["own"]
            self.peer = arg["peer"]
            self.dev = self.host["addrs"][self.own]
            require(
                self.peer not in self.host["addrs"] and ipaddress.ip_address(self.peer).is_private,
                "local peer",
            )
            self.counters = nic_stats(self.dev)
            return {"ready": self.trial}
        if op == "listen":
            require(
                self.role == "server" and self.trial == "link" and not self.children, "wrong role"
            )
            self.listener = socket.socket()
            self.listener.settimeout(15)
            self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            self.listener.bind((self.own, 17831))
            self.listener.listen(1)
            return "ready"
        if op == "calibrate":
            require(self.trial == "link" and not self.children, "invalid phase")
            if self.role == "server":
                conn, _ = self.listener.accept()
                self.listener.close()
                self.listener = None
            else:
                conn = socket.create_connection(
                    (self.peer, 17831), timeout=10, source_address=(self.own, 0)
                )
            with conn:
                require(
                    conn.getpeername()[0] == self.peer and conn.getsockname()[0] == self.own,
                    "wrong calibration peer",
                )
                rates = link_probe(conn, self.role)
            after = nic_stats(self.dev)
            return {
                "mbps": rates,
                "ena": {k: after[k] - v for k, v in self.counters.items() if k in after},
            }
        if op == "serve":
            price = self.role == "driver"
            route = "prices" if price else arg["route"].lstrip("/")
            require(route in ("prices", "fork", "quote", "echo"), "route")
            size = arg.get("bytes", 0)
            require(size in (8192, 65536) if route == "echo" else size == 0, "body size")
            port = 17832 if price else 17831
            client = "vpc-lambda" if arg.get("elastic") and not price else self.peer
            env = {
                "CRUSH_BIND": f"{self.own}:{port}",
                "CRUSH_PRICE_IP": self.peer,
                "CRUSH_PEER": client,
            }
            engine = "tokio" if price else arg["engine"]
            require(engine in ("tokio", "unslow"), "runtime")
            self.children["http"] = Process(
                f"{16 - self.price_workers}-15" if price else "0-15",
                [
                    HTTP,
                    engine,
                    self.price_workers if price else arg["workers"],
                    "serve",
                    route,
                    size,
                    17832 if route in ("fork", "quote") else 0,
                    0,
                    0,
                ],
                env,
                self.path / "http.err",
            )
            result = self.children["http"].read(timeout=8)
            require(result["port"] == port and result["owner"] == (engine == "unslow"), "listener")
            return result
        if op == "warm":
            require(self.role == "driver", "wrong role")
            profile = self.path / "profile.json"
            profile.write_text(json.dumps(arg))
            self.trace = self.path / "events.gz"
            self.children["driver"] = Process(
                f"0-{self.generator_cpus - 1}",
                [DRIVER, "measure", profile, self.trace, self.own, f"{self.peer}:17831"],
                {},
                self.path / "driver.err",
            )
            return self.children["driver"].read(timeout=60)
        if op == "masks":
            return {name: cpu_mask(child) for name, child in self.children.items()}
        if op == "start":
            self.warmed = nic_stats(self.dev)
            self.before = snapshot(self.dev)
            return self.children["http"].read("start", timeout=5)
        if op == "measure":
            return self.children["driver"].read("start")
        if op == "stop":
            cost = self.children["http"].read("stop", timeout=5)
            end = snapshot(self.dev)
            counters = nic_stats(self.dev)
            # Keep the full-window gate. The split diagnoses when an allowance
            # was exceeded, even if average demand during measurement was low.
            stats = delta(self.before, end, nic_delta(self.counters, counters))
            stats["ena_warm"] = nic_delta(self.counters, self.warmed)
            stats["ena_measured"] = nic_delta(self.warmed, counters)
            return {"cost": cost, "guest": stats}
        if op == "close":
            self.children["driver"].p.stdin.write(b"close\n")
            return {"closing": True}
        if op == "quit":
            p = self.children["http"]
            counts = p.read("quit", timeout=25)
            peers = p.finish()
            require(counts["connections"] == len(peers), "connection totals")
            return {"counts": counts, "peers": peers}
        if op == "collect":
            p = self.children["driver"]
            report = p.read(timeout=90)
            diagnostics = p.finish(driver=True)
            return {
                "report": report,
                "diagnostics": diagnostics,
                "sha256": sha(self.trace),
                "bytes": self.trace.stat().st_size,
            }
        if op == "abort":
            self.clean()
            return {"aborted": True}
        raise ValueError(op)


if __name__ == "__main__":
    node = Node(sys.argv[1])
    try:
        for line in sys.stdin:
            try:
                request = json.loads(line)
                print(json.dumps({"ok": node.act(request["op"], request.get("arg"))}), flush=True)
            except Exception as exc:  # noqa: BLE001 - return every RPC error and reap children
                node.clean()
                print(json.dumps({"error": repr(exc)}), flush=True)
    finally:
        node.clean()

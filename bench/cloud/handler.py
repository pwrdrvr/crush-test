"""Lambda adapter for the dedicated native driver, restricted to the trial's private endpoint."""

import base64
import hashlib
import ipaddress
import json
import os
import socket
import subprocess
import tempfile
import time
from pathlib import Path


def validate(event, now):
    if (
        set(event) != {"profile", "start_ms", "trial", "worker"}
        or event["trial"] != os.environ.get("CRUSH_TRIAL")
        or not event["trial"]
    ):
        raise ValueError("inactive or mismatched trial")
    target = ipaddress.IPv4Address(os.environ["CRUSH_TARGET"])
    if not any(
        target in ipaddress.IPv4Network(x)
        for x in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
    ):
        raise ValueError("expected private endpoint")
    p = event["profile"]
    if not 0 <= event["worker"] < 32 or not 0 < event["start_ms"] - now <= 45000:
        raise ValueError("start time or worker out of range")
    if (
        p["mode"] not in ("queued", "bounded")
        or not 1 <= p["seconds"] <= 30
        or not 0 <= p["warmup_ms"] <= 3000
    ):
        raise ValueError("unsupported scenario")
    if not (
        1 <= p["workers"] <= 2
        and 1 <= p["lanes"] <= 128
        and 1 <= p["rate"] <= 10000
        and p["rate"] * p["seconds"] <= 60000
        and len(p["routes"]) == 1
        and p["routes"][0]["path"] in ("/quote", "/fork")
        and len(p["routes"][0]["request"]) <= 1024
        and len(p["routes"][0]["response"]) <= 1024
        and 1 <= p["burst"] <= min(p["lanes"], p["rate"])
    ):
        raise ValueError("unsupported fixture")
    return str(target)


def line(child):
    data = child.stdout.readline()
    if not data:
        raise RuntimeError("driver stopped")
    return json.loads(data)


def handler(event, context):
    target = validate(event, time.time_ns() // 1_000_000)
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.connect((target, 17831))
        source = s.getsockname()[0]
    with tempfile.TemporaryDirectory() as d:
        plan = Path(d) / "plan"
        trace = Path(d) / "events.gz"
        plan.write_text(json.dumps(event["profile"]))
        binary = Path(__file__).with_name("crush-driver")
        child = subprocess.Popen(
            [binary, "measure", plan, trace, source, target + ":17831"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        try:
            ready = line(child)
            if ready.get("stage") != "warm":
                raise RuntimeError("warmup")
            due = event["start_ms"] * 1_000_000
            available = time.time_ns()
            if available >= due:
                raise RuntimeError("missed barrier")
            time.sleep(max(0, (due - time.time_ns() - 1_000_000) / 1e9))
            while time.time_ns() < due:
                pass
            begin = time.time_ns()
            child.stdin.write(b"start\nclose\n")
            child.stdin.flush()
            end = line(child)
            report = line(child)
            if child.wait(timeout=8) != 0 or end["stage"] != "drained" or report["total"]["errors"]:
                raise RuntimeError("incomplete driver")
            data = trace.read_bytes()
            return {
                "trial": event["trial"],
                "link_local_adapter": ipaddress.IPv4Address(source).is_link_local,
                "worker": event["worker"],
                "ready": ready,
                "warm_lead_ns": due - available,
                "signal_lag_ns": begin - due,
                "driver": end,
                "report": report,
                "trace": base64.b64encode(data).decode(),
                "sha256": hashlib.sha256(data).hexdigest(),
            }
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
            child.stdin.close()
            child.stdout.close()

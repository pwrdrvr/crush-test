"""Same application and driver binary across all comparisons."""

import hashlib
import json
import random
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ARMS = {
    "T": ("tokio", 16, "/fork"),
    "U": ("unslow", 16, "/fork"),
    "UU": ("unslow", 16, "/fork"),
    "AA": ("tokio", 16, "/fork"),
    "T1": ("tokio", 1, "/fork"),
    "TP4": ("tokio", 16, "/fork"),
    "UP4": ("unslow", 16, "/fork"),
    "TI": ("tokio", 16, "/quote"),
    "UI": ("unslow", 16, "/quote"),
}


def basket(path):
    # Independent fixture from the published order-0 oracle, no newline.
    body = {
        "id": 0,
        "member": True,
        "items": [{"sku": f"SKU-{137 * i:04d}", "quantity": 1 + (3 * i) % 11} for i in range(8)],
    }
    return {
        "path": path,
        "request": json.dumps(body, separators=(",", ":")),
        "response": '{"id":0,"subtotal":103430,"discount":6379,"tax":7036,"total":104087}',
    }


def profile(
    rate,
    lanes=128,
    seconds=10,
    warmup_ms=2000,
    burst=1,
    workers=8,
    mode="queued",
    route="/fork",
    seed=281229,
    deadline_us=5000,
):
    return {
        "mode": mode if rate else "capacity",
        "lanes": lanes,
        "rate": rate,
        "seconds": seconds,
        "warmup_ms": warmup_ms,
        "burst": burst,
        "deadline_us": deadline_us,
        "workers": workers,
        "routes": [basket(route)],
        "seed": seed,
    }


def orders(labels, rounds, seed):
    """Williams order balances positions and first-order carryover for even n."""
    rng = random.Random(seed)
    n = len(labels)
    if n % 2 or len(set(labels)) != n or n == 0:
        raise ValueError("use distinct arms in even groups")
    rows = []
    while len(rows) < rounds:
        arms = rng.sample(labels, n)
        offsets = [0] + [x for i in range(1, n // 2) for x in (i, -i)] + [n // 2]
        block = [[arms[(i + j) % n] for j in offsets] for i in range(n)]
        rng.shuffle(block)
        rows.extend(block)
    return rows[:rounds]


def series(name, labels, rounds, seed, **fields):
    rows = []
    for block, order in enumerate(orders(labels, rounds, seed)):
        for pos, arm in enumerate(order):
            engine, size, path = ARMS[arm]
            rows.append(
                {
                    "id": f"{name}-{block:02}-{pos}-{arm}",
                    "block": block,
                    "slot": pos,
                    "arm": arm,
                    "engine": engine,
                    "workers": size,
                    "series": name,
                    "profile": profile(**fields, route=path, seed=seed),
                }
            )
    return rows


def digest(obj):
    return hashlib.sha256(
        json.dumps(obj, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()

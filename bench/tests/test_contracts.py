import itertools
import sys
import unittest
from copy import deepcopy
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from cloud.fleet import ROLES, placement
from experiment import audit_trial, identities, jobs, link_budget, verify_masks
from unslow.plan import basket, digest, orders, series


def guests():
    return {
        role: {
            "id": str(i),
            "ip": f"10.0.0.{i}",
            "volume": str(i),
            "token": str(i),
            "az": "zone",
            "subnet": "subnet",
            "vpc": "vpc",
            "base": "base",
        }
        for i, role in enumerate(ROLES, 1)
    }


class PairChecks(unittest.TestCase):
    def test_placement_rejects_collisions_and_mismatches(self):
        hosts = guests()
        placement(hosts)
        for key in hosts["server"]:
            other = deepcopy(hosts)
            other["server"][key] = (
                hosts["driver"][key] if key in ("id", "volume", "ip", "token") else "mismatch"
            )
            with self.subTest(key=key), self.assertRaises(ValueError):
                placement(other)
        for ip in ("127.0.0.1", "169.254.1.1", "0.0.0.0", "8.8.8.8"):
            with self.assertRaises(ValueError):
                hosts["server"]["ip"] = ip
                placement(hosts)

    def test_boot_and_binary_witnesses(self):
        hosts = guests()
        build = {"driver_hash": "driver", "server_hash": "same"}
        info = {
            role: dict(
                boot=role, instance=h["id"], addrs={h["ip"]: "eth0"}, cpu=list(range(16)), **build
            )
            for role, h in hosts.items()
        }
        identities(info, hosts, build)
        for key, value in (
            ("boot", "server"),
            ("instance", "other"),
            ("server_hash", "bad"),
            ("driver_hash", "bad"),
            ("addrs", {}),
            ("cpu", [0, 1]),
        ):
            bad = deepcopy(info)
            bad["driver"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                identities(bad, hosts, build)

    def test_order_and_carryover(self):
        for n in (2, 4, 6, 8):
            arms = list(range(n))
            rows = orders(arms, n, 1)
            self.assertEqual(rows, orders(arms, n, 1))
            self.assertEqual(
                sorted((a, b) for r in rows for a, b in itertools.pairwise(r)),
                sorted(itertools.permutations(arms, 2)),
            )
            for pos in zip(*rows):
                self.assertEqual(sorted(pos), arms)

    def test_stable_inputs(self):
        self.assertEqual(len(basket("/fork")["request"]), 290)
        self.assertEqual(len(basket("/fork")["response"]), 68)
        for panel in [
            "smoke",
            "control",
            "medium",
            "light",
            "busy",
            "pressure",
            "pulse",
            "screen",
            "checkpoint",
            "bounded",
            "lanes",
            "headroom",
            "knee",
            "confirm",
            "transfer",
            "transfer8",
            "duration",
            "quick",
            "upstream",
            "width",
            "sustained",
        ]:
            plan = jobs(panel)
            self.assertEqual(len(plan), len({r["id"] for r in plan}))
            for _, rows in itertools.groupby(plan, key=lambda r: (r["series"], r["block"])):
                normalized = []
                for r in rows:
                    profile = deepcopy(r["profile"])
                    profile["routes"][0].pop("path")
                    normalized.append(digest(profile))
                self.assertEqual(len(set(normalized)), 1)

    def test_two_rate_shortcut_matches_the_full_window_study(self):
        full = jobs("duration")
        short = jobs("quick")
        self.assertEqual((len(full), len(short)), (64, 32))
        self.assertEqual([r for r in full if r["profile"]["seconds"] == 10], short)
        for offset in range(4):
            self.assertEqual(len({j["series"] for j in full[4 * offset :: 16]}), 4)
        for job in short:
            profile = job["profile"]
            matched = [
                other
                for other in full
                if other["profile"]["rate"] == profile["rate"]
                and other["profile"]["seconds"] == 30
                and (other["block"], other["slot"]) == (job["block"], job["slot"])
            ]
            self.assertEqual(len(matched), 1)
            self.assertEqual(matched[0]["arm"], job["arm"])
            self.assertEqual(matched[0]["profile"], profile | {"seconds": 30, "warmup_ms": 10000})

    def test_upstream_and_generator_masks(self):
        plans = jobs("upstream")
        self.assertEqual(len(plans), 16)
        self.assertEqual(len({digest(job["profile"]) for job in plans}), 1)
        for job in plans:
            layout = job["layout"]
            workers = 4 if job["arm"].endswith("P4") else 8
            masks = {
                "server": {"http": list(range(16))},
                "driver": {"driver": list(range(8)), "http": list(range(16 - workers, 16))},
            }
            verify_masks(layout, masks)
            masks["driver"]["http"].insert(0, 7)
            with self.assertRaisesRegex(ValueError, "affinity"):
                verify_masks(layout, masks)
        self.assertEqual(
            {(j["profile"]["workers"], j["profile"]["lanes"]) for j in jobs("width")},
            {(8, 384), (8, 512), (6, 512)},
        )
        self.assertTrue(
            all(
                j["layout"] == {"price_workers": 8, "generator_cpus": 8}
                for j in jobs("width") + jobs("sustained")
            )
        )

    def test_bidirectional_preflight(self):
        plan = jobs("transfer")
        retry = jobs("transfer8")
        self.assertEqual({j["profile"]["lanes"] for j in retry}, {8})
        self.assertTrue(all(j["require_nic_phases"] for j in retry))
        for original, smaller in zip(plan, retry, strict=True):
            self.assertEqual(original["profile"] | {"lanes": 8}, smaller["profile"])
        sizes = set()
        for j in plan:
            route = j["profile"]["routes"][0]
            self.assertEqual(route["path"], "/echo")
            self.assertEqual(route["request"], route["response"])
            sizes.add(len(route["request"].encode()))
        self.assertEqual(sizes, {8192, 65536})
        evidence = {
            r: {
                "ena": {
                    f"{key}_allowance_exceeded": 0
                    for key in ("bw_in", "bw_out", "pps", "conntrack", "linklocal")
                },
                "mbps": {k: [2300, 2400, 2500] for k in ROLES},
            }
            for r in ROLES
        }
        self.assertAlmostEqual(link_budget(plan, evidence), 792.576)
        self.assertEqual(link_budget(plan, evidence), link_budget(retry, evidence))
        for role in ROLES:
            for key in ROLES:
                bad = deepcopy(evidence)
                bad[role]["mbps"][key][1] = 1500
                with self.assertRaises(ValueError):
                    link_budget(plan, bad)
            for value in ({}, evidence[role]["ena"] | {"pps_allowance_exceeded": 1}):
                bad = deepcopy(evidence)
                bad[role]["ena"] = value
                with self.assertRaises(ValueError):
                    link_budget(plan, bad)

    def test_negative_trial(self):
        job = series("check", ["T", "U"], 1, 12, rate=10, seconds=1, lanes=2)[0]
        total = {
            "correct": 10,
            "validated_bytes": 680,
            "offered": 10,
            "in_window": 9,
            "drained": 1,
            "errors": 0,
            "admitted": 10,
            "sent": 10,
            "dropped": 0,
            "per_second": [9],
            "last_ns": 10**9,
        }
        row = {
            "id": job["id"],
            "digest": digest(job),
            "warm": {"warm_calls": [1, 1], "ports": [5, 6]},
            "report": {"lane_calls": [5, 5], "total": total, "routes": {"/fork": total}},
            "peers_ok": True,
            "driver_cost": {"elapsed_ns": 10**9},
        }
        for name in ROLES:
            row[name] = {
                "counts": {
                    "calls": 12,
                    "connections": 2,
                    "min_calls": 6,
                    "max_calls": 6,
                    "at_most_one_call": 0,
                },
                "cost": {"user_us": 50, "sys_us": 1},
                "guest": {"seconds": 1.01},
            }
        audit_trial(job, row)
        for path, value in (
            (["warm", "ports"], [5, 5]),
            (["peers_ok"], False),
            (["digest"], "changed"),
            (["server", "counts", "calls"], 11),
            (["driver", "counts", "connections"], 3),
            (["server", "guest", "seconds"], 0.1),
            (["report", "total", "errors"], 1),
            (["report", "total", "last_ns"], 10**9 + 1),
            (["report", "total", "validated_bytes"], 679),
            (["report", "total", "offered"], 9),
        ):
            bad = deepcopy(row)
            part = bad
            for name in path[:-1]:
                part = part[name]
            part[path[-1]] = value
            with self.subTest(key=path), self.assertRaises(ValueError):
                audit_trial(job, bad)

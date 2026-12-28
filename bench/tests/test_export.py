"""Exercise the public artifacts without AWS or private raw traces."""

import csv
import gzip
import hashlib
import json
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

import deadlines
import evidence
from backlog import MS, check_zoom, timeline, zoom
from capacity import flags
from cloud import fleet
from experiment import ALLOWANCES, AllowanceExceeded, jobs, validate_nic
from lane_spread import bin_completions, summarize
from render import render
from repeats import agreement
from report import save
from stability import EVENT, slices
from verify_results import check_trial, check_worker_table, package, rows_from, verify


class ExportTests(unittest.TestCase):
    def test_backlog_half_open_bins_expiry_drain_and_integrity(self):
        row = {
            "pair": 1,
            "panel": "example",
            "series": "small",
            "block": 0,
            "arm": "T",
            "rate": 3,
            "lanes": 1,
            "seconds": 1,
            "deadline_us": 5000,
            "offered": 3,
            "dropped": 1,
            "sent": 2,
            "correct": 2,
            "errors": 0,
            "drained": 1,
            "deadline_misses": 1,
            "per_second": "[1]",
            "plan_sha256": "12" * 32,
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "events.gz"
            with gzip.open(path, "wb") as f:
                f.write(b"CT01" + bytes.fromhex(row["plan_sha256"]) + struct.pack("<Q", 3))
                f.write(EVENT.pack(0, 0, MS, 2 * MS, 0))
                f.write(EVENT.pack(2 * MS, 2 * MS + 1, 2 * MS + 2, 1000 * MS, 0))
                f.write(EVENT.pack(3 * MS, 1000 * MS + 1, 0, 0, 2))
            row["trace_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
            bins = list(timeline(path, row))
            self.assertEqual(bins[0]["awaiting_send"], 1)
            self.assertEqual(bins[1]["in_flight"], 1)
            self.assertEqual(bins[2]["misses_due_ms"], 1)
            self.assertEqual(bins[2]["correct_ms"], 1)
            self.assertEqual(bins[-1]["awaiting_release"], 1)
            self.assertEqual(bins[-1]["outstanding"], 2)
            excerpt = list(zoom(bins, row))
            self.assertEqual([excerpt[0]["relative_ms"], excerpt[-1]["relative_ms"]], [-3, 60])
            check_zoom(row, excerpt)
            excerpt[2]["correct_ms"] += 1
            with self.assertRaisesRegex(ValueError, "backlog flow"):
                check_zoom(row, excerpt)
            with self.assertRaisesRegex(ValueError, "changed trace"):
                list(timeline(path, row | {"trace_sha256": "11" * 32}))

    def test_phase_where_deadline_is_crossed_and_concentration(self):
        base = dict.fromkeys(("pair", "panel", "series", "block", "arm", "trace_sha256"), 0)
        sample = base | {
            "route": "/fork",
            "deadline_us": 1,
            "deadline_misses": 100,
            "offered": 100,
            "late_starts": 75,
        }
        events = []
        for i in range(100):
            due = i * 2000 if i < 99 else 10**9
            spans = [0, 0, 0, 0]
            spans[i % 4] = 1001
            events.append(
                {
                    "index": i,
                    "route": "/fork",
                    "lane": i % 2,
                    "status": "correct",
                    "deadline_miss": "1",
                    "due_ns": due,
                    "release_ns": due + spans[0],
                    "send_ns": due + sum(spans[:3]),
                    "end_ns": due + 1001,
                    **dict(zip(deadlines.PHASES, spans, strict=True)),
                }
            )
        result = deadlines.summarize(sample, reversed(events))
        self.assertEqual([result[k] for k in deadlines.CROSSED], [25] * 4)
        self.assertEqual(
            (result["start_99_ns"], result["span_99_ns"], result["lanes_in_span"]), (0, 196000, 2)
        )
        self.assertEqual(result["most_in_one_second"], 99)
        self.assertEqual([result[k] for k in deadlines.TOTAL_MS], ["0.025025"] * 4)
        with self.assertRaisesRegex(ValueError, "late-start"):
            deadlines.summarize(sample | {"late_starts": 70}, events)
        events[1]["send_ns"] += 1
        with self.assertRaisesRegex(ValueError, "bad deadline record"):
            deadlines.summarize(sample, events)

    def test_linked_misses_need_an_exact_predecessor_on_the_same_lane(self):
        # index, lane, prior completion while blocked, send, end, late start
        events = [
            (0, 0, None, 10, 22, False),
            (1, 1, 22, 23, 24, True),  # different lane
            (2, 0, 22, 23, 26, True),
            (4, 0, 26, 26, 30, False),
            (6, 0, 31, 32, 33, True),  # intervening on-time reply
            (8, 0, 33, 34, 46, True),  # another slow exchange
            (10, 0, None, 47, 51, False),  # no wait
            (12, 0, 51, 52, 62, True),  # exactly the budget
        ]
        self.assertEqual(
            deadlines.chains(reversed(events), 10),
            {
                "slow_exchange_lanes": 1,
                "slow_send_span_ns": 24,
                "slow_end_span_ns": 24,
                "linked_misses": 2,
                "linked_late_starts": 1,
                "longest_chain": 3,
            },
        )

    def test_archive_is_opt_in_and_whitelisted(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            target = folder / "share.zip"
            with self.assertRaisesRegex(ValueError, "closed"):
                package(folder, target)
            (folder / "evidence.json").write_text("{}")
            (folder / "fleet.json").write_text("private")
            (folder / "README.md").write_text("[guide](../README.md#panel-catalog)")
            for secret in ("10.0.0.1", "sg-abcdef01234567890", "arn:aws:", "123456789012"):
                (folder / "trials.csv").write_text(secret)
                with self.assertRaisesRegex(ValueError, "private"):
                    package(folder, target)
                self.assertFalse(target.exists())
            (folder / "trials.csv").write_text("example")
            package(folder, target)
            with zipfile.ZipFile(target) as z:
                self.assertEqual(
                    set(z.namelist()), {"README.md", "trials.csv", "evidence.json", "SHA256SUMS"}
                )
                self.assertEqual(z.read("README.md"), b"guide in `bench/README.md`")
                for line in z.read("SHA256SUMS").decode().splitlines():
                    checksum, name = line.split("  ")
                    self.assertEqual(hashlib.sha256(z.read(name)).hexdigest(), checksum)
            with self.assertRaises(FileExistsError):
                package(folder, target)

    def test_lane_split_uses_completion_and_ignores_drain(self):
        row = {
            "mode": "capacity",
            "lanes": 2,
            "seconds": 2,
            "offered": 7,
            "correct": 7,
            "plan_sha256": "cd" * 32,
            "per_second": "[3,3]",
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "test.gz"
            with gzip.open(path, "wb") as sink:
                sink.write(b"CT01" + bytes.fromhex(row["plan_sha256"]))
                for lane in ([50, 100, 10**9, 2 * 10**9], [90, 10**9, 10**9 + 5]):
                    sink.write(struct.pack("<Q", len(lane)))
                    for end in lane:
                        sink.write(EVENT.pack(end - 3, end - 2, end - 1, end, 0))
            row["trace_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
            bins = bin_completions(path, row)
            self.assertEqual(bins, [[2, 1], [1, 2]])
            sample = summarize(bins)
            self.assertEqual((sample["slow_second"], sample["fast_second"]), (2, 1))
            self.assertEqual((sample["odd_dip_pct"], sample["odd_lanes_slower"]), (-100, 0))
            with self.assertRaisesRegex(ValueError, "bin mismatch"):
                bin_completions(path, row | {"per_second": "[3,4]"})

    def test_two_point_cpu_screen_requires_a_common_direction(self):
        self.assertTrue(agreement(-9, -11))
        self.assertTrue(agreement(2, 3))
        self.assertFalse(agreement(0, 0))
        self.assertFalse(agreement(-0.5, 0.5))
        self.assertFalse(agreement(3.0, 5.001))

    def test_only_ena_stop_at_end_of_verified_prefix_can_be_disclosed(self):
        plan = jobs("transfer")
        clean = dict.fromkeys(ALLOWANCES, 0)
        failed = dict(clean, bw_out_allowance_exceeded=5)
        with self.assertRaises(AllowanceExceeded):
            validate_nic(failed)
        clean_row = {
            "id": plan[0]["id"],
            "trace_sha256": "cd" * 32,
            "offered": 12000,
            "correct": 12000,
            "ena": {"driver": clean, "server": clean},
        }
        last = clean_row | {"id": plan[1]["id"], "ena": {"driver": failed, "server": clean}}
        proof = {
            "reason": "ENA allowance exceeded",
            "planned": len(plan),
            "excluded": [clean_row, last],
        }
        self.assertEqual(evidence.check_stop("transfer", proof), 2)
        for rows in (
            [],
            [last],
            [clean_row],
            [last, clean_row],
            [clean_row, last, last],
            [clean_row, last | {"trace_sha256": ""}],
            [clean_row, last | {"ena": {"driver": failed, "server": {}}}],
        ):
            with self.assertRaises(ValueError):
                evidence.check_stop("transfer", proof | {"excluded": rows})
        with self.assertRaises(ValueError):
            evidence.check_stop("busy", proof)

    def test_temporal_check_uses_due_including_cross_boundary_reply(self):
        row = {
            "lanes": 1,
            "seconds": 2,
            "rate": 3,
            "burst": 2,
            "offered": 6,
            "correct": 5,
            "panel": "pulse",
            "series": "test",
            "block": 0,
            "arm": "T",
            "plan_sha256": "ab" * 32,
        }
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "events.gz"
            with gzip.open(path, "wb") as f:
                f.write(b"CT01" + bytes.fromhex(row["plan_sha256"]) + struct.pack("<Q", 6))
                for i in range(6):
                    due = (i // 2) * 2 * 10**9 // 3
                    end = 1_100_000_000 if i == 3 else due + 100
                    f.write(
                        EVENT.pack(due, due, due, end, 0)
                        if i < 5
                        else EVENT.pack(due, due, 0, 0, 1)
                    )
            row["trace_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
            first, second = slices(path, row, 1)
            self.assertEqual(
                (first["offered"], first["correct"], second["offered"], second["correct"]),
                (4, 4, 2, 1),
            )
            self.assertEqual(first["p999_us"], 433333.334)
            self.assertEqual(second["p999_us"], 0.1)
            with self.assertRaisesRegex(ValueError, "changed trace"):
                list(slices(path, row | {"trace_sha256": "00" * 32}, 1))

    def test_capacity_checks_do_not_treat_missing_probe_as_headroom(self):
        fixed = {
            "rate": 100,
            "goodput": 99,
            "goodput_cv_pct": 3,
            "probe_margin": 2.01,
            "errors": 0,
            "dropped": 0,
            "gen_pct": 79.99,
            "price_pct": 79.99,
            "network_checked": 1,
            "nic_pct": 49.99,
        }
        self.assertEqual(flags(fixed), [])
        for field, value, reason in (
            ("errors", 1, "delivery"),
            ("dropped", 1, "delivery"),
            ("goodput", 98, "delivery"),
            ("probe_margin", 2, "link"),
            ("probe_margin", None, "no probe"),
            ("goodput_cv_pct", 3.01, "variation"),
            ("network_checked", 0, "ENA"),
            ("gen_pct", 80, "driver"),
            ("price_pct", 80, "price"),
            ("nic_pct", 50, "NIC"),
        ):
            with self.subTest(field=field):
                self.assertEqual(flags(fixed | {field: value}), [reason])
        self.assertEqual(flags(fixed | {"rate": 0, "goodput": 72}), [])

    def test_published_export(self):
        trials, count = verify(ROOT / "results")
        self.assertGreater(trials, 0)
        self.assertGreater(count, 0)

    def test_worker_table_is_bound_to_exact_pairs_and_replayed_traces(self):
        folder = ROOT / "results"
        all_pairs = fleet.load(folder / "evidence.json")["pairs"]
        traces = {p["pair"]: p["lambda_traces"] for p in all_pairs if p.get("lambda_traces")}
        known = {p["pair"] for p in all_pairs}
        check_worker_table(folder, known, traces)
        with self.assertRaisesRegex(ValueError, "unknown Lambda"):
            check_worker_table(folder, {1, 2}, traces)
        with self.assertRaisesRegex(ValueError, "unbound Lambda"):
            check_worker_table(folder, known, {})
        with self.assertRaisesRegex(ValueError, "differ from verified workers"):
            check_worker_table(folder, known, traces | {1: ["a" * 64]})
        with tempfile.TemporaryDirectory() as temp, self.assertRaisesRegex(ValueError, "missing"):
            check_worker_table(Path(temp), known, traces)

    def test_rejects_stale_or_inconsistent_trials(self):
        source = ROOT / "results" / "trials.csv"
        r = next(rows_from(source))
        job = jobs(r["panel"])[0]
        check_trial(r.copy(), job)
        for k, value in [
            ("web_cpu_us", 0),
            ("arm", "other"),
            ("per_second", "[0]"),
            ("deadline_misses", -1),
            ("plan_sha256", "0" * 64),
            ("validated_bytes", 1),
            ("network_checked", 1),
        ]:
            with self.subTest(k=k), self.assertRaises(ValueError):
                bad = {**r, k: value}
                if k == "network_checked":
                    bad["driver_ena_exceeded"] = 1
                check_trial(bad, job)

    def test_viewer_shares_the_capacity_gate_with_the_report(self):
        with (ROOT / "results" / "trials.csv").open(newline="") as handle:
            first = next(csv.DictReader(handle))
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "input.csv"
            dest = Path(tmp) / "result.html"
            save(
                source,
                [
                    {**first, "panel": "pressure", "goodput_cv_pct": 12, "probe_margin": ""},
                    {**first, "panel": "busy"},
                ],
            )
            render(source, dest)
            data = dest.read_text().split('id="data">')[1].split("</script>")[0]
            fields, rows = json.loads(data)
            checks = fields.index("checks")
            self.assertIn("variation", rows[0][checks])
            self.assertIn("no probe", rows[0][checks])
            self.assertIsNone(rows[1][checks])

    @unittest.skipUnless(shutil.which("node"), "JavaScript runtime unavailable")
    def test_published_viewer_agrees_with_all_offline_comparisons(self):
        def key(row):
            return tuple(row[k] for k in ("pair", "panel", "series", "baseline", "candidate"))

        folder = ROOT / "results"
        payload = (folder / "explore.html").read_text().split('id="data">')[1].split("</script>")[0]
        rendered = json.loads(
            subprocess.check_output(
                ["node", ROOT / "tests" / "check_viewer.cjs"], input=payload, text=True, timeout=30
            )
        )
        expected = {key(r): r for r in rows_from(folder / "summary.csv")}
        for actual in rendered:
            row = expected.pop(key(actual))
            for field, value in actual.items():
                if field.endswith("_pct") and value is not None:
                    self.assertAlmostEqual(
                        value, row[field], delta=0.0001, msg=f"{key(actual)} {field}"
                    )
                else:
                    self.assertEqual(value, row[field])
        self.assertFalse(expected)

    def test_viewer_rejects_untrusted_fields(self):
        with (ROOT / "results" / "trials.csv").open(newline="") as handle:
            first = next(csv.DictReader(handle))
        with tempfile.TemporaryDirectory() as tmp:
            csv_path = Path(tmp) / "trials.csv"
            dest = Path(tmp) / "result.html"
            for k, v in [("panel", "</script>"), ("web_cpu_us", "nan"), ("per_second", "[true]")]:
                with self.subTest(k=k), self.assertRaises(ValueError):
                    save(csv_path, [{**first, k: v}])
                    render(csv_path, dest)
            self.assertFalse(dest.exists())

    def test_closeout_checks_original_records_before_redaction(self):
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            for name in (
                "driver-linux",
                "unslow-http",
                "sources.json",
                "bundle.tar.gz",
                "adapter.patch",
            ):
                (state / name).write_text(name)
            hashes = {p.name: evidence.sha(p) for p in state.iterdir()}
            fleet.write_json(state / "frozen.json", hashes)
            fleet.write_json(
                state / "build.json",
                {"driver_hash": hashes["driver-linux"], "server_hash": hashes["unslow-http"]},
            )
            fleet.write_json(
                state / "grant.json",
                {
                    "expiresAt": 5000,
                    "resourceId": "pool",
                    "units": 2,
                    "outcome": "granted",
                    "allocationId": "offline-test",
                },
            )
            hosts = {
                k: {"disk_deleted": True, "terminated": True, "az": "us-west-1a"}
                for k in fleet.ROLES
            }
            data = {
                "clean": True,
                "type": fleet.TYPE,
                "region": "us-west-1",
                "slot_pool": "pool",
                "started": 1,
                "closed": 4,
                "hosts": hosts,
                "allocation": "offline-test",
            }
            fleet.write_json(state / "fleet.json", data)
            who = {k: {"boot": f"boot-id-{k}", "kernel": "7.0.0-1021-aws"} for k in fleet.ROLES}
            for panel in ("smoke", "control"):
                (state / panel).mkdir()
                fleet.write_json(state / panel / "hosts.json", who)
            with patch.object(evidence, "identities"):

                def check():
                    return evidence.closeout(state, 1, ["smoke", "control"], set())

                good = check()
                self.assertEqual(good["fleet_elapsed_s"], 3)
                self.assertNotIn("offline-test", str(good))
                self.assertNotIn("boot-id", str(good))
                seen = set()
                evidence.closeout(state, 1, ["smoke", "control"], seen)
                other = {r: h | {"boot": "new-" + r} for r, h in who.items()}
                for panel in ("smoke", "control"):
                    fleet.write_json(state / panel / "hosts.json", other)
                with self.assertRaisesRegex(ValueError, "same reservation"):
                    evidence.closeout(state, 2, ["smoke", "control"], seen)
                for panel in ("smoke", "control"):
                    fleet.write_json(state / panel / "hosts.json", who)
                for changes in ({"closed": 6}, {"clean": False}, {"allocation": "wrong"}):
                    fleet.write_json(state / "fleet.json", data | changes)
                    with self.assertRaises(ValueError):
                        check()
                fleet.write_json(state / "fleet.json", data)
                fleet.write_json(state / "control/storage.json", {"closed": False})
                with self.assertRaisesRegex(ValueError, "checkpoint"):
                    check()
                fleet.write_json(state / "control/storage.json", {"closed": True})
                who["driver"]["boot"] = "reboot"
                fleet.write_json(state / "control/hosts.json", who)
                with self.assertRaisesRegex(ValueError, "rebooted"):
                    check()

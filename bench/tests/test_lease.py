"""The Tokio worktree is optional. These tests provide its narrow audit interface."""

import hashlib
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import lease_report


class LeaseReader(unittest.TestCase):
    def setUp(self):
        self.trace = b"""index,lane,due_ns,release_ns,decision_ns,end_ns,status
0,0,0,3,4,2500100,ok
2,0,2000000,2000003,2600001,0,drop
1,1,1000000,1000003,1000004,1100000,ok
3,1,3000000,3000003,3000004,4200000,ok
"""
        self.window = {
            "job": {"rate": 1000},
            "id": "fixture",
            "hosts": {},
            "start": 10,
            "end": 30,
            "reports": {},
            "trace_sha256": hashlib.sha256(self.trace).hexdigest(),
        }
        self.fixture = Mock()
        self.fixture.route.side_effect = lambda job, lane: ("ping", "echo")[lane]
        self.fixture.audit.return_value = {
            "offered": 4,
            "good": 3,
            "dropped": 1,
            "route_good": {"ping": 1, "echo": 2},
            "route_skips": {"ping": 1},
            "in_window": 2,
            "release_ns": [3] * 5,
            "lag_ns": [4] * 5,
            "after_dispatch_ns": [1199996] + [2500096] * 4,
            "latency_ns": [1200000] + [2500100] * 4,
            "cpu_ms_success": 1,
            "user_us": 700,
            "sys_us": 300,
            "voluntary": 1,
            "involuntary": 2,
            "driver_cpu_ms": 1,
            "driver_cores": 0.4,
        }

    def test_dropped_decision_is_not_a_write(self):
        r = lease_report.read_window(self.fixture, self.window, self.trace, deadline_us=1500)
        self.fixture.reservations.assert_called_once_with(
            self.window["job"], {}, 10, 30, released=True
        )
        self.assertEqual(r["total"]["release_send_ns"]["max"], 1)
        self.assertEqual(r["total"]["due_send_ns"]["max"], 4)
        self.assertEqual(r["total"]["deadline_misses"], 1)
        self.assertEqual(r["total"]["in_window_per_s"], 500)
        self.assertEqual(r["routes"]["echo"]["drained"], 1)
        self.assertEqual(r["routes"]["ping"]["sent"], 1)
        self.assertEqual(r["routes"]["ping"]["dropped"], 1)
        self.assertEqual(r["routes"]["ping"]["on_time"], 0)

    def test_requires_original_checks(self):
        with self.assertRaisesRegex(ValueError, "trace identity"):
            lease_report.read_window(self.fixture, self.window, self.trace + b" ")
        self.fixture.reservations.side_effect = ValueError("missing placement")
        with self.assertRaisesRegex(ValueError, "placement"):
            lease_report.read_window(self.fixture, self.window, self.trace)
        self.fixture.audit.assert_not_called()
        self.fixture.reservations.side_effect = None
        self.fixture.audit.side_effect = ValueError("wrong sequence")
        with self.assertRaisesRegex(ValueError, "sequence"):
            lease_report.read_window(self.fixture, self.window, self.trace)

    def test_trace_and_controller_quantiles_must_agree(self):
        self.fixture.audit.return_value["lag_ns"] = [5] * 5
        with self.assertRaisesRegex(ValueError, "clock mismatch"):
            lease_report.read_window(self.fixture, self.window, self.trace)

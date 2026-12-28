"""Offline state, guest, and transfer recovery regressions. No AWS calls or sockets."""

import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import elastic
import evidence
import experiment
import inspect_run
import suite
from cloud import checkpoint, fleet
from cloud.fleet import load, write_json


class StateTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.enterContext(
            patch.multiple(fleet, REGION="us-west-1", SLOT_POOL="pool", ALIAS="linux")
        )
        self.enterContext(patch.object(fleet, "account", return_value="test"))
        self.enterContext(patch.object(fleet, "shared_clean"))
        self.enterContext(patch.object(fleet.time, "sleep"))
        self.launcher = self.enterContext(patch.object(fleet, "launcher"))
        self.aws = self.enterContext(
            patch.object(fleet, "aws", return_value={"Volumes": [], "SecurityGroups": []})
        )
        self.grant = {
            "outcome": "granted",
            "resourceId": "pool",
            "allocationId": "pair",
            "units": 2,
            "expiresAt": 4000000,
        }
        self.hosts = {
            role: {"token": role, "name": "name-" + role, "base": "base"} for role in fleet.ROLES
        }
        self.data = {
            "owner": "owner",
            "account": "test",
            "region": "us-west-1",
            "slot_pool": "pool",
            "fleet": "linux",
            "allocation": "pair",
            "hosts": self.hosts,
            "started": 100,
        }
        self.journal = self.root / "fleet.json"
        write_json(self.root / "grant.json", self.grant)

    def test_state_claim_and_foreign_journal(self):
        with fleet.claim(self.root), self.assertRaisesRegex(ValueError, "in use"):
            fleet.up(self.root, "us-west-1a", 10)
        with fleet.claim(self.root), self.assertRaisesRegex(ValueError, "in use"):
            fleet.down(self.root)

        def race(*_):
            write_json(self.journal, self.data)
            raise ValueError("other writer")

        args = SimpleNamespace(
            state=self.root,
            panels=["smoke"],
            plan=False,
            remaining=10,
            source=self.root,
            reuse=None,
            compare_lambda=False,
            s3=False,
            zone="zone",
        )
        with (
            patch.object(suite.remote, "stage"),
            patch.object(suite.shutil, "disk_usage", return_value=SimpleNamespace(free=10**12)),
            patch.object(fleet, "up", side_effect=race),
            patch.object(fleet, "down") as down,
            self.assertRaisesRegex(ValueError, "other writer"),
        ):
            suite.suite(args)
        down.assert_not_called()
        with self.assertRaisesRegex(ValueError, "launch owner"):
            fleet.down(self.root, "loser")
        with self.assertRaises(FileExistsError):
            write_json(self.journal, {"owner": "loser"}, exclusive=True)
        self.assertEqual(load(self.journal), self.data)
        self.launcher.assert_not_called()

    def test_grant_shrinks_during_preflight_and_across_trials(self):
        with (
            patch.object(fleet, "preflight", return_value="base"),
            patch.object(fleet.time, "time", side_effect=[100, 401]),
            self.assertRaisesRegex(ValueError, "live two-unit"),
        ):
            fleet.up(self.root, "us-west-1a", 10)
        self.assertFalse(self.journal.exists())
        self.launcher.assert_not_called()
        with patch.object(fleet.time, "time", return_value=1000):
            fleet.check_window(self.root, self.data, 150)
            for extra in (
                {"expiresAt": 1330000},
                {"deadlineAt": 1330000},
                {"allocationId": "other"},
            ):
                write_json(self.root / "grant.json", self.grant | extra)
                with self.subTest(extra=extra), self.assertRaises(ValueError):
                    fleet.check_window(self.root, self.data, 150)
            write_json(self.root / "grant.json", self.grant)
            with self.assertRaises(ValueError):
                fleet.check_window(self.root, self.data | {"grant_expires_ms": 1330000}, 150)
            with self.assertRaises(ValueError):
                fleet.check_window(self.root, self.data, 2280)

    def test_reusing_build_needs_new_reservation(self):
        previous = self.root / "previous"
        previous.mkdir()
        fleet.independent_build(self.root, previous)
        write_json(previous / "grant.json", self.grant)
        with self.assertRaisesRegex(ValueError, "reused reservation"):
            fleet.independent_build(self.root, previous)
        write_json(previous / "grant.json", self.grant | {"allocationId": "independent"})
        fleet.independent_build(self.root, previous)
        write_json(previous / "fleet.json", self.data)
        with self.assertRaisesRegex(ValueError, "reused reservation"):
            fleet.independent_build(self.root, previous)

    def test_partial_launch_async_shutdown_and_idempotent_close(self):
        # The launcher created a VM but the launch call never returned its disk to the controller.
        write_json(self.journal, self.data)
        states = {role: iter(["running", "shutting-down", "terminated"]) for role in fleet.ROLES}

        def find(token):
            return {
                "State": {"Name": next(states[token])},
                "InstanceId": token,
                "BlockDeviceMappings": [{"Ebs": {"VolumeId": "volume-" + token}}],
            }

        def terminate(command, alias, option, token):
            self.assertEqual(command, "down")
            self.assertEqual(load(self.journal)["hosts"][token]["volume"], "volume-" + token)

        self.launcher.side_effect = terminate
        with (
            patch.object(fleet, "find", side_effect=find),
            patch.object(fleet.time, "time", return_value=2000),
        ):
            fleet.down(self.root)
        self.assertEqual(self.launcher.call_count, 2)
        closed = load(self.journal)
        self.assertTrue(closed["clean"])
        for h in closed["hosts"].values():
            self.assertTrue(h["disk_deleted"])
            self.assertEqual(h["terminated"], 2000)
            self.assertIn(
                call(
                    "ec2", "describe-volumes", "--filters", "Name=volume-id,Values=" + h["volume"]
                ),
                self.aws.call_args_list,
            )
        with patch.object(fleet.time, "time", return_value=5000):
            fleet.down(self.root)
        self.assertEqual(load(self.journal), closed)
        self.assertEqual(self.launcher.call_count, 2)

    def test_disk_required_on_retry_even_if_guest_record_disappeared(self):
        self.hosts["server"].update(terminated=123, disk_deleted=True)
        self.hosts["driver"].update(terminated=124)
        write_json(self.journal, self.data)
        with (
            patch.object(fleet, "find", return_value=None),
            self.assertRaisesRegex(ValueError, "disk identity unknown"),
        ):
            fleet.down(self.root)
        self.assertFalse(load(self.journal).get("clean"))
        self.hosts["driver"]["volume"] = "owned"
        write_json(self.journal, self.data)
        self.aws.return_value = {"Volumes": [{}]}
        with self.assertRaisesRegex(ValueError, "disk still exists"):
            fleet.down(self.root)
        self.assertFalse(load(self.journal).get("clean"))
        self.aws.return_value = {"Volumes": [], "SecurityGroups": []}
        fleet.down(self.root)
        closed = load(self.journal)
        self.assertTrue(closed["clean"])
        self.assertEqual(closed["hosts"]["driver"]["terminated"], 124)
        self.launcher.assert_not_called()

    def test_never_claim_termination_without_observing_it(self):
        write_json(self.journal, self.data)
        item = {"State": {"Name": "shutting-down"}, "InstanceId": "still-shutting-down"}
        with (
            patch.object(fleet, "find", return_value=item) as find,
            self.assertRaisesRegex(ValueError, "termination unknown"),
        ):
            fleet.down(self.root)
        self.assertLessEqual(find.call_count, 82)
        self.assertFalse(load(self.journal).get("clean"))
        self.launcher.assert_not_called()

    def test_expired_recovery_pins_environment(self):
        with patch.object(experiment, "recover") as restore:
            for field in ("region", "account", "allocation", "slot_pool", "fleet"):
                write_json(self.journal, self.data | {field: "foreign"})
                with self.subTest(field=field), self.assertRaises(ValueError):
                    experiment.recover_checkpoint(self.root, "transport")
            restore.assert_not_called()
            write_json(self.journal, self.data)
            experiment.recover_checkpoint(self.root, "transport")
            restore.assert_called_once_with(self.root / "transport")

    def test_probe_recovery_handles_flat_and_per_transfer_layouts(self):
        folder = self.root / "transport"
        folder.mkdir()
        (folder / "probe-1").mkdir()
        name = "crush-checkpoint-" + "a" * 32
        write_json(folder / "storage.json", {"bucket": name, "closed": False})
        client = Mock()
        keys = []
        for i, path in enumerate((folder / "copy.gz", folder / "probe-1/events.gz")):
            key = f"file{i}"
            keys.append({"Key": key, "Size": 4})
            write_json(
                path.with_name(path.name + ".transfer.json"),
                {"bucket": name, "key": key, "bytes": 4, "sha256": "digest"},
            )
        client.client.list_objects_v2.return_value = {"Contents": keys, "IsTruncated": False}
        with patch.object(checkpoint, "Bucket", return_value=client):
            checkpoint.recover(folder)
        self.assertEqual(
            client.fetch.call_args_list,
            [
                call("file0", folder / "copy.gz", 4, "digest"),
                call("file1", folder / "probe-1/events.gz", 4, "digest"),
            ],
        )
        client.close.assert_called_once_with()

    def test_missing_store_and_cross_panel_overlap_include_exclusions(self):
        self.data["closed"] = 300
        for i, name in enumerate(["smoke", "transfer"]):
            path = self.root / name / "trial"
            path.mkdir(parents=True)
            write_json(
                path / "result.json",
                {"begin": 110 + i * 8, "end": 112 + i * 8, "checkpoint": 120 + i * 8},
            )

        def verify():
            evidence.trial_intervals(self.root, ["smoke", "transfer"], self.data, self.grant)

        with self.assertRaisesRegex(ValueError, "overlapping"):
            verify()
        path = self.root / "transfer/trial"
        write_json(
            path / "result.json", {"begin": 120, "end": 122, "offhost": 123, "checkpoint": 126}
        )
        with self.assertRaisesRegex(ValueError, "missing checkpoint"):
            verify()
        write_json(path.parent / "storage.json", {"bucket": "right", "closed": True})
        verify()
        write_json(path / "events.gz.transfer.json", {"bucket": "wrong"})
        with self.assertRaisesRegex(ValueError, "bucket mismatch"):
            verify()
        write_json(path / "events.gz.transfer.json", {"bucket": "right"})
        verify()

    def test_inspect_mixed_plans_uses_assigned_cpus(self):
        workers = self.root / "elastic-example"
        workers.mkdir()
        write_json(workers / "plan.json", {"count": 4, "sources": 2})
        panel = self.root / "width"
        path = panel / "trial"
        path.mkdir(parents=True)
        write_json(panel / "plan.json", [{"id": "trial", "layout": {"generator_cpus": 8}}])
        cost = {"user_us": 7200000, "sys_us": 0, "elapsed_ns": 10**9}
        host = {"cost": cost, "guest": {"rx_mbps": 0, "tx_mbps": 0}}
        total = {
            "correct": 1,
            "dropped": 0,
            "goodput": 1,
            "due_validated_us": {"p50": 1, "p99": 1, "p999": 1},
            "due_release_us": {"p99": 1},
            "release_send_us": {"p99": 1},
        }
        write_json(
            path / "result.json",
            {
                "report": {"total": total},
                "driver_cost": cost,
                "driver": host,
                "server": host,
                "checkpoint": 3,
                "end": 2,
            },
        )
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            inspect_run.inspect(self.root)
        self.assertIn("Lambda partial workers 4 sources 2", output.getvalue())
        self.assertEqual(output.getvalue().splitlines()[-1].split()[6], "90")

    def test_multisource_recovery_owns_exact_journaled_peers_even_on_retry(self):
        trial = "elastic-example"
        folder = self.root / trial
        folder.mkdir()
        self.hosts["server"].update(sg="shared", ip="10.0.0.1")
        write_json(self.journal, self.data)
        sources = [{"Function": name, "WorkerGroup": name} for name in ("one", "two", "three")]
        write_json(folder / "access.json", {"server": "shared", "trial": trial, "sources": sources})
        rules = {}

        def rule(group, peer, description):
            key = group + "-" + peer
            rules[key] = {
                "GroupId": group,
                "Description": description,
                "IsEgress": group != "shared",
                "FromPort": 17831,
                "ToPort": 17831,
                "IpProtocol": "tcp",
                "SecurityGroupRuleId": key,
                "ReferencedGroupInfo": {"GroupId": peer},
            }

        for peer in ["one", "two", "three"]:
            rule("shared", peer, trial)
            rule(peer, "shared", trial)
        rule("shared", "unrelated", "other")
        rule("shared", "foreign", trial)

        def request(service, operation, **params):
            self.assertEqual(service, "ec2")
            if operation == "describe-security-group-rules":
                group = params["Filters"][0]["Values"][0]
                return {"SecurityGroupRules": [r for r in rules.values() if r["GroupId"] == group]}
            key = params["SecurityGroupRuleIds"][0]
            self.assertEqual(rules[key]["GroupId"], params["GroupId"])
            self.assertEqual(
                operation,
                "revoke-security-group-" + ("egress" if rules[key]["IsEgress"] else "ingress"),
            )
            del rules[key]

        with (
            patch.object(
                elastic.deploy,
                "outputs",
                side_effect=lambda name: {"Function": name, "WorkerGroup": name},
            ),
            patch.object(elastic.deploy, "idle"),
            patch.object(elastic, "request", side_effect=request),
            patch.object(elastic, "update") as update,
        ):
            with self.assertRaisesRegex(ValueError, "unrecognized access"):
                elastic.recover(self.root, trial)
            update.assert_not_called()
            self.assertEqual(len(rules), 8)
            del rules["shared-foreign"]
            del rules["shared-one"]
            elastic.recover(self.root, trial)
            self.assertEqual(update.call_args_list, [call(info, trial) for info in sources])
            self.assertEqual(set(rules), {"shared-unrelated"})
            elastic.recover(self.root, trial)
            self.assertEqual(set(rules), {"shared-unrelated"})

    def test_lambda_lifetime_requires_a_receipt_and_covers_drain(self):
        folder = self.root / "elastic-example"
        folder.mkdir()
        write_json(self.journal, self.data)
        # The CLI must stop before identities or traffic parsing if no receipt is present.
        (self.root / "grant.json").rename(self.root / "old-grant.json")
        with self.assertRaises(FileNotFoundError):
            elastic.replay(self.root, folder.name)
        plan = {"trial": folder.name, "count": 1, "start_ms": 120000}
        write_json(folder / "plan.json", plan)
        write_json(folder / "profile.json", {"seconds": 3})
        worker = {
            "driver": {"stage": "drained", "elapsed_ns": 3100000000},
            "signal_lag_ns": 1000000,
            "report": {"total": {"last_ns": 3050000000}},
        }
        self.data["closed"] = 130

        def check(data, grant):
            return elastic.trial_interval(folder, data, grant, [worker])

        before, after = check(self.data, self.grant)
        self.assertEqual(before, 107.5)
        self.assertAlmostEqual(after, 123.101)
        for changes in ({"started": 121}, {"closed": 123.05}, {"allocation": "unrelated"}):
            with self.subTest(change=changes), self.assertRaises(ValueError):
                check(self.data | changes, self.grant)
        with self.assertRaises(ValueError):
            check(self.data, self.grant | {"expiresAt": 123000})
        write_json(folder / "plan.json", plan | {"begin_ns": 102 * 10**9})
        timing = {"begin_ns": 102 * 10**9, "finish_ns": 125 * 10**9}
        write_json(folder / "timing.json", timing)
        self.assertEqual(check(self.data, self.grant), (102, 125))
        for change in (
            {"finish_ns": 123 * 10**9},
            {"finish_ns": 140 * 10**9},
            {"begin_ns": 99 * 10**9},
        ):
            write_json(folder / "timing.json", timing | change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                check(self.data, self.grant)
        write_json(folder / "timing.json", timing)
        worker["report"]["total"]["last_ns"] = 4 * 10**9
        with self.assertRaisesRegex(ValueError, "drain"):
            check(self.data, self.grant)

    def test_lambda_barrier_cannot_intersect_a_native_checkpoint(self):
        folder = self.root / "elastic-partial"
        folder.mkdir()
        write_json(folder / "plan.json", {"trial": folder.name, "count": 1, "start_ms": 121000})
        write_json(folder / "profile.json", {"seconds": 3})
        path = self.root / "busy" / "trial"
        path.mkdir(parents=True)
        write_json(path / "result.json", {"begin": 101, "end": 106, "checkpoint": 120})
        with self.assertRaisesRegex(ValueError, "overlapping"):
            evidence.trial_intervals(self.root, ["busy"], self.data | {"closed": 150}, self.grant)

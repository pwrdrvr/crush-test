"""Offline only. No sockets, credentials or AWS account required."""

import base64
import contextlib
import hashlib
import io
import os
import sys
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import elastic
import report
import suite
from cloud import control, deploy, fleet, guest, handler, remote
from cloud.checkpoint import Bucket
from unslow.plan import profile


class ElasticTests(unittest.TestCase):
    def test_invoke_stream_read_once(self):
        client = Mock()
        data = io.BytesIO(b'{"valid":true}')
        client.invoke.return_value = {"StatusCode": 200, "Payload": data}
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.dict(control._clients, {"invoke": client}),
        ):
            path = Path(directory) / "result"
            response = control.invoke("fixture", path, {"id": 1})
            self.assertEqual(response, {"StatusCode": 200})
            self.assertTrue(data.closed)
            self.assertEqual(fleet.load(path), {"valid": True})
            client.invoke.assert_called_once_with(
                FunctionName="fixture", InvocationType="RequestResponse", Payload=b'{"id": 1}'
            )

    def test_controller_passes_structured_permissions(self):
        params = {"GroupId": "fixture", "SecurityGroupRuleIds": ["sgr-owned"]}
        client = Mock()
        with patch.dict(control._clients, {"ec2": client}):
            control.request("ec2", "revoke-security-group-egress", **params)
            client.revoke_security_group_egress.assert_called_once_with(**params)
        with patch.object(fleet, "aws") as api:
            control.request("ec2", "revoke-security-group-egress", **params)
            self.assertEqual(
                api.call_args.args[:3], ("ec2", "revoke-security-group-egress", "--cli-input-json")
            )

    def test_concurrent_pool_unwinds_every_source(self):
        for fault in ("setup", "inside"):
            entered = []
            closed = []

            @contextlib.contextmanager
            def guard(info, server, trial, signature, fault=fault, entered=entered, closed=closed):
                if fault == "setup" and info == 1:
                    raise RuntimeError("setup")
                entered.append(info)
                try:
                    yield
                finally:
                    closed.append(info)

            with (
                patch.object(elastic, "access", guard),
                self.assertRaises(RuntimeError),
                elastic.access_pool([0, 1, 2, 3], {}, "test", ("layer", 4096)),
            ):
                raise RuntimeError("inside")
            self.assertEqual(sorted(closed), sorted(entered))
            self.assertEqual(len(entered), 3 if fault == "setup" else 4)

    def test_bounded_worker(self):
        now = 1_001_000
        event = {
            "trial": "run",
            "worker": 0,
            "start_ms": now + 2000,
            "profile": profile(1000, workers=1, lanes=16),
        }
        with patch.dict(os.environ, CRUSH_TARGET="10.0.0.10", CRUSH_TRIAL="run"):
            self.assertEqual(handler.validate(event, now), "10.0.0.10")
            for change in [
                {"trial": ""},
                {"trial": "past"},
                {"worker": 32},
                {"target": "10.0.0.10"},
                {"start_ms": now},
                {"start_ms": now + 45001},
            ]:
                with self.subTest(change=change), self.assertRaises(ValueError):
                    handler.validate(event | change, now)
            for change in [
                {"seconds": 31},
                {"rate": 10001},
                {"mode": "capacity"},
                {"workers": 3},
                {"lanes": 0},
                {"rate": 10000, "seconds": 7},
                {"burst": 17},
                {"warmup_ms": -1},
            ]:
                with self.subTest(change=change), self.assertRaises(ValueError):
                    handler.validate(event | {"profile": event["profile"] | change}, now)
            for ip in ("0.0.0.0", "127.0.0.1", "169.254.169.254", "8.8.8.8", "192.0.2.1"):
                with patch.dict(os.environ, CRUSH_TARGET=ip), self.assertRaises(ValueError):
                    handler.validate(event, now)

    def test_role_cleanup_on_partial_setup_or_worker_failure(self):
        info = {"Function": "worker", "WorkerGroup": "clients"}
        host = {"sg": "server", "ip": "10.0.0.2"}
        for fault in ("ingress", "egress", "invoke"):
            calls = []

            def fake(service, op, *args, calls=calls, fault=fault, **params):
                calls.append(op)
                if op == "authorize-security-group-" + fault:
                    raise RuntimeError("interrupt")
                return {"SecurityGroupRules": [{"SecurityGroupRuleId": op}]}

            with (
                patch.object(
                    deploy,
                    "idle",
                    return_value={
                        "State": "Active",
                        "MemorySize": 4096,
                        "Layers": [{"Arn": "layer"}],
                    },
                ),
                patch.object(elastic, "request", fake),
                patch.object(elastic, "update") as fn,
            ):
                with (
                    self.assertRaises(RuntimeError),
                    elastic.access(info, host, "trial", ("layer", 4096)),
                ):
                    raise RuntimeError("worker")
                if fault == "invoke":
                    fn.assert_called_with(info, "trial")
                    self.assertEqual(
                        calls[-2:],
                        ["revoke-security-group-egress", "revoke-security-group-ingress"],
                    )
                elif fault == "egress":
                    self.assertEqual(calls[-1], "revoke-security-group-ingress")
                else:
                    self.assertEqual(len(calls), 1)

    def test_other_trial_cannot_be_disarmed(self):
        with (
            patch.object(
                deploy,
                "config",
                return_value={"Environment": {"Variables": {"CRUSH_TRIAL": "different"}}},
            ),
            patch.object(elastic, "request") as api,
        ):
            with self.assertRaises(ValueError):
                elastic.update({"Function": "worker"}, "mine")
            api.assert_not_called()

    def test_pool_and_network_witness(self):
        self.assertEqual(len(set(deploy.names(4))), 4)
        with self.assertRaises(ValueError):
            deploy.names(5)
        host = {"ip": "10.0.0.1", "subnet": "subnet"}
        group = {"WorkerGroup": "group"}
        nic = {
            "InterfaceType": "lambda",
            "Groups": [{"GroupId": "group"}],
            "PrivateIpAddresses": [{"PrivateIpAddress": "10.0.0.2"}],
        }
        with patch.object(elastic, "request", return_value={"NetworkInterfaces": [nic]}):
            self.assertEqual(elastic.source_witnesses([group], host), [["10.0.0.2"]])
            nic["InterfaceType"] = "interface"
            with self.assertRaises(ValueError):
                elastic.source_witnesses([group], host)


class RunTests(unittest.TestCase):
    def test_descriptor_reserve_only_raises_a_local_soft_limit(self):
        with (
            patch.object(guest.resource, "getrlimit") as read,
            patch.object(guest.resource, "setrlimit") as write,
        ):
            read.return_value = 1024, 4096
            guest.reserve_descriptors()
            write.assert_called_once_with(guest.resource.RLIMIT_NOFILE, (2048, 4096))
            write.reset_mock()
            read.return_value = 4096, 4096
            guest.reserve_descriptors()
            read.return_value = 1024, 1024
            with self.assertRaisesRegex(ValueError, "descriptor"):
                guest.reserve_descriptors()
            write.assert_not_called()

    def test_allowance_warm_and_measured_deltas_must_reconcile(self):
        from experiment import reconcile_nic

        counters = {"bw_in": 4, "bw_out": 1}
        warmed = {"bw_in": 9, "bw_out": 1}
        end = {"bw_in": 9, "bw_out": 2}
        metrics = {
            "ena": guest.nic_delta(counters, end),
            "ena_warm": guest.nic_delta(counters, warmed),
            "ena_measured": guest.nic_delta(warmed, end),
        }
        self.assertEqual(metrics["ena_measured"], {"bw_in": 0, "bw_out": 1})
        reconcile_nic(metrics)
        metrics["ena_warm"]["bw_in"] = 0
        with self.assertRaisesRegex(ValueError, "inconsistent allowance"):
            reconcile_nic(metrics)

    def test_repeated_calibration_and_explicit_guest_layout(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(guest, "ROOT", Path(tmp)),
            patch.object(guest, "identity", return_value={"addrs": {"10.0.0.1": "eth0"}}),
            patch.object(guest, "nic_stats", return_value={}),
            patch.object(guest, "Process") as spawn,
        ):
            node = guest.Node("driver")
            init = {"own": "10.0.0.1", "peer": "10.0.0.2", "id": "link"}
            for _ in range(3):
                self.assertEqual(node.act("init", init), {"ready": "link"})
            node.act(
                "init",
                init | {"id": "separate", "layout": {"generator_cpus": 8, "price_workers": 8}},
            )
            spawn.return_value.read.return_value = {"port": 17832, "owner": False}
            node.act("serve", {})
            mask, cmd, _, _ = spawn.call_args.args
            self.assertEqual((mask, cmd[2]), ("8-15", 8))
            node.act("warm", {})
            self.assertEqual(spawn.call_args.args[0], "0-7")
            with self.assertRaisesRegex(ValueError, "CPU layout"):
                node.act("init", init | {"layout": {"generator_cpus": 12, "price_workers": 8}})

    def test_application_port_is_only_for_basket_price_calls(self):
        # The pinned application asserts (port > 0) == route.cart().
        with (
            patch.object(guest, "identity", return_value={}),
            patch.object(guest, "Process") as spawn,
        ):
            for role, route, size, price_port, web_port in (
                ("server", "echo", 65536, 0, 17831),
                ("server", "echo", 8192, 0, 17831),
                ("server", "fork", 0, 17832, 17831),
                ("server", "quote", 0, 17832, 17831),
                ("driver", "prices", 0, 0, 17832),
            ):
                with self.subTest(route=route, size=size):
                    node = guest.Node(role)
                    node.path = Path(".")
                    node.own = "10.0.0.1"
                    node.peer = "10.0.0.2"
                    spawn.return_value.read.return_value = {"port": web_port, "owner": False}
                    node.act(
                        "serve",
                        {"route": "/" + route, "bytes": size, "engine": "tokio", "workers": 16},
                    )
                    _, command, env, _ = spawn.call_args.args
                    self.assertEqual(command[3:], ["serve", route, size, price_port, 0, 0])
                    self.assertEqual(env["CRUSH_BIND"], f"{node.own}:{web_port}")

    def test_checkpoint_never_discards_bad_or_unverified_bytes(self):
        raw = b"original"
        b = Bucket.__new__(Bucket)
        b.client = Mock()
        b.owner = "controller"
        b.name = "trial"
        sha = hashlib.sha256(raw).hexdigest()
        obj = {
            "ContentLength": len(raw),
            "ETag": "tag",
            "ChecksumSHA256": base64.b64encode(bytes.fromhex(sha)).decode(),
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "events.gz"
            b.client.get_object.return_value = obj | {"Body": io.BytesIO(b"corrupt!")}
            with self.assertRaises(ValueError):
                b.fetch("event", path, len(raw), sha)
            self.assertFalse(path.exists())
            b.client.delete_object.assert_not_called()
            for _ in range(2):
                b.client.get_object.return_value = obj | {"Body": io.BytesIO(raw)}
                b.fetch("event", path, len(raw), sha)
                self.assertEqual(path.read_bytes(), raw)
                b.client.delete_object.assert_called_with(
                    Bucket=b.name, Key="event", ExpectedBucketOwner=b.owner, IfMatch="tag"
                )
            path.write_bytes(b"different")
            b.client.get_object.return_value = obj | {"Body": io.BytesIO(raw)}
            with self.assertRaises(ValueError):
                b.fetch("event", path, len(raw), sha)
            self.assertEqual(b.client.delete_object.call_count, 2)

    def test_peer_rules_exclude_unexpected_sources(self):
        host = {"name": "crush-a", "vpc": "vpc", "ingress_only": True}
        peer = {"ip": "10.2.3.4"}
        rule = {
            "IpProtocol": "tcp",
            "FromPort": 17831,
            "ToPort": 17831,
            "IpRanges": [{"CidrIp": "10.2.3.4/32"}],
            "Ipv6Ranges": [],
            "UserIdGroupPairs": [],
            "PrefixListIds": [],
        }
        sg = {
            "GroupName": "crush-a",
            "VpcId": "vpc",
            "IpPermissions": [rule],
            "Tags": [{"Key": "CrushTest", "Value": "crush-a"}],
            "IpPermissionsEgress": [],
        }
        fleet.peer_rules(sg, host, peer, 17831)
        for bad in (
            {"Tags": []},
            {"IpPermissions": [rule, rule]},
            {"IpPermissionsEgress": [rule]},
            {"IpPermissions": [rule | {"IpRanges": [{"CidrIp": "0.0.0.0/0"}]}]},
            {"IpPermissions": [rule | {"ToPort": 17832}]},
        ):
            with self.assertRaises(ValueError):
                fleet.peer_rules(sg | bad, host, peer, 17831)

    def test_before_launch(self):
        study = suite.estimate(["busy"], True, True)
        self.assertEqual(study["trials"], 32)
        self.assertGreater(study["reserve_usd"], fleet.PAIR_RESERVE)
        self.assertGreater(
            suite.estimate(["busy"], True, False)["schedule_estimate_s"],
            study["schedule_estimate_s"],
        )
        for panels in ([], ["busy", "busy"], ["quick", "duration"], ["typo"]):
            with self.assertRaises(ValueError):
                suite.estimate(panels, True, True)

    def test_teardown_and_ownership(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            a = SimpleNamespace(
                compare_lambda=False,
                panels=["smoke"],
                state=state,
                remaining=0,
                source=state,
                reuse=None,
                s3=False,
                zone="zone",
                plan=False,
            )

            def attempted(*args):
                fleet.write_json(state / "fleet.json", {"owner": args[3]})
                raise RuntimeError("second guest failed")

            with (
                patch.object(remote, "stage"),
                patch.object(fleet, "up", side_effect=attempted) as up,
                patch.object(fleet, "down") as down,
                patch.object(suite.shutil, "disk_usage", return_value=SimpleNamespace(free=10**12)),
            ):
                with self.assertRaises(ValueError):
                    suite.suite(a)
                up.assert_not_called()
                down.assert_not_called()
                a.remaining = 10
                with self.assertRaises(RuntimeError):
                    suite.suite(a)
                down.assert_called_once_with(state, up.call_args.args[3])
                with self.assertRaises(ValueError):
                    suite.suite(a)
                down.assert_called_once_with(state, up.call_args.args[3])

    def test_preflight_fails_before_a_paid_launch_and_allows_retry(self):
        with (
            tempfile.TemporaryDirectory() as folder,
            patch.object(fleet, "up") as launch,
            patch.object(fleet, "down") as down,
            patch.object(suite.shutil, "disk_usage", return_value=SimpleNamespace(free=10**12)),
            patch.dict(os.environ, CRUSH_SOURCES="4"),
            patch.object(suite.importlib.util, "find_spec", return_value=True),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            state = Path(folder)
            args = SimpleNamespace(
                compare_lambda=False,
                panels=["smoke"],
                state=state,
                remaining=10,
                source=state,
                reuse=None,
                s3=False,
                zone="zone",
                plan=False,
            )
            with (
                patch.object(remote, "stage", side_effect=ValueError("missing source")),
                self.assertRaisesRegex(ValueError, "missing source"),
            ):
                suite.suite(args)
            args.compare_lambda = True

            def stage(repo, destination):
                (destination / "bundle.tar.gz").touch()

            with (
                patch.object(remote, "stage", side_effect=stage),
                patch.object(
                    suite.pool, "reconcile", return_value={"memory_matches_config": False}
                ) as status,
                self.assertRaisesRegex(ValueError, "worker memory"),
            ):
                suite.suite(args)
            status.assert_called_once_with()
            self.assertEqual(list(state.iterdir()), [])
            args.plan = True
            with patch.object(suite.pool, "reconcile") as status:
                suite.suite(args)
                status.assert_not_called()
            launch.assert_not_called()
            down.assert_not_called()

    def test_archive_refuses_tampering_before_remote_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tok = root / "frozen"
            tok.mkdir()
            for f in (
                "driver-linux",
                "unslow-http",
                "adapter.patch",
                "bundle.tar.gz",
                "sources.json",
                "build.log",
            ):
                (tok / f).write_bytes(b"0")
            sha = remote.hashlib.sha256(b"0").hexdigest()
            fleet.write_json(tok / "build.json", {"server_hash": sha, "driver_hash": sha})
            remote.freeze(tok, None)
            (tok / "driver-linux").write_bytes(b"1")
            with patch.object(remote, "mount_bundle") as push, self.assertRaises(ValueError):
                remote.reuse(root, {}, tok)
            push.assert_not_called()

    def test_paired_effects_are_not_ratios_of_aggregate_counts(self):
        base = {
            k: 1
            for k in (
                "pair",
                "panel",
                "series",
                "block",
                "plan_sha256",
                "server_hash",
                "driver_hash",
                "web_cpu_us",
                "gen_cpu_us",
                "price_cpu_us",
                "web_switches",
                "goodput",
                "latency_p50_us",
                "latency_p95_us",
                "latency_p99_us",
                "latency_p999_us",
                "network_checked",
                "clean_fixed",
                "rate",
            )
        }
        rows = [base | {"arm": "T"}, base | {"arm": "U", "web_cpu_us": 0.8, "clean_fixed": 0}]
        c = next(report.comparisons(rows))
        self.assertAlmostEqual(c["web_cpu_us_change_pct"], -20)
        self.assertEqual(c["both_clean_fixed"], 0)
        for k in ("plan_sha256", "server_hash", "driver_hash"):
            other = deepcopy(rows)
            other[1][k] = "different"
            with self.assertRaises(ValueError):
                list(report.comparisons(other))
        with self.assertRaises(ValueError):
            list(report.comparisons(rows + rows))

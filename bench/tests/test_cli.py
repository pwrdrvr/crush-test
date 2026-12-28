"""Check the installed command from outside Git and exercise deployment without AWS."""

import base64
import hashlib
import json
import os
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

import cli
import client_catalog
import elastic
import install
import pool
from cloud import deploy, fleet

ACCOUNT = "0" * 12
REGION = "us-west-1"
VPC = "vpc-" + "a" * 8
SUBNET = "subnet-" + "b" * 8
CONFIG = f"""profile = "example"
account_id = "{ACCOUNT}"
region = "{REGION}"
zone = "{REGION}a"
vpc = "{VPC}"
subnet = "{SUBNET}"
"""


def elf(machine=62, segment=1):
    data = bytearray(120)
    data[:7] = b"\x7fELF\x02\x01\x01"
    struct.pack_into("<HH", data, 16, 3, machine)
    struct.pack_into("<Q", data, 32, 64)
    struct.pack_into("<HH", data, 54, 56, 1)
    struct.pack_into("<I", data, 64, segment)
    return bytes(data)


class Interface(unittest.TestCase):
    def test_private_config_allowlist(self):
        with tempfile.TemporaryDirectory() as d:
            cfg = Path(d) / "study.toml"
            cfg.write_text(CONFIG)
            cfg.chmod(0o644)
            with self.assertRaisesRegex(ValueError, "owner-only"):
                cli.configuration(str(cfg))
            cfg.chmod(0o600)
            with patch.dict(os.environ, AWS_REGION="elsewhere", AWS_DEFAULT_REGION="elsewhere"):
                settings = cli.configuration(str(cfg))
                self.assertEqual(settings["AWS_REGION"], REGION)
                self.assertEqual(settings["AWS_DEFAULT_REGION"], REGION)
            self.assertEqual(settings["AWS_PROFILE"], "example")
            self.assertEqual(settings["CRUSH_SUBNET"], SUBNET)
            self.assertEqual(settings["CRUSH_ACCOUNT_ID"], ACCOUNT)
            diagnostics = cli.doctor(str(cfg))
            self.assertNotIn(ACCOUNT, json.dumps(diagnostics))
            self.assertFalse(diagnostics["launcher_ready"])
            self.assertEqual(diagnostics["configured_sources"], 1)
            for extra in (
                'stack = "demo-2"',
                "sources = 0",
                "sources = true",
                "sources = 5",
                "memory_mb = 4095",
                'launcher = "./file"',
                'aws_secret_key = "bad"',
                "pair_reserve_usd = nan",
            ):
                cfg.write_text(CONFIG + extra)
                with self.subTest(extra=extra), self.assertRaises(ValueError):
                    cli.configuration(str(cfg))
            for body in (
                CONFIG.replace("us-west-1a", "us-west-2a"),
                CONFIG.replace("us-west-1", "us-west-1 "),
                CONFIG.replace(ACCOUNT, "1"),
            ):
                cfg.write_text(body)
                with self.assertRaises(ValueError):
                    cli.configuration(str(cfg))

    def test_launchers_and_receipts(self):
        grant = {"resourceId": "slots", "allocationId": "pair", "units": 2, "outcome": "granted"}
        record = {"allocation": "pair", "slot_pool": "slots"}
        self.assertTrue(fleet.reservation_matches(record, grant))
        for bad in (
            {"outcome": "queued"},
            {"resourceId": "elsewhere"},
            {"allocationId": "x"},
            {"units": 1},
        ):
            self.assertFalse(fleet.reservation_matches(record, grant | bad))
        with patch.object(fleet, "SLOT_POOL", ""):
            self.assertFalse(fleet.reservation_matches({"allocation": "pair"}, grant))
        with (
            patch.dict(os.environ, CRUSH_SUBNET=SUBNET),
            self.assertRaisesRegex(ValueError, "subnet"),
        ):
            fleet.network({"subnet": "wrong", "az": "az", "vpc": VPC})

    def test_native_catalog_matches_pinned_study_inputs(self):
        self.assertEqual((ROOT.parent / "src/catalog.json").read_text(), client_catalog.catalog())

    def test_installer_preserves_other_commands(self):
        with tempfile.TemporaryDirectory() as d:
            prefix = Path(d)
            command = prefix / "bin/crush-test"
            command.parent.mkdir()
            command.write_text("other")
            with self.assertRaisesRegex(ValueError, "unrelated"):
                install.install(prefix)
            self.assertEqual(command.read_text(), "other")
            command.write_bytes(b"\xffnative")
            with self.assertRaisesRegex(ValueError, "unrelated"):
                install.install(prefix)
            self.assertEqual(command.read_bytes(), b"\xffnative")
            with self.assertRaisesRegex(ValueError, "unexpected command"):
                install.install(prefix, "../elsewhere")

    @unittest.skipUnless((ROOT / "target/release/crush-driver").is_file(), "build --release first")
    def test_installed_command_in_an_unrelated_directory(self):
        with tempfile.TemporaryDirectory() as d:
            prefix = Path(d) / "prefix with 'spaces"
            command = install.install(prefix)
            self.assertEqual(install.install(prefix), command)
            alternate = install.install(prefix, "crush-test-study")
            self.assertEqual(alternate.name, "crush-test-study")
            self.assertEqual(alternate.read_bytes(), command.read_bytes())
            releases = list((prefix / "share/crush-test/releases").iterdir())
            self.assertEqual(len(releases), 1)
            self.assertEqual(
                {str(p.relative_to(releases[0])) for p in releases[0].rglob("*") if p.is_file()},
                set(install.PAYLOAD),
            )

            def run(*args):
                return subprocess.check_output([command, *args], cwd=d, text=True)

            self.assertIn("crush-test ", run("--version"))
            self.assertIn("Install", run("docs"))
            self.assertIn("driver", run("docs", "reference"))
            for cmd in cli.SCRIPTS:
                self.assertIn("usage:", run(cmd, "--help"))
            plan = Path(d) / "file name.json"
            plan.write_text(run("profile", "steady"))
            self.assertEqual(json.loads(run("check", plan))["scheduled"], 100_000)
            self.assertEqual(json.loads(run("plan", "quick"))["trials"], 32)
            result = subprocess.run(
                [command, "pool", "status"],
                cwd=d,
                capture_output=True,
                check=False,
                text=True,
                env={**os.environ, "CRUSH_ACCOUNT_ID": ACCOUNT, "CRUSH_REGION": REGION},
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("--config", result.stderr)

    def test_reproducible_package_and_rejections(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            native, archive = root / "driver", root / "out.zip"
            for bad in (b"not an executable", elf(machine=183), elf(segment=3), elf()[:-1]):
                native.write_bytes(bad)
                with self.assertRaises(ValueError):
                    deploy.package_layer(native, archive)
                self.assertFalse(archive.exists())
            native.write_bytes(elf())
            deploy.package_layer(native, archive)
            deploy.package_layer(native, root / "same.zip")
            raw, sha = deploy.check_archive(archive)
            self.assertEqual(sha, hashlib.sha256(elf()).hexdigest())
            self.assertEqual(raw, (root / "same.zip").read_bytes())
            with self.assertRaises(FileExistsError):
                deploy.package_layer(native, archive)
            with zipfile.ZipFile(archive, "a") as z:
                z.writestr("extra", b"unexpected")
            with self.assertRaisesRegex(ValueError, "unexpected layer files"):
                deploy.check_archive(archive)


class WorkerPool(unittest.TestCase):
    """A tiny stateful AWS CLI double. Mutations are separately countable."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        config = root / "config.toml"
        config.write_text(CONFIG)
        config.chmod(0o600)
        self.enterContext(
            patch.dict(os.environ, cli.configuration(str(config)) | {"CRUSH_SOURCES": "4"})
        )
        self.enterContext(patch.object(fleet, "REGION", REGION))
        self.enterContext(patch.object(deploy, "REGION", REGION))
        self.enterContext(patch.object(fleet, "aws", side_effect=self.aws))
        self.enterContext(patch.object(deploy.subprocess, "run", side_effect=self.cloudformation))
        self.partition = "aws"
        self.stack_status = "CREATE_COMPLETE"
        self.inactive = set()
        self.pending = set()
        self.layers = {}
        self.stacks = {}
        self.mutations = []
        self.fault = None
        self.template = (deploy.HERE / "elastic.yaml").read_text()
        self.native = root / "native"
        self.native.write_bytes(elf())
        self.archive = root / "worker.zip"
        deploy.package_layer(self.native, self.archive)

    def aws(self, service, operation, *args):
        params = json.loads(args[1]) if args and args[0] == "--cli-input-json" else {}
        if operation == "get-caller-identity":
            return {
                "Account": "wrong" if self.fault == "account" else ACCOUNT,
                "Arn": f"arn:{self.partition}:sts::{ACCOUNT}:assumed-role/example/test",
            }
        if operation == "describe-subnets":
            return {
                "Subnets": [
                    {
                        "OwnerId": ACCOUNT,
                        "SubnetId": SUBNET,
                        "State": "available",
                        "VpcId": VPC,
                        "AvailabilityZone": REGION + ("c" if self.fault == "zone" else "a"),
                    }
                ]
            }
        if operation == "describe-stacks":
            name = params["StackName"]
            if name not in self.stacks:
                raise subprocess.CalledProcessError(
                    1, "describe-stacks", stderr="ValidationError Stack does not exist"
                )
            tags = [{"Key": "Project", "Value": "crush-test"}]
            if self.fault == "tag":
                tags = []
            return {
                "Stacks": [
                    {
                        "StackStatus": self.stack_status,
                        "Tags": tags,
                        "Outputs": [
                            {"OutputKey": "Function", "OutputValue": name},
                            {"OutputKey": "WorkerGroup", "OutputValue": "sg-" + name},
                        ],
                    }
                ]
            }
        if operation == "get-function-configuration":
            name = params["FunctionName"]
            arn, mb = self.stacks[name]
            status = "Inactive" if name in self.inactive else "Active"
            if name in self.pending:
                self.pending.remove(name)
                status = "Pending"
            trial = "in-use" if self.fault == "busy" and name.endswith("-4") else ""
            return {
                "FunctionName": name,
                "Runtime": "python3.13",
                "Handler": "index.handler",
                "Timeout": 100,
                "Architectures": ["x86_64"],
                "Layers": [{"Arn": arn}],
                "MemorySize": mb,
                "State": status,
                "LastUpdateStatus": "Successful",
                "Environment": {"Variables": {"CRUSH_TRIAL": trial, "CRUSH_TARGET": ""}},
                "VpcConfig": {
                    "VpcId": VPC,
                    "SubnetIds": ["wrong" if self.fault == "network" else SUBNET],
                    "SecurityGroupIds": ["sg-" + name],
                },
            }
        if operation == "describe-security-groups":
            rule = {
                "IpProtocol": "tcp",
                "FromPort": 1,
                "ToPort": 1,
                "IpRanges": [{"CidrIp": "127.0.0.1/32"}],
                "Ipv6Ranges": [{"CidrIpv6": "::/0"}] if self.fault == "egress" else [],
                "PrefixListIds": [],
                "UserIdGroupPairs": [],
            }
            return {"SecurityGroups": [{"IpPermissions": [], "IpPermissionsEgress": [rule]}]}
        if operation == "get-template":
            return {"TemplateBody": self.template}
        if operation == "publish-layer-version":
            raw = Path(args[-1].removeprefix("fileb://")).read_bytes()
            arn = f"arn:{self.partition}:lambda:{fleet.REGION}:{ACCOUNT}:layer:{deploy.LAYER}:{len(self.layers) + 1}"
            self.layers[arn] = base64.b64encode(hashlib.sha256(raw).digest()).decode()
            self.mutations.append("publish")
            return {"LayerVersionArn": arn}
        if operation == "get-layer-version-by-arn":
            arn = params["Arn"]
            return {
                "LayerVersionArn": arn,
                "CompatibleRuntimes": ["python3.13"],
                "CompatibleArchitectures": ["x86_64"],
                "Content": {"CodeSha256": self.layers[arn]},
            }
        self.fail(f"unexpected {service} {operation}")

    def cloudformation(self, command, **_):
        self.assertEqual(command[:5], ["aws", "--region", fleet.REGION, "cloudformation", "deploy"])
        name = command[command.index("--stack-name") + 1]
        params = dict(p.split("=", 1) for p in command if isinstance(p, str) and "=" in p)
        self.assertEqual(params["Function"], name)
        self.assertEqual(params["Subnet"], SUBNET)
        self.assertEqual(params["Vpc"], VPC)
        if self.fault == "partial" and name.endswith("-2"):
            raise subprocess.CalledProcessError(1, "deployment")
        self.stacks[name] = (params["DriverLayer"], int(params["MemoryMB"]))
        self.mutations.append(name)

    def test_preview_growth_retry_and_idempotence(self):
        for count in (1, 2, 4):
            with patch.dict(os.environ, CRUSH_SOURCES=str(count)):
                before = len(self.stacks)
                result = pool.reconcile(self.archive)
                self.assertEqual(result["changes"], count - before)
                self.assertEqual(self.mutations, [])
                self.assertEqual(pool.reconcile(self.archive, apply=True)["action"], "applied")
                self.assertEqual(len(self.layers), 1)
                self.assertEqual(len(self.stacks), count)
                self.mutations.clear()
                self.assertEqual(pool.reconcile(self.archive, apply=True)["action"], "unchanged")
                status = pool.reconcile()
                self.assertEqual(status["sources"], count)
                self.assertTrue(status["idle"])
                self.assertNotIn(ACCOUNT, json.dumps(status))
                self.assertEqual(self.mutations, [])
        with patch.dict(os.environ, CRUSH_MEMORY_MB="2048"):
            self.assertFalse(pool.reconcile()["memory_matches_config"])
            self.assertFalse(pool.reconcile(self.archive, apply=True)["new_layer"])
            self.assertEqual(pool.reconcile()["memory_mb"], 2048)
            self.assertNotIn("publish", self.mutations)

    def test_partial_deploy_converges(self):
        self.fault = "partial"
        with self.assertRaises(subprocess.CalledProcessError):
            pool.reconcile(self.archive, apply=True)
        self.fault = None
        self.assertEqual(len(self.stacks), 1)
        self.assertEqual(pool.reconcile(self.archive, apply=True)["changes"], 3)
        self.assertEqual(self.mutations.count("publish"), 1)
        self.assertEqual(len(self.stacks), 4)

    def test_abort_before_publishing_or_changing_any_stack(self):
        pool.reconcile(self.archive, apply=True)
        self.mutations.clear()
        self.native.write_bytes(elf() + b"version two")
        new = self.archive.with_name("next.zip")
        deploy.package_layer(self.native, new)
        for fault in ("account", "zone", "busy", "network", "tag", "egress"):
            self.fault = fault
            with self.subTest(fault=fault), self.assertRaises(ValueError):
                pool.reconcile(new, apply=True)
            self.assertEqual(self.mutations, [])
        self.fault = None
        layer, memory = self.stacks[deploy.STACK]
        self.stacks[deploy.STACK] = (layer.replace(ACCOUNT, "1" * 12), memory)
        with self.assertRaisesRegex(ValueError, "unexpected layer"):
            pool.reconcile(new, apply=True)
        self.assertEqual(self.mutations, [])
        self.stacks[deploy.STACK] = (layer, memory)
        self.assertEqual(pool.reconcile(new, apply=True)["layer_version"], 2)
        self.assertEqual(self.mutations.count("publish"), 1)

    def test_trial_selection_rejects_foreign_or_drifted_single_worker(self):
        pool.reconcile(self.archive, apply=True)
        host, _ = pool.target()
        sources, expected = deploy.sources_for(host, 1)
        self.assertEqual(len(sources), 1)
        self.assertEqual(expected, self.stacks[deploy.STACK])
        arn, _ = expected
        self.mutations.clear()
        for bad in (
            arn.replace(ACCOUNT, "1" * 12),
            arn.replace(REGION, "us-west-2"),
            arn.replace(deploy.LAYER, "other"),
            arn.replace("arn:aws:", "arn:aws-cn:"),
        ):
            self.stacks[deploy.STACK] = (bad, 4096)
            with self.assertRaisesRegex(ValueError, "unexpected layer"):
                deploy.sources_for(host, 1)
        self.stacks[deploy.STACK] = (arn, 2048)
        with self.assertRaisesRegex(ValueError, "memory"):
            deploy.sources_for(host, 1)
        with (
            patch.object(elastic, "request") as writes,
            self.assertRaisesRegex(ValueError, "changed before access"),
            elastic.access(sources[0], host, "trial", expected),
        ):
            self.fail("drifted worker gained access")
        writes.assert_not_called()
        self.assertEqual(self.mutations, [])

    def test_reserved_suffix_and_completed_rollback(self):
        pool.reconcile(self.archive, apply=True)
        self.mutations.clear()
        for suffix in ("-2", "-3", "-4"):
            with (
                patch.object(deploy, "STACK", deploy.STACK + suffix),
                self.assertRaisesRegex(ValueError, "reserved"),
            ):
                pool.reconcile(self.archive, apply=True)
        for state in ("ROLLBACK_COMPLETE", "UPDATE_ROLLBACK_FAILED", "UPDATE_ROLLBACK_IN_PROGRESS"):
            self.stack_status = state
            with self.assertRaisesRegex(ValueError, "not ready"):
                pool.reconcile(self.archive, apply=True)
        self.assertEqual(self.mutations, [])
        self.stack_status = "UPDATE_ROLLBACK_COMPLETE"
        with patch.dict(os.environ, CRUSH_MEMORY_MB="2048"):
            self.assertEqual(pool.reconcile(self.archive, apply=True)["changes"], 4)
            self.assertTrue(pool.reconcile()["memory_matches_config"])

    def test_verified_partition_used_on_first_apply(self):
        self.partition = "aws-us-gov"
        with (
            patch.object(fleet, "REGION", "us-gov-west-1"),
            patch.object(deploy, "REGION", "us-gov-west-1"),
        ):
            self.assertEqual(pool.reconcile(self.archive, apply=True)["action"], "applied")
            self.assertTrue(
                next(iter(self.layers)).startswith("arn:aws-us-gov:lambda:us-gov-west-1:")
            )
            self.assertEqual(pool.reconcile(self.archive, apply=True)["action"], "unchanged")
            host, _ = pool.target()
            self.assertEqual(len(deploy.sources_for(host, 4)[0]), 4)
        self.assertEqual(self.mutations.count("publish"), 1)

    def test_wake_is_explicit_and_waits_for_inactive_sources(self):
        pool.reconcile(self.archive, apply=True)
        self.mutations.clear()
        self.inactive.update(deploy.names(2))

        def reactivate(function, path, event):
            self.assertEqual(event, {})
            self.inactive.remove(function)
            self.pending.add(function)
            raise subprocess.CalledProcessError(1, "invoke", stderr="ResourceNotReadyException")

        with (
            patch.object(pool.control, "invoke", side_effect=reactivate) as invoke,
            patch.object(pool.time, "sleep") as pause,
        ):
            status = pool.reconcile()
            self.assertFalse(status["ready"])
            self.assertEqual(status["inactive_sources"], 2)
            self.assertEqual(pool.reconcile(self.archive)["action"], "unchanged")
            host, _ = pool.target()
            with self.assertRaisesRegex(ValueError, "wake"):
                deploy.sources_for(host, 4)
            with (
                patch.dict(os.environ, CRUSH_MEMORY_MB="2048"),
                self.assertRaisesRegex(ValueError, "wake"),
            ):
                pool.reconcile(self.archive, apply=True)
            invoke.assert_not_called()
            self.assertEqual(self.mutations, [])
            self.assertEqual(pool.wake()["reactivated"], 2)
            self.assertEqual(pause.call_count, 2)
            self.assertTrue(pool.reconcile()["ready"])
            self.assertEqual(pool.wake()["reactivated"], 0)
            self.assertEqual(invoke.call_count, 2)

    def test_wake_refuses_bad_dependencies_and_times_out(self):
        pool.reconcile(self.archive, apply=True)
        self.inactive.add(deploy.STACK)
        self.fault = "busy"
        with (
            patch.object(pool.control, "invoke") as invoke,
            self.assertRaisesRegex(ValueError, "active trial"),
        ):
            pool.wake()
        invoke.assert_not_called()
        self.fault = None
        with (
            patch.object(
                pool.control,
                "invoke",
                side_effect=subprocess.CalledProcessError(1, "invoke", stderr="AccessDenied"),
            ),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            pool.wake()
        with (
            patch.object(pool.control, "invoke"),
            patch.object(pool.time, "monotonic", side_effect=[1, 182]),
            self.assertRaisesRegex(ValueError, "timed out"),
        ):
            pool.wake()

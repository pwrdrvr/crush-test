"""Build a private, idle-at-rest Lambda worker using the native driver."""

import base64
import hashlib
import io
import os
import re
import stat
import struct
import subprocess
import tarfile
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import NamedTuple

from . import fleet
from .control import request
from .fleet import REGION, require

STACK = os.environ.get("CRUSH_STACK", "crush-test-driver-v2")
LAYER = os.environ.get("CRUSH_LAYER", "crush-test-http-driver")
HERE = Path(__file__).resolve().parent


def compile_layer(state, driver):
    archive = state / "driver.zip"
    native = state / "crush-driver"
    # Keep the Linux comparison executables and the frozen source tree intact.
    package = state / "worker-src.tar.gz"
    with tarfile.open(package, "w:gz") as files:
        for name in ["Cargo.toml", "Cargo.lock", "src", "profiles"]:
            files.add(HERE.parent / name, arcname=name)
    driver.push(package, "worker-src.tar.gz")
    command = """set -eu
mkdir -p crush-worker
tar xzf worker-src.tar.gz -C crush-worker
cd crush-worker
export CARGO_TARGET_DIR="$HOME/crush/target"
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add x86_64-unknown-linux-musl
cargo build --locked --release --target x86_64-unknown-linux-musl
file "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/crush-driver"
"""
    with (state / "musl.log").open("w") as f:
        driver.shell(command, stdout=f, stderr=subprocess.STDOUT, timeout=270)
    key = "crush/target/x86_64-unknown-linux-musl/release/crush-driver"
    checksum = driver.call("sha256sum " + key).split()[0]
    driver.pull(key, native, checksum)
    native.chmod(0o755)
    package_layer(native, archive)
    return archive


BINARY = "python/crush-driver"
RUNTIME = "python/crush_runtime.py"
LIMIT = 32 * 1024 * 1024


def check_native(data):
    # Reject macOS, ARM and dynamically linked builds before publishing a layer.
    require(
        64 <= len(data) <= LIMIT
        and data[:7] == b"\x7fELF\x02\x01\x01"
        and struct.unpack_from("<H", data, 16)[0] in (2, 3)
        and struct.unpack_from("<H", data, 18)[0] == 62,
        "expected an x86-64 Linux ELF executable",
    )
    offset = struct.unpack_from("<Q", data, 32)[0]
    stride, count = struct.unpack_from("<HH", data, 54)
    require(
        stride == 56 and count and 64 <= offset <= len(data) - stride * count,
        "invalid ELF program headers",
    )
    types = [struct.unpack_from("<I", data, offset + i * stride)[0] for i in range(count)]
    require(1 in types and 3 not in types, "use a static musl executable")


def package_layer(native, archive):
    require(native.stat().st_size <= LIMIT, "binary too large")
    data = native.read_bytes()
    check_native(data)
    with zipfile.ZipFile(archive, "x") as z:
        for name, payload, mode in [
            (BINARY, data, 0o755),
            (RUNTIME, (HERE / "handler.py").read_bytes(), 0o644),
        ]:
            entry = zipfile.ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = (stat.S_IFREG | mode) << 16
            z.writestr(entry, payload, compress_type=zipfile.ZIP_DEFLATED)


def check_archive(archive):
    require(archive.stat().st_size <= LIMIT, "archive too large")
    raw = archive.read_bytes()
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        require(sorted(z.namelist()) == [BINARY, RUNTIME], "unexpected layer files")
        for name, mode in ((BINARY, 0o755), (RUNTIME, 0o644)):
            entry = z.getinfo(name)
            require(
                entry.file_size <= LIMIT and entry.external_attr >> 16 == stat.S_IFREG | mode,
                "invalid layer file size or permissions",
            )
        native = z.read(BINARY)
        check_native(native)
        require(z.read(RUNTIME) == (HERE / "handler.py").read_bytes(), "layer handler mismatch")
    return raw, hashlib.sha256(native).hexdigest()


def names(sources):
    """Distinct SG/subnet combinations discourage sharing the same Hyperplane ENI."""
    require(1 <= sources <= 4, "source pool size")
    require(not re.search(r"-[234]$", STACK), "reserved source stack suffix")
    return [STACK if i == 1 else f"{STACK}-{i}" for i in range(1, sources + 1)]


def install(host, layer, stack, memory_mb=4096):
    require(stack in names(4), "unexpected stack")
    previous = inspect_worker(host, stack, optional=True)
    if previous:
        require(previous.state == "Active", "run pool wake before an update")
        check_layer_name(layer_prefix(*fleet.identity()), previous.signature[0])
    subprocess.run(
        [
            "aws",
            "--region",
            REGION,
            "cloudformation",
            "deploy",
            "--stack-name",
            stack,
            "--template-file",
            HERE / "elastic.yaml",
            "--parameter-overrides",
            "Vpc=" + host["vpc"],
            "Subnet=" + host["subnet"],
            "DriverLayer=" + layer,
            "MemoryMB=" + str(memory_mb),
            "Function=" + stack,
            "--capabilities",
            "CAPABILITY_IAM",
            "--no-fail-on-empty-changeset",
            "--tags",
            "Project=crush-test",
        ],
        check=True,
        timeout=600,
    )
    info = outputs(stack)
    idle(info)
    return info


class Worker(NamedTuple):
    info: dict
    signature: tuple[str, int]
    state: str


def layer_prefix(owner, partition):
    return f"arn:{partition}:lambda:{fleet.REGION}:{owner}:layer:{LAYER}:"


def check_layer_name(prefix, arn):
    require(
        arn.startswith(prefix) and re.fullmatch(r"[1-9][0-9]*", arn[len(prefix) :]),
        "unexpected layer account, region or name",
    )


def layer_digest(prefix, arn):
    check_layer_name(prefix, arn)
    version = request("lambda", "get-layer-version-by-arn", Arn=arn)
    require(
        version["LayerVersionArn"] == arn
        and "x86_64" in version["CompatibleArchitectures"]
        and "python3.13" in version["CompatibleRuntimes"],
        "unexpected layer identity or runtime",
    )
    return base64.b64decode(version["Content"]["CodeSha256"], validate=True).hex()


def signature(fn):
    require(len(fn.get("Layers", [])) == 1, "unexpected function layers")
    return fn["Layers"][0]["Arn"], fn["MemorySize"]


def inspect_worker(host, stack, *, optional=False):
    try:
        info = outputs(stack)
    except subprocess.CalledProcessError as exc:
        if optional and "ValidationError" in exc.stderr and "does not exist" in exc.stderr:
            return None
        raise
    fn = idle(info)
    vpc = fn["VpcConfig"]
    require(
        vpc["SubnetIds"] == [host["subnet"]]
        and vpc["VpcId"] == host["vpc"]
        and vpc["SecurityGroupIds"] == [info["WorkerGroup"]],
        "worker network mismatch",
    )
    return Worker(info, signature(fn), fn["State"])


def pool(host, sources, optional=False):
    with ThreadPoolExecutor(max_workers=4) as workers:
        results = list(
            workers.map(
                lambda stack: inspect_worker(host, stack, optional=optional), names(sources)
            )
        )
    present = [worker for worker in results if worker is not None]
    require(
        len({w.info["WorkerGroup"] for w in present}) == len(present), "duplicate worker groups"
    )
    if not optional:
        require(len({w.signature for w in present}) == 1, "different driver versions")
    return results


def sources_for(host, sources):
    workers = pool(host, sources)
    require(all(w.state == "Active" for w in workers), "inactive worker, run pool wake")
    expected = workers[0].signature
    require(expected[1] == int(os.environ.get("CRUSH_MEMORY_MB", "4096")), "wrong worker memory")
    layer_digest(layer_prefix(*fleet.identity()), expected[0])
    return [w.info for w in workers], expected


def outputs(name=STACK):
    require(name in names(4), "unexpected stack")
    stack = request("cloudformation", "describe-stacks", StackName=name)["Stacks"][0]
    require(
        stack["StackStatus"] in ("CREATE_COMPLETE", "UPDATE_COMPLETE", "UPDATE_ROLLBACK_COMPLETE"),
        "stack not ready",
    )
    require({"Key": "Project", "Value": "crush-test"} in stack["Tags"], "wrong owner")
    info = {kv["OutputKey"]: kv["OutputValue"] for kv in stack["Outputs"]}
    require(info["Function"] == name, "wrong function")
    return info


def config(info):
    return request("lambda", "get-function-configuration", FunctionName=info["Function"])


def idle(info):
    fn = config(info)
    require(
        fn["State"] in ("Active", "Inactive")
        and fn["LastUpdateStatus"] == "Successful"
        and fn["Environment"] == {"Variables": {"CRUSH_TRIAL": "", "CRUSH_TARGET": ""}},
        "worker updating, unavailable, or in an active trial",
    )
    require(
        fn["FunctionName"] == info["Function"]
        and fn["Runtime"] == "python3.13"
        and fn["Handler"] == "index.handler"
        and fn["Architectures"] == ["x86_64"]
        and fn["Timeout"] == 100,
        "unexpected worker runtime",
    )
    sg = request("ec2", "describe-security-groups", GroupIds=[info["WorkerGroup"]])[
        "SecurityGroups"
    ][0]
    rules = sg["IpPermissionsEgress"]
    require(
        not sg["IpPermissions"]
        and len(rules) == 1
        and rules[0]["IpProtocol"] == "tcp"
        and not rules[0]["Ipv6Ranges"]
        and not rules[0]["PrefixListIds"]
        and rules[0]["IpRanges"] == [{"CidrIp": "127.0.0.1/32"}]
        and rules[0]["FromPort"] == 1
        and rules[0]["ToPort"] == 1
        and not rules[0]["UserIdGroupPairs"],
        "unexpected access",
    )
    return fn

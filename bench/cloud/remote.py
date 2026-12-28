"""Short-lived EC2 Instance Connect key over SSM. No public SSH rule."""

import contextlib
import hashlib
import json
import os
import shlex
import subprocess
import tempfile
import time
from pathlib import Path

from unslow.stage import stage

from .fleet import REGION, aws, parallel, require, run, write_json


def host_key(instance):
    cmd = aws(
        "ssm",
        "send-command",
        "--document-name",
        "AWS-RunShellScript",
        "--instance-ids",
        instance,
        "--parameters",
        json.dumps({"commands": ["cat /etc/ssh/ssh_host_ed25519_key.pub"]}),
    )["Command"]["CommandId"]
    for _ in range(24):
        try:
            res = aws(
                "ssm", "get-command-invocation", "--command-id", cmd, "--instance-id", instance
            )
        except subprocess.CalledProcessError as exc:
            if "InvocationDoesNotExist" not in exc.stderr:
                raise
        else:
            if res["Status"] == "Success":
                key = res["StandardOutputContent"].split()
                require(key[0] == "ssh-ed25519" and len(key) > 1, "expected ed25519 host key")
                return " ".join(key[:2])
            require(res["Status"] in ("InProgress", "Pending", "Delayed"), "host key lookup failed")
        time.sleep(1)
    raise TimeoutError("could not pin host key")


class Remote:
    def __init__(self, role, host, tmp):
        self.instance = host["id"]
        self.role = role
        self.dest = "ubuntu@" + self.instance
        self.socket = str(tmp / role)
        key = tmp / (role + ".key")
        known = tmp / (role + ".hosts")
        known.write_text(f"{self.instance} {host_key(self.instance)}\n")
        run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key)
        result = aws(
            "ec2-instance-connect",
            "send-ssh-public-key",
            "--instance-id",
            self.instance,
            "--availability-zone",
            host["az"],
            "--instance-os-user",
            "ubuntu",
            "--ssh-public-key",
            Path(str(key) + ".pub").read_text().strip(),
        )
        require(result["Success"], "Instance Connect")
        proxy = f"aws ssm start-session --region {REGION} --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p"
        master = [
            "ssh",
            "-F",
            "/dev/null",
            "-S",
            self.socket,
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "UserKnownHostsFile=" + str(known),
            "-o",
            "IdentitiesOnly=yes",
            "-i",
            str(key),
            "-o",
            "BatchMode=yes",
            "-o",
            "ProxyCommand=" + proxy,
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ConnectTimeout=30",
            "-M",
            "-N",
            "-f",
            self.dest,
        ]
        # Capture over ordinary files so detached master and plugin cannot keep pipes open.
        with (tmp / (role + ".ssh")).open("w+") as log:
            ok = subprocess.run(master, stdout=log, stderr=log, timeout=60, check=False)
            log.seek(0)
            require(ok.returncode == 0, log.read()[-900:])
        self.cmd = [
            "ssh",
            "-F",
            "/dev/null",
            "-S",
            self.socket,
            "-o",
            "ProxyCommand=false",
            self.dest,
        ]

    def close(self):
        subprocess.run(
            ["ssh", "-F", "/dev/null", "-S", self.socket, "-O", "exit", self.dest],
            capture_output=True,
            check=False,
            timeout=12,
        )

    def shell(self, cmd, **kw):
        return subprocess.run([*self.cmd, cmd], check=True, **kw)

    def call(self, cmd):
        return self.shell(cmd, capture_output=True, text=True, timeout=60).stdout.strip()

    def push(self, src, dst):
        with src.open("rb") as f:
            self.shell("cat > " + shlex.quote(dst), stdin=f, timeout=150)

    def pull(self, src, dst, digest):
        require(not dst.exists(), "duplicate local file")
        tmp = dst.with_suffix(dst.suffix + ".part")
        with tmp.open("wb") as f:
            self.shell("cat " + shlex.quote(src), stdout=f, timeout=240)
            f.flush()
            os.fsync(f.fileno())
        with tmp.open("rb") as f:
            require(hashlib.file_digest(f, "sha256").hexdigest() == digest, "bad transfer")
        tmp.replace(dst)
        fd = os.open(dst.parent, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def agent(self, extended=False):
        program = "cloud/extended.py" if extended else "cloud/guest.py"
        return subprocess.Popen(
            [*self.cmd, "cd crush && timeout 3150 python3 -u " + program + " " + self.role],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            bufsize=-1,
        )


@contextlib.contextmanager
def sessions(hosts):
    with (
        tempfile.TemporaryDirectory(dir="/tmp", prefix="ct-") as d,
        contextlib.ExitStack() as stack,
    ):

        def connect(role):
            remote = Remote(role, hosts[role], Path(d))
            stack.callback(remote.close)
            return remote

        yield parallel(connect)


def mount_bundle(root, remotes):
    bundle = root / "bundle.tar.gz"
    expected = hashlib.sha256(bundle.read_bytes()).hexdigest()

    # Build both components on the driver and copy the same server binary to the SUT.
    def deploy(role):
        r = remotes[role]
        r.push(bundle, "bundle.tar.gz")
        r.shell(
            "set -eu; echo '"
            + expected
            + "  bundle.tar.gz' | sha256sum --check; mkdir -p crush; tar -xzf bundle.tar.gz -C crush; "
            "cd crush; mkdir -p unslow/experiments/http/target/release",
            timeout=30,
        )

    parallel(deploy)


HTTP = "crush/unslow/experiments/http/target/release/unslow-http"
DRIVER = "crush/target/release/crush-driver"


def freeze(root, driver):
    """Archive the exact binaries used, without trusting a compiler on the next pair."""
    from .fleet import load

    build = load(root / "build.json")
    if not (root / "driver-linux").exists():
        driver.pull(DRIVER, root / "driver-linux", build["driver_hash"])
    names = [
        "driver-linux",
        "unslow-http",
        "adapter.patch",
        "bundle.tar.gz",
        "sources.json",
        "build.log",
        "build.json",
    ]
    hashes = {k: hashlib.sha256((root / k).read_bytes()).hexdigest() for k in names}
    require(
        hashes["driver-linux"] == build["driver_hash"]
        and hashes["unslow-http"] == build["server_hash"],
        "unexpected build",
    )
    write_json(root / "frozen.json", hashes)


def check_archive(archive):
    """Validate all inputs before renting a guest, and again when copying."""
    from .fleet import load

    hashes = load(archive / "frozen.json")
    build = load(archive / "build.json")
    require(
        set(hashes)
        == {
            "driver-linux",
            "unslow-http",
            "adapter.patch",
            "bundle.tar.gz",
            "sources.json",
            "build.log",
            "build.json",
        },
        "incomplete archive",
    )
    for name, digest in hashes.items():
        require(
            hashlib.sha256((archive / name).read_bytes()).hexdigest() == digest, "archive changed"
        )
    require(
        hashes["driver-linux"] == build["driver_hash"]
        and hashes["unslow-http"] == build["server_hash"],
        "unexpected executable",
    )
    return hashes, build


def reuse(root, remotes, archive):
    """Restage a trusted earlier build. No compilation or package downloads."""
    import shutil

    hashes, build = check_archive(archive)
    for name, digest in hashes.items():
        require(not (root / name).exists(), "use empty build directory")
        shutil.copyfile(archive / name, root / name)
        require(hashlib.sha256((root / name).read_bytes()).hexdigest() == digest, "archive changed")
    mount_bundle(root, remotes)

    def install(role):
        guest = remotes[role]
        guest.push(root / "unslow-http", HTTP)
        guest.shell("chmod 755 " + HTTP)
        require(guest.call("sha256sum " + HTTP).split()[0] == build["server_hash"], "web mismatch")
        if role == "driver":
            guest.shell("mkdir -p crush/target/release")
            guest.push(root / "driver-linux", DRIVER)
            guest.shell("chmod 755 " + DRIVER)
            require(
                guest.call("sha256sum " + DRIVER).split()[0] == build["driver_hash"],
                "driver mismatch",
            )

    parallel(install)
    write_json(root / "frozen.json", hashes)
    print("Verified the same driver and service executables on the new pair")


def prepare(root, remotes, source=None):
    if source is not None:
        stage(source, root)
    mount_bundle(root, remotes)
    driver, server = remotes["driver"], remotes["server"]
    print("Compiling the pinned Unslow fixture and native driver", flush=True)
    command = """set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd crush
rustc -Vv
cargo build --release --locked --manifest-path unslow/experiments/http/Cargo.toml &
app=$!
cargo build --release --locked --jobs 6
cargo test --release --locked --jobs 4
wait "$app"
sha256sum target/release/crush-driver unslow/experiments/http/target/release/unslow-http
"""
    with (root / "build.log").open("w") as f:
        driver.shell(command, stdout=f, stderr=subprocess.STDOUT, timeout=420)
    binary = "crush/unslow/experiments/http/target/release/unslow-http"
    digest = driver.call("sha256sum " + binary).split()[0]
    driver.pull(binary, root / "unslow-http", digest)
    server.push(root / "unslow-http", binary)
    server.shell("chmod 755 " + binary)
    require(server.call("sha256sum " + binary).split()[0] == digest, "binary mismatch")
    driver_hash = driver.call("sha256sum crush/target/release/crush-driver").split()[0]
    write_json(root / "build.json", {"driver_hash": driver_hash, "server_hash": digest})
    freeze(root, driver)
    print("Matching application hashes on both guests", flush=True)

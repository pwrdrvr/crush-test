"""Build and install the CLI for one user. This never contacts AWS."""

import argparse
import hashlib
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
MARKER = "#!/bin/sh\n# Managed by Crush Test install.py\n"
# No recursive copy of a working tree. A state directory can contain trial tokens or raw data.
PAYLOAD = [
    "Cargo.toml",
    "Cargo.lock",
    "README.md",
    "GUIDE.md",
    "explore.html",
    "backlog.py",
    "capacity.py",
    "cli.py",
    "deadlines.py",
    "elastic.py",
    "evidence.py",
    "experiment.py",
    "history.py",
    "inspect_run.py",
    "lane_spread.py",
    "lease_report.py",
    "plot_lanes.py",
    "plot_queue.py",
    "plot_rates.py",
    "pool.py",
    "render.py",
    "repeats.py",
    "report.py",
    "stability.py",
    "suite.py",
    "transport_probe.py",
    "verify_results.py",
    "worker_report.py",
    "cloud/__init__.py",
    "cloud/checkpoint.py",
    "cloud/control.py",
    "cloud/deploy.py",
    "cloud/elastic.yaml",
    "cloud/fleet.py",
    "cloud/guest.py",
    "cloud/handler.py",
    "cloud/remote.py",
    "unslow/__init__.py",
    "unslow/plan.py",
    "unslow/stage.py",
    "src/arrivals.rs",
    "src/diagnose.rs",
    "src/http.rs",
    "src/main.rs",
    "src/plan.rs",
    "src/trace.rs",
    "profiles/steady.json",
    "profiles/burst.json",
    "profiles/capacity.json",
    "target/release/crush-driver",
]


def release_id(folder):
    digest = hashlib.sha256()
    for name in PAYLOAD:
        path = folder / name
        if path.is_symlink() or not path.is_file():
            raise ValueError("missing or linked release file " + name)
        digest.update(name.encode() + b"\0" + hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()[:20]


def managed(command):
    if not command.is_file():
        return False
    with command.open("rb") as f:
        return f.read(len(MARKER)) == MARKER.encode()


def install(prefix, command_name="crush-test"):
    if command_name not in ("crush-test", "crush-test-study"):
        raise ValueError("unexpected command name")
    bin_dir = prefix / "bin"
    releases = prefix / "share/crush-test/releases"
    command = bin_dir / command_name
    if command.is_symlink() or (command.exists() and not managed(command)):
        raise ValueError("refusing to overwrite an unrelated executable")
    bin_dir.mkdir(exist_ok=True, parents=True)
    releases.mkdir(exist_ok=True, parents=True)
    identity = release_id(ROOT)
    dest = releases / identity
    if not dest.exists():
        with tempfile.TemporaryDirectory(dir=releases) as directory:
            stage = Path(directory) / "new"
            for name in PAYLOAD:
                (stage / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / name, stage / name)
            (stage / "target/release/crush-driver").chmod(0o700)
            if release_id(stage) != identity:
                raise ValueError("source changed during install")
            stage.rename(dest)
    if dest.is_symlink() or release_id(dest) != identity:
        raise ValueError("installed files differ, move the damaged release and retry")
    # Keep the venv interpreter path (resolving a symlink would drop boto3).
    argv = [sys.executable, "-B", str(dest / "cli.py")]
    subprocess.run(
        [*argv, "check", dest / "profiles/steady.json"], check=True, stdout=subprocess.DEVNULL
    )
    with tempfile.TemporaryDirectory(dir=bin_dir) as directory:
        wrapper = Path(directory) / "crush-test"
        wrapper.write_text(MARKER + "exec " + shlex.join(argv) + ' "$@"\n')
        wrapper.chmod(0o700)
        wrapper.replace(command)
    return command


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, default=Path.home() / ".local")
    parser.add_argument("--offline", action="store_true", help="use cached Cargo dependencies")
    parser.add_argument(
        "--command",
        choices=("crush-test", "crush-test-study"),
        default="crush-test",
        help="use crush-test-study alongside the native client",
    )
    args = parser.parse_args()
    if sys.version_info < (3, 11):  # noqa: UP036 - the installer also runs on older systems.
        parser.error("Python 3.11+ required")
    subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "--locked",
            "--target-dir",
            "target",
            *(["--offline"] if args.offline else []),
        ],
        cwd=ROOT,
        check=True,
    )
    command = install(args.prefix.expanduser().resolve(), args.command)
    print(f"Installed {command}", flush=True)
    subprocess.run([command, "--version"], check=True)


if __name__ == "__main__":
    main()

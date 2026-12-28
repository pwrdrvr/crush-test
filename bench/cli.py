"""One entry point for the native driver and the Python controllers."""

import argparse
import importlib.util
import json
import math
import os
import re
import shutil
import stat
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent
NATIVE = {
    "check": "PLAN",
    "replay": "PLAN TRACE",
    "diagnose": "PLAN TRACE",
    "csv": "PLAN TRACE [all|drops|deadlines|tail|exceptions]",
}
SCRIPTS = {
    "suite": "suite.py",
    "fleet": "cloud/fleet.py",
    "experiment": "experiment.py",
    "elastic": "elastic.py",
    "pool": "pool.py",
    "report": "report.py",
    "verify": "verify_results.py",
    "lease-report": "lease_report.py",
    "worker-report": "worker_report.py",
    "inspect": "inspect_run.py",
    "deadlines": "deadlines.py",
}
HELP = """Offline
  doctor                             List local configs and check prerequisites offline
  profile steady|burst|capacity      Print an example plan as JSON
  check PLAN                         Validate and hash a plan
  replay|diagnose|csv PLAN TRACE     Verify a trace and print metrics or individual arrivals
  plan PANEL ... [--s3]              Estimate a study, e.g. plan quick
  report OUT STATE ... --audit       Replay a study from original checkpoints
  verify EXPORT                      Verify a published report
  lease-report, worker-report        Analyze Tokio leases or Lambda results
  inspect, deadlines                 Inspect checkpoints or evaluate deadline sensitivity
  docs [reference]                   Deployment guide or detailed measurement protocol

Cloud (prefix with --config NAME or --config PATH.toml)
  pool package --binary FILE --out ZIP   Prepare a static Linux layer offline
  pool status                            Verify a deployed, idle pool (read-only)
  pool wake                              Reactivate inactive workers without a trial
  pool deploy ZIP [--apply]              Compare or install the pool, no guests needed
  suite STATE PANEL ...                  Run an Unslow study on a reserved guest pair
  fleet, experiment, elastic              Manage a pair, a panel, or private bursts

Run crush-test COMMAND --help for arguments. No cloud access is needed for plan or docs.
"""
# Only these settings may cross the config boundary. Never load shell commands or credentials.
SETTINGS = {
    "profile": r"[a-zA-Z0-9_][a-zA-Z0-9_.@+/-]*",
    "account_id": r"[0-9]{12}",
    "region": r"[a-z]{2}(-[a-z]+)+-[0-9]+",
    "zone": r"[a-z]{2}(-[a-z]+)+-[0-9]+[a-z]",
    "subnet": r"subnet-(?:[0-9a-f]{8}|[0-9a-f]{17})",
    "vpc": r"vpc-(?:[0-9a-f]{8}|[0-9a-f]{17})",
    "stack": r"[a-zA-Z][a-zA-Z0-9-]{0,61}",
    "layer": r"[a-zA-Z0-9_-]{1,64}",
    "launcher": r"/[^\x00\r\n]+",
    "fleet": r"[a-zA-Z0-9][a-zA-Z0-9_.-]*",
    "slot_pool": r"[a-zA-Z0-9][a-zA-Z0-9_./:-]*",
}
REQUIRED = {"profile", "account_id", "region", "zone", "vpc", "subnet"}


def configuration(name):
    if re.fullmatch(r"[a-zA-Z0-9_-]+", name):
        path = Path.home() / ".config" / "crush-test" / (name + ".toml")
    else:
        path = Path(name).expanduser()
    mode = path.lstat()
    if not stat.S_ISREG(mode.st_mode) or mode.st_mode & 0o077 or mode.st_uid != os.getuid():
        raise ValueError("use an owner-only regular config file (chmod 600)")
    with path.open("rb") as stream:
        cfg = tomllib.load(stream)
    if cfg.keys() - SETTINGS.keys() - {"sources", "memory_mb", "pair_reserve_usd"}:
        raise ValueError("unknown config key, see crush-test docs")
    if missing := REQUIRED - cfg.keys():
        raise ValueError("missing settings " + ", ".join(sorted(missing)))
    for key, pattern in SETTINGS.items():
        if key in cfg and (not isinstance(cfg[key], str) or not re.fullmatch(pattern, cfg[key])):
            raise ValueError("invalid setting " + key)
    if cfg["zone"][:-1] != cfg["region"]:
        raise ValueError("zone outside configured region")
    if type(cfg.get("sources", 1)) is not int or not 1 <= cfg.get("sources", 1) <= 4:
        raise ValueError("sources must be 1 through 4")
    if type(cfg.get("memory_mb", 4096)) is not int or cfg.get("memory_mb", 4096) not in (
        2048,
        4096,
    ):
        raise ValueError("memory_mb must be 2048 or 4096")
    reserve = cfg.get("pair_reserve_usd", 2.5)
    if type(reserve) not in (int, float) or not math.isfinite(reserve) or reserve < 2.5:
        raise ValueError("invalid pair reserve")
    if re.search(r"-[234]$", cfg.get("stack", "")):
        raise ValueError("stack suffixes -2, -3 and -4 are reserved for worker names")
    env = {
        "AWS_PROFILE": cfg.pop("profile"),
        "AWS_PAGER": "",
        "AWS_REGION": cfg["region"],
        "AWS_DEFAULT_REGION": cfg["region"],
    }
    env.update({"CRUSH_" + k.upper(): str(v) for k, v in cfg.items()})
    return env


def version():
    with (ROOT / "Cargo.toml").open("rb") as stream:
        package = tomllib.load(stream)["package"]
    build = ROOT.name if ROOT.parent.name == "releases" else "source"
    return f"crush-test {package['version']} ({build})"


def doctor(name):
    """No AWS calls, configuration values, instance names or credentials in diagnostics."""
    settings = configuration(name) if name else {}
    folder = Path.home() / ".config/crush-test"
    result = {
        "version": version(),
        "configs": sorted(
            p.stem
            for p in folder.glob("*.toml")
            if re.fullmatch(r"[a-zA-Z0-9_-]+", p.stem) and not p.is_symlink()
        ),
        "local_guide": (folder / "README.md").is_file(),
        "boto3": importlib.util.find_spec("boto3") is not None,
        "tools": {
            k: bool(shutil.which(k))
            for k in ("aws", "session-manager-plugin", "git", "ssh", "ssh-keygen")
        },
    }
    if name:
        launcher = Path(settings.get("CRUSH_LAUNCHER", ""))
        result["launcher_ready"] = bool(
            launcher.is_file()
            and os.access(launcher, os.X_OK)
            and settings.get("CRUSH_FLEET")
            and settings.get("CRUSH_SLOT_POOL")
        )
        result["configured_sources"] = int(settings.get("CRUSH_SOURCES", "1"))
    return result


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(
        prog="crush-test",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        description="Repeatable off-host HTTP experiments",
        epilog=HELP,
        allow_abbrev=False,
    )
    parser.add_argument("--version", action="version", version=version())
    parser.add_argument("--config", metavar="NAME", help="private config name or file path")
    parser.add_argument("command", nargs="?", metavar="COMMAND")
    parser.add_argument("args", nargs=argparse.REMAINDER, metavar="ARG")
    a = parser.parse_args()
    cmd, args = a.command, a.args
    if cmd in (None, "help"):
        parser.print_help()
        return
    if cmd == "doctor":
        if args:
            parser.error("usage: crush-test [--config NAME] doctor")
        try:
            print(json.dumps(doctor(a.config), indent=2))
        except (OSError, ValueError) as exc:
            parser.error(str(exc))
        return
    if cmd == "docs":
        if args not in ([], ["reference"]):
            parser.error("usage: crush-test docs [reference]")
        print((ROOT / ("README.md" if args else "GUIDE.md")).read_text(), end="")
        return
    if cmd == "profile":
        if len(args) != 1 or args[0] not in {"steady", "burst", "capacity"}:
            parser.error("usage: crush-test profile steady|burst|capacity")
        print((ROOT / "profiles" / (args[0] + ".json")).read_text(), end="")
        return
    if cmd in NATIVE:
        if not args or args[0] in {"-h", "--help"}:
            print(f"usage: crush-test {cmd} {NATIVE[cmd]}")
            return
        binary = ROOT / "target/release/crush-driver"
        os.execv(binary, [str(binary), cmd, *args])
    if cmd == "plan":
        if not args or args[0] in {"-h", "--help"}:
            print("usage: crush-test plan PANEL ... [--s3] [--reuse STATE] [--compare-lambda]")
            print("See crush-test docs reference for panels. This command never contacts AWS.")
            return
        cmd, args = "suite", ["unused", "--plan", *args]
    if cmd not in SCRIPTS:
        parser.error(f"unknown command {cmd!r}")
    # Standalone scripts accept explicit CRUSH_* variables. The installed CLI uses
    # exactly the named configuration, never leftover settings from another run.
    for key in list(os.environ):
        if key.startswith("CRUSH_"):
            del os.environ[key]
    if a.config:
        try:
            os.environ.update(configuration(a.config))
        except (ValueError, OSError) as exc:
            parser.error(str(exc))
    elif not any(arg in {"-h", "--help"} for arg in args):
        needs_config = (
            cmd == "fleet"
            or (cmd == "suite" and "--plan" not in args)
            or (cmd == "pool" and args and args[0] != "package")
            or (cmd == "experiment" and args and args[0] not in ("plan", "audit"))
            or (cmd == "elastic" and args and args[0] != "audit")
        )
        if needs_config:
            parser.error("use crush-test --config NAME before cloud commands")
    os.execv(sys.executable, [sys.executable, "-B", "-u", str(ROOT / SCRIPTS[cmd]), *args])


if __name__ == "__main__":
    main()

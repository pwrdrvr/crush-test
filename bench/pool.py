"""Package once per worker release. Inspect or deploy separately from any running study."""

import argparse
import base64
import hashlib
import json
import os
import re
import subprocess
import tempfile
import zipfile
from pathlib import Path

from cloud import deploy, fleet
from cloud.fleet import require


def target():
    """Resolve the explicitly configured network before reading or modifying any stack."""
    owner = fleet.account()
    host = {k: os.environ["CRUSH_" + k.upper()] for k in ("subnet", "vpc", "zone")}
    subnets = fleet.aws("ec2", "describe-subnets", "--subnet-ids", host["subnet"])["Subnets"]
    require(len(subnets) == 1, "missing subnet")
    s = subnets[0]
    require(
        s["OwnerId"] == owner
        and s["SubnetId"] == host["subnet"]
        and s["State"] == "available"
        and s["VpcId"] == host["vpc"]
        and s["AvailabilityZone"] == host["zone"],
        "subnet, account or zone mismatch",
    )
    return host, f"arn:aws:lambda:{fleet.REGION}:{owner}:layer:{deploy.LAYER}:"


def layer_digest(prefix, arn):
    require(
        arn.startswith(prefix) and re.fullmatch(r"[1-9][0-9]*", arn[len(prefix) :]),
        "unexpected layer account, region or name",
    )
    version = fleet.aws("lambda", "get-layer-version-by-arn", "--arn", arn)
    require(
        version["LayerVersionArn"] == arn
        and "x86_64" in version["CompatibleArchitectures"]
        and "python3.13" in version["CompatibleRuntimes"],
        "unexpected layer identity or runtime",
    )
    return base64.b64decode(version["Content"]["CodeSha256"], validate=True).hex()


def publish(raw, prefix, sha):
    # Pass exactly the bytes that were inspected. Keep the transient file owner-only.
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "driver.zip"
        path.write_bytes(raw)
        result = fleet.aws(
            "lambda",
            "publish-layer-version",
            "--layer-name",
            deploy.LAYER,
            "--compatible-runtimes",
            "python3.13",
            "--compatible-architectures",
            "x86_64",
            "--zip-file",
            "fileb://" + str(path),
        )
    arn = result["LayerVersionArn"]
    require(layer_digest(prefix, arn) == sha, "published layer differs from archive")
    return arn


def same_template(stack):
    data = fleet.aws(
        "cloudformation", "get-template", "--stack-name", stack, "--template-stage", "Original"
    )
    body = data["TemplateBody"]
    return (
        isinstance(body, str) and body.strip() == (deploy.HERE / "elastic.yaml").read_text().strip()
    )


def reconcile(archive=None, apply=False):
    """Read-only unless given both an inspected archive and an explicit apply flag."""
    require(archive or not apply, "apply requires an archive")
    if archive:
        raw, driver = deploy.check_archive(archive)
        sha = hashlib.sha256(raw).hexdigest()
    count = int(os.environ.get("CRUSH_SOURCES", "1"))
    memory = int(os.environ.get("CRUSH_MEMORY_MB", "4096"))
    host, prefix = target()
    # Check ownership, placement, idle grants and peer rules for every slot before publishing.
    workers = deploy.pool(host, count, optional=bool(archive))
    current = {row[1][0] for row in workers if row}
    digests = {arn: layer_digest(prefix, arn) for arn in sorted(current)}
    if not archive:
        arn, mb = workers[0][1]
        return {
            "sources": count,
            "idle": True,
            "memory_mb": mb,
            "memory_matches_config": mb == memory,
            "layer_version": int(arn[len(prefix) :]),
            "archive_sha256": digests[arn],
        }
    match = next((arn for arn, digest in digests.items() if digest == sha), None)
    changes = []
    for stack, row in zip(deploy.names(count), workers, strict=True):
        if not row or row[1] != (match, memory) or not same_template(stack):
            changes.append(stack)
    summary = {
        "sources": count,
        "archive_sha256": sha,
        "driver_sha256": driver,
        "memory_mb": memory,
        "changes": len(changes),
        "new_layer": not match,
    }
    if not changes:
        return summary | {"action": "unchanged", "layer_version": int(match[len(prefix) :])}
    if not apply:
        return summary | {"action": "preview"}
    layer = match or publish(raw, prefix, sha)
    # Reread each worker immediately before changing it. Retain completed stacks
    # on interruption. A retry reuses the matching immutable layer and converges.
    for stack in changes:
        deploy.install(host, layer, stack, memory)
    workers = deploy.pool(host, count)
    require(all(row[1] == (layer, memory) for row in workers), "deployment mismatch")
    return summary | {"action": "applied", "layer_version": int(layer[len(prefix) :])}


def main():
    parser = argparse.ArgumentParser(prog="crush-test pool", description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    package = commands.add_parser("package", help="create a layer locally, no AWS access")
    package.add_argument(
        "--binary", required=True, type=Path, help="static Linux x86-64 crush-driver"
    )
    package.add_argument("--out", required=True, type=Path, help="new .zip file")
    commands.add_parser("status", help="read-only placement, layer and idle checks")
    update = commands.add_parser("deploy", help="preview or apply an idle worker pool")
    update.add_argument("archive", type=Path, help="trusted driver.zip from pool package")
    update.add_argument("--apply", action="store_true", help="publish and deploy changes")
    args = parser.parse_args()
    try:
        if args.command == "package":
            deploy.package_layer(args.binary, args.out)
            raw, driver = deploy.check_archive(args.out)
            result = {"archive_sha256": hashlib.sha256(raw).hexdigest(), "driver_sha256": driver}
        elif args.command == "status":
            result = reconcile()
        else:
            result = reconcile(args.archive, args.apply)
        print(json.dumps(result, sort_keys=True))
    except subprocess.CalledProcessError as exc:
        # Some AWS errors contain account IDs, resource names or signed URLs.
        if "SSO session" in (exc.stderr or ""):
            parser.error(
                "AWS SSO session expired. Sign in with aws sso login for the configured profile."
            )
        parser.error(
            f"AWS command failed (exit {exc.returncode}). Check profile, access and stack status."
        )
    except (OSError, ValueError, zipfile.BadZipFile) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    os.umask(0o077)
    main()

"""Optional short-lived regional checkpoint. Keep AWS credentials on the controller."""

import base64
import hashlib
import json
import os
import re
import shlex
import time
import uuid

from .fleet import REGION, load, require, write_json

# Pass a one-file signed PUT on stdin only. No shell expansion or command logging.
PUT = """import json,sys,urllib.request
cfg=json.load(sys.stdin)
with open(cfg['path'],'rb') as f:
    req=urllib.request.Request(cfg['url'],data=f,method='PUT',headers=cfg['headers'])
    try:
        with urllib.request.urlopen(req,timeout=60) as r:
            if r.status != 200: sys.exit(2)
    except urllib.error.HTTPError as e:
        import xml.etree.ElementTree as xml
        print(e.code,xml.fromstring(e.read()).findtext('Code'),file=sys.stderr)
        sys.exit(3)
    except Exception as e:
        print(type(e).__name__,file=sys.stderr)
        sys.exit(3)
"""


class Bucket:
    def __init__(self, folder):
        import boto3
        from botocore.config import Config

        self.owner = os.environ["CRUSH_ACCOUNT_ID"]
        session = boto3.session.Session(region_name=REGION)
        require(
            session.client("sts").get_caller_identity()["Account"] == self.owner, "bucket owner"
        )
        self.client = session.client(
            "s3",
            endpoint_url=f"https://s3.{REGION}.amazonaws.com",
            config=Config(
                signature_version="s3v4",
                s3={"addressing_style": "virtual"},
                retries={"max_attempts": 2},
                read_timeout=60,
            ),
        )
        self.name = "crush-checkpoint-" + uuid.uuid4().hex
        self.log = folder / "storage.json"
        self.created = False

    def __enter__(self):
        write_json(self.log, {"bucket": self.name, "closed": False})
        self.client.create_bucket(
            Bucket=self.name,
            **(
                {}
                if REGION == "us-east-1"
                else {"CreateBucketConfiguration": {"LocationConstraint": REGION}}
            ),
            ObjectOwnership="BucketOwnerEnforced",
        )
        self.created = True
        try:
            self.client.put_public_access_block(
                Bucket=self.name,
                ExpectedBucketOwner=self.owner,
                PublicAccessBlockConfiguration={
                    "BlockPublicAcls": True,
                    "IgnorePublicAcls": True,
                    "BlockPublicPolicy": True,
                    "RestrictPublicBuckets": True,
                },
            )
            self.client.put_bucket_lifecycle_configuration(
                Bucket=self.name,
                ExpectedBucketOwner=self.owner,
                LifecycleConfiguration={
                    "Rules": [
                        {
                            "ID": "expire",
                            "Status": "Enabled",
                            "Filter": {"Prefix": ""},
                            "Expiration": {"Days": 1},
                        }
                    ]
                },
            )
        except BaseException:
            self.close()
            raise
        return self

    def close(self):
        if self.created:
            # Deliberately refuse to discard any unverified object after an interruption.
            self.client.delete_bucket(Bucket=self.name, ExpectedBucketOwner=self.owner)
            write_json(self.log, {"bucket": self.name, "closed": True})
            self.created = False

    def __exit__(self, *args):
        self.close()

    def save(self, driver, remote_path, destination, size, sha):
        key = uuid.uuid4().hex + ".gz"
        checksum = base64.b64encode(bytes.fromhex(sha)).decode()
        journal = destination.parent / (destination.name + ".transfer.json")
        write_json(journal, {"bucket": self.name, "key": key, "bytes": size, "sha256": sha})
        params = {
            "Bucket": self.name,
            "Key": key,
            "ContentLength": size,
            "ChecksumSHA256": checksum,
            "ServerSideEncryption": "AES256",
            "IfNoneMatch": "*",
        }
        cfg = {
            "path": remote_path,
            "headers": {
                "Content-Length": str(size),
                "x-amz-checksum-sha256": checksum,
                "x-amz-server-side-encryption": "AES256",
                "If-None-Match": "*",
            },
            "url": self.client.generate_presigned_url("put_object", Params=params, ExpiresIn=180),
        }
        driver.shell("python3 -c " + shlex.quote(PUT), input=json.dumps(cfg).encode(), timeout=95)
        uploaded = time.time()
        self.fetch(key, destination, size, sha)
        return uploaded

    def fetch(self, key, destination, size, sha):
        checksum = base64.b64encode(bytes.fromhex(sha)).decode()
        get = {"Bucket": self.name, "Key": key, "ExpectedBucketOwner": self.owner}
        obj = self.client.get_object(**get, ChecksumMode="ENABLED")
        require(
            obj["ContentLength"] == size and obj["ChecksumSHA256"] == checksum, "invalid object"
        )
        digest = hashlib.sha256()
        part = destination.with_suffix("." + uuid.uuid4().hex + ".part")
        with obj["Body"] as src:
            if destination.exists():
                with destination.open("rb") as f:
                    digest = hashlib.file_digest(f, "sha256")
            else:
                with part.open("xb") as f:
                    while chunk := src.read(1024 * 1024):
                        digest.update(chunk)
                        f.write(chunk)
                    f.flush()
                    os.fsync(f.fileno())
        require(digest.hexdigest() == sha, "checkpoint mismatch")
        if part.exists():
            require(not destination.exists(), "duplicate checkpoint")
            part.rename(destination)
        fd = os.open(destination.parent, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
        self.client.delete_object(**get, IfMatch=obj["ETag"])


def journals(folder):
    for path in folder.glob("*/events.gz.transfer.json"):
        yield path, path.parent / "events.gz"
    # Also recover the original flat probe layout after an interrupted PUT.
    legacy = folder / "copy.gz.transfer.json"
    if legacy.is_file() and folder.name == "transport":
        yield legacy, folder / "copy.gz"


def recover(folder):
    """Restore verified trial files from an interrupted upload, never certify the panel."""
    record = load(folder / "storage.json")
    require(
        not record["closed"] and re.fullmatch(r"crush-checkpoint-[0-9a-f]{32}", record["bucket"]),
        "closed or unrecognized bucket",
    )
    bucket = Bucket(folder)
    bucket.name = record["bucket"]
    pending = {}
    for path, destination in journals(folder):
        data = load(path)
        require(
            data["bucket"] == bucket.name and data["key"] not in pending, "bucket or key mismatch"
        )
        pending[data["key"]] = (destination, data)
    listing = bucket.client.list_objects_v2(Bucket=bucket.name, ExpectedBucketOwner=bucket.owner)
    objects = listing.get("Contents", [])
    require(
        not listing["IsTruncated"] and all(item["Key"] in pending for item in objects),
        "unrecognized objects, preserving bucket",
    )
    for item in objects:
        key = item["Key"]
        destination, data = pending[key]
        require(data["bytes"] == item["Size"], "size mismatch")
        bucket.fetch(key, destination, data["bytes"], data["sha256"])
    bucket.created = True
    bucket.close()

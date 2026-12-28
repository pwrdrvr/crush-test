"""Re-use API connections for short fanout trials. No SDK requirement for offline replay."""

import json
import os
import subprocess

from . import fleet

# Filled on the main thread before any concurrent requests.
_clients = {}


def enable_sdk():
    import boto3
    from botocore.config import Config

    session = boto3.session.Session(region_name=fleet.REGION)
    fleet.require(
        session.client("sts").get_caller_identity()["Account"] == os.environ["CRUSH_ACCOUNT_ID"],
        "worker account mismatch",
    )
    config = Config(
        retries={"mode": "standard", "total_max_attempts": 3}, connect_timeout=8, read_timeout=25
    )
    clients = {k: session.client(k, config=config) for k in ("cloudformation", "ec2", "lambda")}
    # Do not retry an invocation. A transient client failure may be a lost
    # response after the worker has already generated its entire trace.
    clients["invoke"] = session.client(
        "lambda",
        config=Config(
            connect_timeout=8,
            read_timeout=115,
            max_pool_connections=16,
            retries={"mode": "standard", "total_max_attempts": 1},
        ),
    )
    _clients.update(clients)


def request(service, operation, **params):
    if _clients:
        method = getattr(_clients[service], operation.replace("-", "_"))
        return method(**params)
    return fleet.aws(service, operation, "--cli-input-json", json.dumps(params))


def invoke(function, path, event):
    payload = json.dumps(event)
    if _clients:
        response = _clients["invoke"].invoke(
            FunctionName=function, InvocationType="RequestResponse", Payload=payload.encode()
        )
        body = response.pop("Payload")
        try:
            path.write_bytes(body.read())
        finally:
            body.close()
        return response
    result = subprocess.run(
        [
            "aws",
            "--region",
            fleet.REGION,
            "lambda",
            "invoke",
            "--function-name",
            function,
            "--cli-read-timeout",
            "115",
            "--cli-binary-format",
            "raw-in-base64-out",
            "--payload",
            payload,
            "--output",
            "json",
            str(path),
        ],
        env={**os.environ, "AWS_MAX_ATTEMPTS": "1"},
        capture_output=True,
        text=True,
        check=True,
        timeout=125,
    )
    return json.loads(result.stdout)

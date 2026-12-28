"""Create a source bundle from a pinned tree without touching the Unslow checkout."""

import difflib
import hashlib
import io
import json
import subprocess
import tarfile
from pathlib import Path

PIN = "09947706ae83c5ac2abce1e4ee9b9361e810a680"
ROOT = Path(__file__).resolve().parents[1]
APP = "experiments/http/src/application.rs"
PORT = 17831
PRICES = 17832


def adapt(original):
    changes = [
        (
            'TcpListener::bind(("127.0.0.1", 0))',
            'TcpListener::bind(std::env::var("CRUSH_BIND").expect("private listen address"))',
        ),
        (
            'TcpStream::connect(("127.0.0.1", port))',
            'TcpStream::connect((std::env::var("CRUSH_PRICE_IP").expect("off-host catalog"), port))',
        ),
        (
            "let stream=accepted.unwrap().0;",
            """let (stream,peer)=accepted.unwrap();
                let allowed=std::env::var("CRUSH_PEER").expect("expected client");
                assert!(allowed == "vpc-lambda" || peer.ip().to_string() == allowed);
                eprintln!("PEER {peer}");""",
        ),
    ]
    code = original
    for old, new in changes:
        if code.count(old) != 1:
            raise ValueError(f"unexpected adapter context {old}")
        code = code.replace(old, new)
    return code


def stage(repo, destination):
    tree = subprocess.check_output(
        [
            "git",
            "-C",
            str(repo),
            "archive",
            PIN,
            "Cargo.toml",
            "Cargo.lock",
            "src",
            "examples",
            "experiments/http/src",
            "experiments/http/Cargo.toml",
            "experiments/http/Cargo.lock",
        ]
    )
    files = {}
    with tarfile.open(fileobj=io.BytesIO(tree)) as archive:
        for item in archive:
            if item.isfile():
                files["unslow/" + item.name] = archive.extractfile(item).read()
    original = files["unslow/" + APP].decode()
    code = adapt(original)
    files["unslow/" + APP] = code.encode()
    patch = "".join(
        difflib.unified_diff(
            original.splitlines(True), code.splitlines(True), "a/" + APP, "b/" + APP
        )
    )
    (destination / "adapter.patch").write_text(patch)
    for name in ["Cargo.lock", "Cargo.toml", "cloud/guest.py", "profiles/steady.json"]:
        files[name] = (ROOT / name).read_bytes()
    for source in (ROOT / "src").glob("*.rs"):
        files["src/" + source.name] = source.read_bytes()
    with tarfile.open(destination / "bundle.tar.gz", mode="x:gz") as archive:
        for name, data in sorted(files.items()):
            header = tarfile.TarInfo(name)
            header.size = len(data)
            archive.addfile(header, io.BytesIO(data))
    manifest = {
        "unslow": PIN,
        "sources": {k: hashlib.sha256(v).hexdigest() for k, v in files.items()},
    }
    (destination / "sources.json").write_text(json.dumps(manifest, indent=2))
    return manifest

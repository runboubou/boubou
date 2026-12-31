"""Build the signed record consumed by the native installers and the download page."""

import base64
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile

from release_source import VERSION, Refused, require
from release_store import digest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging"))
import commands

ORIGIN = "https://dl.runboubou.com/"
FILES = {
    "macos-arm64": "BouBou.dmg",
    "windows-x64": "BouBou-Setup.exe",
    "linux-x64": "BouBou-linux-x64.tar.gz",
    "linux-x64-deb": "BouBou-linux-x64.deb",
    "linux-x64-rpm": "BouBou-linux-x64.rpm",
}


def url(target, version):
    return ORIGIN + f"{target.split('-')[0]}/{version}/{FILES[target]}"


def receipts(folder, source, run_id):
    """The native jobs have verified the contents. Match their exact files and payload IDs."""
    version = source["version"]
    mac = json.loads((folder / "macos-arm64.json").read_bytes())
    linux = json.loads((folder / "linux-x64.json").read_bytes())
    windows = json.loads((folder / "windows-signatures.json").read_bytes())
    origin = windows["declared_source"]
    require(windows["schema_version"] == 1 and origin["source_commit"] == source["commit"]
            and origin["run_id"] == run_id, "Windows evidence belongs to a different build")
    setup, = [file for file in windows["files"] if file["role"] == "setup"]
    require(setup["path"] == FILES["windows-x64"] and setup["owner"] == "boubou",
            "Expected the verified outer Setup")
    require(mac["publisher"].startswith("Developer ID Application:"), "Cannot publish an ad hoc disk image")
    require(mac["version"] == linux["version"] == version and mac["name"] == FILES["macos-arm64"]
            and linux["name"] == FILES["linux-x64"], "Unexpected package name or version")
    records = {"macos-arm64": mac, "linux-x64": linux, "windows-x64": setup}
    payloads = {"macos": mac["executables"]["Contents/MacOS/BouBou"],
                "windows": setup["sha256"], "linux": linux["inventory_sha256"]}
    artifacts = {}
    for target, name in FILES.items():
        path = folder / name
        require(path.is_file() and not path.is_symlink(), f"Missing {name}")
        size, sha = path.stat().st_size, digest(path)
        if target in records:
            receipt = records[target]
            require(sha == receipt["sha256"] and size == receipt["size"], f"Changed {name}")
        artifacts[target] = dict(url=url(target, version), size=size, sha256=sha,
                                 payload_sha256=payloads[target.split("-")[0]])
    expected = "".join(f"{artifacts[key]['sha256']}  {FILES[key]}\n" for key in ("linux-x64-deb", "linux-x64-rpm"))
    require((folder / "linux-wrappers.sha256").read_text() == expected, "Changed Linux wrapper")
    return artifacts


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def encode(raw):
    return base64.urlsafe_b64encode(raw).decode().rstrip("=")


def decode(text):
    raw = base64.urlsafe_b64decode(text + "===")
    require(encode(raw) == text, "Invalid Base64url encoding")
    return raw


def canonical(value):
    return json.dumps(value, separators=(",", ":"), sort_keys=True).encode()


def seal(value, private):
    data = canonical(value)
    with tempfile.NamedTemporaryFile() as message:
        message.write(data)
        message.flush()
        signature = subprocess.check_output(
            ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", "/dev/stdin", "-in", message.name],
            input=private)
    return canonical(dict(signed=encode(data), signature=encode(signature)))


def verified(envelope, public, previous=None):
    require(len(envelope) <= 65536, "Release metadata exceeds the installer limit")
    record = json.loads(envelope)
    data, signature = decode(record["signed"]), decode(record["signature"])
    require(len(signature) == 64, "Invalid Ed25519 key or signature length")
    # OpenSSL reads SubjectPublicKeyInfo (RFC 8410). Installers embed only its 32-byte public key.
    with tempfile.TemporaryDirectory() as work:
        message, proof = Path(work) / "message", Path(work) / "signature"
        message.write_bytes(data)
        proof.write_bytes(signature)
        for pin in (public, previous) if previous else (public,):
            key = decode(pin)
            require(len(key) == 32, "Invalid Ed25519 key or signature length")
            result = subprocess.run(["openssl", "pkeyutl", "-verify", "-pubin", "-keyform", "DER",
                                     "-inkey", "/dev/stdin", "-rawin", "-in", message, "-sigfile", proof],
                                    input=bytes.fromhex("302a300506032b6570032100") + key,
                                    capture_output=True)
            if result.returncode == 0:
                return json.loads(data)
    raise Refused("Invalid release signature")


def check(offer):
    """A new release is complete. Withdrawal may deliberately leave no downloads."""
    version = offer["version"]
    require(VERSION.fullmatch(version) and offer["tag"] == "v" + version, "Invalid stable version")
    for name in ("sequence", "expires", "release_id"):
        require(type(offer[name]) is int and 0 < offer[name] < 2**64, f"Invalid {name}")
    removed = offer["withdrawn"]
    require(isinstance(removed, list) and all(commands.SHA256.fullmatch(item) for item in removed),
            "Invalid withdrawals")
    entries = offer["artifacts"]
    if entries == {} and removed:
        return
    require(entries.keys() == FILES.keys(), "The release needs all platforms")
    for target, item in entries.items():
        require(item["url"] == url(target, version) and type(item["size"]) is int and item["size"] > 0,
                f"Invalid download for {target}")
        for sha in (item["sha256"], item["payload_sha256"]):
            require(commands.SHA256.fullmatch(sha) and sha not in removed, f"Invalid or withdrawn {target}")
    windows = entries["windows-x64"]
    require(windows["sha256"] == windows["payload_sha256"], "Windows must deliver the outer Setup")
    for wrapper in ("linux-x64-deb", "linux-x64-rpm"):
        require(entries[wrapper]["payload_sha256"] == entries["linux-x64"]["payload_sha256"],
                "Linux packages must install the same payload")


def next_offer(source, artifacts, previous, expires, *, action="release"):
    """Advance the channel independently of the product version. Never downgrade an installation."""
    old = previous or {"sequence": 0, "withdrawn": []}
    removed = set(old["withdrawn"])
    if action == "release":
        require(artifacts and (not previous or tuple(map(int, source["version"].split("."))) >
                               tuple(map(int, old["version"].split(".")))), "Use a new, higher product version")
    else:
        require(previous and action in ("renew", "withdraw"), "No current release")
        require(all(source[k] == old[k] for k in source), "Channel operation changed release identity")
        artifacts = old["artifacts"]
        if action == "withdraw":
            require(artifacts, "This release is already withdrawn")
            for item in artifacts.values():
                removed.update((item["sha256"], item["payload_sha256"]))
            artifacts = {}
        else:
            require(artifacts, "A withdrawn release cannot be renewed")
            require(expires > old["expires"], "A renewal must extend the current validity")
    offer = dict(source, sequence=old["sequence"] + 1, expires=expires,
                 withdrawn=sorted(removed), artifacts=artifacts)
    check(offer)
    return offer


def read(envelope, public):
    """Commands pin the envelope itself. Sign them separately to avoid a circular digest."""
    offer = verified(envelope, public)
    check(offer)
    targets = commands.SUFFIXES if offer["artifacts"] else ()
    lines = {target: commands.command(target, envelope) for target in targets}
    return offer, {"offer_sha256": sha256(envelope), "commands": lines}

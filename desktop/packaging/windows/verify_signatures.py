"""Verify a private Windows PE-only staging tree and publish a new inventory.

Policy schema 1: a nonempty `files` object keyed by exact slash-separated paths.
Each file has a `role`, `owner` (`boubou` or `vendor`), and an ordered
`signatures` list (primary, then secondaries). Each signature specifies the
full Windows X.500 `publisher` (CN first), `issuer_sha256` (DER certificate),
and required certificate `eku` OID. Vendor files require `upstream_sha256`
for the complete upstream file. No signing identities are built in.

Use a staging tree owned by the caller, with no concurrent producers. File
handles deny write/delete sharing through inventory publication; the tree is
re-enumerated before publishing. The inventory describes verified bytes, not
an immutable staging directory or authenticated source/run provenance.
"""

import argparse
import hashlib
import json
import os
import re
import stat
import sys
import unicodedata
from contextlib import ExitStack
from pathlib import Path
from tempfile import NamedTemporaryFile

import pe

SHA256 = re.compile(r"[0-9a-f]{64}")
OID = re.compile(r"[0-2](?:\.(?:0|[1-9][0-9]*))+")
DEVICE = re.compile(r"(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³])", re.IGNORECASE)
REPARSE = stat.FILE_ATTRIBUTE_REPARSE_POINT


def checked_object(value, keys, label):
    if not isinstance(value, dict) or value.keys() != set(keys):
        raise ValueError(f"invalid fields for {label}: expected {', '.join(keys)}")


def checked_text(value, label, pattern=None):
    if (not isinstance(value, str) or not value or value != value.strip()
            or any(unicodedata.category(char) in {"Cc", "Cs"} for char in value)
            or (pattern is not None and not pattern.fullmatch(value))):
        raise ValueError(f"invalid {label}: {value!r}")
    return value


def component(name):
    if (not name or name.endswith((".", " ")) or any(c in '<>:"\\/|?*' or ord(c) < 32 for c in name)
            or not unicodedata.is_normalized("NFC", name)
            or DEVICE.fullmatch(name.split(".", 1)[0].rstrip(" "))):
        raise ValueError(f"noncanonical Windows path component: {name!r}")
    return name


def unique_object(items):
    result = {}
    for key, value in items:
        if key in result:
            raise ValueError(f"duplicate policy key: {key!r}")
        result[key] = value
    return result


def read_policy(data):
    policy = json.loads(data.decode("utf-8"), object_pairs_hook=unique_object)
    checked_object(policy, ("schema_version", "files"), "policy")
    if type(policy["schema_version"]) is not int or policy["schema_version"] != 1:
        raise ValueError("unsupported policy schema_version")
    files = policy["files"]
    if not isinstance(files, dict) or not files:
        raise ValueError("policy must list at least one PE file")
    for name, entry in files.items():
        checked_text(name, "policy path")
        for part in name.split("/"):
            component(part)
        checked_object(entry, ("role", "owner", "signatures", "upstream_sha256")
                       if isinstance(entry, dict) and entry.get("owner") == "vendor"
                       else ("role", "owner", "signatures"), name)
        checked_text(entry["role"], f"{name} role")
        if entry["owner"] == "vendor":
            checked_text(entry["upstream_sha256"], f"{name} upstream SHA-256", SHA256)
        elif entry["owner"] != "boubou":
            raise ValueError(f"{name}: expected owner boubou or vendor")
        signatures = entry["signatures"]
        if not isinstance(signatures, list) or not signatures:
            raise ValueError(f"{name}: expected at least the primary signature identity")
        for signature in signatures:
            checked_object(signature, ("publisher", "issuer_sha256", "eku"), f"{name} signature")
            checked_text(signature["publisher"], f"{name} publisher")
            checked_text(signature["issuer_sha256"], f"{name} issuing certificate SHA-256", SHA256)
            checked_text(signature["eku"], f"{name} profile EKU", OID)
    return files


def expected_tree(files):
    """Map each exact directory (root is '') to its expected immediate children."""
    directories = {"": set()}
    folded = {}
    for name in files:
        path = ""
        parts = name.split("/")
        for index, part in enumerate(parts):
            directories[path].add(part)
            path = f"{path}/{part}" if path else part
            key = path.casefold()
            if folded.setdefault(key, path) != path:
                raise ValueError(f"aliased policy paths: {folded[key]} and {path}")
            if index < len(parts) - 1:
                if path in files:
                    raise ValueError(f"policy path is both file and directory: {path}")
                directories.setdefault(path, set())
    return directories


def check_tree(root, directories):
    for parent, expected in directories.items():
        with os.scandir(root / parent) as scan:
            observed = set()
            for entry in scan:
                relative = f"{parent}/{entry.name}" if parent else entry.name
                info = entry.stat(follow_symlinks=False)
                if (info.st_file_attributes & REPARSE or not (
                    stat.S_ISDIR(info.st_mode) if relative in directories else stat.S_ISREG(info.st_mode)
                )):
                    raise ValueError(f"{relative}: unexpected file type or reparse point")
                observed.add(entry.name)
        if observed != expected:
            raise ValueError(f"tree mismatch in {parent or '.'}: missing {sorted(expected - observed)}, "
                             f"extra {sorted(observed - expected)}")


def lock_ancestors(path, locks, opened, wintrust):
    if not re.fullmatch(r"[A-Za-z]:\\", path.anchor):
        raise ValueError(f"expected a local drive path: {path}")
    for directory in (*reversed(path.parents), path):
        if directory not in opened:
            actual = locks.enter_context(wintrust.locked_directory(directory))
            if actual != directory:
                raise ValueError(f"aliased directory path: {directory} resolves to {actual}")
            opened[directory] = actual
    return opened[path]


def verify_file(root, name, policy, opened, wintrust):
    handle, stream, size = opened
    image = pe.inspect(stream, size, authenticode=True)
    if image is None:
        raise ValueError("not a PE image")
    machine, signed = image
    if not signed:
        raise ValueError("no embedded Authenticode signature")
    stream.seek(0)
    digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if policy["owner"] == "vendor" and digest != policy["upstream_sha256"]:
        raise ValueError("preserved vendor whole-file SHA-256 mismatch")
    stream.seek(0)
    signatures = wintrust.verify_signatures(root / name, handle, policy["signatures"])
    return {"path": name, "role": policy["role"], "owner": policy["owner"], "size": size, "sha256": digest,
            "machine": f"0x{machine:04x}", "signatures": signatures}


def require_new(path):
    try:
        path.lstat()
    except FileNotFoundError:
        return
    raise FileExistsError(f"output already exists: {path}")


def publish(output, inventory, before_rename):
    # Windows os.rename is atomic within this directory and does not replace an existing target.
    temporary = None
    try:
        with NamedTemporaryFile(mode="w", encoding="utf-8", newline="\n", dir=output.parent,
                                prefix=".signature-inventory-", suffix=".tmp", delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(inventory, stream, indent=2, sort_keys=True)
            stream.write("\n")
        before_rename()
        os.rename(temporary, output)
    except BaseException:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
        raise


def make_inventory(root, policy, output, source):
    if sys.platform != "win32":
        raise ValueError("signature verification requires native Windows")
    import wintrust

    data = policy.read_bytes()
    files = read_policy(data)
    directories = expected_tree(files)
    root = Path(os.path.abspath(root))
    output = Path(os.path.abspath(output))
    component(output.name)
    with ExitStack() as locks:
        opened_dirs = {}
        root = lock_ancestors(root, locks, opened_dirs, wintrust)
        output = lock_ancestors(output.parent, locks, opened_dirs, wintrust) / output.name
        if output.is_relative_to(root):
            raise ValueError("output must be outside the staging tree")
        require_new(output)
        for name in sorted(directories.keys() - {""}):
            locked = locks.enter_context(wintrust.locked_directory(root / name))
            if locked.relative_to(root).as_posix() != name:
                raise ValueError(f"aliased staging directory: {name}")
        check_tree(root, directories)
        entries = []
        opened = {}
        for name in sorted(files):
            try:
                opened[name] = locks.enter_context(wintrust.locked_file(root / name))
            except (OSError, ValueError) as error:
                raise ValueError(f"{name}: {error}") from error
        for name, file in opened.items():
            try:
                entries.append(verify_file(root, name, files[name], file, wintrust))
            except (OSError, ValueError) as error:
                raise ValueError(f"{name}: {error}") from error

        def check_locked_tree():
            check_tree(root, directories)
            for name, (handle, _, size) in opened.items():
                if wintrust.file_size(handle) != size:
                    raise ValueError(f"{name}: staged file size changed")

        publish(output, {"schema_version": 1, "declared_source": source, "files": entries,
                         "policy_sha256": hashlib.sha256(data).hexdigest()}, check_locked_tree)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--policy", type=Path, required=True)
    parser.add_argument("--source-commit", required=True)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--run-attempt", type=int, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        checked_text(args.source_commit, "source commit", re.compile(r"[0-9a-f]{40}"))
        checked_text(args.run_id, "run ID", re.compile(r"[1-9][0-9]*"))
        if args.run_attempt < 1:
            raise ValueError("run attempt must be positive")
        make_inventory(args.root, args.policy, args.output, {
            "source_commit": args.source_commit, "run_id": args.run_id, "run_attempt": args.run_attempt,
        })
    except (OSError, ValueError) as error:
        parser.exit(1, f"signature verification failed: {error}\n")


if __name__ == "__main__":
    main()

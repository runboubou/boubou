"""Exercise the Windows signature inventory with pinned upstream signed bytes."""

import argparse
import copy
import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

REPO = Path(__file__).resolve().parents[2]
WINDOWS = REPO / "desktop/packaging/windows"
SPEECH = REPO / "packaging/qwen/windows"
sys.path[:0] = [str(WINDOWS), str(SPEECH)]
import verify_signatures as verifier
from boubou_speech import REDIST
from build_runtime import REDIST_DIR, REDIST_SHA256, REDIST_URL, download

DLL = "vcruntime140_1.dll"
SIZE = 50544
ROLE = "vc-runtime"
PLACE = f"runtime/{DLL}"
SOURCE = {"source_commit": "a" * 40, "run_id": "123", "run_attempt": 2}

# Extracted independently from the pinned VSIX's embedded PKCS#7 chains and
# RFC 3161 TSTInfo, not from verifier output. These are test identities only.
LOCATION = "O=Microsoft Corporation, L=Redmond, S=Washington, C=US"
SIGNERS = [
    {"publisher": f"CN=Microsoft Windows Software Compatibility Publisher, {LOCATION}",
     "issuer_sha256": "8ef01bb5e07987053659e039e5a72580c88c444bc1a31ab412ce81a4ad53044e",
     "eku": "1.3.6.1.4.1.311.10.3.26"},
    {"publisher": f"CN=Microsoft Corporation, {LOCATION}",
     "issuer_sha256": "3dadfaf812dd1bbaef45834ccbd188f3cd97139e2ed1aca69c2dd63082142f8f",
     "eku": "1.3.6.1.4.1.311.10.3.21"},
]
# Microsoft Root Certificate Authority 2011, which issued both issuing certificates.
ROOT = "847df6a78497943f27fc72eb93f9a637320a02b561d0a91b09e87a7807ed7c61"
LEAVES = [
    "20453e514c4f7183a20945ebc7fb2480e6232b524826a95ad7305c7e0c30db45",
    "cb97e8e85e8e9321fb2646e9574efd17669b3b0581d24262ac7c8a227433a244",
]
TSA = [
    ("E002-05E0-D947", "b7ca3df122b6f0ff952bc4ba6c6a3e491e384b6092628511532e7a5f683aba92", "06.9580000"),
    ("3303-05E0-D947", "00ef21079f15551ae01272f08672c0c02f98648a75456a126cbd03ef8f0a3d44", "07.9860000"),
]
TSA_ISSUER = "ebec1edd9e140d9c105cc62b15a915c5443ddc514a35e5773c09afb0274c7ba5"


def owner(vendor=True):
    if vendor:
        return {"role": ROLE, "owner": "vendor", "signatures": copy.deepcopy(SIGNERS), "upstream_sha256": REDIST[DLL]}
    return {"role": ROLE, "owner": "boubou", "signatures": [
        {"publisher": signer["publisher"], "root_sha256": ROOT, "eku": signer["eku"]} for signer in SIGNERS]}


def policy_bytes(files):
    return json.dumps({"schema_version": 1, "files": files}).encode("utf-8")


def digest(data):
    return hashlib.sha256(data).hexdigest()


class PolicyTests(unittest.TestCase):
    def test_exact_nested_inventory(self):
        files = {PLACE: owner(), "desktop.exe": owner(vendor=False), "runtime/cpu/helper.dll": owner()}
        parsed = verifier.read_policy(policy_bytes(files))
        self.assertEqual(verifier.expected_tree(parsed), {
            "": {"runtime", "desktop.exe"}, "runtime": {DLL, "cpu"}, "runtime/cpu": {"helper.dll"},
        })

    def test_noncanonical_relative_paths(self):
        for path in ("", "/a.dll", "a//b", "a/../b", "a/./b", "a\\b", "C:/a", "a:stream", "a.", "a ",
                     "CON.txt", "com¹.txt", "LPT1 .dll", "CONIN$", "e\u0301.dll", "a\x00.dll"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                verifier.read_policy(policy_bytes({path: owner()}))

    def test_case_alias_and_file_directory_collisions(self):
        for paths in (("runtime/a.dll", "Runtime/b.dll"), ("a.dll", "A.DLL"), ("runtime", "runtime/a.dll")):
            with self.subTest(paths=paths), self.assertRaises(ValueError):
                parsed = verifier.read_policy(policy_bytes(dict.fromkeys(paths, owner())))
                verifier.expected_tree(parsed)

    def test_policy_requires_reviewed_exact_fields(self):
        missing_hash = owner()
        missing_hash.pop("upstream_sha256")
        missing_eku = owner()
        missing_eku["signatures"][1].pop("eku")
        for invalid in ({}, {PLACE: missing_hash}, {PLACE: missing_eku},
                        {PLACE: dict(owner(), extra="ignored")}, {PLACE: dict(owner(), signatures=[])},
                        {PLACE: dict(owner(), upstream_sha256="f" * 63)},
                        {PLACE: dict(owner(), owner="boubou")},
                        {PLACE: dict(owner(), signatures=owner(vendor=False)["signatures"])},
                        {PLACE: dict(owner(vendor=False), signatures=owner()["signatures"])}):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                verifier.read_policy(policy_bytes(invalid))
        duplicate = policy_bytes({PLACE: owner()}).replace(b'"schema_version": 1', b'"schema_version": 2, "schema_version": 1')
        with self.assertRaisesRegex(ValueError, "duplicate policy key"):
            verifier.read_policy(duplicate)


class NativeSignatureCase(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="boubou-signatures-", dir=os.environ.get("RUNNER_TEMP"))
        self.addCleanup(scratch.cleanup)
        self.base = Path(scratch.name)
        self.root = self.base / "stage"
        self.file = self.root / PLACE
        self.file.parent.mkdir(parents=True)
        self.policy = self.base / "policy.json"
        self.output = self.base / "inventory.json"

    def run_cli(self, files=None, *, output=None, failure=None):
        self.policy.write_bytes(policy_bytes({PLACE: owner()} if files is None else files))
        output = self.output if output is None else output
        result = subprocess.run([sys.executable, "-B", str(WINDOWS / "verify_signatures.py"),
                                 "--root", str(self.root), "--policy", str(self.policy),
                                 "--source-commit", SOURCE["source_commit"], "--run-id", SOURCE["run_id"],
                                 "--run-attempt", str(SOURCE["run_attempt"]), "--output", str(output)],
                                capture_output=True, text=True, timeout=90)
        if failure is None:
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(output.read_bytes())
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(failure, result.stderr)
        self.assertFalse(output.exists(), result.stderr)
        self.assertEqual(list(self.base.glob(".signature-inventory-*.tmp")), [])


class NativeSignatures(NativeSignatureCase):
    @classmethod
    def setUpClass(cls):
        scratch = tempfile.TemporaryDirectory(prefix="boubou-signatures-", dir=os.environ.get("RUNNER_TEMP"))
        cls.addClassCleanup(scratch.cleanup)
        archive = Path(scratch.name) / "redist.vsix"
        print("Downloading pinned CRT fixture", flush=True)
        download(REDIST_URL, REDIST_SHA256, archive)
        with zipfile.ZipFile(archive) as source:
            cls.fixture = source.read(f"{REDIST_DIR}.CRT/{DLL}")
        if len(cls.fixture) != SIZE or digest(cls.fixture) != REDIST[DLL]:
            raise ValueError(f"pinned {DLL} does not match the reviewed fixture size/hash")

    def setUp(self):
        super().setUp()
        self.file.write_bytes(self.fixture)

    def test_verified_inventory_carries_exact_bytes_and_both_timestamps(self):
        other = "another.exe"
        (self.root / other).write_bytes(self.fixture)
        inventory = self.run_cli({PLACE: owner(), other: owner()})
        self.assertEqual(inventory["schema_version"], 1)
        self.assertEqual(inventory["declared_source"], SOURCE)
        self.assertEqual(inventory["policy_sha256"], digest(self.policy.read_bytes()))
        signatures = []
        for i, (esn, tsa_leaf, seconds) in enumerate(TSA):
            signatures.append({"index": i, "signer": {**SIGNERS[i], "leaf_sha256": LEAVES[i], "root_sha256": ROOT}, "timestamp": {
                "publisher": f"CN=Microsoft Time-Stamp Service, OU=nShield TSS ESN:{esn}, OU=Microsoft America Operations, {LOCATION}",
                "leaf_sha256": tsa_leaf, "issuer_sha256": TSA_ISSUER,
                "utc": f"2026-10-23T14:42:{seconds}Z", "policy": "authenticode-timestamp",
            }})
        self.assertEqual(inventory["files"], [
            {"path": name, "role": ROLE, "owner": "vendor", "size": SIZE, "sha256": digest(self.fixture),
             "machine": "0x8664", "signatures": signatures} for name in (other, PLACE)
        ])

    def test_wrong_signer_policy_at_each_index(self):
        for index, field, wrong in ((0, "publisher", SIGNERS[1]["publisher"]),
                                    (1, "issuer_sha256", SIGNERS[0]["issuer_sha256"]),
                                    (1, "eku", SIGNERS[0]["eku"])):
            with self.subTest(index=index, field=field):
                entry = owner()
                entry["signatures"][index][field] = wrong
                self.run_cli({PLACE: entry}, failure=f"signature {index}: signer identity mismatch")

    def test_our_files_need_the_root_and_only_record_the_issuer(self):
        entry = owner(vendor=False)
        inventory = self.run_cli({PLACE: entry})
        self.assertEqual([signature["signer"] for signature in inventory["files"][0]["signatures"]],
                         [{**signer, "leaf_sha256": leaf, "root_sha256": ROOT}
                          for signer, leaf in zip(SIGNERS, LEAVES)])
        self.output.unlink()
        for field, wrong in (("publisher", SIGNERS[1]["publisher"]), ("root_sha256", SIGNERS[0]["issuer_sha256"]),
                             ("eku", SIGNERS[1]["eku"])):
            with self.subTest(field=field):
                entry = owner(vendor=False)
                entry["signatures"][0][field] = wrong
                self.run_cli({PLACE: entry}, failure="signature 0: signer identity mismatch")

    def test_unlisted_secondary_signature_is_rejected(self):
        entry = owner()
        entry["signatures"].pop()
        self.run_cli({PLACE: entry}, failure="signature count mismatch: expected 1, found 2")

    def test_unsigned_built_desktop_is_rejected(self):
        shutil.copyfile(self.unsigned_desktop, self.file)
        self.run_cli({PLACE: owner(vendor=False)}, failure="no embedded Authenticode signature")

    def test_modified_signed_section_is_rejected_by_native_trust(self):
        image = bytearray(self.fixture)
        nt, = struct.unpack_from("<I", image, 0x3c)
        optional_size, = struct.unpack_from("<H", image, nt + 20)
        section = nt + 24 + optional_size
        self.assertEqual(image[section:section + 8], b".text\0\0\0")
        size, offset = struct.unpack_from("<II", image, section + 16)
        self.assertGreater(size, 64)
        image[offset + 64] ^= 1
        self.file.write_bytes(image)
        self.run_cli({PLACE: owner(vendor=False)}, failure="signature 0: WinVerifyTrust failed (0x80096010)")

    def test_second_outer_certificate_record_is_rejected(self):
        image = bytearray(self.fixture)
        nt, = struct.unpack_from("<I", image, 0x3c)
        security = nt + 24 + 112 + 4 * 8
        offset, size = struct.unpack_from("<II", image, security)
        self.assertEqual(offset + size, len(image))
        image.extend(image[offset:])
        struct.pack_into("<I", image, security + 4, size * 2)
        self.file.write_bytes(image)
        self.run_cli({PLACE: owner(vendor=False)}, failure="Expected one Authenticode WIN_CERTIFICATE record")

    def test_vendor_digest_is_required_even_for_valid_signed_file(self):
        self.run_cli({PLACE: dict(owner(), upstream_sha256="0" * 64)}, failure="preserved vendor whole-file SHA-256 mismatch")

    def test_policy_file_inventory_must_match_exactly(self):
        self.file.rename(self.file.with_name("other.dll"))
        self.run_cli(failure=f"missing ['{DLL}'], extra ['other.dll']")
        self.file.with_name("other.dll").rename(self.file)
        (self.root / "extra.txt").write_text("not a PE", encoding="utf-8")
        self.run_cli(failure="extra ['extra.txt']")

    def test_non_pe_and_malformed_pe_are_rejected(self):
        for content, error in ((b"not an executable", "not a PE image"), (b"MZ", "PE range outside image")):
            with self.subTest(content=content):
                self.file.write_bytes(content)
                self.run_cli({PLACE: owner(vendor=False)}, failure=error)

    def test_staged_hard_link_and_reparse_directory_are_rejected(self):
        shared = self.base / DLL
        self.file.rename(shared)
        os.link(shared, self.file)
        self.run_cli(failure="hard-linked file")
        self.file.unlink()
        target = self.base / "elsewhere"
        target.mkdir()
        shared.rename(target / DLL)
        self.file.parent.rmdir()
        subprocess.run(["cmd.exe", "/d", "/c", "mklink", "/J", str(self.file.parent), str(target)],
                       check=True, capture_output=True, timeout=10)
        self.run_cli(failure="reparse point")

    def test_output_must_be_outside_stage(self):
        self.run_cli(output=self.root / "inventory.json", failure="output must be outside the staging tree")

    def test_existing_write_handle_prevents_verification(self):
        with self.file.open("r+b"):
            self.run_cli(failure="Cannot lock")

    def test_file_stays_locked_and_output_is_not_replaced_at_publication(self):
        import wintrust

        self.policy.write_bytes(policy_bytes({PLACE: owner()}))
        target = self.output
        rename = wintrust.rename_file
        attempted = []

        def at_rename(handle, output):
            attempted.append(True)
            temporary, = self.base.glob(".signature-inventory-*.tmp")
            with self.assertRaises(PermissionError), self.file.open("r+b"):
                pass
            with self.assertRaises(PermissionError):
                self.file.rename(self.base / "moved.dll")
            with self.assertRaises(PermissionError), temporary.open("r+b"):
                pass
            with self.assertRaises(PermissionError):
                temporary.rename(self.base / "moved.tmp")
            target.write_bytes(b"competing inventory")
            rename(handle, output)

        with patch.object(wintrust, "rename_file", side_effect=at_rename):
            with self.assertRaises(FileExistsError):
                verifier.make_inventory(self.root, self.policy, target, SOURCE)
        self.assertEqual(attempted, [True])
        self.assertEqual(target.read_bytes(), b"competing inventory")
        self.assertEqual(self.file.read_bytes(), self.fixture)
        self.assertEqual(list(self.base.glob(".signature-inventory-*.tmp")), [])

    def test_published_inventory_is_the_locked_temporary_file(self):
        import wintrust

        rename = wintrust.rename_file
        identities = []

        def at_rename(handle, output):
            before = wintrust.metadata(handle)
            rename(handle, output)
            after = output.stat()
            identities.append(((before.dwVolumeSerialNumber, before.nFileIndexHigh << 32 | before.nFileIndexLow),
                               (after.st_dev, after.st_ino)))

        with patch.object(wintrust, "rename_file", side_effect=at_rename):
            self.policy.write_bytes(policy_bytes({PLACE: owner()}))
            verifier.make_inventory(self.root, self.policy, self.output, SOURCE)
        self.assertEqual(len(identities), 1)
        self.assertEqual(*identities[0])
        self.assertEqual(list(self.base.glob(".signature-inventory-*.tmp")), [])


class NativeNoTimestamp(NativeSignatureCase):
    def test_no_timestamp_with_otherwise_trusted_signature(self):
        shutil.copyfile(self.no_timestamp_fixture, self.file)
        sdk = Path(os.environ["ProgramFiles(x86)"]) / "Windows Kits/10/bin"
        tool = max(sdk.glob("10.*/x64/signtool.exe"), key=lambda path: tuple(map(int, path.parents[1].name.split("."))))
        result = subprocess.run([str(tool), "verify", "/pa", str(self.file)],
                                capture_output=True, text=True, timeout=90)
        self.assertEqual(result.returncode, 0, f"SignTool verify /pa: {result.stdout}\n{result.stderr}")
        signer = json.loads(self.no_timestamp_policy.read_text(encoding="utf-8-sig"))
        entry = {"role": ROLE, "owner": "boubou", "signatures": [signer]}
        self.run_cli({PLACE: entry}, failure="signature 0: expected one verified timestamp, found 0")


def load_tests(loader, _tests, _pattern):
    # The Quality workflow exercises the same policy tests. Native CI
    # opts into the real trust tests by supplying the built unsigned executable.
    return loader.loadTestsFromTestCase(PolicyTests)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--unsigned-desktop", type=Path)
    parser.add_argument("--no-timestamp-fixture", type=Path)
    parser.add_argument("--no-timestamp-policy", type=Path)
    parser.add_argument("--native-lane", choices=("pinned", "no-timestamp"))
    args = parser.parse_args()
    if bool(args.no_timestamp_fixture) != bool(args.no_timestamp_policy) or (
        args.no_timestamp_fixture and not args.unsigned_desktop
    ):
        parser.error("--no-timestamp-fixture and --no-timestamp-policy require each other and --unsigned-desktop")
    if args.native_lane and not args.unsigned_desktop:
        parser.error("--native-lane requires --unsigned-desktop")
    if (args.native_lane == "no-timestamp") != bool(args.no_timestamp_fixture):
        parser.error("the no-timestamp lane requires both fixture and policy, and other lanes forbid them")
    loader = unittest.defaultTestLoader
    suite = unittest.TestSuite()
    if args.native_lane != "no-timestamp":
        suite.addTests(loader.loadTestsFromTestCase(PolicyTests))
    if args.unsigned_desktop is not None:
        if sys.platform != "win32":
            parser.error("--unsigned-desktop requires native Windows")
        if args.native_lane == "no-timestamp":
            NativeNoTimestamp.no_timestamp_fixture = args.no_timestamp_fixture.resolve(strict=True)
            NativeNoTimestamp.no_timestamp_policy = args.no_timestamp_policy.resolve(strict=True)
            suite.addTests(loader.loadTestsFromTestCase(NativeNoTimestamp))
        else:
            NativeSignatures.unsigned_desktop = args.unsigned_desktop.resolve(strict=True)
            suite.addTests(loader.loadTestsFromTestCase(NativeSignatures))
    sys.exit(not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful())

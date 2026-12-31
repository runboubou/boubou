"""The signed release offer, from synthetic native receipts and a disposable key."""

import copy
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import release_offer
from release_source import Refused

SOURCE = {"version": "1.2.3", "tag": "v1.2.3", "commit": "a" * 40, "tag_oid": "b" * 40, "release_id": 7,
          "notes_sha256": "c" * 64}
RUN_ID = "123"
EXPIRES, RENEWED = 4_000_000_001, 4_000_000_002
MAC_PROGRAM, INVENTORY = "1" * 64, "2" * 64
PACKAGES = {"BouBou.dmg": b"image", "BouBou-Setup.exe": b"outer setup", "BouBou-linux-x64.tar.gz": b"archive",
            "BouBou-linux-x64.deb": b"deb wrapper", "BouBou-linux-x64.rpm": b"rpm wrapper"}


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def files(folder):
    """Write what the native jobs hand over: five packages and three receipts."""
    for name, data in PACKAGES.items():
        (folder / name).write_bytes(data)

    def package(name):
        return {"size": len(PACKAGES[name]), "sha256": sha256(PACKAGES[name])}

    def program(path, role, size, sha):
        return {"path": path, "role": role, "owner": "boubou", "size": size, "sha256": sha, "machine": "0x8664",
                "signatures": []}

    (folder / "linux-wrappers.sha256").write_text("".join(
        f"{sha256(data)}  {name}\n" for name, data in PACKAGES.items() if name.endswith((".deb", ".rpm"))))
    setup = package("BouBou-Setup.exe")
    receipts = {
        "macos-arm64.json": {
            "version": SOURCE["version"], "build": "10203", "name": "BouBou.dmg", **package("BouBou.dmg"),
            "publisher": "Developer ID Application: Example (0000000000)",
            "executables": {"Contents/MacOS/BouBou": MAC_PROGRAM, "Contents/MacOS/boubou-cli": "3" * 64}},
        "linux-x64.json": {
            "version": SOURCE["version"], "name": "BouBou-linux-x64.tar.gz", **package("BouBou-linux-x64.tar.gz"),
            "inventory_sha256": INVENTORY, "requirements": {"BouBou": {"libc.so.6": ["GLIBC_2.35"]}}},
        "windows-signatures.json": {
            "schema_version": 1, "policy_sha256": "4" * 64,
            "declared_source": {"source_commit": SOURCE["commit"], "run_id": RUN_ID, "run_attempt": 1},
            "files": [program("BouBou-Setup.exe", "setup", setup["size"], setup["sha256"]),
                      program("app/BouBou.exe", "desktop", 5, "5" * 64)]}}
    for name, receipt in receipts.items():
        (folder / name).write_text(json.dumps(receipt, indent=2) + "\n")


def keys():
    """A new Ed25519 key that never touches the disk: private PEM and unpadded Base64url public key."""
    private = subprocess.check_output(["openssl", "genpkey", "-algorithm", "ED25519"])
    public = subprocess.check_output(["openssl", "pkey", "-pubout", "-outform", "DER"], input=private)
    return private, release_offer.encode(public[-32:])


class ReleaseOffer(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.private, cls.public = keys()

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = Path(temporary.name)
        files(self.folder)
        self.artifacts = self.receipts()
        self.offer = release_offer.next_offer(SOURCE, self.artifacts, None, EXPIRES)

    def receipts(self):
        return release_offer.receipts(self.folder, SOURCE, RUN_ID)

    def refuses(self, message, function, *args, **options):
        with self.assertRaisesRegex(Refused, message):
            function(*args, **options)

    def seal(self, offer):
        return release_offer.seal(offer, self.private)

    def test_first_offer_binds_every_package_to_its_payload(self):
        expected = {}
        for target, folder, name, payload in (
                ("macos-arm64", "macos", "BouBou.dmg", MAC_PROGRAM),
                ("windows-x64", "windows", "BouBou-Setup.exe", sha256(PACKAGES["BouBou-Setup.exe"])),
                ("linux-x64", "linux", "BouBou-linux-x64.tar.gz", INVENTORY),
                ("linux-x64-deb", "linux", "BouBou-linux-x64.deb", INVENTORY),
                ("linux-x64-rpm", "linux", "BouBou-linux-x64.rpm", INVENTORY)):
            expected[target] = {"url": f"https://dl.runboubou.com/{folder}/1.2.3/{name}", "size": len(PACKAGES[name]),
                                "sha256": sha256(PACKAGES[name]), "payload_sha256": payload}
        self.assertEqual(self.offer, {**SOURCE, "sequence": 1, "expires": EXPIRES, "withdrawn": [],
                                      "artifacts": expected})

    def test_the_installer_fixture_matches_the_channel(self):
        fixture = Path(__file__).resolve().parents[1] / "fixtures"
        envelope = (fixture / "stable.json").read_bytes()
        public = (fixture / "release-key.txt").read_text().strip()
        self.assertEqual(release_offer.verified(envelope, public), {**self.offer, "previous_sha256": None})
        release_offer.read(envelope, public)

    def test_every_file_is_required(self):
        for path in sorted(self.folder.iterdir()):
            with self.subTest(path.name):
                data = path.read_bytes()
                path.unlink()
                with self.assertRaises((Refused, FileNotFoundError)):
                    self.receipts()
                path.write_bytes(data)
        self.receipts()

    def test_packages_must_be_the_verified_regular_files(self):
        for name in ("BouBou.dmg", "BouBou-Setup.exe", "BouBou-linux-x64.tar.gz"):
            with self.subTest(name):
                (self.folder / name).write_bytes(PACKAGES[name].swapcase())
                self.refuses(f"Changed {name}", self.receipts)
                (self.folder / name).write_bytes(PACKAGES[name])
        deb = self.folder / "BouBou-linux-x64.deb"
        deb.write_bytes(b"unexpected")
        self.refuses("Changed Linux wrapper", self.receipts)
        deb.unlink()
        deb.symlink_to("BouBou-linux-x64.rpm")
        self.refuses("Missing BouBou-linux-x64.deb", self.receipts)

    def test_receipts_must_describe_this_build(self):
        mac, linux, windows = "macos-arm64.json", "linux-x64.json", "windows-signatures.json"
        for name, path, value, message in (
                (mac, ["version"], "1.2.4", "name or version"),
                (mac, ["name"], "BouBou-local.dmg", "name or version"),
                (mac, ["publisher"], "-", "ad hoc"),
                (mac, ["size"], 1, "Changed BouBou.dmg"),
                (linux, ["version"], "1.2.2", "name or version"),
                (linux, ["name"], "other.tar.gz", "name or version"),
                (windows, ["schema_version"], 2, "different build"),
                (windows, ["declared_source", "source_commit"], "f" * 40, "different build"),
                (windows, ["declared_source", "run_id"], "124", "different build"),
                (windows, ["files", 0, "path"], "Setup.exe", "outer Setup"),
                (windows, ["files", 0, "owner"], "vendor", "outer Setup")):
            with self.subTest(name, path=path):
                original = (self.folder / name).read_bytes()
                receipt = json.loads(original)
                field = receipt
                for key in path[:-1]:
                    field = field[key]
                field[path[-1]] = value
                (self.folder / name).write_text(json.dumps(receipt))
                self.refuses(message, self.receipts)
                (self.folder / name).write_bytes(original)

    def test_incomplete_or_inconsistent_offers_are_refused(self):
        for target in self.artifacts:
            with self.subTest(target):
                partial = {key: item for key, item in self.artifacts.items() if key != target}
                self.refuses("all platforms", release_offer.next_offer, SOURCE, partial, None, EXPIRES)
        for target, field, value, message in (
                ("macos-arm64", "url", "https://example.com/BouBou.dmg", "Invalid download"),
                ("macos-arm64", "size", 0, "Invalid download"),
                ("macos-arm64", "sha256", "A" * 64, "Invalid or withdrawn"),
                ("windows-x64", "payload_sha256", "6" * 64, "outer Setup"),
                ("linux-x64-deb", "payload_sha256", "6" * 64, "same payload"),
                ("linux-x64-rpm", "payload_sha256", "6" * 64, "same payload")):
            with self.subTest(target, field=field):
                artifacts = copy.deepcopy(self.artifacts)
                artifacts[target][field] = value
                self.refuses(message, release_offer.next_offer, SOURCE, artifacts, None, EXPIRES)
        self.refuses("stable version", release_offer.next_offer, {**SOURCE, "tag": "v1.2.4"}, self.artifacts, None,
                     EXPIRES)
        self.refuses("Invalid expires", release_offer.next_offer, SOURCE, self.artifacts, None, 0)

    def test_signature_is_deterministic_and_covers_every_byte(self):
        envelope = self.seal(self.offer)
        self.assertEqual(envelope, self.seal(dict(reversed(self.offer.items()))))
        self.assertEqual(release_offer.verified(envelope, self.public), self.offer)

        record = json.loads(envelope)
        forged = release_offer.encode(release_offer.canonical({**self.offer, "sequence": 2}))
        other = json.loads(release_offer.seal(self.offer, keys()[0]))["signature"]
        # The last character of 64 encoded bytes has four unused bits, so its successor decodes to the same bytes.
        alias = record["signature"][:-1] + chr(ord(record["signature"][-1]) + 1)
        for change, message in (({"signed": forged}, "Invalid release signature"),
                                ({"signature": other}, "Invalid release signature"),
                                ({"signature": record["signature"][:-2]}, "signature length"),
                                ({"signature": alias}, "Base64url")):
            with self.subTest(message, field=list(change)):
                self.refuses(message, release_offer.verified, json.dumps({**record, **change}).encode(), self.public)
        self.refuses("Invalid release signature", release_offer.read, envelope, keys()[1])
        self.refuses("installer limit", release_offer.verified, envelope + b" " * 65536, self.public)

    def test_commands_pin_the_exact_envelope_through_a_renewal(self):
        envelope = self.seal(self.offer)
        renewal = release_offer.next_offer(SOURCE, None, self.offer, RENEWED, action="renew")
        self.assertEqual(renewal, {**self.offer, "sequence": 2, "expires": RENEWED})
        renewed = self.seal(renewal)
        # The same signed offer in other bytes is another download.
        spaced = json.dumps(json.loads(envelope), indent=2).encode()

        _, first = release_offer.read(envelope, self.public)
        self.assertEqual(first["commands"].keys(), {"macos-arm64", "windows-x64", "linux-x64"})
        for current, expires in ((envelope, EXPIRES), (spaced, EXPIRES), (renewed, RENEWED)):
            _, result = release_offer.read(current, self.public)
            self.assertEqual(result["offer_sha256"], sha256(current))
            for target, line in result["commands"].items():
                with self.subTest(target, expires=expires):
                    self.assertEqual(line.count(sha256(current)), 1)
                    self.assertEqual(line, first["commands"][target].replace(sha256(envelope), sha256(current))
                                     .replace(str(EXPIRES), str(expires)))

    def test_renewal_only_extends_the_current_release(self):
        renew = {"action": "renew"}
        self.refuses("No current release", release_offer.next_offer, SOURCE, None, None, RENEWED, **renew)
        self.refuses("must extend", release_offer.next_offer, SOURCE, None, self.offer, EXPIRES, **renew)
        for field, value in (("version", "1.2.4"), ("commit", "f" * 40), ("tag_oid", "f" * 40), ("release_id", 8),
                             ("notes_sha256", "f" * 64)):
            for action in ("renew", "withdraw"):
                with self.subTest(field, action=action):
                    self.refuses("changed release identity", release_offer.next_offer, {**SOURCE, field: value}, None,
                                 self.offer, RENEWED, action=action)

    def test_versions_only_increase(self):
        def release(version, previous):
            source = {**SOURCE, "version": version, "tag": f"v{version}"}
            artifacts = {target: {**item, "url": item["url"].replace("1.2.3", version)}
                         for target, item in self.artifacts.items()}
            return release_offer.next_offer(source, artifacts, previous, RENEWED)

        newer = release("1.10.0", self.offer)
        self.assertEqual((newer["sequence"], newer["version"]), (2, "1.10.0"))
        for version in ("1.10.0", "1.9.9", "0.11.0"):
            with self.subTest(version):
                self.refuses("higher product version", release, version, newer)

    def test_withdrawal_removes_downloads_and_never_offers_their_bytes_again(self):
        digests = sorted({item[field] for item in self.artifacts.values() for field in ("sha256", "payload_sha256")})
        withdrawn = release_offer.next_offer(SOURCE, None, self.offer, RENEWED, action="withdraw")
        self.assertEqual(withdrawn, {**self.offer, "sequence": 2, "expires": RENEWED, "withdrawn": digests,
                                     "artifacts": {}})
        envelope = self.seal(withdrawn)
        self.assertEqual(release_offer.read(envelope, self.public)[1],
                         {"offer_sha256": sha256(envelope), "commands": {}})

        self.refuses("already withdrawn", release_offer.next_offer, SOURCE, None, withdrawn, RENEWED,
                     action="withdraw")
        self.refuses("higher product version", release_offer.next_offer, SOURCE, self.artifacts, withdrawn, RENEWED)
        source = {**SOURCE, "version": "1.2.4", "tag": "v1.2.4"}
        artifacts = {target: {**item, "url": item["url"].replace("1.2.3", "1.2.4")}
                     for target, item in self.artifacts.items()}
        self.refuses("withdrawn macos-arm64", release_offer.next_offer, source, artifacts, withdrawn, RENEWED)
        for target, item in artifacts.items():
            item["sha256"] = sha256(target.encode())
            item["payload_sha256"] = "7" * 64
        artifacts["windows-x64"]["payload_sha256"] = artifacts["windows-x64"]["sha256"]
        fixed = release_offer.next_offer(source, artifacts, withdrawn, RENEWED)
        self.assertEqual((fixed["sequence"], fixed["withdrawn"]), (3, digests))


if __name__ == "__main__":
    unittest.main()

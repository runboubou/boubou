import hashlib
from io import BytesIO
import json
from pathlib import Path, PureWindowsPath
import shutil
import stat
import struct
import subprocess
from tempfile import TemporaryDirectory
import tomllib
import unittest
from unittest.mock import patch
import warnings
import zipfile
import zlib

from check_windows_installer import (APP, CLI, LAUNCHER, MODELS, OTHERS, OURS, PACKAGE, TITLE, command_lock,
                                     files_in, lay, run_uninstaller, stage, verify_file, verify_receipt)
import pair
import release
import runtime

VERSION = "1.2.3-beta.4"
MANIFEST = f"""<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata><id>{PACKAGE}</id><title>{TITLE}</title><description>{TITLE}</description>
<authors>{TITLE}</authors><version>{VERSION}</version><channel>win</channel>
<mainExe>{APP}</mainExe><os>win</os><rid>win-x64</rid><machineArchitecture>x64</machineArchitecture>
<shortcutLocations>StartMenuRoot</shortcutLocations><shortcutAumid>velopack.{PACKAGE}</shortcutAumid>
<runtimeDependencies /></metadata></package>""".encode()

LICENSES = {"BouBou/LICENSE": b"MIT", "some-crate-1.0.0/LICENSE-MIT": b"MIT\r\n"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def pe_image(*, x86=False, certificate=False, tag=0):
    image = bytearray(1024)
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, 0x80)
    optional, directories = 0x98, 96 if x86 else 112
    optional_size = directories + 16 * 8
    struct.pack_into("<4sHHIIIHH", image, 0x80, b"PE\0\0", 0x14C if x86 else 0x8664,
                     1, 0, 0, 0, optional_size, 0x102 if x86 else 0x22)
    struct.pack_into("<H", image, optional, 0x10B if x86 else 0x20B)
    struct.pack_into("<I", image, optional + 4, 0x200)  # SizeOfCode
    struct.pack_into("<II", image, optional + 16, 0x1000, 0x1000)  # entry point, BaseOfCode
    struct.pack_into("<I" if x86 else "<Q", image, optional + (28 if x86 else 24), 0x400000)
    struct.pack_into("<II", image, optional + 32, 0x1000, 0x200)  # section/file alignment
    struct.pack_into("<HH", image, optional + 40, 6, 0)  # OS version
    struct.pack_into("<HH", image, optional + 48, 6, 0)  # subsystem version
    struct.pack_into("<II", image, optional + 56, 0x2000, 0x200)  # SizeOfImage, SizeOfHeaders
    struct.pack_into("<H", image, optional + 68, 2)  # GUI
    struct.pack_into("<IIII" if x86 else "<QQQQ", image, optional + 72,
                     0x100000, 0x1000, 0x100000, 0x1000)
    struct.pack_into("<I", image, optional + directories - 4, 16)
    struct.pack_into("<8sIIII12xI", image, optional + optional_size,
                     b".text", 0x200, 0x1000, 0x200, 0x200, 0x60000020)
    image[0x200:0x206] = bytes([0xB8, tag, 0, 0, 0, 0xC3])  # mov eax, tag; ret
    if certificate:
        struct.pack_into("<II", image, optional + directories + 32, len(image), 16)
        image += struct.pack("<IHH8s", 16, 0x200, 2, b"not-sig!")
    return bytes(image)


class Fixture:
    marker = bytes.fromhex("94f0b17b6893e02937eb34ef53aae7d42b54f5707ef5d6f57854983e5e94ed7d")
    app, update, stub, cli, launcher = (pe_image(tag=tag) for tag in (1, 2, 3, 5, 6))
    nuspec = f"{PACKAGE}.nuspec"
    sq_version = "lib/app/sq.version"
    app_member = f"lib/app/{APP}"
    cli_member = f"lib/app/{CLI}"
    launcher_member = f"lib/app/{LAUNCHER}"
    update_member = "lib/app/Squirrel.exe"
    stub_member = f"lib/app/{TITLE}_ExecutionStub.exe"
    entries = {
        nuspec: MANIFEST + b"\r\n",
        sq_version: MANIFEST,
        app_member: app,
        cli_member: cli,
        launcher_member: launcher,
        update_member: update,
        stub_member: stub,
        "_rels/.rels": (f'<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                       f'<Relationship Type="http://schemas.microsoft.com/packaging/2010/07/manifest" '
                       f'Target="/{nuspec}" Id="R1"/></Relationships>').encode(),
        "[Content_Types].xml": b'<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>',
    }

    def __init__(self, path, version=VERSION, app=None, cli=None):
        self.scratch = Path(path).resolve()
        self.version = version
        self.app = self.app if app is None else app
        self.entries = dict(self.entries)
        self.cli = self.cli if cli is None else cli
        self.entries |= {self.app_member: self.app, self.cli_member: self.cli}
        self.programs = {"desktop": digest(self.app), "cli": digest(self.cli), "cli-launcher": digest(self.launcher)}
        # Two versions share one folder of texts, as in pair.py.
        self.texts = (self.scratch.parent if self.scratch.name in pair.SLOTS else self.scratch) / "licenses"
        for relative, data in LICENSES.items():
            path = self.texts / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            self.entries[f"lib/app/licenses/{relative}"] = data
        for name in (self.nuspec, self.sq_version):
            self.entries[name] = self.entries[name].replace(VERSION.encode(), version.encode())
        output = self.scratch / "pack"
        output.mkdir()
        self.setup = output / f"{PACKAGE}-win-Setup.exe"
        self.package = output / f"{PACKAGE}-{version}-full.nupkg"

    def pack(self, entries):
        with zipfile.ZipFile(self.package, "w", zipfile.ZIP_DEFLATED) as archive:
            for name, data in entries:
                archive.writestr(name, data)

    def bundle(self, embedded=None, *, offset=1024, length=None, marker=True, duplicate=False):
        if embedded is None:
            embedded = self.package.read_bytes()
        if length is None:
            length = len(embedded)
        native = bytearray(pe_image())
        fields = struct.pack("<qq", offset, length) + self.marker
        if marker:
            native[0x220:0x220 + len(fields)] = fields
        if duplicate:
            native[0x260:0x260 + len(fields)] = fields
        self.setup.write_bytes(native + embedded)

    def inventory(self):
        with patch.object(stage, "UPDATE_SHA256", digest(self.update)):
            return stage.write_inventory(self.setup, self.package, self.scratch, self.version, self.texts,
                                         self.programs)

    def install(self):
        self.pack(self.entries.items())
        self.bundle()
        files = self.inventory()["files"]
        root = self.scratch / PACKAGE
        for relative, data in {
            f"current/{APP}": self.app, f"current/{CLI}": self.cli, f"current/{LAUNCHER}": self.launcher,
            "Update.exe": self.update, f"{TITLE}.exe": self.stub,
            "current/sq.version": MANIFEST, f"packages/{self.package.name}": self.package.read_bytes(),
            **{f"current/licenses/{name}": data for name, data in LICENSES.items()},
        }.items():
            target = root / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        return root, files


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.enterContext(patch.object(stage, "cargo_version", return_value=VERSION))
        self.proof = Fixture(self.root)
        self.workers = self.root / "workers"
        self.workers.mkdir()
        self.enterContext(patch.object(runtime, "vendors", return_value={}))
        for index, name in enumerate(runtime.WORKERS):
            (self.workers / name).write_bytes(pe_image(tag=index, certificate=True))
        (self.workers / runtime.RECEIPT).write_bytes(runtime.receipt(self.workers, cuda=False))
        for path in self.workers.iterdir():
            self.proof.entries[f"lib/app/{path.name}"] = path.read_bytes()
        self.proof.pack(self.proof.entries.items())
        self.proof.bundle()
        self.velopack = self.proof.setup
        self.velopack.write_bytes(self.velopack.read_bytes() + b"signature")
        self.setup = self.root / "setup.exe"
        self.setup.write_bytes(pe_image() + self.velopack.read_bytes() + b"signature")
        self.programs = self.root / "programs"
        self.programs.mkdir()
        for role, path in stage.programs(self.programs).items():
            path.write_bytes(self.proof.entries[stage.MEMBERS[role][0]])

    def lay_out(self):
        release.lay_out(self.setup, self.root / "pack", self.programs, self.proof.texts, self.root / "layout",
                        release.SIGNER, self.workers, cuda=False)

    def test_every_signed_file_is_laid_out_with_its_role(self):
        self.lay_out()
        tree = self.root / "layout/tree"
        files = json.loads((self.root / "layout/policy.json").read_text())["files"]
        self.assertEqual({name: file["role"] for name, file in files.items()}, {
            "BouBou-Setup.exe": "setup", stage.SETUP: "velopack-setup", APP: "desktop",
            CLI: "cli", LAUNCHER: "cli-launcher",
            "Update.exe": "updater-uninstaller", stage.STUB: "launcher-stub",
            **{name: "worker" for name in runtime.WORKERS}})
        self.assertEqual({path.name for path in tree.iterdir()}, files.keys())
        self.assertEqual([(tree / name).read_bytes() for name in (APP, CLI, LAUNCHER, "Update.exe", stage.STUB)],
                         [self.proof.app, self.proof.cli, self.proof.launcher, self.proof.update, self.proof.stub])

    def test_a_program_that_signing_changed_is_refused(self):
        for role, path in stage.programs(self.programs).items():
            original = path.read_bytes()
            path.write_bytes(pe_image(tag=90))
            with self.subTest(role=role), self.assertRaisesRegex(AssertionError, "Signing changed boubou-"):
                self.lay_out()
            path.write_bytes(original)
            shutil.rmtree(self.root / "layout")

    def test_both_hosts_pin_the_same_worker_receipt(self):
        receipt = self.workers / runtime.RECEIPT
        paths = stage.programs(self.programs)
        hosts = {role: paths[role] for role in ("desktop", "cli")}
        for path in hosts.values():
            path.write_bytes(pe_image() + digest(receipt.read_bytes()).encode())
        stage.require_receipt(paths, receipt)
        for role, path in hosts.items():
            original = path.read_bytes()
            path.write_bytes(pe_image() + digest(b"other workers").encode())
            with self.subTest(role=role), self.assertRaisesRegex(AssertionError, f"The {role} does not pin"):
                stage.require_receipt(paths, receipt)
            path.write_bytes(original)

    def test_worker_substitution_in_the_package_is_refused(self):
        name = next(iter(runtime.WORKERS))
        (self.workers / name).write_bytes(pe_image(tag=90, certificate=True))
        (self.workers / runtime.RECEIPT).write_bytes(runtime.receipt(self.workers, cuda=False))
        with self.assertRaisesRegex(AssertionError, "Changed worker file"):
            self.lay_out()

    def test_layers_that_differ_are_refused(self):
        original = self.setup.read_bytes()
        self.setup.write_bytes(original.replace(b"signature", b"another!!", 1))
        with self.assertRaisesRegex(AssertionError, "does not carry this Velopack Setup"):
            self.lay_out()
        self.setup.write_bytes(original)
        self.proof.package.write_bytes(self.proof.package.read_bytes() + b"x")
        with self.assertRaisesRegex(AssertionError, "carries another package"):
            self.lay_out()


class PE(unittest.TestCase):
    def test_identifies_actual_format_independently_of_suffix(self):
        with TemporaryDirectory() as folder:
            for name, data, expected in (
                ("renamed.txt", pe_image(x86=True, certificate=True), (0x14C, True)),
                ("extensionless", pe_image(), (0x8664, False)),
                ("native.pyd", pe_image(certificate=True), (0x8664, True)),
                ("text.exe", b"not executable", None),
            ):
                with self.subTest(name=name):
                    path = Path(folder) / name
                    path.write_bytes(data)
                    with path.open("rb") as file:
                        self.assertEqual(stage.pe.inspect(file, len(data)), expected)

    def test_rejects_malformed_headers_sections_and_certificate_ranges(self):
        original = pe_image(certificate=True)
        for offset, fmt, value, message in (
            (0x3C, "<I", 0xFFFFFFFF, "range"),
            (0x3C, "<I", 32, "signature"),
            (0x98, "<H", 0, "optional"),
            (0x98, "<H", 0x10B, "optional"),
            (0x98 + 108, "<I", 17, "header ranges"),
            (0x98 + 240 + 20, "<I", 0xFFFF, "section range"),
            (0x98 + 112 + 32, "<I", 0x200, "certificate table range"),
            (0x98 + 112 + 32, "<I", 0, "certificate table range"),
            (1024, "<I", 32, "certificate entry range"),
        ):
            with self.subTest(offset=offset, value=value), self.assertRaisesRegex(ValueError, message):
                mutated = bytearray(original)
                struct.pack_into(fmt, mutated, offset, value)
                stage.pe.inspect(BytesIO(mutated), len(mutated))
        for data in (b"MZ", original[:0x98], original[:-1]):
            with self.subTest(size=len(data)), self.assertRaisesRegex(ValueError, "range"):
                stage.pe.inspect(BytesIO(data), len(data))


class ToolArchive(unittest.TestCase):
    def test_rejects_bad_tool_bytes_before_extraction(self):
        expected = b"pinned"
        with TemporaryDirectory() as folder:
            for i, contents in enumerate((b"pinned+", b"pin", b"PINNED")):
                with self.subTest(contents=contents), self.assertRaisesRegex(AssertionError, "archive"):
                    stage.receive_tool(BytesIO(contents), Path(folder) / str(i),
                                       len(expected), digest(expected))


class FullPackage(unittest.TestCase):
    def test_inventory_records_source_and_installed_identity_outside_payload(self):
        with TemporaryDirectory() as folder:
            fixture = Fixture(folder)
            fixture.pack(fixture.entries.items())
            # The marker in the archive is data, not a second native bundle header.
            with zipfile.ZipFile(fixture.package, "a") as archive:
                archive.comment = fixture.marker
            fixture.bundle()
            inventory = fixture.inventory()
            report = fixture.scratch / stage.INVENTORY
            original = report.read_bytes()
            self.assertEqual(inventory, json.loads(original))
            self.assertEqual(inventory["review_status"], "review-pending")
            self.assertEqual(inventory["version"], VERSION)
            self.assertEqual(inventory["tool"]["sha256"], stage.TOOL_SHA256)
            self.assertNotIn(folder.encode(), original)
            self.assertEqual(set(fixture.setup.parent.iterdir()), {fixture.setup, fixture.package})
            files = inventory["files"]
            self.assertEqual(
                {role: entry["installed_path"] for role, entry in files.items() if "installed_path" in entry},
                {"desktop": f"current/{APP}", "cli": f"current/{CLI}", "cli-launcher": f"current/{LAUNCHER}",
                 "updater-uninstaller": "Update.exe",
                 "launcher-stub": f"{TITLE}.exe", "app-manifest": "current/sq.version",
                 "full-package": f"packages/{fixture.package.name}",
                 **{f"licenses/{name}": f"current/licenses/{name}" for name in LICENSES}},
            )
            for role, data in (
                ("setup", fixture.setup.read_bytes()), ("desktop", fixture.app),
                ("cli", fixture.cli), ("cli-launcher", fixture.launcher),
                ("updater-uninstaller", fixture.update), ("launcher-stub", fixture.stub),
                ("package-manifest", MANIFEST + b"\r\n"), ("app-manifest", MANIFEST),
                ("full-package", fixture.package.read_bytes()),
            ):
                with self.subTest(role=role):
                    self.assertEqual((files[role]["size"], files[role]["sha256"]), (len(data), digest(data)))
                    if data.startswith(b"MZ"):
                        self.assertEqual(files[role]["pe_machine"], 0x8664)
                        self.assertIs(files[role]["embedded_certificate_present"], False)
            fixture.inventory()
            self.assertEqual(report.read_bytes(), original)

    def test_rejects_missing_duplicate_aliased_redirected_or_unexpected_members(self):
        with TemporaryDirectory() as folder:
            fixture = Fixture(folder)
            entries = list(fixture.entries.items())
            alias = fixture.app_member.upper()
            symlink = zipfile.ZipInfo(fixture.stub_member)
            symlink.create_system = 3
            symlink.external_attr = (stat.S_IFLNK | 0o777) << 16
            reparse = zipfile.ZipInfo(fixture.stub_member)
            reparse.external_attr = stat.FILE_ATTRIBUTE_REPARSE_POINT
            extra_name = zipfile.ZipInfo(fixture.stub_member)
            alternate = b"unexpected.exe"
            extra_name.extra = struct.pack("<HHBI", 0x7075, 5 + len(alternate), 1,
                                           zlib.crc32(fixture.stub_member.encode())) + alternate
            without_stub = [(name, data) for name, data in entries if name != fixture.stub_member]
            without_cli = [(name, data) for name, data in entries if name != fixture.cli_member]
            for bad_entries, message in (
                (without_stub, "members"),
                (without_cli, "members"),
                (without_cli + [("lib/app/boubou.exe", fixture.cli)], "members"),
                (entries + [(fixture.app_member, fixture.app)], "members"),
                (entries + [(alias, fixture.app)], "members"),
                (entries + [("other.nuspec", MANIFEST)], "members"),
                (without_stub + [("lib/app/../" + f"{TITLE}_ExecutionStub.exe", fixture.stub)], "members"),
                (without_stub + [("lib\\app\\" + f"{TITLE}_ExecutionStub.exe", fixture.stub)], "members"),
                (entries + [("extra.pyd", fixture.stub)], "members"),
                (without_stub + [(fixture.stub_member + ".__symlink", b"target")], "members"),
                (without_stub + [(symlink, b"target")], "attributes"),
                (without_stub + [(reparse, fixture.stub)], "attributes"),
                (without_stub + [(extra_name, fixture.stub)], "attributes"),
            ):
                with self.subTest(member=bad_entries[-1][0]), warnings.catch_warnings():
                    warnings.filterwarnings("ignore", message="Duplicate name:", category=UserWarning)
                    fixture.pack(bad_entries)
                    with self.assertRaisesRegex(AssertionError, message):
                        stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_rejects_a_missing_unknown_or_changed_license_text(self):
        with TemporaryDirectory() as folder:
            fixture = Fixture(folder)
            text = "lib/app/licenses/BouBou/LICENSE"
            without = {name: data for name, data in fixture.entries.items() if name != text}
            for entries, message in ((without, f"members.*{text}"),
                                     (fixture.entries | {"lib/app/licenses/other.txt": b"x"}, "members.*other.txt"),
                                     (fixture.entries | {text: b"MIX"}, "Changed license text")):
                with self.subTest(message=message):
                    fixture.pack(entries.items())
                    with self.assertRaisesRegex(AssertionError, message):
                        stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_rejects_local_header_name_different_from_central_directory(self):
        with TemporaryDirectory() as folder:
            fixture = Fixture(folder)
            fixture.pack(fixture.entries.items())
            original = fixture.nuspec.encode()
            fixture.package.write_bytes(fixture.package.read_bytes().replace(original, original.lower(), 1))
            with self.assertRaisesRegex(zipfile.BadZipFile, "differ"):
                stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_rejects_wrong_byte_identity_format_or_manifest_relationship(self):
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixture = Fixture(folder)
            bad_manifest = MANIFEST.replace(VERSION.encode(), b"1.2.3")
            for name, data, message in (
                (fixture.app_member, pe_image(tag=4), "differs from its input"),
                (fixture.cli_member, pe_image(tag=4), "differs from its input"),
                (fixture.launcher_member, pe_image(tag=4), "differs from its input"),
                (fixture.cli_member, fixture.launcher, "differs from its input"),
                (fixture.update_member, pe_image(tag=4), "differs from its input"),
                (fixture.stub_member, b"not native", "not an AMD64 PE"),
                (fixture.stub_member, pe_image(x86=True), "not an AMD64 PE"),
                (fixture.nuspec, bad_manifest, "manifest version"),
                (fixture.sq_version, bad_manifest, "manifest version"),
                ("[Content_Types].xml", fixture.stub, "Unexpected executable content"),
                ("_rels/.rels", fixture.entries["_rels/.rels"].replace(b'Target="/', b'Target="/../'),
                 "manifest relationship"),
            ):
                with self.subTest(name=name, message=message):
                    fixture.pack((fixture.entries | {name: data}).items())
                    with self.assertRaisesRegex(AssertionError, message):
                        stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_rejects_utf16_in_either_manifest(self):
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixture = Fixture(folder)
            for name in (fixture.nuspec, fixture.sq_version):
                for encoding in ("utf-16", "utf-16-le"):
                    with self.subTest(name=name, encoding=encoding):
                        data = fixture.entries[name].decode("utf-8").encode(encoding)
                        fixture.pack((fixture.entries | {name: data}).items())
                        with self.assertRaisesRegex(AssertionError, "UTF-8 manifest"):
                            stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_utf8_bytes_require_a_matching_declaration_in_either_manifest(self):
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixture = Fixture(folder)
            for name, role in ((fixture.nuspec, "package-manifest"), (fixture.sq_version, "app-manifest")):
                for encoding, accepted in ((None, True), ("utf-8", True), ("UtF-8", True),
                                           ("UTF-16", False), ("ISO-8859-1", False)):
                    with self.subTest(name=name, encoding=encoding):
                        declaration = b"" if encoding is None else (
                            f'<?xml version="1.0" encoding="{encoding}"?>\r\n'.encode("utf-8"))
                        data = declaration + fixture.entries[name]
                        fixture.pack((fixture.entries | {name: data}).items())
                        if accepted:
                            files = stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)
                            self.assertEqual(files[role]["sha256"], digest(data))
                        else:
                            with self.assertRaisesRegex(AssertionError, "UTF-8 manifest declaration"):
                                stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_rejects_mismatched_bundle_bytes_and_invalid_ranges(self):
        with TemporaryDirectory() as folder:
            fixture = Fixture(folder)
            fixture.pack(fixture.entries.items())
            data = fixture.package.read_bytes()
            for args, message in (
                ({"offset": -1}, "bundle range"),
                ({"offset": 2**40}, "bundle range"),
                ({"length": -1}, "bundle range"),
                ({"length": len(data) + 1}, "bundle range"),
                ({"embedded": data + b"x", "length": len(data)}, "bundle range"),
                ({"embedded": data[:-1] + bytes([data[-1] ^ 1])}, "bundle bytes differ"),
                ({"marker": False}, "bundle marker"),
                ({"duplicate": True}, "bundle marker"),
            ):
                with self.subTest(args=args.keys()):
                    fixture.bundle(**args)
                    with self.assertRaisesRegex(AssertionError, message):
                        stage.verify_embedded_package(fixture.setup, fixture.package)

    def test_rejects_ambiguous_or_noncanonical_metadata_in_each_manifest(self):
        title = f"<title>{TITLE}</title>".encode()
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixture = Fixture(folder)
            for original, replacement, field in (
                (title, title * 2, "title"),
                (title, b"<description>" + title + b"</description>", "description"),
                (b"</metadata>", b"</metadata><metadata/>", "metadata"),
                (b"</metadata>", b"</metadata>" + title, "metadata"),
                (title, title + b'<other:title xmlns:other="urn:other">Example</other:title>', "title"),
                (b"StartMenuRoot", b"Start<![CDATA[Menu]]>Root", "shortcutlocations"),
                (b"</metadata>", b"<shortcutAmuid>velopack.Example</shortcutAmuid></metadata>", "shortcutamuid"),
                (b"<os>win</os>", b"<os>linux</os>", "os"),
                (b"<machineArchitecture>x64</machineArchitecture>", b"", "machinearchitecture"),
            ):
                for name in (fixture.nuspec, fixture.sq_version):
                    with self.subTest(name=name, replacement=replacement):
                        fixture.pack((fixture.entries | {name: MANIFEST.replace(original, replacement)}).items())
                        with self.assertRaisesRegex(AssertionError, f"manifest {field}"):
                            stage.verify_candidate(fixture.package, VERSION, fixture.texts, fixture.programs)

    def test_rejects_wrong_manifest_and_nonempty_dependencies_or_feed(self):
        for xml, field in [
            (MANIFEST.replace(VERSION.encode(), b"1.2.3"), "version"),
            (MANIFEST.replace(b"<runtimeDependencies />", b"<runtimeDependencies>net10</runtimeDependencies>"),
             "runtimedependencies"),
            (MANIFEST.replace(b"</metadata>", b"<updateFeed>https://example.test</updateFeed></metadata>"),
             "updatefeed"),
        ]:
            with self.subTest(field=field), self.assertRaisesRegex(AssertionError, field):
                stage.verify_manifest(xml, VERSION)


class InstalledIdentity(unittest.TestCase):
    def test_refuses_to_run_with_changed_program_updater_stub_manifest_or_cached_package(self):
        with TemporaryDirectory() as folder, patch("check_windows_installer.subprocess.run") as run:
            fixture = Fixture(folder)
            root, files = fixture.install()
            log = fixture.scratch / "uninstall.log"
            for entry in files.values():
                if relative := entry.get("installed_path"):
                    path = root / relative
                    data = path.read_bytes()
                    path.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
                    with self.subTest(path=relative), self.assertRaisesRegex(AssertionError, "differs"):
                        run_uninstaller(root, files, log, {})
                    run.assert_not_called()
                    path.write_bytes(data)
            run_uninstaller(root, files, log, {})
            run.assert_called_once_with([root / "Update.exe", "--uninstall", "--silent", "--log", log],
                                        env={}, check=True, timeout=90)

    def test_refuses_redirected_files_and_cache_directory_even_with_matching_bytes(self):
        with TemporaryDirectory() as folder, patch("check_windows_installer.subprocess.run") as run:
            fixture = Fixture(folder)
            root, files = fixture.install()
            for relative in (f"current/{APP}", f"current/{CLI}", f"current/{LAUNCHER}", "current/sq.version",
                             f"{TITLE}.exe", "packages"):
                path = root / relative
                target = fixture.scratch / path.name
                path.rename(target)
                path.symlink_to(target, target_is_directory=target.is_dir())
                with self.subTest(path=relative), self.assertRaisesRegex(AssertionError, "redirected"):
                    run_uninstaller(root, files, fixture.scratch / "uninstall.log", {})
                run.assert_not_called()
                path.unlink()
                target.rename(path)

    def test_refuses_missing_stub(self):
        with TemporaryDirectory() as folder, patch("check_windows_installer.subprocess.run") as run:
            fixture = Fixture(folder)
            root, files = fixture.install()
            (root / f"{TITLE}.exe").unlink()
            with self.assertRaises(FileNotFoundError):
                run_uninstaller(root, files, fixture.scratch / "uninstall.log", {})
            run.assert_not_called()

    def test_refuses_changed_setup_before_execution(self):
        with TemporaryDirectory() as folder:
            fixture = Fixture(folder)
            fixture.pack(fixture.entries.items())
            fixture.bundle()
            entry = fixture.inventory()["files"]["setup"]
            data = fixture.setup.read_bytes()
            fixture.setup.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
            with self.assertRaisesRegex(AssertionError, "Setup.exe differs"):
                verify_file(fixture.scratch, entry["path"], entry)


class PlayerData(unittest.TestCase):
    def test_lists_the_data_folder_without_what_a_link_leads_to(self):
        with TemporaryDirectory() as folder:
            home = Path(folder) / "BouBou"
            outside = lay(home)
            (home / "link").symlink_to(home.parent / "elsewhere", target_is_directory=True)
            self.assertEqual(files_in(home), sorted(OURS + MODELS + OTHERS))
            for path, contents in outside.items():
                self.assertFalse(path.is_relative_to(home))
                self.assertEqual(path.read_bytes(), contents)

    def test_only_a_command_lock_of_the_check_goes_again(self):
        with TemporaryDirectory() as folder:
            home = Path(folder) / "BouBou"
            with self.assertRaisesRegex(AssertionError, "failed check"), command_lock(home) as lock:
                self.assertTrue(lock.is_file())
                raise AssertionError("failed check")
            self.assertEqual(files_in(home), [])
            lock.write_bytes(b"user")
            with command_lock(home):
                pass
            self.assertEqual(lock.read_bytes(), b"user")


class Receipt(unittest.TestCase):
    def test_checks_per_user_paths_and_exact_quiet_command(self):
        root = PureWindowsPath(r"C:\Users\Runner\AppData\Local") / PACKAGE
        exe, update = root / "current" / APP, root / "Update.exe"
        fields = {"DisplayName": (TITLE, 1), "Publisher": (TITLE, 1),
                  "DisplayVersion": ("1.2.3", 1), "NoModify": (1, 4), "NoRepair": (1, 4),
                  "InstallLocation": (str(root).lower(), 1), "DisplayIcon": (str(exe), 1),
                  "UninstallString": (f'"{update}" --uninstall', 1),
                  "QuietUninstallString": (f'"{update}" --uninstall --silent', 1)}
        verify_receipt(fields.get, root, exe, update, VERSION)
        for key, corrupt in [
            ("InstallLocation", (r"C:\Program Files\BouBouApp", 1)),
            ("QuietUninstallString", (f'"{update}" --uninstall --silent --extra', 1)),
            ("QuietUninstallString", (f'"{update}" --uninstall --SILENT', 1)),
            ("QuietUninstallString", (r'"C:\Other\Update.exe" --uninstall --silent', 1)),
            ("QuietUninstallString", (fields["QuietUninstallString"][0], 2)),
        ]:
            with self.subTest(corrupt=corrupt), self.assertRaisesRegex(AssertionError, key):
                verify_receipt((fields | {key: corrupt}).get, root, exe, update, VERSION)


class Pair(unittest.TestCase):
    def make_pair(self, root):
        fixtures = []
        for slot, version, tag in zip(pair.SLOTS, pair.VERSIONS, (7, 8)):
            directory = Path(root) / slot
            directory.mkdir()
            fixture = Fixture(directory, version, pe_image(tag=tag), pe_image(tag=tag + 10))
            fixture.pack(fixture.entries.items())
            fixture.bundle()
            fixture.inventory()
            fixtures.append(fixture)
        receipts = [{"version": f.version, "programs": f.programs} for f in fixtures]
        return fixtures, receipts

    def test_valid_pair_and_wrong_receipt_order(self):
        with TemporaryDirectory() as root, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixtures, receipts = self.make_pair(root)
            records = pair.verify_pair(Path(root), receipts)
            self.assertEqual(records[0]["files"]["updater-uninstaller"]["sha256"],
                             records[1]["files"]["updater-uninstaller"]["sha256"])
            for bad in ([receipts[1], receipts[0]], [receipts[0], receipts[0]]):
                with self.assertRaises(AssertionError):
                    pair.verify_pair(Path(root), bad)

    def test_bad_manifests_and_wrong_compiler_output(self):
        with TemporaryDirectory() as root, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixtures, receipts = self.make_pair(root)
            for fixture in fixtures:
                for name in (fixture.nuspec, fixture.sq_version):
                    for old, new in ((PACKAGE.encode(), b"WrongPackage"),
                                     (f"velopack.{PACKAGE}".encode(), b"wrong.aumid"),
                                     (fixture.version.encode(), b"0.0.1-old")):
                        with self.subTest(slot=fixture.version, name=name, old=old):
                            entries = fixture.entries | {name: fixture.entries[name].replace(old, new)}
                            fixture.pack(entries.items())
                            fixture.bundle()
                            with self.assertRaises(AssertionError):
                                pair.verify_pair(Path(root), receipts)
                fixture.pack(fixture.entries.items())
                fixture.bundle()
                fixture.inventory()
            a, b = fixtures
            # The other version's desktop or CLI
            for role, member, data in (("desktop", b.app_member, a.app), ("cli", b.cli_member, a.cli)):
                b.pack((b.entries | {member: data}).items())
                b.bundle()
                stage.write_inventory(b.setup, b.package, b.scratch, b.version, b.texts,
                                      b.programs | {role: digest(data)})
                with self.subTest(role=role), self.assertRaisesRegex(AssertionError, "differs from its input"):
                    pair.verify_pair(Path(root), receipts)

    def test_exchanged_and_altered_files_are_rejected_without_rewriting_inventory(self):
        with TemporaryDirectory() as root, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixtures, receipts = self.make_pair(root)
            a, b = fixtures
            for attr in ("package", "setup"):
                left, right = getattr(a, attr), getattr(b, attr)
                original = left.read_bytes()
                left.write_bytes(right.read_bytes())
                before = (a.scratch / stage.INVENTORY).read_bytes()
                with self.assertRaises((AssertionError, zipfile.BadZipFile)):
                    pair.verify_pair(Path(root), receipts)
                self.assertEqual((a.scratch / stage.INVENTORY).read_bytes(), before)
                left.write_bytes(original)
            report = a.scratch / stage.INVENTORY
            original = report.read_bytes()
            for bad in ((b.scratch / stage.INVENTORY).read_bytes(), b"broken",
                        original.replace(b"current/boubou-desktop.exe", b"current/other.exe"),
                        original.replace(receipts[0]["programs"]["cli"].encode(), b"0" * 64),
                        original.replace(b'"pe_machine": 34404', b'"pe_machine": 332')):
                report.write_bytes(bad)
                with self.assertRaises(AssertionError):
                    pair.verify_pair(Path(root), receipts)
                self.assertEqual(report.read_bytes(), bad)
            report.unlink()
            with self.assertRaises(FileNotFoundError):
                pair.verify_pair(Path(root), receipts)
            report.write_bytes(original)
            data = bytearray(a.setup.read_bytes())
            data[0x205] ^= 1
            a.setup.write_bytes(data)
            with self.assertRaises(AssertionError):
                pair.verify_pair(Path(root), receipts)

    def test_fixture_rejects_signed_payload_roles(self):
        with TemporaryDirectory() as root, patch.object(stage, "UPDATE_SHA256", digest(Fixture.update)):
            fixtures, receipts = self.make_pair(root)
            fixture = fixtures[0]
            for member in (fixture.app_member, fixture.cli_member, fixture.launcher_member, fixture.update_member,
                           fixture.stub_member):
                signed = pe_image(certificate=True, tag=1)
                fixture.pack((fixture.entries | {member: signed}).items())
                fixture.bundle()
                with self.assertRaises(AssertionError):
                    pair.verify_pair(Path(root), receipts)
            fixture.pack(fixture.entries.items())
            fixture.bundle()
            image = bytearray(fixture.setup.read_bytes())
            struct.pack_into("<II", image, 0x98 + 112 + 32, 1024, 16)
            fixture.setup.write_bytes(image)
            with self.assertRaises(AssertionError):
                pair.verify_pair(Path(root), receipts)

    def test_each_setup_is_of_the_version_that_it_carries(self):
        with TemporaryDirectory() as folder:
            scratch = Path(folder)
            source, output = scratch / "src", scratch / "target" / pair.TARGET / "debug"
            source.mkdir()
            output.mkdir(parents=True)
            for name in ("Cargo.toml", "Cargo.lock"):
                shutil.copyfile(stage.ROOT / name, source / name)

            def pack(_, directory, *, version, **options):
                (directory / "pack").mkdir()
                (directory / "pack" / stage.SETUP).write_bytes(f"Velopack {version}".encode())

            def cargo_build(source, target, version, binary, BOUBOU_VELOPACK_SETUP):
                manifest = tomllib.loads((source / "Cargo.toml").read_text(encoding="utf-8"))
                compiled = manifest["workspace"]["package"]["version"].encode()
                (output / f"{binary}.exe").write_bytes(compiled + Path(BOUBOU_VELOPACK_SETUP).read_bytes())
                return subprocess.CompletedProcess([], 0)

            with patch.multiple(pair, export_source=lambda _: (source, "commit"), cargo_build=cargo_build,
                                build_programs=lambda *_: {}), \
                    patch.multiple(stage, prepare_tool=lambda _: None, pack=pack, require_clean_start=lambda _: None), \
                    patch.object(pair.licenses, "build"):
                pair.build_pair(scratch)
                for slot, version in zip(pair.SLOTS, pair.VERSIONS):
                    self.assertEqual((scratch / f"BouBou-Setup-{slot}.exe").read_bytes(),
                                     f"{version}Velopack {version}".encode())
                # The source is of the second version now.
                with self.assertRaisesRegex(AssertionError, "another version than what it carries"):
                    pair.build_setup(source, scratch / "target", pair.VERSIONS[0],
                                     scratch / "A/pack" / stage.SETUP, scratch / "mixed.exe")

    def test_rewrites_real_repository_templates(self):
        manifest = (stage.ROOT / "Cargo.toml").read_text(encoding="utf-8")
        lock = (stage.ROOT / "Cargo.lock").read_text(encoding="utf-8")
        with TemporaryDirectory() as folder:
            pair.set_fixture_version(Path(folder), manifest, lock, pair.VERSIONS[0])
            packages = tomllib.loads((Path(folder) / "Cargo.lock").read_text())["package"]
            self.assertEqual({p["version"] for p in packages if "source" not in p}, {pair.VERSIONS[0]})

    def test_scoped_version_rewrite(self):
        manifest = '[workspace.package]\nversion = "1.0.0"\n\n[workspace]\nmembers = []\n'
        lock = "version = 4\n" + "".join(
            f'\n[[package]]\nname = "{name}"\nversion = "1.0.0"\n'
            for name in ("boubou", "boubou-runtime", "boubou-desktop", "boubou-game-link", "boubou-server",
                         *pair.licenses.NATIVE["WORKERS"], "unrelated"))
        with TemporaryDirectory() as folder:
            source = Path(folder)
            pair.set_fixture_version(source, manifest, lock, pair.VERSIONS[0])
            self.assertIn('name = "unrelated"\nversion = "1.0.0"',
                          (source / "Cargo.lock").read_text())
            for bad in (lock.replace('name = "boubou"', 'name = "missing"'),
                        lock + '\n[[package]]\nname = "boubou"\nversion = "1.0.0"\n',
                        lock.replace('version = "1.0.0"', 'version = "1.0.1"', 1)):
                with self.assertRaises(AssertionError):
                    pair.set_fixture_version(source, manifest, bad, pair.VERSIONS[0])


if __name__ == "__main__":
    unittest.main()

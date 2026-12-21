import hashlib
from io import BytesIO
from pathlib import Path, PureWindowsPath
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import warnings
import zipfile

from check_windows_installer import APP, MANIFEST_MISMATCH, PACKAGE, run_uninstaller, stage, verify_receipt

VERSION = "1.2.3-beta.4"
MANIFEST = f"""<package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd">
<metadata><id>{PACKAGE}</id><title>{PACKAGE}</title><version>{VERSION}</version>
<mainExe>{APP}</mainExe><shortcutLocations>StartMenuRoot</shortcutLocations>
<runtimeDependencies /></metadata></package>""".encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


class ToolArchive(unittest.TestCase):
    def test_rejects_bad_tool_bytes_before_extraction(self):
        expected = b"pinned"
        with TemporaryDirectory() as folder:
            for i, contents in enumerate((b"pinned+", b"pin", b"PINNED")):
                with self.subTest(contents=contents), self.assertRaisesRegex(AssertionError, "archive"):
                    stage.receive_tool(BytesIO(contents), Path(folder) / str(i),
                                       len(expected), digest(expected))


class FullPackage(unittest.TestCase):
    def test_rejects_changed_updater_app_or_payload(self):
        app, updater = b"desktop", b"update"
        correct = [(APP, app), ("Squirrel.exe", updater), ("sq.version", MANIFEST),
                   (f"{PACKAGE}_ExecutionStub.exe", b"stub")]
        variants = [([], [], None), ([(APP, b"other")], [], APP),
                    ([("Squirrel.exe", b"other")], [], "Squirrel.exe"),
                    ([("feed.json", b"extra")], [], "payload"),
                    ([(APP, app), (APP, app)], [], "payload"),
                    ([], [("other.nuspec", MANIFEST)], "root manifest")]
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(updater)):
            archive = Path(folder) / "candidate.nupkg"
            for changes, extra, error in variants:
                unchanged = [(name, data) for name, data in correct if name not in dict(changes)]
                with self.subTest(changes=changes, extra=extra), warnings.catch_warnings():
                    warnings.filterwarnings("ignore", message="Duplicate name:", category=UserWarning)
                    with zipfile.ZipFile(archive, "w") as z:
                        z.writestr(f"{PACKAGE}.nuspec", MANIFEST + b"\r\n")
                        for name, data in unchanged + changes:
                            z.writestr(f"lib/app/{name}", data)
                        for name, data in extra:
                            z.writestr(name, data)
                    if error:
                        with self.assertRaisesRegex(AssertionError, error):
                            stage.verify_candidate(archive, VERSION, digest(app))
                    else:
                        self.assertEqual(stage.verify_candidate(archive, VERSION, digest(app)), digest(MANIFEST))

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


class Uninstaller(unittest.TestCase):
    def test_refuses_to_run_pinned_updater_with_changed_or_redirected_hook(self):
        app, updater = b"desktop", b"update"
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(updater)):
            scratch = Path(folder).resolve()
            root = scratch / PACKAGE
            current = root / "current"
            current.mkdir(parents=True)
            update, exe = root / "Update.exe", current / APP
            update.write_bytes(updater)
            (current / "sq.version").write_bytes(MANIFEST)
            exe.write_bytes(b"changed")
            target = scratch / APP
            target.write_bytes(app)
            for problem, message in [("changed", "differs"), ("redirected", "redirected")]:
                if problem == "redirected":
                    exe.unlink()
                    exe.symlink_to(target)
                with self.subTest(problem=problem), patch("check_windows_installer.subprocess.run") as run:
                    with self.assertRaisesRegex(AssertionError, message):
                        run_uninstaller(root, digest(app), digest(MANIFEST), scratch / "uninstall.log", {})
                    run.assert_not_called()
                    self.assertTrue(update.is_file())
                    self.assertTrue(exe.is_file())

    def test_refuses_byte_changed_or_redirected_manifest(self):
        app, updater = b"desktop", b"update"
        with TemporaryDirectory() as folder, patch.object(stage, "UPDATE_SHA256", digest(updater)):
            scratch = Path(folder).resolve()
            root = scratch / PACKAGE
            current = root / "current"
            current.mkdir(parents=True)
            (root / "Update.exe").write_bytes(updater)
            (current / APP).write_bytes(app)
            manifest = current / "sq.version"
            manifest.write_bytes(MANIFEST + b"\n")
            with self.assertRaisesRegex(AssertionError, MANIFEST_MISMATCH):
                run_uninstaller(root, digest(app), digest(MANIFEST), scratch / "uninstall.log", {})
            target = scratch / "sq.version"
            target.write_bytes(MANIFEST)
            manifest.unlink()
            manifest.symlink_to(target)
            with self.assertRaisesRegex(AssertionError, "redirected.*sq.version"):
                run_uninstaller(root, digest(app), digest(MANIFEST), scratch / "uninstall.log", {})


class Receipt(unittest.TestCase):
    def test_checks_per_user_paths_and_exact_quiet_command(self):
        root = PureWindowsPath(r"C:\Users\Runner\AppData\Local") / PACKAGE
        exe, update = root / "current" / APP, root / "Update.exe"
        fields = {"DisplayName": (PACKAGE, 1), "Publisher": (PACKAGE, 1),
                  "DisplayVersion": ("1.2.3", 1), "NoModify": (1, 4), "NoRepair": (1, 4),
                  "InstallLocation": (str(root).lower(), 1), "DisplayIcon": (str(exe), 1),
                  "UninstallString": (f'"{update}" --uninstall', 1),
                  "QuietUninstallString": (f'"{update}" --uninstall --silent', 1)}
        verify_receipt(fields.get, root, exe, update, VERSION)
        for key, corrupt in [
            ("InstallLocation", (r"C:\Program Files\BouBouSetupProof", 1)),
            ("QuietUninstallString", (f'"{update}" --uninstall --silent --extra', 1)),
            ("QuietUninstallString", (f'"{update}" --uninstall --SILENT', 1)),
            ("QuietUninstallString", (r'"C:\Other\Update.exe" --uninstall --silent', 1)),
            ("QuietUninstallString", (fields["QuietUninstallString"][0], 2)),
        ]:
            with self.subTest(corrupt=corrupt), self.assertRaisesRegex(AssertionError, key):
                verify_receipt((fields | {key: corrupt}).get, root, exe, update, VERSION)


if __name__ == "__main__":
    unittest.main()

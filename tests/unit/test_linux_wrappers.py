"""The Linux .deb and .rpm wrappers around a small payload."""

import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
WRAPPERS = runpy.run_path(str(ROOT / "desktop/packaging/linux/wrappers.py"))
PAYLOAD = "usr/lib/boubou-installer"
ENTRY = "usr/share/applications/com.runboubou.boubou-installer.desktop"
# Each stand-in keeps what the real tool would read. The .deb is its last argument.
DPKG_DEB = '#!/bin/sh\nfor deb; do tree=$last; last=$deb; done\ncp -Rp "$tree" "$deb"\n'
RPMBUILD = '#!/bin/sh\nfor spec; do :; done\ncp "$spec" "$KEPT"\nprintf "%s\\n" "$@" > "$KEPT.arguments"\n'


class LinuxWrappers(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.stage = self.work / "a stage/BouBou"
        (self.stage / "licenses").mkdir(parents=True)
        # An executable that is not world-readable, as after extraction under a strict umask.
        shutil.copyfile("/bin/sh", self.stage / "BouBou")
        (self.stage / "BouBou").chmod(0o700)
        (self.stage / "licenses/BouBou.txt").write_text("License")
        (self.stage / "licenses").chmod(0o700)
        (self.stage / "inventory.json").write_text(json.dumps({"version": "1.2.0-beta.10", "files": {}}))
        self.output = self.work / "an output"

    def check_tree(self, tree):
        payload = tree / PAYLOAD
        files = {path.relative_to(self.stage) for path in self.stage.rglob("*")}
        self.assertEqual({path.relative_to(payload) for path in payload.rglob("*")}, files)
        for name in files:
            if (self.stage / name).is_file():
                self.assertEqual((payload / name).read_bytes(), (self.stage / name).read_bytes())
        modes = {name: (payload / name).stat().st_mode & 0o777 for name in ("BouBou", "licenses", "inventory.json")}
        self.assertEqual(modes, {"BouBou": 0o755, "licenses": 0o755, "inventory.json": 0o644})
        self.assertIn(f"\nExec=/{PAYLOAD}/BouBou --install\n", (tree / ENTRY).read_text())
        self.assertEqual({path.relative_to(tree).as_posix() for path in tree.rglob("*")
                          if path.is_file() and payload not in path.parents and path.parent.name != "DEBIAN"}, {ENTRY})

    def test_both_tools_receive_the_exact_payload_and_no_scripts(self):
        tools = self.work / "bin"
        tools.mkdir()
        for name, script in (("dpkg-deb", DPKG_DEB), ("rpmbuild", RPMBUILD)):
            (tools / name).write_text(script)
            (tools / name).chmod(0o755)
        kept = self.work / "spec"
        with patch.dict(os.environ, PATH=f"{tools}:{os.environ['PATH']}", KEPT=str(kept)):
            WRAPPERS["wrap"](self.stage, self.output)

        self.assertEqual([path.name for path in self.output.iterdir()], ["BouBou-linux-x64.deb"])
        deb = self.output / "BouBou-linux-x64.deb"
        self.check_tree(deb)
        self.assertEqual([path.name for path in (deb / "DEBIAN").iterdir()], ["control"])
        control = (deb / "DEBIAN/control").read_text()
        self.assertIn("\nVersion: 1.2.0~beta.10\n", control)
        self.assertNotIn("Depends", control)
        spec = kept.read_text()
        self.assertIn("\nVersion: 1.2.0~beta.10\n", spec)
        self.assertIn('\ncp -a "%{tree}/usr" "%{buildroot}/"\n', spec)
        self.assertNotRegex(spec, r"(?m)^%(pre|post|trigger)")

    @unittest.skipUnless(shutil.which("dpkg-deb"), "needs dpkg-deb")
    def test_the_native_deb(self):
        tree = self.work / "tree"
        WRAPPERS["lay_out"](self.stage, tree)
        self.output.mkdir()
        WRAPPERS["build_deb"](tree, "1.2.0~beta.10", self.output)
        deb = self.output / "BouBou-linux-x64.deb"
        subprocess.run(["dpkg-deb", "--raw-extract", deb, self.work / "deb"], check=True)
        self.check_tree(self.work / "deb")
        for newer in ("1.2.0", "1.2.0~beta.11"):
            subprocess.run(["dpkg", "--compare-versions", "1.2.0~beta.10", "lt", newer], check=True)

    @unittest.skipUnless(shutil.which("rpmbuild"), "needs rpmbuild")
    def test_the_native_rpm(self):
        tree = self.work / "tree"
        WRAPPERS["lay_out"](self.stage, tree)
        self.output.mkdir()
        WRAPPERS["build_rpm"](tree, "1.2.0~beta.10", self.work, self.output)
        rpm = self.output / "BouBou-linux-x64.rpm"

        def query(*options):
            return subprocess.check_output(["rpm", "-qp", *options, rpm], text=True).splitlines()

        installed = {f"/{PAYLOAD}", f"/{ENTRY}", *(f"/{PAYLOAD}/{path.relative_to(self.stage)}"
                                                 for path in self.stage.rglob("*"))}
        self.assertEqual(set(query("--list")), installed)
        self.assertEqual(query("--scripts"), [])
        self.assertEqual([name for name in query("--requires") if not name.startswith("rpmlib(")], [])
        files = query("--qf", "[%{FILENAMES} %{FILEMODES:perms} %{FILEUSERNAME} %{FILEDIGESTS}\n]")
        digest = subprocess.check_output(["sha256sum", self.stage / "BouBou"], text=True).split()[0]
        self.assertIn(f"/{PAYLOAD}/BouBou -rwxr-xr-x root {digest}", files)


if __name__ == "__main__":
    unittest.main()

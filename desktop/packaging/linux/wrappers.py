"""Wrap the extracted Linux payload in unsigned .deb and .rpm packages named BouBou Installer.

Run on Linux with dpkg-deb and rpmbuild on PATH. STAGE is the BouBou folder of the exact release archive.
OUTPUT receives BouBou-linux-x64.deb and BouBou-linux-x64.rpm. Each installs a copy of the payload and an
application entry that installs BouBou for the account that opens it. Neither runs scripts.
"""
import argparse
import json
import shutil
import subprocess
import tempfile
from pathlib import Path

PAYLOAD = "usr/lib/boubou-installer"
ENTRY = "usr/share/applications/com.runboubou.boubou-installer.desktop"
SUMMARY = "Install BouBou for your account"

DESKTOP = f"""[Desktop Entry]
Type=Application
Name=BouBou Installer
Exec=/{PAYLOAD}/BouBou --install
Icon=/{PAYLOAD}/boubou.png
Terminal=false
Categories=Utility;
"""

CONTROL = f"""Package: boubou-installer
Version: {{version}}
Architecture: amd64
Maintainer: BouBou
Section: utils
Priority: optional
Homepage: https://runboubou.com
Description: {SUMMARY}
"""

# rpmbuild would otherwise strip the programs, link their build IDs and require every library they can use.
SPEC = f"""%global debug_package %{{{{nil}}}}
%global __spec_install_post %{{{{nil}}}}
%global _build_id_links none
Name: boubou-installer
Version: {{version}}
Release: 1
Summary: {SUMMARY}
License: MIT
URL: https://runboubou.com
AutoReqProv: no

%description
{SUMMARY}.

%install
mkdir -p "%{{{{buildroot}}}}"
cp -a "%{{{{tree}}}}/usr" "%{{{{buildroot}}}}/"

%files
/{PAYLOAD}
/{ENTRY}
"""


def lay_out(stage, tree):
    """The files both packages install, with modes that do not depend on the umask here or at extraction."""
    shutil.copytree(stage, tree / PAYLOAD)
    entry = tree / ENTRY
    entry.parent.mkdir(parents=True)
    entry.write_text(DESKTOP)
    for path in (tree, *tree.rglob("*")):
        path.chmod(0o755 if path.is_dir() or path.stat().st_mode & 0o100 else 0o644)


def build_deb(tree, version, output):
    control = tree / "DEBIAN/control"
    control.parent.mkdir()
    control.parent.chmod(0o755)
    control.write_text(CONTROL.format(version=version))
    subprocess.run(["dpkg-deb", "--root-owner-group", "--build", tree, output / "BouBou-linux-x64.deb"], check=True)


def build_rpm(tree, version, work, output):
    spec = work / "boubou-installer.spec"
    spec.write_text(SPEC.format(version=version))
    macros = {"_topdir": work / "rpm", "_rpmdir": output, "_build_name_fmt": "BouBou-linux-x64.rpm", "tree": tree}
    defines = [argument for name, value in macros.items() for argument in ("--define", f"{name} {value}")]
    subprocess.run(["rpmbuild", "-bb", "--target", "x86_64", *defines, spec], check=True)


def wrap(stage, output):
    # Both formats sort ~ before the release itself, as SemVer does with a prerelease.
    version = json.loads((stage / "inventory.json").read_text())["version"].replace("-", "~")
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as work:
        work = Path(work)
        tree = work / "tree"
        lay_out(stage, tree)
        build_deb(tree, version, output)
        build_rpm(tree, version, work, output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("stage", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    wrap(args.stage.resolve(), args.output.resolve())

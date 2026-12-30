"""Sign, pack and verify a whole Setup with the test certificate of test_windows_signatures_fixture.ps1."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

REPO = Path(__file__).resolve().parents[2]
WINDOWS = REPO / "desktop/packaging/windows"
sys.path.insert(0, str(WINDOWS))
import licenses
import public_files
import release
import runtime
import stage

TARGET = "x86_64-pc-windows-msvc"


def verify(layout, inventory):
    return subprocess.run([sys.executable, "-B", WINDOWS / "verify_signatures.py", "--root", layout / "tree",
                           "--policy", layout / "policy.json", "--source-commit", "a" * 40, "--run-id", "1",
                           "--run-attempt", "1", "--output", inventory], capture_output=True, text=True, timeout=120)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workers", type=Path, required=True)
    parser.add_argument("--signtool", type=Path, required=True)
    parser.add_argument("--signer", type=Path, required=True, help="The test signer's entry for the policy")
    parser.add_argument("--sign", required=True, help="SignTool's options for the test certificate")
    args = parser.parse_args()
    programs = REPO / "target" / TARGET / "debug"
    with TemporaryDirectory(prefix="release-", dir=os.environ["RUNNER_TEMP"]) as scratch:
        scratch = Path(scratch).resolve()
        packed, texts = scratch / "packed", scratch / "licenses"
        licenses.build(texts)
        workers = scratch / "workers"
        shutil.copytree(args.workers / "tree", workers, ignore=shutil.ignore_patterns(runtime.RECEIPT))
        subprocess.run([args.signtool, "sign", *args.sign.split(), *(workers / name for name in runtime.WORKERS)],
                       check=True, timeout=180)
        runtime.compare(args.workers, workers, cuda=False)
        receipt = workers / runtime.RECEIPT
        receipt.write_bytes(runtime.receipt(workers, cuda=False))
        # Signing changes every worker digest. Pin the signed fixture just like the release hosts.
        subprocess.run(["cargo", "build", "--locked", "--target", TARGET,
                        *(flag for name in stage.PROGRAMS.values() for flag in ("--bin", name))],
                       cwd=REPO, check=True, timeout=300,
                       env=dict(os.environ, BOUBOU_WINDOWS_WORKERS_SHA256=runtime.digest(receipt)))
        stage.require_receipt(stage.programs(programs), receipt)
        release.pack(programs, texts, packed, ["--signParams", args.sign], workers, cuda=False)
        subprocess.run(["cargo", "build", "--locked", "--target", TARGET, "--bin", "boubou-setup"], cwd=REPO, check=True,
                       env=dict(os.environ, BOUBOU_VELOPACK_SETUP=str(packed / stage.SETUP)), timeout=300)
        setup = programs / "boubou-setup.exe"
        subprocess.run([args.signtool, "sign", *args.sign.split(), setup], check=True, timeout=120)

        signer = json.loads(args.signer.read_text(encoding="utf-8-sig"))
        release.lay_out(setup, packed, programs, texts, scratch / "layout", signer, workers, cuda=False)
        inventory = scratch / "inventory.json"
        result = verify(scratch / "layout", inventory)
        stage.require(result.returncode == 0, result.stderr)
        files = json.loads(inventory.read_bytes())["files"]
        stage.require({file["path"] for file in files} == {
            release.BOUBOU_SETUP, stage.SETUP, stage.APP, stage.CLI, stage.LAUNCHER, "Update.exe", stage.STUB,
            *runtime.WORKERS, *runtime.vendors(False)}, f"Unexpected inventory: {files}")

        # The real files and inventory: only BouBou Setup may be public.
        public = scratch / "public"
        public.mkdir()
        shutil.copyfile(setup, public / release.BOUBOU_SETUP)
        target = f"{public_files.DOWNLOADS}/{stage.cargo_version()}/{release.BOUBOU_SETUP}"
        approved = {release.BOUBOU_SETUP: stage.digest_file(setup)}
        stage.require(public_files.check(public, target, inventory, approved) == stage.digest_file(setup),
                      "The player would get another Setup")
        shutil.copyfile(packed / stage.SETUP, public / "notes.txt")
        try:
            public_files.check(public, target, inventory, approved)
        except AssertionError as error:
            stage.require("velopack-setup" in str(error), f"Unexpected refusal: {error}")
        else:
            raise AssertionError("Velopack's own Setup passed as a public file")

        # The test certificate has our name. Without our EKU and root it is still not ours.
        release.lay_out(setup, packed, programs, texts, scratch / "other", release.SIGNER, workers, cuda=False)
        result = verify(scratch / "other", scratch / "other.json")
        print(result.stderr)
        stage.require(result.returncode == 1 and signer["publisher"] in result.stderr
                      and signer["eku"] in result.stderr, "The verifier did not show the unexpected signer")
    print(f"Verified {len(files)} signed files, from BouBou Setup to the installed programs.")


if __name__ == "__main__":
    main()

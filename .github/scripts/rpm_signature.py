"""Check the signing key, sign an RPM in place, or verify it against the BouBou RPM certificate.

Use the stock Ubuntu gpg and rpm packages. Check and sign read an unencrypted ASCII-armored
signing key from BOUBOU_RPM_SIGNING_KEY. Verify never needs a secret.
"""

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

CERTIFICATE = Path(__file__).resolve().parents[2] / "desktop/packaging/linux/boubou-rpm.asc"


def run(home, *command, check=True, **options):
    """Run a system tool without this process's environment or the account's GnuPG and RPM settings."""
    env = {"PATH": "/usr/bin:/bin", "HOME": home, "GNUPGHOME": home, "LC_ALL": "C"}
    return subprocess.run(command, env=env, stdout=subprocess.PIPE, text=True, check=check, **options).stdout


def fingerprint(home, *listing):
    """Return the fingerprint of the only listed key, which must be a current RSA signing key."""
    rows = [line.split(":") for line in run(home, "gpg", "--batch", "--with-colons", *listing).splitlines()]
    keys = [row for row in rows if row[0] in {"pub", "sub", "sec", "ssb"}]
    if len(keys) != 1:
        raise ValueError("Expected one RPM key without subkeys")
    _, validity, bits, algorithm, *_ = keys[0]
    # Every primary key can certify. Uppercase letters summarize the whole key.
    usage = {letter for letter in keys[0][11] if letter.islower()} - {"c"}
    if validity in {"i", "r", "e"} or algorithm != "1" or bits not in {"3072", "4096"} or usage != {"s"}:
        raise ValueError("Expected a current RSA-3072 or RSA-4096 signing-only RPM key")
    value, = (row[9] for row in rows if row[0] == "fpr")
    if not re.fullmatch("[A-F0-9]{40}", value):
        raise ValueError("Expected a full OpenPGP v4 fingerprint")
    return value


def verify(file):
    with TemporaryDirectory() as home:
        fingerprint(home, "--show-keys", CERTIFICATE)
        database = ("--dbpath", f"{home}/rpmdb")
        run(home, "rpmdb", *database, "--initdb")
        run(home, "rpmkeys", *database, "--import", CERTIFICATE)
        # By default RPM 4 accepts an unsigned package whose digests match.
        report = run(home, "rpmkeys", *database, "--define", "_pkgverify_level all", "--checksig", "--verbose", file)
        if not re.search(r"^\s*Header .*signature.*: OK$", report, re.IGNORECASE | re.MULTILINE):
            raise ValueError(f"No verified header signature\n{report}")
        print(report, end="")


def sign(file=None):
    """With no file, check the key pair before any platform can reserve the release version."""
    secret = os.environ.pop("BOUBOU_RPM_SIGNING_KEY", "")
    if not secret.strip():
        raise ValueError("Missing BOUBOU_RPM_SIGNING_KEY")
    with TemporaryDirectory() as home:
        expected = fingerprint(home, "--show-keys", CERTIFICATE)
        try:
            # gpg can quote lines of a malformed key in its errors.
            run(home, "gpg", "--batch", "--import", input=secret, stderr=subprocess.DEVNULL)
            if fingerprint(home, "--list-secret-keys") != expected:
                raise ValueError("The signing key does not match the checked-in certificate")
            if file is None:
                # A matching but locked key can be imported and listed. Prove unattended signing works.
                run(home, "gpg", "--batch", "--pinentry-mode", "error", "--local-user", expected,
                    "--output", f"{home}/proof.sig", "--detach-sign", CERTIFICATE)
                return
            macros = {"__gpg": "/usr/bin/gpg", "_gpg_name": expected, "_gpg_digest_algo": "sha256",
                      "_gpg_sign_cmd_extra_args": "--batch"}
            defines = [argument for name, value in macros.items() for argument in ("--define", f"{name} {value}")]
            run(home, "rpmsign", *defines, "--addsign", file)
        finally:
            run(home, "gpgconf", "--kill", "gpg-agent", check=False)
    verify(file)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(required=True, dest="action")
    actions.add_parser("check")
    for action in ("sign", "verify"):
        actions.add_parser(action).add_argument("file", type=Path)
    args = parser.parse_args()
    try:
        if args.action == "check":
            sign()
        else:
            {"sign": sign, "verify": verify}[args.action](args.file.resolve(strict=True))
    except subprocess.CalledProcessError as error:
        sys.exit(f"{error.cmd[0]} failed with status {error.returncode}\n{error.stdout}")

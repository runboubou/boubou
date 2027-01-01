"""The signing key reaches only gpg's input, and matching digests alone never pass verification."""

from contextlib import redirect_stdout
import io
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import rpm_signature

SECRET = "fake secret key"
PACKAGE = Path("/work/BouBou-linux-x64.rpm")
DIGESTS = f"{PACKAGE}:\n    Header SHA256 digest: OK\n    Payload SHA256 digest: OK\n"
RPM4 = DIGESTS + "    Header V4 RSA/SHA256 Signature, key ID aaaaaaaa: OK\n"
RPM6 = DIGESTS + f"    Header OpenPGP V4 RSA/SHA256 signature, key fingerprint: {'a' * 40}: OK\n"


def listing(kind="pub", validity="-", bits="4096", algorithm="1", usage="scSC", name="A", extra=""):
    return (f"{kind}:{validity}:{bits}:{algorithm}:{name * 16}:1:::-:::{usage}::::::23::0:\n"
            f"fpr:::::::::{name * 40}:\nuid:-::::1::0::BouBou::::::::::0:\n{extra}")


class RpmSignature(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.public, self.secret, self.report, self.status = listing(), listing("sec"), RPM4, 0
        self.enterContext(patch.object(rpm_signature.subprocess, "run", self.tool))
        self.enterContext(patch.dict(os.environ, {"BOUBOU_RPM_SIGNING_KEY": SECRET}))
        self.enterContext(redirect_stdout(io.StringIO()))

    def tool(self, command, **options):
        self.assertTrue(Path(options["env"]["GNUPGHOME"]).is_dir())
        self.calls.append((command, options))
        output = ""
        if "--show-keys" in command:
            output = self.public
        elif "--list-secret-keys" in command:
            output = self.secret
        elif "--checksig" in command:
            output = self.report
            if self.status:
                raise subprocess.CalledProcessError(self.status, command, output)
        return subprocess.CompletedProcess(command, 0, output)

    def ran(self, argument):
        return [options for command, options in self.calls if argument in command]

    def test_secret_reaches_only_gpg_and_is_gone_before_verification(self):
        rpm_signature.sign(PACKAGE)
        self.assertNotIn("BOUBOU_RPM_SIGNING_KEY", os.environ)
        for command, options in self.calls:
            self.assertNotIn(SECRET, [*map(str, command), *options["env"].values()])
            self.assertNotIn("BOUBOU_RPM_SIGNING_KEY", options["env"])
        receivers = [(command[0], options["stderr"]) for command, options in self.calls if "input" in options]
        self.assertEqual(receivers, [("gpg", subprocess.DEVNULL)])
        signing = self.ran("--addsign")[0]["env"]["GNUPGHOME"]
        checking = self.ran("--checksig")[0]["env"]["GNUPGHOME"]
        self.assertNotEqual(signing, checking)
        self.assertFalse(Path(signing).exists() or Path(checking).exists())

    def test_preflight_signs_only_a_proof_and_closes_the_agent(self):
        rpm_signature.sign()
        self.assertTrue(self.ran("--list-secret-keys"))
        proof, = [command for command, _ in self.calls if "--detach-sign" in command]
        self.assertEqual(proof[-1], rpm_signature.CERTIFICATE)
        self.assertEqual(proof[proof.index("--pinentry-mode") + 1], "error")
        self.assertTrue(self.ran("--kill"))
        self.assertFalse(self.ran("--addsign"))
        with self.assertRaisesRegex(ValueError, "Missing"):
            rpm_signature.sign()

    def test_another_signing_key_is_never_used(self):
        self.secret = listing("sec", name="B")
        with self.assertRaisesRegex(ValueError, "does not match"):
            rpm_signature.sign(PACKAGE)
        self.assertFalse(self.ran("--addsign"))
        self.assertTrue(self.ran("--kill"))

    def test_only_a_verified_header_signature_passes(self):
        for self.report in (RPM4, RPM6):
            rpm_signature.verify(PACKAGE)
        self.assertTrue(self.ran("_pkgverify_level all"))
        for self.report in (DIGESTS, RPM4.replace("aaaaaaaa: OK", "aaaaaaaa: NOKEY")):
            with self.assertRaisesRegex(ValueError, "No verified header signature"):
                rpm_signature.verify(PACKAGE)
        self.report, self.status = RPM4, 1
        with self.assertRaises(subprocess.CalledProcessError):
            rpm_signature.verify(PACKAGE)

    def test_certificate_is_one_current_rsa_signing_key(self):
        subkey = "sub:-:4096:1:CCCCCCCCCCCCCCCC:1::::::e::::::23:\n"
        for self.public in ("", listing() * 2, listing(extra=subkey), listing("sec") + listing(),
                            listing().replace("A" * 40, "A" * 16),
                            listing(bits="2048"), listing(algorithm="22"), listing(usage="sceSCE"),
                            listing(usage="cC"), listing(validity="e"), listing(validity="r")):
            with self.subTest(self.public), self.assertRaises(ValueError):
                rpm_signature.verify(PACKAGE)
        self.assertFalse(self.ran("--import"))


if __name__ == "__main__":
    unittest.main()

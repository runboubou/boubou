from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = (ROOT / ".github/workflows/linux-installer.yml").read_text()
JOBS = dict(re.findall(r"^  (\w+):\n((?:    .*\n|\n)+)", WORKFLOW.split("\njobs:\n")[1] + "\n", re.M))
DOWNLOADS = "BouBou-linux-x64.tar.gz BouBou-linux-x64.deb BouBou-linux-x64.rpm"
SIGNATURE = 'python3 -B .github/scripts/rpm_signature.py {} "$RUNNER_TEMP/linux/BouBou-linux-x64.rpm"'


class LinuxReleaseSigningTests(unittest.TestCase):
    def test_checkout_checks_the_key_only_before_a_build(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        self.assertEqual(release.count("secrets.BOUBOU_RPM_SIGNING_KEY"), 2)
        # The preflight can pass even when the reusable workflow receives an empty secret.
        linux = release.split("\n  linux:\n")[1].split("\n  rehearsal:\n")[0]
        self.assertIn("uses: ./.github/workflows/linux-installer.yml", linux)
        self.assertIn("    secrets:\n      BOUBOU_RPM_SIGNING_KEY: ${{ secrets.BOUBOU_RPM_SIGNING_KEY }}\n", linux)
        self.assertIn("      BOUBOU_RPM_SIGNING_KEY: {required: true}\n", WORKFLOW.split("\njobs:")[0])
        source = release.split("\n  source:\n")[1].split("\n  verify:\n")[0]
        check, = [step for step in source.split("\n      - ") if "secrets.BOUBOU_RPM_SIGNING_KEY" in step]
        self.assertIn("if: inputs.operation == 'rehearse' || inputs.operation == 'qualify'", check)
        self.assertIn("run: python3 -B .github/scripts/rpm_signature.py check", check)

    def test_only_the_signing_step_reaches_the_key(self):
        self.assertEqual(list(JOBS), ["build", "sign", "check"])
        self.assertEqual(WORKFLOW.count("secrets.BOUBOU_RPM_SIGNING_KEY"), 1)
        steps = re.split(r"(?m)^      - ", JOBS["sign"])
        step, = [step for step in steps if "secrets.BOUBOU_RPM_SIGNING_KEY" in step]
        self.assertIn(SIGNATURE.format("sign"), step)
        self.assertNotIn("*stage", step)
        self.assertEqual([name for name, job in JOBS.items() if "environment: release-authority\n" in job], ["sign"])

    def test_final_downloads_are_hashed_and_reserved_only_after_signing(self):
        self.assertNotIn("--reserve", JOBS["build"] + JOBS["check"])
        steps = ("sha256sum BouBou-linux-x64.deb BouBou-linux-x64.rpm | cmp - linux-wrappers.sha256", "> ../unchanged.sha256", SIGNATURE.format("sign"),
                 "sha256sum -c ../unchanged.sha256",
                 "sha256sum BouBou-linux-x64.deb BouBou-linux-x64.rpm > linux-wrappers.sha256",
                 f"--reserve {DOWNLOADS}")
        places = [JOBS["sign"].index(step) for step in steps]
        self.assertEqual(places, sorted(places))

    def test_startup_on_the_glibc_baseline_and_a_fresh_rpm_verifier(self):
        self.assertIn("runs-on: ubuntu-22.04\n", JOBS["build"])
        self.assertIn("runs-on: ubuntu-24.04\n", JOBS["check"])
        for job, folder in (("build", "unpacked"), ("check", "archive")):
            self.assertIn(f"../{folder}/BouBou/BouBou --setup-check", JOBS[job])
            self.assertIn(f"../{folder}/BouBou/boubou-cli --version", JOBS[job])

    def test_the_check_verifies_the_signed_handoff_before_using_it(self):
        check = JOBS["check"]
        self.assertIn("needs: sign\n", check)
        self.assertNotIn("needs.build", check)
        self.assertEqual(check.count("needs.sign.outputs.transfer"), 2)
        self.assertLess(check.index(SIGNATURE.format("verify")), check.index("tar -xzf"))

    def test_both_verifying_jobs_check_out_the_public_key(self):
        self.assertIn("            desktop/packaging/linux/boubou-rpm.asc\n", JOBS["sign"])
        self.assertIn("            desktop/packaging/linux\n", JOBS["check"])


if __name__ == "__main__":
    unittest.main()

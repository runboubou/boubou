"""Rehearse the release.yml commands offline. Only aws, gh and HTTPS are simulated. Git, OpenSSL and keys are real."""

import contextlib
from datetime import datetime, timezone
from email.message import Message
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch
from urllib.request import HTTPSHandler
from urllib.response import addinfourl

import release_channel
import release_checks
from release_offer import FILES, ORIGIN, verified
import release_source
from release_source import REPO, Refused
from release_store import Bucket, transfer
from team_ci import CONTROLLER
import test_release_offer as fixtures
from trusted_review_gate import REPO_ID

# Follow the order in the workflow itself, so that moving a check behind the promotion fails here.
WORKFLOW = (Path(__file__).resolve().parents[1] / "workflows/release.yml").read_text()
PREPARE, *PUBLISH = re.findall(r"run: python3 -B \.github/scripts/(release_ch\w+)\.py (.+)", WORKFLOW)
COMMANDS = {"release_channel": release_channel.main, "release_checks": release_checks.main}
BUNDLES = {"MAC": ["BouBou.dmg", "macos-arm64.json"], "WINDOWS": ["BouBou-Setup.exe", "windows-signatures.json"],
           "LINUX": [*list(FILES.values())[2:], "linux-x64.json", "linux-wrappers.sha256"]}
STABLE = ("download", "stable.json")
REPOSITORY = {"id": REPO_ID, "full_name": REPO}
NOW = int(time.time())
run, Popen = subprocess.run, subprocess.Popen


def etag(data):
    return None if data is None else f'"{hashlib.md5(data).hexdigest()}"'


class ReleaseChannel(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.objects, self.cdn, self.gh, self.writes = {}, {}, {}, []  # cdn overrides what the public origin serves.
        self.states = {"private": "success", "public": "success", "live": "success"}
        self.rival = None  # A record that another writer stores just before our conditional write.
        self.private, self.public = fixtures.keys()
        self.base = {
            "PATH": os.environ["PATH"], "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "GH_TOKEN": "dummy", "GITHUB_REPOSITORY": REPO, "GITHUB_REF_PROTECTED": "true",
            "GITHUB_EVENT_PATH": str(self.root / "event.json"), "GITHUB_OUTPUT": str(self.root / "output"),
            "STAGE_BUCKET": "stage", "DOWNLOAD_BUCKET": "download",
            "AWS_ENDPOINT_URL_S3": f"https://{'a' * 32}.r2.cloudflarestorage.com", "AWS_SECRET_ACCESS_KEY": "dummy"}
        for context in (
                contextlib.redirect_stdout(io.StringIO()), patch.object(release_source, "ROOT", self.root),
                patch("subprocess.run", self.command), patch("subprocess.Popen", self.local),
                patch("socket.socket", side_effect=AssertionError("Unexpected network access")),
                patch.object(HTTPSHandler, "https_open", lambda _, request: self.https(request))):
            self.enterContext(context)
        self.git("init", "-q")

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
                                       cwd=self.root, text=True).strip()

    def local(self, command, *args, **options):
        self.assertIn(command[0], ("git", "openssl"), "Unexpected program")
        return Popen(command, *args, **options)

    def command(self, command, **options):
        if command[0] == "gh":
            self.assertEqual(command[1:4], ["api", "--hostname", "github.com"])
            answer = self.gh[command[4].removeprefix(f"repos/{REPO}/")]
            return subprocess.CompletedProcess(command, 0, json.dumps(answer), "")
        return self.aws(command, options["env"]) if command[0] == "aws" else run(command, **options)

    def aws(self, command, env):
        def option(name):
            return command[command.index(name) + 1]

        def refuse(code):
            return subprocess.CompletedProcess(command, 254, "", f"An error occurred ({code})")

        bucket, answer = option("--bucket"), {}
        self.assertEqual(env["AWS_ACCESS_KEY_ID"], bucket, "This step has no credentials for the bucket")
        if command[2] == "list-objects-v2":
            answer["Contents"] = [{"Key": key} for name, key in sorted(self.objects)
                                  if name == bucket and key.startswith(option("--prefix"))]
        else:
            item = bucket, option("--key")
            if command[2] == "put-object":
                if item == STABLE and self.rival:
                    self.objects[item], self.rival = self.rival, None
                expected = option("--if-match") if "--if-match" in command else None
                self.assertTrue(expected or option("--if-none-match") == "*")
                if etag(self.objects.get(item)) != expected:
                    return refuse("PreconditionFailed")
                self.objects[item] = Path(option("--body")).read_bytes()
                self.writes.append(item)
            else:
                self.assertEqual(command[2], "get-object")
                if item not in self.objects:
                    return refuse("NoSuchKey")
                Path(command[-1]).write_bytes(self.objects[item])
            answer["ETag"] = etag(self.objects[item])
        return subprocess.CompletedProcess(command, 0, json.dumps(answer), "")

    def https(self, request):
        url = request.full_url
        if url.startswith(ORIGIN):
            key = url.removeprefix(ORIGIN)
            data = self.cdn.get(key, self.objects.get(("download", key)))
        else:
            self.assertEqual(url, f"https://api.github.com/repos/{REPO}/commits/{os.environ['GITHUB_SHA']}/statuses?per_page=100")
            data = json.dumps([
                {"context": name, "state": state, "creator": {"id": CONTROLLER}}
                for channel, state in self.states.items()
                for name in release_checks.contexts(channel, os.environ["CANDIDATE"])]).encode()
        response = addinfourl(io.BytesIO(data or b""), Message(), url, 404 if data is None else 200)
        response.msg = ""
        return response

    def tag(self, version):
        """Publish a GitHub Release of a new commit."""
        self.version, number = version, int(version.replace(".", ""))
        (self.root / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
        self.git("add", "Cargo.toml")
        self.git("commit", "-qm", version)
        self.sha = sha = self.git("rev-parse", "HEAD")
        self.release = {"id": number, "tag_name": f"v{version}", "draft": False, "prerelease": False, "body": "Fixes."}
        (self.root / "event.json").write_text(json.dumps(
            {"action": "published", "repository": REPOSITORY, "release": self.release}))
        self.gh.update({
            f"releases/{number}": self.release, "git/ref/heads/main": {"object": {"sha": sha}},
            f"git/ref/tags/v{version}": {"ref": f"refs/tags/v{version}", "object": {"type": "commit", "sha": sha}},
            f"compare/{sha}...{sha}": {"status": "identical", "merge_base_commit": {"sha": sha}},
            f"actions/workflows/quality.yml/runs?event=push&branch=main&head_sha={sha}&status=success": {
                "workflow_runs": [{"event": "push", "head_branch": "main", "head_sha": sha, "status": "completed",
                                   "conclusion": "success", "head_repository": REPOSITORY}]}})

    def step(self, env, script, arguments, **values):
        with patch.dict(os.environ, {**env, **values}, clear=True):
            COMMANDS[script](*shlex.split(os.path.expandvars(arguments)))

    def start(self, number, action="release", *, build="", **values):
        """Run the source, native build and candidate jobs. Return the environment of the publish job."""
        created = datetime.fromtimestamp(NOW + number * 60, timezone.utc).isoformat()
        self.gh[f"actions/runs/{number}"] = {"created_at": created}
        env = {**self.base, "GITHUB_RUN_ID": str(number), "BOUBOU_RELEASE_KEY": self.public, "GITHUB_SHA": self.sha}
        stage = {"AWS_ACCESS_KEY_ID": "stage"}
        folder = Path(tempfile.mkdtemp(dir=self.root))
        if action == "release":
            env.update(GITHUB_EVENT_NAME="release", GITHUB_REF=f"refs/tags/v{self.version}",
                       GITHUB_REF_NAME=f"v{self.version}")
            unique = {name: f"{name} {self.version}{build}".encode() for name in fixtures.PACKAGES}
            with (patch.dict(fixtures.SOURCE, version=self.version, commit=self.sha),
                  patch.dict(fixtures.PACKAGES, unique), patch.multiple(
                      fixtures, RUN_ID=str(number), MAC_PROGRAM=fixtures.sha256(b"mac" + self.sha.encode()),
                      INVENTORY=fixtures.sha256(b"linux" + self.sha.encode()))):
                fixtures.files(folder)
            with patch.dict(os.environ, {**env, **stage}, clear=True):
                env["RELEASE_SOURCE"] = json.dumps(release_source.source())
                for name, files in BUNDLES.items():
                    os.environ["RUNNER_OS"] = name
                    downloads = [file for file in files if file in FILES.values()]
                    receipts = [file for file in files if file not in downloads]
                    env[name + "_BUNDLE"] = transfer(Bucket("stage"), folder, receipts, reserve=downloads)
        else:
            env.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main", OPERATION=action,
                       EXPECTED_OFFER=fixtures.sha256(self.objects[STABLE]))
        env.update(values)
        self.step(env, *PREPARE, **stage, RUNNER_TEMP=str(folder), BOUBOU_SIGNING_KEY=self.private.decode())
        env["CANDIDATE"] = (self.root / "output").read_text().split("candidate=")[-1].strip()
        return env

    def publish(self, env, before_promote=lambda: None):
        folder = tempfile.mkdtemp(dir=self.root)
        for script, arguments in PUBLISH:
            if script == "release_checks":
                self.assertIn("if: github.event_name == 'release' || inputs.operation == 'renew'\n"
                              "        run: python3 -B .github/scripts/release_checks.py " + arguments, WORKFLOW)
                if env.get("OPERATION") == "withdraw":
                    continue
            if arguments == "promote":
                before_promote()
            bucket = "stage" if arguments == "fetch" else "download"
            self.step(env, script, arguments, RUNNER_TEMP=folder, AWS_ACCESS_KEY_ID=bucket)
        self.assertEqual(fixtures.sha256(self.objects[STABLE]), env["CANDIDATE"])
        return verified(self.objects[STABLE], env["BOUBOU_RELEASE_KEY"])

    def refuses(self, message, function, *args, error=Refused, **options):
        """A refusal leaves the channel exactly as it was."""
        before = self.objects.get(STABLE)
        with self.assertRaisesRegex(error, message):
            function(*args, **options)
        self.assertEqual(self.objects.get(STABLE), before)

    def test_release_renew_withdraw_and_fix(self):
        self.tag("1.2.3")
        first = self.start(1)
        self.assertEqual({bucket for bucket, _ in self.writes}, {"stage"})
        released = self.publish(first)
        self.assertEqual((released["sequence"], released["previous_sha256"], self.writes[-1]), (1, None, STABLE))
        renewed = self.publish(self.start(2, "renew"))
        self.assertEqual(renewed, {**released, "sequence": 2, "expires": released["expires"] + 60,
                                   "previous_sha256": first["CANDIDATE"]})
        self.refuses("channel advanced", self.publish, first)
        self.gh.clear()  # Withdrawal works even after the GitHub Release and its tag are gone.
        withdrawn = self.publish(self.start(3, "withdraw"))
        self.assertEqual((withdrawn["sequence"], withdrawn["artifacts"]), (3, {}))
        self.tag("1.2.4")
        fixed = self.publish(self.start(4))
        self.assertEqual((fixed["sequence"], fixed["version"]), (4, "1.2.4"))
        self.assertEqual(fixed["withdrawn"], withdrawn["withdrawn"])

    def test_failed_evaluation_never_reaches_the_channel(self):
        self.tag("1.2.3")
        env = self.start(1)
        for channel, public in (("private", False), ("public", True)):
            with self.subTest(channel), patch.dict(self.states, {channel: "failure"}):
                self.refuses("incomplete", self.publish, env, error=SystemExit)
                self.assertEqual(any(bucket == "download" for bucket, _ in self.writes), public)
        self.refuses("release changed", self.publish, env, lambda: self.release.update(body="Edited."))
        self.release["body"] = "Fixes."
        corrupt = {"macos/1.2.3/BouBou.dmg": b"corrupt"}
        self.refuses("Public bytes differ", self.publish, env, lambda: self.cdn.update(corrupt))
        self.cdn.clear()
        with patch("time.time", return_value=NOW + 31 * 86400):
            self.refuses("candidate expired", self.publish, env)
        self.assertEqual(self.publish(env)["sequence"], 1)

    def test_late_revocation_or_expiry_stops_the_final_write(self):
        self.tag("1.2.3")
        env = self.start(1)
        with patch.dict(self.states):
            self.refuses("incomplete", self.publish, env, lambda: self.states.update(public="failure"), error=SystemExit)

        def final_lookup():
            result = release_source.source()
            now.return_value = NOW + 31 * 86400
            return result

        with patch("time.time", return_value=NOW) as now:
            def delay():
                self.enterContext(patch.object(release_channel, "source", final_lookup))

            self.refuses("candidate expired", self.publish, env, delay)

    def test_renewal_checks_its_new_commands_but_withdrawal_needs_no_machines(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        renewal = self.start(2, "renew")
        for phase in ("private", "public"):
            with self.subTest(phase), patch.dict(self.states, {phase: "failure"}):
                self.refuses("incomplete", self.publish, renewal, error=SystemExit)
        with patch.dict(self.states, private="failure", public="failure", live="failure"):
            self.assertFalse(self.publish(self.start(3, "withdraw"))["artifacts"])

    def test_unapproved_windows_files_block_promotion(self):
        self.tag("1.2.3")
        self.objects["download", "windows/1.2.3/other.exe"] = b"inner setup"
        self.refuses("Unexpected public Windows files", self.publish, self.start(1))

    def test_live_failure_reports_the_published_state_and_retry_cannot_switch_it_again(self):
        self.tag("1.2.3")
        env = self.start(1)
        with patch.dict(self.states, live="failure"), self.assertRaisesRegex(SystemExit, "incomplete"):
            self.publish(env)
        self.assertEqual(fixtures.sha256(self.objects[STABLE]), env["CANDIDATE"])
        self.assertEqual(self.publish(env)["sequence"], 1)
        self.assertEqual(self.writes.count(STABLE), 1)

    def test_reruns_keep_the_same_bytes(self):
        self.tag("1.2.3")
        # Native verification failed after signing and before the authority could prepare the offer.
        with patch.object(release_channel, "prepare", side_effect=InterruptedError), self.assertRaises(InterruptedError):
            self.start(1)
        self.refuses("PreconditionFailed", self.start, 1, build="rebuilt", error=RuntimeError)
        env = self.start(1)
        self.assertEqual(self.start(1)["CANDIDATE"], env["CANDIDATE"])
        self.refuses("PreconditionFailed", self.start, 2, build="rebuilt", error=RuntimeError)
        self.publish(env)
        writes = list(self.writes)
        self.publish(env)
        self.assertEqual(self.writes, writes)
        self.refuses("higher product version", self.start, 1)

    def test_key_rotation_preserves_the_old_installers_until_replacement_or_withdrawal(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        old, retired = self.public, self.private
        self.private, self.public = fixtures.keys()
        self.tag("1.2.4")
        self.refuses("Invalid release signature", self.start, 2)
        self.refuses("Invalid release signature", self.start, 3, "renew", PREVIOUS_RELEASE_KEY=old)
        withdrawal = self.start(4, "withdraw", PREVIOUS_RELEASE_KEY=old)
        with patch.object(self, "private", retired):
            self.refuses("Invalid release signature", self.start, 5, PREVIOUS_RELEASE_KEY=old)
        self.assertEqual(self.publish(self.start(6, PREVIOUS_RELEASE_KEY=old))["sequence"], 2)
        self.refuses("Invalid release signature", verified, self.objects[STABLE], old)
        self.assertEqual(self.publish(self.start(7, "renew", PREVIOUS_RELEASE_KEY=old))["sequence"], 3)
        self.refuses("channel advanced", self.publish, withdrawal)
        self.tag("1.2.5")
        self.assertEqual(self.publish(self.start(8, PREVIOUS_RELEASE_KEY=old))["sequence"], 4)

    def test_restage_the_same_installers_after_a_concurrent_renewal(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        renewal = self.start(2, "renew")
        self.tag("1.2.4")
        first = self.start(3)
        self.publish(renewal)
        self.refuses("channel advanced", self.publish, first)
        second = self.start(3)
        self.assertNotEqual(second["CANDIDATE"], first["CANDIDATE"])
        self.assertEqual(self.publish(second)["sequence"], 3)

    def test_only_one_writer_advances_the_channel(self):
        self.tag("1.2.3")
        first = self.start(1)
        for env in (first, None):  # Another writer wins between our read of the origin and our write.
            env, before = env or self.start(2, "renew"), self.objects.get(STABLE)
            self.rival = b"another record"
            with self.assertRaisesRegex(RuntimeError, "PreconditionFailed"):
                self.publish(env)
            self.assertEqual(self.objects.pop(STABLE), b"another record")
            if before:
                self.objects[STABLE] = before
            self.publish(env)
        renew, withdraw = self.start(3, "renew"), self.start(4, "withdraw")
        self.assertEqual(self.publish(withdraw)["sequence"], 3)
        self.refuses("channel advanced", self.publish, renew)
        self.refuses("Review the current record", self.start, 5, "renew", EXPECTED_OFFER=first["CANDIDATE"])


if __name__ == "__main__":
    unittest.main()

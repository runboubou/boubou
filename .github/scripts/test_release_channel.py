"""Rehearse the release.yml commands offline. Only aws, gh and HTTPS are simulated. Git, OpenSSL and keys are real."""

import contextlib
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
from release_offer import FILES, ORIGIN, canonical, read, sha256, verified
import release_source
import release_store
from release_source import REPO, Refused
from release_store import Bucket, transfer
from team_ci import CONTROLLER
import test_release_offer as fixtures
from trusted_review_gate import MAINTAINERS, REPO_ID

# Follow the order in the workflow itself, so that moving a check behind the promotion fails here.
WORKFLOW = (Path(__file__).resolve().parents[1] / "workflows/release.yml").read_text()
CHECK, REHEARSE, PREPARE, RESOLVE, *DELIVER, LIVE = re.findall(r"run: python3 -B \.github/scripts/(release_ch\w+)\.py (.+)", WORKFLOW)
QUALIFY, PUBLISH = DELIVER[:4], DELIVER[4:]
COMMANDS = {"release_channel": release_channel.main, "release_checks": release_checks.main}
BUNDLES = {"MAC": ["BouBou.dmg", "macos-arm64.json"], "WINDOWS": ["BouBou-Setup.exe", "windows-signatures.json"],
           "LINUX": [*list(FILES.values())[2:], "linux-x64.json", "linux-wrappers.sha256"]}
STABLE = ("download", "stable.json")
REPOSITORY = {"id": REPO_ID, "full_name": REPO}
run, Popen = subprocess.run, subprocess.Popen


def etag(data):
    return None if data is None else f'"{hashlib.md5(data).hexdigest()}"'


class ReleaseChannel(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.objects, self.cdn, self.gh, self.writes = {}, {}, {}, []  # cdn overrides what the public origin serves.
        self.states = {"private": "success", "final": "success", "live": "success"}
        self.rival = None  # A record that another writer stores just before our conditional write.
        self.private, self.public = fixtures.keys()
        self.base = {
            "PATH": os.environ["PATH"], "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "GH_TOKEN": "dummy", "GITHUB_REPOSITORY": REPO, "GITHUB_REF_PROTECTED": "true", "GITHUB_RUN_ATTEMPT": "1",
            "GITHUB_EVENT_PATH": str(self.root / "event.json"), "GITHUB_OUTPUT": str(self.root / "output"),
            "STAGE_BUCKET": "stage", "DOWNLOAD_BUCKET": "download",
            "AWS_ENDPOINT_URL_S3": f"https://{'a' * 32}.r2.cloudflarestorage.com", "AWS_SECRET_ACCESS_KEY": "dummy"}
        for context in (
                contextlib.redirect_stdout(io.StringIO()), patch.object(release_source, "ROOT", self.root),
                patch.object(release_store, "ROOT", self.root),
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
                {"context": name, "state": state, "creator": {"id": CONTROLLER},
                 "target_url": release_checks.attempt_url(
                     os.environ["GITHUB_RUN_ID"] if channel == "live" else self.qualifying_run,
                     os.environ["GITHUB_RUN_ATTEMPT"] if channel == "live" else self.qualifying_attempt)}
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
        env = {**self.base, "GITHUB_RUN_ID": str(number), "BOUBOU_RELEASE_KEY": self.public, "GITHUB_SHA": self.sha}
        stage = {"AWS_ACCESS_KEY_ID": "stage"}
        folder = Path(tempfile.mkdtemp(dir=self.root))
        if action == "release":
            draft = self.root / f"dispatch-{number}.json"
            actor = {"id": min(MAINTAINERS)}
            run_data = dict(id=number, run_attempt=1, head_sha=self.sha, head_branch="main", actor=actor,
                            triggering_actor=actor, repository=REPOSITORY, head_repository=REPOSITORY,
                            event="workflow_dispatch", path=".github/workflows/release.yml",
                            status="completed", conclusion="success")
            self.gh[f"actions/runs/{number}/attempts/1"] = self.gh[f"actions/runs/{number}"] = run_data
            inputs = dict(operation="qualify", expected=self.sha, draft_id=str(self.release["id"]),
                          notes_sha256=sha256(self.release["body"].encode()))
            draft.write_text(json.dumps(dict(repository=REPOSITORY, inputs=inputs)))
            env.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main",
                       GITHUB_EVENT_PATH=str(draft), OPERATION="qualify")
            with patch.dict(os.environ, env, clear=True):
                env["RELEASE_SOURCE"] = json.dumps(release_source.qualification())
        else:
            env.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main", OPERATION=action,
                       EXPECTED_OFFER=fixtures.sha256(self.objects[STABLE]))
        output = self.root / "output"
        output.write_text("")
        self.step(env, *CHECK, BOUBOU_SIGNING_KEY=self.private.decode())
        self.assertEqual(output.read_text(), f"public_key={self.public}\n")
        if action == "release":
            unique = {name: f"{name} {self.version}{build}".encode() for name in fixtures.PACKAGES}
            with (patch.dict(fixtures.SOURCE, version=self.version, commit=self.sha),
                  patch.dict(fixtures.PACKAGES, unique), patch.multiple(
                      fixtures, RUN_ID=str(number), MAC_PROGRAM=fixtures.sha256(b"mac" + self.sha.encode()),
                      INVENTORY=fixtures.sha256(b"linux" + self.sha.encode()))):
                fixtures.files(folder)
            with patch.dict(os.environ, {**env, **stage}, clear=True):
                for name, files in BUNDLES.items():
                    os.environ["RUNNER_OS"] = name
                    downloads = [file for file in files if file in FILES.values()]
                    receipts = [file for file in files if file not in downloads]
                    env[name + "_BUNDLE"] = transfer(Bucket("stage"), folder, receipts, reserve=downloads)
        env.update(values)
        self.step(env, *PREPARE, **stage, RUNNER_TEMP=str(folder), BOUBOU_SIGNING_KEY=self.private.decode())
        env["CANDIDATE"] = output.read_text().split("candidate=")[-1].strip()
        return env

    def qualify(self, env):
        self.qualifying_run = env["GITHUB_RUN_ID"]
        self.qualifying_attempt = env.get("GITHUB_RUN_ATTEMPT", "1")
        folder = tempfile.mkdtemp(dir=self.root)
        for script, arguments in QUALIFY:
            self.step(env, script, arguments, RUNNER_TEMP=folder, AWS_ACCESS_KEY_ID="stage")
        public = dict(env, GITHUB_EVENT_NAME="release", GITHUB_REF=f"refs/tags/v{self.version}",
                      GITHUB_REF_NAME=f"v{self.version}", GITHUB_EVENT_PATH=self.base["GITHUB_EVENT_PATH"],
                      GITHUB_RUN_ID=str(int(env["GITHUB_RUN_ID"]) + 10000), OPERATION="")
        with patch.dict(os.environ, public, clear=True):
            public["RELEASE_SOURCE"] = json.dumps(release_source.source())
        output = Path(env["GITHUB_OUTPUT"])
        output.write_text("")
        self.step(public, *RESOLVE, AWS_ACCESS_KEY_ID="stage", RUNNER_TEMP=tempfile.mkdtemp(dir=self.root))
        values = dict(line.split("=", 1) for line in output.read_text().splitlines())
        self.assertEqual(values["candidate"], env["CANDIDATE"])
        public.update(QUALIFY_RUN=values["qualify_run"], QUALIFY_ATTEMPT=values["qualify_attempt"])
        return public

    def publish(self, env, before_promote=lambda: None):
        if env.get("OPERATION") == "qualify":
            env = self.qualify(env)
        folder = tempfile.mkdtemp(dir=self.root)
        for script, arguments in PUBLISH:
            if env.get("OPERATION") == "withdraw" and (script == "release_checks" or arguments == "upload"):
                continue
            if arguments == "promote":
                before_promote()
            bucket = "stage" if arguments == "fetch" else "download"
            self.step(env, script, arguments, RUNNER_TEMP=folder, AWS_ACCESS_KEY_ID=bucket)
        self.assertEqual(fixtures.sha256(self.objects[STABLE]), env["CANDIDATE"])
        if env["GITHUB_EVENT_NAME"] == "release":
            self.step(env, *LIVE)
        return verified(self.objects[STABLE], env["BOUBOU_RELEASE_KEY"])

    def refuses(self, message, function, *args, error=Refused, **options):
        """A refusal leaves the channel exactly as it was."""
        before = self.objects.get(STABLE)
        with self.assertRaisesRegex(error, message):
            function(*args, **options)
        self.assertEqual(self.objects.get(STABLE), before)

    def test_a_release_stays_available_until_withdrawn_or_replaced(self):
        self.tag("1.2.3")
        first = self.qualify(self.start(1))
        self.assertEqual({bucket for bucket, _ in self.writes}, {"stage"})
        released = self.publish(first)
        self.assertEqual((released["sequence"], released["previous_sha256"], self.writes[-1]), (1, None, STABLE))
        self.gh.clear()  # Installation and withdrawal must work even if the old Release is gone.
        with patch("time.time", return_value=time.time() + 366 * 86400):
            current, commands = read(self.objects[STABLE], self.public)
            saved = self.objects["download", f"commands/{first['CANDIDATE']}.json"]
            self.assertEqual(current, released)
            self.assertEqual(verified(saved, self.public), commands)
        with patch.dict(self.states, private="failure", final="failure", live="failure"):
            withdrawal = self.start(2, "withdraw")
            with patch.dict(self.cdn, {"stable.json": self.objects[STABLE]}), self.assertRaisesRegex(Refused, "Public bytes"):
                self.publish(withdrawal)
            withdrawn = self.publish(withdrawal)
            self.assertEqual(self.writes.count(STABLE), 2)
        self.assertEqual((withdrawn["sequence"], withdrawn["artifacts"]), (2, {}))
        self.refuses("channel advanced", self.publish, first)
        self.tag("1.2.4")
        fixed = self.publish(self.start(3))
        self.assertEqual((fixed["sequence"], fixed["version"]), (3, "1.2.4"))
        self.assertEqual(fixed["withdrawn"], withdrawn["withdrawn"])

    def test_promotion_first_saves_the_outgoing_release(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        self.assertFalse(any("releases/" in key for _, key in self.writes))
        first, saved = self.objects[STABLE], ("download", "releases/1.2.3.json")
        self.tag("1.2.4")
        env = self.start(2)
        self.refuses("Public bytes differ", self.publish, env, lambda: self.cdn.update({saved[1]: b"corrupt"}))
        self.cdn.clear()
        self.publish(env)
        self.assertEqual(self.objects[saved], first)
        self.assertEqual(self.writes[-2:], [saved, STABLE])
        self.publish(self.start(3, "withdraw"))
        self.tag("1.2.5")
        self.publish(self.start(4))
        self.assertEqual([key for _, key in self.writes if "releases/" in key], [saved[1]])

    def test_withdrawing_an_older_version_keeps_the_live_downloads(self):
        for number, version in enumerate(("1.2.3", "1.2.4"), 1):
            self.tag(version)
            self.publish(self.start(number))
        older = verified(self.objects["download", "releases/1.2.3.json"], self.public)
        live, parent = verified(self.objects[STABLE], self.public), sha256(self.objects[STABLE])
        self.refuses("No older release", self.start, 3, "withdraw-version", WITHDRAW_VERSION="1.2.1")
        for version in ("1.2.4", "1.2.5", "../1.2.3"):
            self.refuses("Expected an older", self.start, 3, "withdraw-version", WITHDRAW_VERSION=version)
        self.objects["download", "releases/1.2.2.json"] = self.objects["download", "releases/1.2.3.json"]
        self.refuses("another version", self.start, 3, "withdraw-version", WITHDRAW_VERSION="1.2.2")
        before = len(self.writes)
        self.gh.clear()
        import commands as templates
        with patch.dict(self.states, private="failure", final="failure", live="failure"), \
                patch.dict(templates.SIGNER, publisher="A different publisher on main"):
            env = self.start(3, "withdraw-version", WITHDRAW_VERSION="1.2.3")
            commands = f"commands/{env['CANDIDATE']}.json"
            self.refuses("Public bytes differ", self.publish, env, lambda: self.cdn.update({commands: b"stale"}))
            self.cdn.clear()
            current = self.publish(env)
        prefix = f"candidates/3/{env['CANDIDATE']}/"
        self.assertEqual(self.writes[before:], [("stage", prefix + commands), ("stage", prefix + "stable.json"),
                                                ("download", commands), STABLE])
        removed = {item[field] for item in older["artifacts"].values() for field in ("sha256", "payload_sha256")}
        self.assertEqual(current, dict(live, sequence=3, withdrawn=sorted(removed), previous_sha256=parent))
        _, lines = read(self.objects[STABLE], self.public)
        self.assertEqual(verified(self.objects["download", commands], self.public), lines)
        self.publish(env)  # A lost reply changes nothing on the retry.
        self.assertEqual(len(self.writes), before + 4)
        self.refuses("already withdrawn", self.start, 4, "withdraw-version", WITHDRAW_VERSION="1.2.3")

    def test_an_interrupted_promotion_keeps_the_saved_release(self):
        for number, version in enumerate(("1.2.3", "1.2.4"), 1):
            self.tag(version)
            self.publish(self.start(number))
        live, saved = self.objects[STABLE], ("download", "releases/1.2.4.json")
        withdrawal = self.start(3, "withdraw-version", WITHDRAW_VERSION="1.2.3")
        self.tag("1.2.5")
        with self.assertRaisesRegex(Refused, "channel advanced"):
            self.publish(self.start(4), lambda: self.publish(withdrawal))
        self.assertEqual(self.objects[saved], live)
        self.refuses("Expected an older", self.start, 5, "withdraw-version", WITHDRAW_VERSION="1.2.4")
        env = self.start(4)
        with patch.dict(self.objects, {saved: self.objects["download", "releases/1.2.3.json"]}):
            self.refuses("A different release", self.publish, env)
        self.assertEqual(self.publish(env)["sequence"], 4)
        self.assertEqual(self.objects[saved], live)

    def test_a_rehearsal_can_check_the_key_but_cannot_use_the_channel(self):
        env = dict(self.base, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main",
                   OPERATION="rehearse", BOUBOU_RELEASE_KEY=self.public)
        self.step(env, *CHECK, BOUBOU_SIGNING_KEY=self.private.decode())
        for task in ("prepare", "seal", "accept", "resolve", "fetch", "upload", "promote", "live"):
            with self.subTest(task):
                self.refuses("Explicit withdrawal required", self.step, env, "release_channel", task)
        self.assertFalse(self.writes)

    def test_rehearsal_checks_all_private_files_without_an_installable_record(self):
        env = dict(self.base, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main",
                   GITHUB_RUN_ID=fixtures.RUN_ID, OPERATION="rehearse", BOUBOU_RELEASE_KEY=self.public,
                   BOUBOU_SIGNING_KEY=self.private.decode(), AWS_ACCESS_KEY_ID="stage",
                   RELEASE_SOURCE=json.dumps({"commit": fixtures.SOURCE["commit"], "version": fixtures.SOURCE["version"]}))
        fixtures.files(self.root)
        with patch.dict(os.environ, env, clear=True):
            for platform, files in BUNDLES.items():
                env[platform + "_BUNDLE"] = transfer(Bucket("stage"), self.root, files)
        before = self.writes.copy()
        self.step(env, *REHEARSE)
        self.assertEqual(self.writes, before)
        self.refuses("Missing release transfer", self.step, env, *REHEARSE, LINUX_BUNDLE="", error=ValueError)
        changed = json.dumps({"commit": "b" * 40, "version": fixtures.SOURCE["version"]})
        self.refuses("Windows evidence", self.step, env, *REHEARSE, RELEASE_SOURCE=changed)

    def test_only_explicit_withdrawal_of_the_current_offer_is_allowed(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        for operation in ("", "renew", "other"):
            with self.subTest(operation):
                self.refuses("Explicit withdrawal required", self.start, 2, operation)
        self.refuses("Review the current record", self.start, 3, "withdraw", EXPECTED_OFFER="0" * 64)

    def test_failed_evaluation_never_reaches_the_channel(self):
        self.tag("1.2.3")
        env = self.start(1)
        for channel in ("private", "final"):
            with self.subTest(channel), patch.dict(self.states, {channel: "failure"}):
                self.refuses("incomplete", self.publish, env, error=SystemExit)
                self.assertFalse(any(bucket == "download" for bucket, _ in self.writes))
        self.refuses("release changed", self.publish, env, lambda: self.release.update(body="Edited."))
        self.release["body"] = "Fixes."
        corrupt = {"macos/1.2.3/BouBou.dmg": b"corrupt"}
        self.refuses("Public bytes differ", self.publish, env, lambda: self.cdn.update(corrupt))
        self.cdn.clear()
        with patch.dict(self.states):
            self.refuses("incomplete", self.publish, env, lambda: self.states.update(final="failure"), error=SystemExit)
        self.assertEqual(self.publish(env)["sequence"], 1)

    def test_announcement_requires_the_same_tested_downloads_and_notes(self):
        self.tag("1.2.3")
        draft = self.start(1)
        for task in ("upload", "promote", "live", "resolve"):
            self.refuses("cannot publish", self.step, draft, "release_channel", task)
        announcement = self.qualify(draft)
        self.assertFalse(any(bucket == "download" for bucket, _ in self.writes))
        self.assertNotEqual(announcement["GITHUB_RUN_ID"], announcement["QUALIFY_RUN"])
        wrong = dict(announcement, QUALIFY_ATTEMPT="2")
        self.refuses("does not approve", self.publish, wrong)
        with patch.dict(self.gh["actions/runs/1"], conclusion="cancelled"):
            self.refuses("does not approve", self.publish, announcement)
        with patch.dict(self.states, final="failure"):
            self.refuses("incomplete", self.publish, announcement, error=SystemExit)
        sealed = "stage", f"sealed/1/{draft['CANDIDATE']}/macos/1.2.3/BouBou.dmg"
        with patch.dict(self.objects, {sealed: b"different"}):
            self.refuses("Private bytes differ", self.publish, announcement)
        published = json.loads(announcement["RELEASE_SOURCE"])
        with patch.dict(self.release, body="Edited."):
            event = self.root / "edited.json"
            event.write_text(json.dumps(dict(action="published", repository=REPOSITORY, release=self.release)))
            edited = dict(announcement, GITHUB_EVENT_PATH=str(event),
                          RELEASE_SOURCE=json.dumps(dict(published, notes_sha256=sha256(b"Edited."))))
            self.refuses("release changed", self.publish, edited)
        self.assertFalse(any(bucket == "download" for bucket, _ in self.writes))
        self.publish(announcement)

    def test_a_new_successful_attempt_replaces_the_previous_approval(self):
        self.tag("1.2.3")
        draft = self.start(1)
        first = self.qualify(draft)
        self.gh["actions/runs/1/attempts/2"] = self.gh["actions/runs/1"] = dict(
            self.gh["actions/runs/1"], run_attempt=2)
        self.refuses("does not approve", self.publish, first)
        second = self.qualify(dict(draft, GITHUB_RUN_ATTEMPT="2"))
        self.assertEqual(second["QUALIFY_ATTEMPT"], "2")
        self.assertEqual(first["CANDIDATE"], second["CANDIDATE"])
        self.assertFalse(any(bucket == "download" for bucket, _ in self.writes))
        self.publish(second)

    def test_unapproved_windows_files_block_promotion(self):
        self.tag("1.2.3")
        self.objects["download", "windows/1.2.3/other.exe"] = b"inner setup"
        self.refuses("Unexpected public Windows files", self.publish, self.start(1))

    def test_only_the_running_workflow_step_requests_a_check(self):
        digest = "d" * 64
        run = dict(id=1, run_attempt=2, head_sha="a" * 40, event="release", status="in_progress")
        jobs = WORKFLOW.replace("${{ needs.candidate.outputs.digest }}", digest).split("\n  live:\n")
        actions = []
        for section, event in zip(jobs, ("workflow_dispatch", "release"), strict=True):
            run.update(event=event, head_branch="main")
            title = re.search(r"^    name: (Verify .+)$", section, re.M)[1]
            names = re.findall(r"- name: (Accept .+)", section)
            steps = [dict(name=name, status="pending") for name in names]
            job = dict(run, run_id=1, id=42, name=title, steps=steps)
            for step in steps:
                step["status"] = "in_progress"
                self.assertIsNone(release_checks.request(dict(run, event="push"), job))
                self.assertIsNone(release_checks.request(run, dict(job, run_attempt=1)))
                self.assertIsNone(release_checks.request(run, dict(job, status="completed")))
                request = release_checks.request(run, job)
                self.assertEqual(request["digest"], digest)
                actions.append(request["phase"])
                step["status"] = "completed"
            self.assertIsNone(release_checks.request(run, job))
        self.assertEqual(actions, [args.split()[0] for script, args in QUALIFY if script == "release_checks"] + ["live"])
        self.assertEqual(LIVE, ("release_channel", "live"))

    def test_device_observations_match_the_signed_offer(self):
        self.tag("1.2.3")
        digest = self.start(1)["CANDIDATE"]
        prefix = f"candidates/1/{digest}/"
        record = self.objects["stage", prefix + "stable.json"]
        commands = self.objects["stage", prefix + f"commands/{digest}.json"]
        offer, lines = read(record, self.public)
        release = [offer["sequence"], sha256(canonical(offer))]
        request = dict(run=1, attempt=2, commit=self.sha, job=42, phase="private", digest=digest)
        observed = dict(request=request, record=record.decode(), commands=commands.decode())
        for platform, target in release_checks.PLATFORMS.items():
            links = {key: item["url"] for key, item in offer["artifacts"].items() if key.startswith(target)}
            installed = {key: dict(version="boubou 1.2.3", release=release, certificate_sha256=sha256(key.encode()))
                         for key in links}
            script = "install.ps1" if platform == "windows" else "install.sh"
            observed.update(copied=lines["commands"][target], script=lines["scripts"][script],
                            links=links, installed=installed)
            self.refuses("installation path", release_checks.verify, request, platform, observed, self.public)
            installed["terminal"] = installed[target].copy()
            self.refuses("reused", release_checks.verify, request, platform, observed, self.public)
            installed["terminal"]["certificate_sha256"] = "1" * 64
            private = release_checks.verify(request, platform, observed, self.public)
            # A failed pipe can exit zero and leave an older working command in place.
            with patch.dict(observed, script=""):
                self.refuses("Wrong hosted install script", release_checks.verify, request, platform, observed, self.public)
            for old in (dict(version="boubou 1.2.2"), dict(release=[0, release[1]])):
                with patch.dict(installed["terminal"], old):
                    self.refuses("Wrong installed", release_checks.verify, request, platform, observed, self.public)
        request["phase"] = "final"
        self.refuses("Missing private", release_checks.verify, request, platform, observed, self.public)
        self.refuses("reused", release_checks.verify, request, platform, observed, self.public, private)
        for result in installed.values():
            result["certificate_sha256"] = sha256(result["certificate_sha256"].encode())
        release_checks.verify(request, platform, observed, self.public, private)
        request["phase"] = "live"
        del observed["installed"]
        release_checks.verify(request, platform, observed, self.public)
        for message, changed in (("another check", dict(request=dict(request, attempt=1))),
                                 ("Unexpected record", dict(record=record.decode() + " ")),
                                 ("Wrong hosted install script", dict(script="old")),
                                 ("Wrong install command", dict(copied="stale")), ("Wrong download links", dict(links={}))):
            self.refuses(message, release_checks.verify, request, platform, observed | changed, self.public)

    def test_live_failure_reports_the_published_state_and_retry_cannot_switch_it_again(self):
        self.tag("1.2.3")
        env = self.qualify(self.start(1))
        with patch.dict(self.states, live="failure"), self.assertRaisesRegex(SystemExit, "incomplete"):
            self.publish(env)
        self.assertEqual(fixtures.sha256(self.objects[STABLE]), env["CANDIDATE"])
        writes = self.writes.copy()
        with patch.dict(self.states, private="failure", final="failure"):
            with patch.dict(self.cdn, {"stable.json": b"earlier revision"}):
                self.refuses("Unexpected live", self.step, env, *LIVE, GITHUB_RUN_ATTEMPT="2")
            self.step(env, *LIVE, GITHUB_RUN_ATTEMPT="3")
        self.assertEqual(self.writes, writes)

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

    def test_key_rotation_verifies_the_previous_record_and_requires_the_new_key(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        old, retired = self.public, self.private
        self.private, self.public = fixtures.keys()
        self.tag("1.2.4")
        self.refuses("Invalid release signature", self.start, 2)
        writes = self.writes.copy()
        with patch.object(self, "private", retired):
            self.refuses("Invalid release signature", self.start, 3, PREVIOUS_RELEASE_KEY=old)
        self.assertEqual(self.writes, writes)
        self.assertEqual(self.publish(self.start(4, PREVIOUS_RELEASE_KEY=old))["sequence"], 2)
        self.refuses("Invalid release signature", verified, self.objects[STABLE], old)

    def test_a_concurrent_withdrawal_requires_a_new_rehearsal_of_the_same_installers(self):
        self.tag("1.2.3")
        self.publish(self.start(1))
        withdrawal = self.start(2, "withdraw")
        self.tag("1.2.4")
        first = self.start(3)
        self.publish(withdrawal)
        self.refuses("channel advanced", self.publish, first)
        second = self.start(3)
        self.assertNotEqual(second["CANDIDATE"], first["CANDIDATE"])
        self.assertEqual(self.publish(second)["sequence"], 3)
        self.refuses("channel advanced", self.publish, withdrawal)

    def test_only_one_writer_advances_the_channel(self):
        for run, version in enumerate(("1.2.3", "1.2.4"), 1):
            self.tag(version)
            env, before = self.start(run), self.objects.get(STABLE)
            self.rival = b"another record"
            with self.assertRaisesRegex(RuntimeError, "PreconditionFailed"):
                self.publish(env)
            self.assertEqual(self.objects.pop(STABLE), b"another record")
            if before:
                self.objects[STABLE] = before
            self.publish(env)


if __name__ == "__main__":
    unittest.main()

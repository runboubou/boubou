import copy
import datetime as dt
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import native_candidate_evidence as e

SHA = 'a' * 40
TIP = 'b' * 40
# upload-artifact output is bare hex; the REST artifact digest has a sha256: prefix.
PRODUCER_ZIP = 'c' * 64
ZIP = 'sha256:' + PRODUCER_ZIP
NOW = dt.datetime(2026, 1, 1, tzinfo=dt.timezone.utc)
SHARDS = json.dumps(['qwen:one ' + e.POCKET, 'qwen:two'])


def step(name, conclusion='success'):
    return {'name': name, 'status': 'completed', 'conclusion': conclusion}


def job(id, name, label, steps=()):
    return {'id': id, 'name': name, 'run_id': 10, 'run_attempt': 1,
            'head_sha': SHA, 'status': 'completed', 'conclusion': 'success',
            'labels': ['self-hosted', label], 'steps': list(steps)}


def pages():
    jobs = [job(1, 'linux', 'ubuntu-24.04'), job(2, 'candidate', 'macos-15'),
            job(3, 'summary', 'ubuntu-24.04'),
            job(4, 'native_cli (macos-15, darwin-arm64)', 'macos-15', [step(e.RELOCATION)]),
            job(5, 'native_cli (ubuntu-24.04, linux-x64)', 'ubuntu-24.04', [step(e.RELOCATION)])]
    for i in range(2):
        steps = [step('Verify native shard ' + str(i)), step(e.PREPARE), step(e.PULL),
                 step(e.INFERENCE), step(e.HARDWARE, 'success' if i else 'skipped')]
        if i == 0:
            steps.append(step(e.RESTART))
        jobs.append(job(6 + i, 'inference (truncated...)', 'macos-15', steps))
    return [{'total_count': len(jobs), 'jobs': jobs[:4]},
            {'total_count': len(jobs), 'jobs': jobs[4:]}]


def check_jobs(value):
    return e.validate_jobs(value, run_id=10, attempt=1, checkout_sha=SHA, shards=SHARDS)


class EvidenceTests(unittest.TestCase):
    def test_run_in_progress_and_candidate_restrictions(self):
        run = {'id': 10, 'run_attempt': 1, 'repository': {'full_name': 'a/b'},
               'path': e.WORKFLOW, 'event': 'workflow_dispatch', 'head_sha': SHA,
               'head_branch': 'main', 'status': 'in_progress'}
        args = dict(repository='a/b', run_id=10, attempt=1, checkout_sha=SHA,
                    ref='refs/heads/main', candidate=True)
        self.assertEqual(e.validate_run(run, **args)['commit'], SHA)
        for field, value in [('id', 11), ('run_attempt', 2), ('path', 'bad'),
                             ('event', 'push'), ('head_sha', TIP), ('head_branch', 'other')]:
            changed = dict(run, **{field: value})
            with self.subTest(field=field), self.assertRaises(e.EvidenceError):
                e.validate_run(changed, **args)
        with self.assertRaises(e.EvidenceError):
            e.validate_run(dict(run, run_attempt=2), **dict(args, attempt=2))
        e.validate_run(dict(run, run_attempt=2), **dict(args, attempt=2, candidate=False))
        with self.assertRaises(e.EvidenceError):
            e.validate_run(dict(run, head_branch='other'), **dict(args, ref='refs/heads/other'))

    def test_version_and_ancestry(self):
        self.assertEqual(e.validate_version('1.2.3-beta.1', '1.2.3-beta.1', 'v1.2.3-beta.1')['tag'], 'v1.2.3-beta.1')
        for producer, tag in [('1.2.4', 'v1.2.3'), ('1.2.3', '1.2.3')]:
            with self.assertRaises(e.EvidenceError):
                e.validate_version('1.2.3', producer, tag)
        for status in ('identical', 'ahead'):
            self.assertEqual(e.validate_ancestry({'status': status, 'merge_base_commit': {'sha': SHA}}, checkout_sha=SHA, main_tip_sha=TIP)['status'], status)
        for status, base in [('behind', SHA), ('diverged', SHA), ('ahead', TIP)]:
            with self.assertRaises(e.EvidenceError):
                e.validate_ancestry({'status': status, 'merge_base_commit': {'sha': base}}, checkout_sha=SHA, main_tip_sha=TIP)

    def test_artifact_identity_and_expiry(self):
        artifact = {'id': 7, 'name': 'boubou-native-cli', 'digest': ZIP, 'size_in_bytes': 123,
                    'expired': False, 'expires_at': '2026-01-02T00:00:00Z',
                    'workflow_run': {'id': 10, 'head_sha': SHA, 'repository_id': 20, 'head_repository_id': 20}}
        args = dict(artifact_id=7, name='boubou-native-cli', zip_digest=PRODUCER_ZIP, run_id=10,
                    checkout_sha=SHA, repository_id=20, now=NOW)
        result = e.validate_artifact(artifact, **args)
        self.assertEqual(result['size'], 123)
        self.assertEqual(result['zip_digest'], ZIP)
        for value in (ZIP, 'sha512:' + PRODUCER_ZIP, PRODUCER_ZIP[:-1], PRODUCER_ZIP + 'c',
                      'd' * 64, None):
            with self.subTest(producer_digest=value), self.assertRaises(e.EvidenceError):
                e.validate_artifact(artifact, **dict(args, zip_digest=value))
        for value in (PRODUCER_ZIP, 'sha512:' + PRODUCER_ZIP, ZIP[:-1], ZIP + 'c', None):
            with self.subTest(rest_digest=value), self.assertRaises(e.EvidenceError):
                e.validate_artifact(dict(artifact, digest=value), **args)
        for field, value in [('id', 8), ('name', 'wrong'), ('digest', 'sha256:' + 'd' * 64),
                             ('expired', True), ('expires_at', '2025-01-01T00:00:00Z'), ('size_in_bytes', 0)]:
            with self.subTest(field=field), self.assertRaises(e.EvidenceError):
                e.validate_artifact(dict(artifact, **{field: value}), **args)
        for field in ('id', 'head_sha', 'repository_id', 'head_repository_id'):
            changed = copy.deepcopy(artifact)
            changed['workflow_run'][field] = 999
            with self.subTest(field=field), self.assertRaises(e.EvidenceError):
                e.validate_artifact(changed, **args)

    def test_jobs_and_shard_proof(self):
        result = check_jobs(pages())
        self.assertEqual(result['inference'][0]['models'], ['qwen:one', e.POCKET])
        self.assertEqual(result['inference'][0]['conversations'], 'candidate archive')
        self.assertEqual(result['inference'][1]['conversations'], 'team-mac/voices on checkout SHA')
        self.assertEqual(result['relocation']['linux-x64']['id'], 5)
        for raw in ('[]', 'not json', '["a", "a"]', '["a  b"]', '[""]'):
            with self.subTest(raw=raw), self.assertRaises(e.EvidenceError):
                e.shards_from_output(raw)
        cases = []
        incomplete = pages(); incomplete.pop(); cases.append(incomplete)
        duplicate = pages(); duplicate[1]['jobs'][-1]['id'] = 6; cases.append(duplicate)
        failed = pages(); failed[1]['jobs'][0]['conclusion'] = 'failure'; cases.append(failed)
        wrong_attempt = pages(); wrong_attempt[1]['jobs'][1]['run_attempt'] = 2; cases.append(wrong_attempt)
        split = pages(); split[1]['jobs'][1]['steps'].remove(step(e.PULL)); split[1]['jobs'][2]['steps'].append(step(e.PULL)); cases.append(split)
        no_restart = pages(); no_restart[1]['jobs'][1]['steps'].remove(step(e.RESTART)); cases.append(no_restart)
        missing = pages(); missing[1]['jobs'][2]['steps'].remove(step(e.HARDWARE)); cases.append(missing)
        failed = pages(); failed[1]['jobs'][2]['steps'][-1]['conclusion'] = 'failure'; cases.append(failed)
        bad_marker = pages(); bad_marker[1]['jobs'][2]['steps'][0]['name'] = 'Verify native shard 0'; cases.append(bad_marker)
        for case in cases:
            with self.subTest(case=case), self.assertRaises(e.EvidenceError):
                check_jobs(case)

    def test_workflow_has_the_audited_jobs_and_steps(self):
        release = (e.ROOT / '.github/workflows/release.yml').read_text()
        callers = re.findall(r'^\s+uses:\s*["\']?(\./[^\s"\']+)', release, re.M)
        self.assertEqual(callers.count('./' + e.WORKFLOW), 1)
        source = (e.ROOT / e.WORKFLOW).read_text().partition('\njobs:\n')[2]
        parts = re.split(r'^  ([\w-]+):\s*$', source, flags=re.M)
        jobs = dict(zip(parts[1::2], parts[2::2]))
        audited = {'linux': [], 'candidate': [], 'summary': [], 'native_cli': [e.RELOCATION],
                   'inference': ['Verify native shard ${{ strategy.job-index }}', e.PREPARE, e.PULL,
                                 e.INFERENCE, e.HARDWARE, e.RESTART]}
        for job, steps in audited.items():
            self.assertIn(job, jobs)
            names = [name.strip('"\'') for name in
                     re.findall(r'^\s+(?:- )?name:\s*(.+?)\s*$', jobs[job], re.M)]
            for name in steps:
                with self.subTest(job=job, step=name):
                    self.assertEqual(names.count(name), 1)

        qualification = release.split('\n  verify:\n', 1)[1].split('\n  mac:\n', 1)[0]
        self.assertIn("if: inputs.operation == 'qualify'", qualification)
        self.assertIn('      release: true\n', qualification)
        self.assertIn('      all_recognizers: true\n', qualification)
        self.assertIn("github.event_name == 'workflow_dispatch' &&", jobs['inference'])
        self.assertIn("github.event_name == 'workflow_dispatch'", jobs['summary'].split('steps:', 1)[0])
        self.assertIn('!(inputs.release == true ||', jobs['native_evidence'])
        gate = jobs['summary'].partition('- name: Require every native check for a release\n')[2]
        self.assertIn("        if: inputs.release == true\n", gate)
        needed = re.search(r'^    needs: \[(.+)\]$', jobs['summary'], re.M)[1].split(', ')
        required = ('linux', 'candidate', 'native_cli', 'inference')
        results = {job: {'result': 'success' if job in required else 'skipped'} for job in needed}
        cases = [(None, 'success')] + [(job, result) for job in required
                                       for result in ('skipped', 'failure', 'cancelled')]
        for job, result in cases:
            needs = dict(results, **({job: {'result': result}} if job else {}))
            with self.subTest(job=job, result=result):
                check = subprocess.run(['bash', '-e', '-c', re.search(r'^        run: (.+)$', gate, re.M)[1]],
                                         env=dict(os.environ, NEEDS=json.dumps(needs)), capture_output=True)
                self.assertEqual(check.returncode == 0, result == 'success', check.stderr)


class AssemblyTests(unittest.TestCase):
    def test_real_archives_and_controlled_rest(self):
        import test_native_cli as native
        fixture = native.Candidate('runTest')
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        fixture.build('--linux', str(fixture.linux))
        version = native.VERSION
        config = {'version': version, 'tag': 'v' + version, 'shards': SHARDS,
                  'archives': str(fixture.dest),
                  'artifacts': {key: {'id': i, 'digest': PRODUCER_ZIP}
                                for i, key in enumerate(('linux', 'native'), 20)},
                  'platforms': {}}
        for platform in (native.MAC, native.LINUX):
            archive = fixture.dest / f'boubou-{version}-{platform}.tar.gz'
            config['platforms'][platform] = {'archive_sha256': native.smoke.sha256(archive)}
        config['platforms'][native.LINUX]['inventory_sha256'] = native.smoke.sha256(fixture.linux / 'SHA256SUMS')
        env = {'GITHUB_REPOSITORY': 'a/b', 'GITHUB_RUN_ID': '10', 'GITHUB_RUN_ATTEMPT': '1',
               'GITHUB_SHA': SHA, 'GITHUB_REF': 'refs/heads/main'}
        run = {'id': 10, 'run_attempt': 1, 'repository': {'full_name': 'a/b', 'id': 7},
               'path': e.WORKFLOW, 'event': 'workflow_dispatch', 'head_sha': SHA, 'head_branch': 'main'}
        metadata = {'actions/runs/10/attempts/1': run,
                    'actions/runs/10/attempts/1/jobs?per_page=100&page=1':
                        {'total_count': 7, 'jobs': sum((p['jobs'] for p in pages()), [])},
                    'git/ref/heads/main': {'object': {'sha': TIP}},
                    f'compare/{SHA}...{TIP}': {'status': 'ahead', 'merge_base_commit': {'sha': SHA}}}
        for key, name in [('linux', 'boubou-linux-x64'), ('native', 'boubou-native-cli')]:
            id = config['artifacts'][key]['id']
            metadata[f'actions/artifacts/{id}'] = {'id': id, 'name': name, 'digest': ZIP, 'size_in_bytes': 123,
                'expired': False, 'expires_at': '2099-01-01T00:00:00Z',
                'workflow_run': {'id': 10, 'head_sha': SHA, 'repository_id': 7, 'head_repository_id': 7}}
        with patch.object(e.subprocess, 'check_output', return_value=SHA + '\n'), \
             patch.dict(native.smoke.BUILD, LICENSES=native.LICENSES):
            result = e.collect(config, fetch=metadata.__getitem__, root=native.ROOT, environ=env)
            text = e.summary(result)
            for platform, details in result['platforms'].items():
                self.assertIn(f"`{details['archive_sha256']}`", text)
                self.assertEqual(set(details["workers"]), set(native.BUILDER["WORKERS"]))
                for name, digest in details['workers'].items():
                    self.assertIn(f"{platform} {name} SHA-256 | `{digest}`", text)
            with self.assertRaises(e.EvidenceError):
                e.collect(dict(config, version="0.0.0"), fetch=metadata.__getitem__, root=native.ROOT, environ=env)
            bad = copy.deepcopy(config)
            bad['platforms'][native.LINUX]['inventory_sha256'] = '0' * 64
            with self.assertRaises(e.EvidenceError):
                e.collect(bad, fetch=metadata.__getitem__, root=native.ROOT, environ=env)
            bad = copy.deepcopy(config)
            bad['platforms']['darwin-arm64']['archive_sha256'] = '0' * 64
            with self.assertRaises(e.EvidenceError):
                e.collect(bad, fetch=metadata.__getitem__, root=native.ROOT, environ=env)

    def test_cli_writes_only_successful_candidate(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            config = directory / 'config.json'
            output = directory / 'ledger.json'
            argv = ['evidence', '--config', str(config), '--output', str(output)]
            for tag, fail in [('', False), ('v1.0.0', True), ('v1.0.0', False)]:
                config.write_text(json.dumps({'tag': tag}))
                with patch.object(sys, 'argv', argv), patch.dict(e.os.environ, GITHUB_STEP_SUMMARY=''), \
                     patch.object(e, 'collect',
                        side_effect=e.EvidenceError('bad') if fail else None,
                        return_value={'schema': 'test'}):
                    if fail:
                        with self.assertRaises(e.EvidenceError):
                            e.main()
                    else:
                        e.main()
                self.assertEqual(output.exists(), bool(tag and not fail))


if __name__ == '__main__':
    unittest.main()

import copy
import datetime as dt
import json
import unittest

import native_candidate_evidence as e

SHA = 'a' * 40
TIP = 'b' * 40
ZIP = 'sha256:' + 'c' * 64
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
                 step(e.INFERENCE), step(e.NPM, 'skipped')]
        if i == 0:
            steps.append(step(e.RESTART))
        jobs.append(job(6 + i, 'inference (truncated...)', 'macos-15', steps))
    return [{'total_count': len(jobs), 'jobs': jobs[:4]},
            {'total_count': len(jobs), 'jobs': jobs[4:]}]


def check_jobs(value):
    return e.validate_jobs(value, run_id=10, attempt=1, checkout_sha=SHA, shards=SHARDS, reused='false')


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
        args = dict(artifact_id=7, name='boubou-native-cli', zip_digest=ZIP, run_id=10,
                    checkout_sha=SHA, repository_id=20, now=NOW)
        self.assertEqual(e.validate_artifact(artifact, **args)['size'], 123)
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
        self.assertEqual(result['inference'][0]['profiles'], ['qwen:one', e.POCKET])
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
        bad_marker = pages(); bad_marker[1]['jobs'][2]['steps'][0]['name'] = 'Verify native shard 0'; cases.append(bad_marker)
        wrong_npm = pages(); wrong_npm[1]['jobs'][1]['steps'][4]['conclusion'] = 'success'; cases.append(wrong_npm)
        for case in cases:
            with self.subTest(case=case), self.assertRaises(e.EvidenceError):
                check_jobs(case)
        with self.assertRaises(e.EvidenceError):
            e.validate_jobs(pages(), run_id=10, attempt=1, checkout_sha=SHA, shards=SHARDS, reused='true')


if __name__ == '__main__':
    unittest.main()

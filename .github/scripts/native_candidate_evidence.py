"""Validate already-fetched REST metadata for native candidate evidence.

This module does not fetch metadata or inspect artifact bytes. Callers must obtain
attempt-specific jobs and compare producer outputs with independently verified bytes.
Validation errors are fatal; returned dictionaries contain only ledger-safe fields.
"""

import datetime as dt
import json
import re

WORKFLOW = '.github/workflows/qwen-macos.yml'
POCKET = 'pocket-tts:english_2026-10'
PREPARE = 'Prepare verified native candidate outside the checkout'
PULL = 'Pull and verify model files'
INFERENCE = 'Check offline speech inference through the loopback service'
NPM = 'Install the npm candidate outside the checkout'
RESTART = 'Check native Pocket speech and offline restart with the same warm cache'
RELOCATION = 'Check native CLI without Node before and after relocation'


class EvidenceError(ValueError):
    """The supplied metadata cannot prove the requested claim."""


def require(condition, message):
    if not condition:
        raise EvidenceError(message)


def sha(value, length=40):
    require(isinstance(value, str) and re.fullmatch('[0-9a-f]{%d}' % length, value) is not None,
            'invalid digest')
    return value


def positive(value, name):
    require(type(value) is int and value > 0, 'invalid ' + name)
    return value


def validate_run(run, *, repository, run_id, attempt, checkout_sha, ref, candidate):
    """Validate an attempt-specific run response; its overall status may be in progress."""
    positive(run_id, 'run id')
    positive(attempt, 'attempt')
    sha(checkout_sha)
    require(isinstance(repository, str) and re.fullmatch(r'[^/\s]+/[^/\s]+', repository), 'invalid repository')
    require(isinstance(run, dict), 'invalid run')
    require(run.get('id') == run_id and run.get('run_attempt') == attempt, 'run identity mismatch')
    require(run.get('repository', {}).get('full_name') == repository, 'run repository mismatch')
    require(run.get('path') == WORKFLOW and run.get('event') == 'workflow_dispatch', 'wrong workflow or event')
    require(run.get('head_sha') == checkout_sha, 'run head mismatch')
    require(isinstance(ref, str) and ref.startswith('refs/heads/') and
            run.get('head_branch') == ref[len('refs/heads/'):], 'run branch mismatch')
    if candidate:
        require(attempt == 1, 'candidate requires a fresh first attempt')
        require(ref == 'refs/heads/main', 'candidate requires main')
    return {'repository': repository, 'workflow': WORKFLOW, 'run_id': run_id,
            'attempt': attempt, 'commit': checkout_sha, 'ref': ref}


def validate_version(cargo_version, producer_version, intended_tag):
    require(isinstance(cargo_version, str) and
            re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?', cargo_version),
            'invalid Cargo version')
    require(producer_version == cargo_version, 'producer version mismatch')
    require(intended_tag == 'v' + cargo_version, 'candidate tag mismatch')
    return {'version': cargo_version, 'tag': intended_tag}


def validate_ancestry(compare, *, checkout_sha, main_tip_sha):
    sha(checkout_sha)
    sha(main_tip_sha)
    require(isinstance(compare, dict) and compare.get('status') in ('identical', 'ahead'), 'checkout is not an ancestor of main')
    require(compare.get('merge_base_commit', {}).get('sha') == checkout_sha, 'wrong merge base')
    # The REST comparison response does not itself identify the requested head tip;
    # the caller must fetch it using these exact pinned endpoint arguments.
    return {'main_tip': main_tip_sha, 'status': compare['status'], 'merge_base': checkout_sha}


def validate_artifact(artifact, *, artifact_id, name, zip_digest, run_id, checkout_sha, repository_id, now):
    positive(artifact_id, 'artifact id')
    positive(run_id, 'run id')
    positive(repository_id, 'repository id')
    sha(checkout_sha)
    require(isinstance(zip_digest, str) and re.fullmatch(r'sha256:[0-9a-f]{64}', zip_digest), 'invalid ZIP digest')
    require(isinstance(name, str) and name, 'invalid artifact name')
    require(isinstance(artifact, dict) and artifact.get('id') == artifact_id and artifact.get('name') == name, 'artifact identity mismatch')
    require(artifact.get('digest') == zip_digest, 'artifact ZIP digest mismatch')
    size = positive(artifact.get('size_in_bytes'), 'artifact size')
    require(artifact.get('expired') is False, 'artifact expired or expiry unknown')
    workflow_run = artifact.get('workflow_run')
    require(isinstance(workflow_run, dict) and workflow_run.get('id') == run_id and
            workflow_run.get('head_sha') == checkout_sha and
            workflow_run.get('repository_id') == repository_id and
            workflow_run.get('head_repository_id') == repository_id, 'artifact provenance mismatch')
    expiry = artifact.get('expires_at')
    try:
        require(isinstance(expiry, str), 'missing artifact expiry')
        expires = dt.datetime.fromisoformat(expiry.replace('Z', '+00:00'))
        require(expires.utcoffset() is not None and isinstance(now, dt.datetime) and now.utcoffset() is not None,
                'expiry requires timezone')
        require(expires > now, 'artifact expired')
    except (ValueError, OverflowError) as exc:
        raise EvidenceError('invalid artifact expiry') from exc
    return {'id': artifact_id, 'name': name, 'zip_digest': zip_digest,
            'size': size, 'expires_at': expiry}


def shards_from_output(raw):
    try:
        shards = json.loads(raw)
    except (TypeError, ValueError) as exc:
        raise EvidenceError('invalid shards JSON') from exc
    require(isinstance(shards, list) and shards, 'empty shards')
    seen = set()
    result = []
    for shard in shards:
        require(isinstance(shard, str) and shard and shard == ' '.join(shard.split()), 'invalid shard')
        profiles = shard.split(' ')
        require(all(re.fullmatch(r'[a-z0-9][a-z0-9._:-]*', p) for p in profiles), 'invalid profile')
        require(not seen.intersection(profiles) and len(set(profiles)) == len(profiles), 'duplicate profile')
        seen.update(profiles)
        result.append(profiles)
    return result


def validate_jobs(pages, *, run_id, attempt, checkout_sha, shards, reused):
    """Validate all pages of the attempt jobs API and return prerequisite records.

    Pages are decoded response objects, not a caller-selected subset. total_count
    must equal the total unique jobs supplied, including unrelated workflow jobs.
    """
    positive(run_id, 'run id')
    positive(attempt, 'attempt')
    sha(checkout_sha)
    require(reused == 'false', 'native runner must not be reused')
    selected = shards_from_output(shards)
    require(isinstance(pages, list) and pages, 'missing job pages')
    require(all(isinstance(p, dict) and isinstance(p.get('jobs'), list) and
                type(p.get('total_count')) is int for p in pages), 'invalid job pages')
    jobs = [job for page in pages for job in page['jobs']]
    require(all(p['total_count'] == len(jobs) for p in pages), 'incomplete jobs')
    require(all(isinstance(j, dict) and type(j.get('id')) is int and j['id'] > 0 for j in jobs), 'invalid job id')
    require(len({j['id'] for j in jobs}) == len(jobs), 'duplicate job id')

    def matching(prefix):
        return [j for j in jobs if isinstance(j.get('name'), str) and
                (j['name'] == prefix or j['name'].startswith(prefix + ' ('))]

    def verified(job, labels, required):
        require(job.get('run_id') == run_id and job.get('run_attempt') == attempt and
                job.get('head_sha') == checkout_sha, 'job provenance mismatch')
        require(job.get('status') == 'completed' and job.get('conclusion') == 'success', 'job not successful')
        require(isinstance(job.get('labels'), list) and all(label in job['labels'] for label in labels), 'runner label mismatch')
        steps = job.get('steps')
        require(isinstance(steps, list), 'missing steps')
        result = {}
        for name, conclusion in required.items():
            matches = [s for s in steps if isinstance(s, dict) and s.get('name') == name]
            require(len(matches) == 1 and matches[0].get('status') == 'completed' and
                    matches[0].get('conclusion') == conclusion, 'missing or unsuccessful step: ' + name)
            result[name] = conclusion
        return {'id': job['id'], 'name': job['name'], 'steps': result}

    records = {}
    for name, label in [('linux', 'ubuntu-24.04'), ('candidate', 'macos-15'), ('summary', 'ubuntu-24.04')]:
        matches = matching(name)
        require(len(matches) == 1 and matches[0]['name'] == name, 'missing or duplicate ' + name)
        records[name] = verified(matches[0], [label], {})
    relocations = matching('native_cli')
    require(len(relocations) == 2, 'missing or duplicate relocation jobs')
    records['relocation'] = {}
    for os_name, platform in [('macos-15', 'darwin-arm64'), ('ubuntu-24.04', 'linux-x64')]:
        name = f'native_cli ({os_name}, {platform})'
        matches = [j for j in relocations if j['name'] == name]
        require(len(matches) == 1, 'wrong relocation matrix')
        records['relocation'][platform] = verified(matches[0], [os_name], {RELOCATION: 'success'})
    inference = matching('inference')
    require(len(inference) == len(selected), 'missing or duplicate inference jobs')
    records['inference'] = []
    for index, profiles in enumerate(selected):
        marker = f'Verify native shard {index}'
        matches = [j for j in inference if isinstance(j.get('steps'), list) and
                   any(isinstance(s, dict) and s.get('name') == marker for s in j['steps'])]
        require(len(matches) == 1, 'missing or duplicate shard marker')
        required = {marker: 'success', PREPARE: 'success', PULL: 'success', INFERENCE: 'success', NPM: 'skipped'}
        if POCKET in profiles:
            required[RESTART] = 'success'
        record = verified(matches[0], ['macos-15'], required)
        record['profiles'] = profiles
        records['inference'].append(record)
    require(len({j['id'] for j in records['inference']}) == len(selected), 'multiple shards in one job')
    return records

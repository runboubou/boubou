"""Verify same-run native candidate evidence and optionally issue a ledger."""

import argparse
import datetime as dt
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib

WORKFLOW = '.github/workflows/qwen-macos.yml'
POCKET = 'pocket-tts:english_2026-10'
PREPARE = 'Prepare verified native candidate outside the checkout'
PULL = 'Pull and verify model files'
INFERENCE = 'Check offline speech inference through the loopback service'
HARDWARE = "Require real conversations on the same commit on the team's Mac"
RESTART = 'Check native Pocket speech and offline restart with the same warm cache'
RELOCATION = 'Check the archive before and after relocation'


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
    # upload-artifact emits bare hex; the REST artifact resource prefixes it.
    require(isinstance(zip_digest, str) and re.fullmatch(r'[0-9a-f]{64}', zip_digest), 'invalid producer ZIP digest')
    require(isinstance(name, str) and name, 'invalid artifact name')
    require(isinstance(artifact, dict) and artifact.get('id') == artifact_id and artifact.get('name') == name, 'artifact identity mismatch')
    rest_digest = artifact.get('digest')
    require(isinstance(rest_digest, str) and re.fullmatch(r'sha256:[0-9a-f]{64}', rest_digest),
            'invalid REST ZIP digest')
    require(rest_digest[7:] == zip_digest, 'artifact ZIP digest mismatch')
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
    return {'id': artifact_id, 'name': name, 'zip_digest': rest_digest,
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


def validate_jobs(pages, *, run_id, attempt, checkout_sha, shards):
    """Validate all pages of the attempt jobs API and return prerequisite records.

    Pages are decoded response objects, not a caller-selected subset. total_count
    must equal the total unique jobs supplied, including unrelated workflow jobs.
    """
    positive(run_id, 'run id')
    positive(attempt, 'attempt')
    sha(checkout_sha)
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
        required = {marker: 'success', PREPARE: 'success', PULL: 'success', INFERENCE: 'success'}
        # Preserve which runner qualified the conversation. A refusal for
        # insufficient memory alone is never a successful inference check.
        hardware = any(isinstance(s, dict) and s.get('name') == HARDWARE and s.get('conclusion') == 'success'
                       for s in matches[0]['steps'])
        required[HARDWARE] = 'success' if hardware else 'skipped'
        if POCKET in profiles:
            required[RESTART] = 'success'
        record = verified(matches[0], ['macos-15'], required)
        record['profiles'] = profiles
        record['conversations'] = 'team-mac/voices on checkout SHA' if hardware else 'candidate archive'
        records['inference'].append(record)
    require(len({j['id'] for j in records['inference']}) == len(selected), 'multiple shards in one job')
    return records


ROOT = Path(__file__).resolve().parents[2]


def api(path):
    """Fetch one exact repository-scoped GitHub REST endpoint with gh's authentication."""
    return json.loads(subprocess.check_output(
        ['gh', 'api', f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"]))


def collect(config, *, fetch=api, root=ROOT, environ=None):
    """Validate producer outputs and downloaded archives; return only ledger-safe data.

    config keys: version, shards, linux_binary_sha256;
    published_runner_url is the address the Mac archive must name, or empty;
    artifacts maps linux/native/runner to {id, digest}; platforms maps
    darwin-arm64/linux-x64 to {archive_sha256, locks}, where locks is the
    two space-separated runtime and models SHA-256 producer outputs.
    archives is the directory downloaded by the native artifact ID.
    """
    env = os.environ if environ is None else environ
    repository = env['GITHUB_REPOSITORY']
    run_id = int(env['GITHUB_RUN_ID'])
    attempt = int(env['GITHUB_RUN_ATTEMPT'])
    checkout = sha(env['GITHUB_SHA'])
    actual = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
    require(actual == checkout, 'checked-out HEAD mismatch')
    cargo_version = tomllib.loads((root / 'Cargo.toml').read_text())['workspace']['package']['version']
    tag = config.get('tag', '')
    require(isinstance(tag, str), 'invalid tag')
    version = validate_version(cargo_version, config['version'], tag or 'v' + cargo_version)
    run = fetch(f'actions/runs/{run_id}/attempts/{attempt}')
    identity = validate_run(run, repository=repository, run_id=run_id, attempt=attempt,
                            checkout_sha=checkout, ref=env['GITHUB_REF'], candidate=bool(tag))
    repository_id = positive(run.get('repository', {}).get('id'), 'repository id')
    pages = []
    page = 1
    while True:
        response = fetch(f'actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}')
        pages.append(response)
        require(isinstance(response, dict) and isinstance(response.get('jobs'), list), 'invalid job page')
        require(type(response.get('total_count')) is int and response['total_count'] >= 0, 'invalid job count')
        count = sum(len(p['jobs']) for p in pages)
        if count >= response['total_count']:
            break
        require(response['jobs'], 'incomplete jobs')
        page += 1
    jobs = validate_jobs(pages, run_id=run_id, attempt=attempt, checkout_sha=checkout,
                         shards=config['shards'])
    names = {'linux': 'boubou-linux-x64', 'native': 'boubou-native-cli', 'runner': 'qwen-native-runner'}
    artifacts = {}
    now = dt.datetime.now(dt.timezone.utc)
    for key, name in names.items():
        producer = config['artifacts'][key]
        artifact_id = positive(producer['id'], 'artifact id')
        artifacts[key] = validate_artifact(fetch(f'actions/artifacts/{artifact_id}'),
                                           artifact_id=artifact_id, name=name,
                                           zip_digest=producer['digest'], run_id=run_id,
                                           checkout_sha=checkout, repository_id=repository_id, now=now)
    require(len({a['id'] for a in artifacts.values()}) == len(names), 'duplicate artifact id')

    sys.path.insert(0, str(root / 'engines'))
    import smoke_native_cli as smoke

    archive_dir = Path(config['archives']).resolve(strict=True)
    platforms = ('darwin-arm64', 'linux-x64')
    filenames = {f'boubou-{cargo_version}-{platform}.tar.gz' for platform in platforms}
    require({p.name for p in archive_dir.iterdir()} == filenames | {f + '.sha256' for f in filenames},
            'native artifact must contain exactly two archives and sidecars')
    payloads = {}
    runner = None
    with tempfile.TemporaryDirectory() as temporary:
        for platform in platforms:
            producer = config['platforms'][platform]
            locks = producer['locks'].split()
            require(len(locks) == 2, 'missing manifest locks')
            for lock in locks:
                sha(lock, 64)
            archive = archive_dir / f'boubou-{cargo_version}-{platform}.tar.gz'
            digest = sha(producer['archive_sha256'], 64)
            require(smoke.sha256(archive) == digest, 'archive producer digest mismatch')
            destination = Path(temporary) / platform
            destination.mkdir()
            try:
                extracted = smoke.verify(archive, destination, platform, cargo_version, checkout, locks)
            except smoke.SmokeError as error:
                raise EvidenceError(str(error)) from error
            binary = smoke.sha256(extracted / 'boubou')
            runtime = json.loads((extracted / 'qwen/runtime.json').read_bytes())
            if platform == 'linux-x64':
                require(binary == sha(config['linux_binary_sha256'], 64), 'Linux binary mismatch')
            else:
                published = config.get('published_runner_url')
                require(not published or runtime['url'] == published, 'archive does not name the published runner')
                runner = {'artifact_id': artifacts['runner']['id'], 'url': runtime['url'],
                          'sha256': sha(runtime['sha256'], 64), 'size': positive(runtime['size'], 'runner size')}
            payloads[platform] = {'archive_sha256': digest, 'binary_sha256': binary,
                                  'runtime_sha256': locks[0], 'models_sha256': locks[1]}
    ancestry = None
    if tag:
        tip = sha(fetch('git/ref/heads/main')['object']['sha'])
        ancestry = validate_ancestry(fetch(f'compare/{checkout}...{tip}'),
                                     checkout_sha=checkout, main_tip_sha=tip)
    return {'schema': 'native-candidate-evidence-v1', **identity, **version,
            'ancestry': ancestry, 'artifacts': artifacts, 'platforms': payloads,
            'mac_runner': runner, 'jobs': jobs,
            'scope': ['development candidate', 'unsigned', 'unpublished',
                      'selected macOS inference', 'Linux relocation only',
                      'Linux runner manifest declared only']}


def summary(ledger):
    """The identities a later hardware run must quote, read from the exact archive."""
    mac, runner = ledger['platforms']['darwin-arm64'], ledger['mac_runner']
    rows = [('Commit', ledger['commit']), ('Mac archive SHA-256', mac['archive_sha256']),
            ('Runtime manifest SHA-256', mac['runtime_sha256']), ('Models manifest SHA-256', mac['models_sha256']),
            ('Runner URL', runner['url']), ('Runner SHA-256', runner['sha256']), ('Runner bytes', runner['size'])]
    return '### Native candidate\n\n| | |\n| --- | --- |\n' + ''.join(f'| {name} | `{value}` |\n' for name, value in rows)


def main():
    parser = argparse.ArgumentParser(description='Validate native evidence; issue a ledger only when tag is nonempty.')
    parser.add_argument('--config', required=True, type=Path, help='JSON producer outputs and downloaded archive directory')
    parser.add_argument('--output', required=True, type=Path, help='new ledger path outside the checkout')
    args = parser.parse_args()
    output = args.output.resolve()
    require(not output.is_relative_to(ROOT.resolve()), 'ledger must be outside checkout')
    require(not output.exists(), 'output already exists')
    config = json.loads(args.config.read_text())
    ledger = collect(config)
    if path := os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(path, 'a') as stream:
            stream.write(summary(ledger))
    if config.get('tag'):
        with tempfile.TemporaryDirectory(dir=output.parent) as temporary:
            staged = Path(temporary) / 'ledger.json'
            with staged.open('x') as stream:
                json.dump(ledger, stream, sort_keys=True, indent=2)
                stream.write('\n')
            os.link(staged, output)


if __name__ == '__main__':
    try:
        main()
    except (EvidenceError, ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        sys.exit(f'Native candidate evidence failed: {error}')

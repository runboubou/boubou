"""Write the candidate's models.json using exact upstream Git objects."""

import argparse
import hashlib
import io
import json
import re
import subprocess
import tempfile
import time
import zipfile
from pathlib import Path
from urllib.parse import quote
from urllib.request import urlopen

# Model files are stored as normal Git blobs or Git LFS pointers on the Hub.
LFS = re.compile(
    rb"version https://git-lfs.github.com/spec/v1\noid sha256:([0-9a-f]{64})\nsize ([0-9]+)\n?"
)

# The profiles and stock voices Boubou offers, which runtime/models/profiles.rs reads too.
CATALOG = json.loads((Path(__file__).resolve().parent / "catalog.json").read_text())
# The pinned repositories those profiles run, in the order models.json lists them:
# - mac: the MLX conversions, whole or by file, then the original cards for attribution.
# - linux: upstream's CUDA engines, which are nano-parakeet, llama.cpp and Kokoro's PyTorch package. A file
#   without a profile serves every Linux profile.
# - shared: weights both runners load the same way. Change these revisions only with their packages: ptts
#   0.4.0 lists phonon-voices at startup, and its Hub client ignores HF_HUB_OFFLINE but returns a file cached
#   at an exact commit without connecting; supertonic 1.3.1 loads the revision it pins, whose stub config.json
#   marks the snapshot for voice.py; ChatTTS 0.2.5 checks its assets against its own hashes.
# - whisper, whisper-tiny: the recognizers only the Mac runner has.
# - clone: what reads a cloned voice. Qwen3-TTS Base weights do, in the size of the entry that speaks;
#   CustomVoice weights cannot. VoxCPM2 reads the twenty languages it speaks and Qwen3-TTS does not.
#   Boubou downloads them only for a cloned voice.
SOURCES = json.loads((Path(__file__).resolve().parent / "model-sources.json").read_text())
REVISIONS = SOURCES["revisions"]
# The Mac profiles that also have an entry with Whisper instead of Parakeet.
WHISPER_PROFILES = SOURCES["whisper_profiles"]
# The names of the voice files a source lists by "voices". The first letter of a Kokoro voice is its
# language. Parakeet hears no Hindi, Japanese or Mandarin, and Linux has no Whisper.
VOICES = {
    "kokoro": CATALOG["kokoro"],
    "kokoro-linux": [voice for voice in CATALOG["kokoro"] if voice[0] not in "hjz"],
    "supertonic": CATALOG["supertonic"],
    "phonon": [voice["id"] for voice in CATALOG["phonon"]],
}

# `boubou clone` holds Whisper, which writes down what an uploaded clip says.
CLONE = "qwen3-tts:clone"
# OmniVoice reads the voices cloned in the other languages Whisper hears, with the files its own entry
# runs.
OMNIVOICE_CLONE = "omnivoice:clone"
# Every Pocket TTS stock config except `english`, an alias of english_2026-10.
POCKET = "kyutai/pocket-tts-without-voice-cloning"
POCKET_CONFIGS = [profile.removeprefix("pocket-tts:") for profile in CATALOG["profiles"]
                  if profile.startswith("pocket-tts:")]
# The SDK's default preset voice for each language, from the revision the SDK reads them at.
POCKET_VOICES = {entry["config"]: entry["voice"] for entry in CATALOG["pocket_languages"]}
POCKET_VOICE_REVISION = REVISIONS[POCKET]
# The SDK's preset voices. Every config has a voice state for each, which speaks the config's language.
POCKET_PRESETS = CATALOG["pocket"]


def retried(action, attempts=4):
    """Run a network call again after a short wait; the Hub sometimes answers 502 or drops a fetch."""
    for attempt in range(1, attempts + 1):
        try:
            return action()
        except (OSError, subprocess.CalledProcessError):
            if attempt == attempts:
                raise
            time.sleep(15 * attempt)


def snapshot(repo, revision, destination, profile, only=None):
    url = f"https://huggingface.co/{repo}"
    with tempfile.TemporaryDirectory() as folder:
        def git(*args):
            return subprocess.check_output(["git", *args], cwd=folder)

        git("init", "--bare", "--quiet")
        retried(lambda: git("-c", "fetch.fsckObjects=true", "fetch", "--quiet", "--depth=1", url, revision))
        if git("rev-parse", "FETCH_HEAD").decode().strip() != revision:
            raise ValueError(f"Unexpected revision for {repo}")
        included = set()
        for entry in git("ls-tree", "-rz", revision).split(b"\0"):
            if not entry:
                continue
            header, name = entry.decode().split("\t", 1)
            mode, kind, oid = header.split()
            if name == ".gitattributes" or (only and name not in only):
                continue
            if mode != "100644" or kind != "blob":
                raise ValueError(f"Unexpected Git entry at {repo}/{name}")
            data = git("cat-file", "blob", oid)
            pointer = LFS.fullmatch(data)
            if pointer:
                checksum, size = pointer[1].decode(), int(pointer[2])
            elif data.startswith(b"version https://git-lfs.github.com/"):
                raise ValueError(f"Invalid LFS pointer at {repo}/{name}")
            else:
                checksum, size = hashlib.sha256(data).hexdigest(), len(data)
            file = {
                "path": f"{destination}/{name}",
                "url": f"{url}/resolve/{revision}/{quote(name)}",
                "size": size,
                "sha256": checksum,
            }
            if profile:
                file["profile"] = profile
            included.add(name)
            yield file
        required = only or {"config.json", "model.safetensors"}
        if profile and not only:
            required |= {"speech_tokenizer/config.json", "speech_tokenizer/model.safetensors"}
        if missing := required - included:
            raise ValueError(f"Missing files in {repo}: {sorted(missing)}")


def file_names(source):
    """The files a source needs, or None for the whole repository."""
    if "files" not in source:
        return None
    voices = VOICES[source["voices"]] if "voices" in source else []
    return {*source["files"], *(source["voice_file"].format(voice) for voice in voices)}


def locked(group):
    """List the files of a group's sources, in order."""
    files = []
    for source in SOURCES[group]:
        repo, revision = source["repo"], REVISIONS[source["repo"]]
        directory = (f"licenses/{repo}/{revision}" if source.get("attribution") else
                     f"hub/models--{repo.replace('/', '--')}/snapshots/{revision}")
        component = {"components": [source["component"]]} if "component" in source else {}
        files.extend({**file, **component}
                     for file in snapshot(repo, revision, directory, source.get("profile"), file_names(source)))
    return files


def pocket_configs():
    """Read the stock configs from the hash-locked SDK wheel that the runner installs."""
    lock = (Path(__file__).resolve().parent / "requirements-macos.lock").read_text()
    version, digest = re.search(r"^pocket-tts==(\S+) --hash=sha256:([0-9a-f]{64})$", lock, re.M).groups()
    url = f"https://files.pythonhosted.org/packages/py3/p/pocket_tts/pocket_tts-{version}-py3-none-any.whl"
    def download():
        with urlopen(url, timeout=90) as response:
            return response.read()

    wheel = retried(download)
    if hashlib.sha256(wheel).hexdigest() != digest:
        raise ValueError("The Pocket TTS wheel does not match the runner lock")
    with zipfile.ZipFile(io.BytesIO(wheel)) as z:
        return {config: z.read(f"pocket_tts/config/{config}.yaml").decode() for config in POCKET_CONFIGS}


def pocket():
    # Profiles share revisions and some files; each profile lists every file it reads.
    needed = {}
    for config, text in pocket_configs().items():
        profile = f"pocket-tts:{config}"
        voice = POCKET_VOICES[config.split("_")[0]]
        embeddings = f"languages/{config}/embeddings"
        files = [(f"{embeddings}/{voice}.safetensors", POCKET_VOICE_REVISION, profile)]
        # voice.py reads one voice state per profile, so each other preset has a profile of its own,
        # pocket-tts:<config>/<voice>, which Boubou downloads only when --voice names that voice.
        files += [(f"{embeddings}/{other}.safetensors", POCKET_VOICE_REVISION, f"{profile}/{other}")
                  for other in POCKET_PRESETS if other != voice]
        for key, ref in re.findall(r"^\s*(\w+): hf://(\S+)$", text, re.M):
            if key == "weights_path" and ref.startswith("kyutai/pocket-tts/"):
                continue  # Gated voice-cloning weights. Offline, the SDK loads the public ones.
            if not ref.startswith(f"{POCKET}/"):
                raise ValueError(f"Unexpected Pocket TTS asset in {config}: {key}")
            files.append((*ref.removeprefix(f"{POCKET}/").split("@"), profile))
        for name, revision, owner in files:
            needed.setdefault(revision, {}).setdefault(name, []).append(owner)
    for revision, names in needed.items():
        directory = f"hub/models--{POCKET.replace('/', '--')}/snapshots/{revision}"
        for file in snapshot(POCKET, revision, directory, None, set(names)):
            for profile in names[file["path"].removeprefix(f"{directory}/")]:
                yield {**file, "profile": profile, "components": ["tts"]}
    for file in snapshot(POCKET, POCKET_VOICE_REVISION, f"licenses/{POCKET}/{POCKET_VOICE_REVISION}",
                         None, {"README.md"}):
        for config in POCKET_CONFIGS:
            yield {**file, "profile": f"pocket-tts:{config}"}


def runnable(profile):
    """Whether Boubou runs `profile`. A Pocket TTS voice profile only adds a voice state to its config's."""
    return "/" not in profile


def with_whisper_profiles(files):
    english = sorted({file["profile"] for file in files if "profile" in file and runnable(file["profile"])})
    result = []
    for file in files:
        profile = file.get("profile")
        if profile in WHISPER_PROFILES:
            file = {key: value for key, value in file.items() if key != "profile"}
            file["profiles"] = [profile, WHISPER_PROFILES[profile]]
        elif file["path"].startswith("hub/models--mlx-community--parakeet-tdt-0.6b-v3/"):
            file = {**file, "profiles": english, "components": ["stt"]}
        result.append(file)
    result.extend({**file, "profiles": list(WHISPER_PROFILES.values()),
                   **({} if file["path"].endswith("/README.md") else {"components": ["stt"]})}
                  for file in locked("whisper"))
    return result


def with_runtime_profiles(files):
    presets = json.loads((Path(__file__).parent / "runtimes.json").read_text())
    legacy = {profile for file in files
              for profile in file.get("profiles", [file["profile"]] if "profile" in file else [])
              if runnable(profile)}
    tiny_profiles = [preset["id"] for preset in presets if preset["stt"] == "whisper-tiny"]
    files = [*files, *({**file, "profiles": tiny_profiles} for file in locked("whisper-tiny"))]
    result = []
    for file in files:
        owners = set(file.get("profiles", [file["profile"]] if "profile" in file else legacy))
        owners.update(preset["id"] for preset in presets if preset["tts"] in owners)
        llm = re.match(r"(?:hub/models--mlx-community--|licenses/Qwen/)(Qwen3\.5-(?:2|4|9|27)B)(?:-4bit)?/", file["path"])
        if llm:
            name = llm[1] + "-4bit"
            owners = (legacy if name == "Qwen3.5-4B-4bit" else set()) | {
                preset["id"] for preset in presets if preset["llm"] == name}
        elif file["path"].startswith("hub/models--mlx-community--parakeet-tdt-0.6b-v3/"):
            owners -= {preset["id"] for preset in presets if preset["stt"] != "parakeet-tdt-0.6b-v3"}
        if not owners:
            raise ValueError(f"No runtime owns {file['path']}")
        result.append({**{key: value for key, value in file.items() if key not in ("profile", "profiles")},
                       "profiles": sorted(owners)})
    return result


def with_cloning(files):
    """Add the weights that only read cloned voices, lend Whisper to `boubou clone`, and OmniVoice's
    weights to the voices it reads (OMNIVOICE_CLONE)."""
    whisper = ("hub/models--mlx-community--whisper-large-v3-turbo/", "hub/models--openai--whisper-large-v3/")
    files = [{**file, "profiles": [*file["profiles"], CLONE]} if file["path"].startswith(whisper) else file
             for file in files]
    omnivoice = "hub/models--k2-fsa--OmniVoice/"
    files = [{**file, "profiles": [*file["profiles"], OMNIVOICE_CLONE]} if file["path"].startswith(omnivoice) else file
             for file in files]
    for file in locked("clone"):
        profile = file.pop("profile")
        files.append({**file, "profiles": [profile]})
    return files


def shared():
    """Weights both runners load the same way, the turn detector and license texts."""
    files = [*locked("shared"), *pocket()]
    files.extend(snapshot(
        "pipecat-ai/smart-turn-v3", "f766f81d3cfdf7737ac64aad813d91bbfd56bf93",
        "smart-turn", None, {"README.md", "smart-turn-v3.2-cpu.onnx"},
    ))
    files.append({
        "path": "licenses/parakeet/CC-BY-4.0.txt",
        "url": "https://raw.githubusercontent.com/creativecommons/cc-legal-tools-data/a0dac18d1a773b4cdb7d8dd5d9bf4efab7901030/docs/licenses/by/4.0/legalcode.txt",
        "size": 18657,
        "sha256": "9ba9550ad48438d0836ddab3da480b3b69ffa0aac7b7878b5a0039e7ab429411",
    })
    files.append({
        "path": "licenses/mms/CC-BY-NC-4.0.txt",
        "url": "https://raw.githubusercontent.com/creativecommons/cc-legal-tools-data/a0dac18d1a773b4cdb7d8dd5d9bf4efab7901030/docs/licenses/by-nc/4.0/legalcode.txt",
        "size": 19347,
        "sha256": "41003d4a74749c0220e33dd415042164b5a1093ed401f36277234f772d22d3d0",
        "profile": "mms-tts:eng",
    })
    return files


def cuda():
    """List the x86-64 Linux runner's files and the profiles each one serves."""
    # ChatTTS takes about 9 s for its first sentence on CUDA, so it stays on the Mac.
    files = [*locked("linux"), *(file for file in shared() if file.get("profile") != "chattts:en")]
    everyone = sorted({file["profile"] for file in files if "profile" in file and runnable(file["profile"])})
    return [{**{key: value for key, value in file.items() if key != "profile"},
             "profiles": [file["profile"]] if "profile" in file else everyone} for file in files]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="output path for models.json")
    parser.add_argument("--cuda", action="store_true", help="lock the x86-64 Linux CUDA runner's models")
    args = parser.parse_args()
    if args.cuda:
        args.output.write_text(json.dumps(cuda(), indent=2) + "\n")
        return
    files = [*locked("mac"), *shared()]
    args.output.write_text(json.dumps(with_cloning(with_runtime_profiles(with_whisper_profiles(files))), indent=2) + "\n")


if __name__ == "__main__":
    main()

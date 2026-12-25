"""Install the local data read by speech-to-speech during startup."""

import hashlib
import io
import subprocess
import tempfile
import zipfile
from urllib.request import urlopen


def install(root):
    """Everything that a conversation reads."""
    nltk = "550b6625bcef1f2abff2ff770a5a0d272c9c6b2a"
    url = f"https://raw.githubusercontent.com/nltk/nltk_data/{nltk}/packages/taggers/averaged_perceptron_tagger_eng.zip"
    with urlopen(url, timeout=90) as response:
        archive = response.read()
    if hashlib.sha256(archive).hexdigest() != "6025f530624335c67d6547d44757b357b4e79bae030a0383e9887a92c1718f0b":
        raise ValueError("Invalid NLTK data: averaged_perceptron_tagger_eng")
    with zipfile.ZipFile(io.BytesIO(archive)) as z:
        z.extractall(root / "nltk_data/taggers")

    # The espeakng-loader wheel bundles espeak-ng 1.52.0 without either license text.
    for name, url, digest in [
        ("espeak-ng/COPYING",
         "https://raw.githubusercontent.com/espeak-ng/espeak-ng/4870adfa25b1a32b4361592f1be8a40337c58d6c/COPYING",
         "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903"),
        ("espeakng-loader/LICENSE",
         "https://raw.githubusercontent.com/thewh1teagle/espeakng-loader/0ddc87adf77e5850d7eeb542ac8a87d421b64daa/LICENSE",
         "b05c73bb1335b4320ec97edff106b3991c12d0acdc6e899c96f061a15039119f"),
    ]:
        with urlopen(url, timeout=90) as response:
            text = response.read()
        if hashlib.sha256(text).hexdigest() != digest:
            raise ValueError(f"Invalid license text: {name}")
        path = root / "licenses" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text)
    return {"nltk_data_revision": nltk, **silero(root),
            "espeak_ng_source": "https://github.com/espeak-ng/espeak-ng/tree/4870adfa25b1a32b4361592f1be8a40337c58d6c"}


def silero(root):
    """The voice detector, which transcription uses too."""
    revision = "066409f3d9db45a30d21dfcbf9147826ffdd7052"
    with tempfile.TemporaryDirectory() as tmp:
        def git(*args):
            return subprocess.check_output(["git", *args], cwd=tmp)
        git("init", "--quiet")
        git("-c", "fetch.fsckObjects=true", "fetch", "--quiet", "--depth=1",
            "https://github.com/snakers4/silero-vad.git", revision)
        if git("rev-parse", "FETCH_HEAD").decode().strip() != revision:
            raise ValueError("Unexpected Silero revision")
        names = git("ls-tree", "-r", "--name-only", revision, "src/silero_vad").decode().splitlines()
        for name in ["hubconf.py", "LICENSE", *names]:
            if name.startswith("src/silero_vad/data/") and not name.endswith((".py", "silero_vad.jit")):
                continue
            path = root / "silero" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(git("show", f"{revision}:{name}"))
    return {"silero_revision": revision}

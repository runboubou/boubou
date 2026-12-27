"""Retrieve pinned texts and Cargo sources for the Windows package."""

import functools
import hashlib
import io
import re
import tarfile
import time
import tomllib
import zipfile
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPException
from urllib.request import urlopen

INDEX = "components.json"
NAMES = re.compile(r"licen[cs]e|copying|copyright|notice", re.IGNORECASE)
# What such a file may be called. Nothing here is a program for Windows, or for the tool that signs.
TEXT = re.compile(r"(un)?(licen[cs]es?|copying|copyrights?|notices?)([-_][\w-]+(\.\d+)*(_[\w-]+)?)?"
                  r"(\.(txt|md|html|mit|apache2|bsd-[23]-clause|candle-(apache|mit)|higgs-audio))?", re.IGNORECASE)


@functools.lru_cache(maxsize=4)  # Entries next to each other share a source. All crates together are 80 MB.
def download(url):
    for wait in (5, 15, 45, None):
        try:
            with urlopen(url, timeout=120) as response:
                return response.read()
        except (OSError, HTTPException):  # GitHub sometimes refuses a burst of requests.
            if wait is None:
                raise
            time.sleep(wait)


def fetch(text):
    data = download(text["url"])
    if member := text.get("member"):
        if text["url"].endswith(".tar.xz"):
            with tarfile.open(fileobj=io.BytesIO(data), mode="r:xz") as archive:
                data = archive.extractfile(member).read()
        else:
            with zipfile.ZipFile(io.BytesIO(data)) as archive:
                data = archive.read(member)
    if hashlib.sha256(data).hexdigest() != text["sha256"]:
        raise ValueError(f"SHA-256 mismatch: {text['url']}")
    return data


def accept(name, data):
    """Refuse everything but a plain text, at a path inside its own part's folder."""
    *folders, last = name.split("/")
    if not (name == INDEX or folders and TEXT.fullmatch(last)):
        raise ValueError(f"Not the name of a license text: {name}")
    if any(not re.fullmatch(r"[\w+-][\w .+-]*", folder, re.ASCII) for folder in folders):
        raise ValueError(f"Unexpected folder: {name}")
    if not data.strip() or b"\0" in data or data.startswith(b"MZ"):
        raise ValueError(f"Not a text: {name}")


def crate(name, version, digest):
    return {"url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate", "sha256": digest}


def locked_crates(entry):
    """The crates that a reviewed entry names, with the digests from the Cargo.lock of that version."""
    packages = {f"{package['name']}-{package['version']}": package
                for package in tomllib.loads(fetch(entry["lock"]).decode())["package"]}
    if unknown := set(entry["linked"]) - packages.keys():
        raise ValueError(f"Not in Cargo.lock: {sorted(unknown)}")
    return {name: crate(packages[name]["name"], packages[name]["version"], packages[name]["checksum"])
            for name in entry["linked"]}


def crate_texts(crates):
    """Read the license texts of each crate, at their paths in it."""
    def read(name):
        texts = {}
        with tarfile.open(fileobj=io.BytesIO(fetch(crates[name])), mode="r:gz") as members:
            for member in members:
                root, _, path = member.name.partition("/")
                if member.isreg() and NAMES.search(path.rpartition("/")[2]) and not path.endswith(".rs"):
                    texts[path] = members.extractfile(member).read()
                    accept(f"{root}/{path}", texts[path])
        return texts

    with ThreadPoolExecutor(4) as pool:
        return dict(zip(crates, pool.map(read, crates)))


def without_text(texts):
    """A nested text can be that of a library in the crate."""
    return all("/" in path for path in texts)

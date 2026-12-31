import io
import json
from hashlib import sha256
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging/windows"))
import licenses
import stage

OTHERS = {name: {"missing": "why"} for name in licenses.OTHERS}


@patch("sys.stderr", new=io.StringIO())
class LicenseDownloadTest(unittest.TestCase):
    def test_a_crashed_curl_restarts_once_and_discards_partial_bytes(self):
        text = b"upstream text\r\n"
        pin = {"url": "https://example.test/notice", "sha256": sha256(text).hexdigest()}
        crash = subprocess.CalledProcessError(0xC0000005, "curl", output=b"partial")
        self.addCleanup(licenses.notices.download.cache_clear)
        with patch.object(subprocess, "check_output", side_effect=[crash, text]) as curl:
            self.assertEqual(licenses.notices.fetch(pin), text)
            self.assertEqual(curl.call_args_list[0], curl.call_args_list[1])
        with patch.object(subprocess, "check_output", side_effect=[crash, b"wrong"]):
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                licenses.notices.fetch(pin | {"url": "https://example.test/other"})

    def test_a_second_crash_and_ordinary_curl_failures_propagate(self):
        for code, attempts in [(0xC0000005, 2), (22, 1)]:
            failure = subprocess.CalledProcessError(code, "curl")
            with patch.object(subprocess, "check_output", side_effect=failure) as curl:
                with self.assertRaises(subprocess.CalledProcessError):
                    licenses.NATIVE["download"]("https://example.test/crate")
                self.assertEqual(curl.call_count, attempts)

    def test_curl_can_restart_on_the_same_pinned_github_fallback(self):
        failures = [subprocess.CalledProcessError(code, "curl") for code in (22, 0xC0000005)]
        with patch.object(subprocess, "check_output", side_effect=[*failures, b"text"]) as curl:
            url = "https://raw.githubusercontent.com/owner/repo/rev/LICENSE"
            self.assertEqual(licenses.NATIVE["download"](url), b"text")
            _, first, retry = curl.call_args_list
            self.assertEqual(first.args[0][-1], "https://api.github.com/repos/owner/repo/contents/LICENSE?ref=rev")
            self.assertEqual(first, retry)


class LicensesTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.rust = self.root / "COPYRIGHT-library.html"
        self.rust.write_bytes(b"<html>")

    def crate(self, name, files):
        folder = self.root / "registry" / name
        for file, data in ({"Cargo.toml": b"", "src/lib.rs": b""} | files).items():
            path = folder / file
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        return {"name": name, "version": "1.0.0", "source": "registry", "license": "MIT",
                "manifest_path": str(folder / "Cargo.toml")}

    def collect(self, crates, reviewed):
        output = self.root / "licenses"
        licenses.collect(crates, reviewed, self.rust, output)
        return output

    def test_every_part_keeps_its_texts_unchanged(self):
        crates = [self.crate("one", {"license-mit": b"a\r\n", "third_party/x/LICENSE": b"b"}),
                  self.crate("two", {"COPYING": b"c", "UNLICENSE": b"d"})]
        output = self.collect(crates, OTHERS)
        texts = {path.relative_to(output).as_posix(): path.read_bytes() for path in output.rglob("*") if path.is_file()}
        index = json.loads(texts.pop("components.json"))
        self.assertEqual(texts, {
            "one-1.0.0/license-mit": b"a\r\n", "one-1.0.0/third_party/x/LICENSE": b"b",
            "two-1.0.0/COPYING": b"c", "two-1.0.0/UNLICENSE": b"d",
            "BouBou/LICENSE": (licenses.ROOT / "LICENSE").read_bytes(),
            "BouBou/LICENSE-windows.txt": licenses.TERMS.read_bytes(),
            "Rust standard library/COPYRIGHT-library.html": b"<html>"})
        self.assertEqual(index, OTHERS | {f"{name}-1.0.0": {"source": "registry", "license": "MIT"}
                                          for name in ("one", "two")})

    def test_a_sibling_crate_supplies_only_an_exact_pinned_notice(self):
        text = b"shared upstream text\r\n"
        pins = [("sys-1.0.0", sha256(text).hexdigest(), "https://example.test/LICENSE", "LICENSE")]
        crates = [self.crate("sys", {}), self.crate("wrapper", {"LICENSE": text})]
        with patch.dict(licenses.NATIVE, pinned_notices=lambda: pins), \
                patch.object(licenses.notices, "download", side_effect=OSError):
            output = self.collect(crates, OTHERS)
            self.assertEqual((output / "sys-1.0.0/NOTICE-0.txt").read_bytes(), text)
            shutil.rmtree(output)
            self.crate("wrapper", {"LICENSE": text.strip()})
            with self.assertRaises(OSError):
                self.collect(crates, OTHERS)

    def test_a_crate_without_a_text_must_be_on_the_list(self):
        crates = [self.crate("bare", {}), self.crate("nested", {"third_party/x/LICENSE": b"x"}),
                  self.crate("source", {"license.rs": b"mod", "src/notice.rs": b"fn"})]
        gaps = r"not in licenses.json: \['bare-1.0.0', 'nested-1.0.0', 'source-1.0.0'\]"
        with self.assertRaisesRegex(ValueError, gaps):
            self.collect(crates, OTHERS)

    def test_the_package_has_the_texts_of_the_desktop_and_the_cli(self):
        shared, own = ({"id": name} for name in ("shared", "ctrlc"))

        def crates(target, *programs, features):
            self.assertEqual((target, programs), (licenses.TARGET, ("boubou-desktop", "boubou")))
            self.assertIn("boubou-runtime/cuda", features)
            return [shared, own]

        with patch.dict(licenses.NATIVE, reachable_packages=crates), \
                patch.object(subprocess, "run"), patch.object(subprocess, "check_output", return_value=""), \
                patch.object(licenses, "collect") as collect:
            licenses.build(self.root / "licenses")
        self.assertEqual(collect.call_args.args[0], [shared, own])

    def test_an_entry_that_nothing_needs_is_refused(self):
        crate = self.crate("one", {"LICENSE": b"a"})
        with self.assertRaisesRegex(ValueError, r"not needed: \['one-1.0.0'\]"):
            self.collect([crate], OTHERS | {"one-1.0.0": {"missing": "why"}})

    def test_the_crates_in_velopack_bring_their_texts(self):
        sources = {}
        lock = '[[package]]\nname = "velopack"\nversion = "0.0.0"\n'
        for name, path in ("own", "LICENSE"), ("one", "LICENSE.MIT"), ("bare", "zstd/COPYING"), ("other", "LICENSE"):
            data = io.BytesIO()
            with tarfile.open(fileobj=data, mode="w:gz") as archive:
                member = tarfile.TarInfo(f"{name}-1.0.0/{path}")
                member.size = 1
                archive.addfile(member, io.BytesIO(b"v"))
            digest = sha256(data.getvalue()).hexdigest()
            sources[f"https://static.crates.io/crates/{name}/{name}-1.0.0.crate"] = data.getvalue()
            lock += f'[[package]]\nname = "{name}"\nversion = "1.0.0"\nchecksum = "{digest}"\n'
        sources["lock"] = lock.encode()
        velopack = {"crates": {"lock": {"url": "lock", "sha256": sha256(lock.encode()).hexdigest()},
                               "linked": ["own-1.0.0", "one-1.0.0", "bare-1.0.0"]}, "missing": "why"}
        reviewed = OTHERS | {"Velopack": velopack}
        own = self.crate("own", {"LICENSE": b"b"})
        self.enterContext(patch.object(licenses.notices, "download", sources.__getitem__))
        with self.assertRaisesRegex(ValueError, r"not in licenses.json: \['bare-1.0.0'\]"):
            self.collect([own], reviewed)
        shutil.rmtree(self.root / "licenses")
        output = self.collect([own], reviewed | {"bare-1.0.0": {"missing": "why"}})
        self.assertEqual({path.relative_to(output).as_posix(): path.read_bytes()
                          for path in output.glob("*-1.0.0/**/*") if path.is_file()},
                         {"own-1.0.0/LICENSE": b"b", "one-1.0.0/LICENSE.MIT": b"v", "bare-1.0.0/zstd/COPYING": b"v"})
        licenses.verify(output)

    def test_only_plain_texts_with_the_name_of_a_license_are_taken(self):
        for name in ("LICENSE", "license-apache-2.0", "UNLICENSE", "COPYRIGHT-library.html", "LICENSE_MIT.txt", "LICENSE.MIT",
                     "LICENSE.BSD-2-Clause", "LICENSE.BSD-3-Clause", "LICENSE-Apache-2.0_WITH_LLVM-exception",
                     "LICENSE.Higgs-Audio", "LICENSE.candle-MIT", "LICENSE.candle-APACHE"):
            licenses.accept(f"one-1.0.0/{name}", b"a")
        for name in ("LICENSE.exe", "license-1.0.dll", "notice.ps1", "my-license", "Cargo.toml"):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "name of a license"):
                licenses.accept(f"one-1.0.0/{name}", b"a")
        for name in ("LICENSE", "/LICENSE", "../LICENSE", "a/../LICENSE", "C:/LICENSE", "a\\b/LICENSE", "./LICENSE"):
            with self.subTest(name=name), self.assertRaises(ValueError):
                licenses.accept(name, b"a")
        for data in (b"", b" \n", b"MZ program", b"a\0b"):
            with self.subTest(data=data), self.assertRaisesRegex(ValueError, "Not a text"):
                licenses.accept("one-1.0.0/LICENSE", data)
        with self.assertRaisesRegex(ValueError, "name of a license"):
            self.collect([self.crate("one", {"LICENSE": b"a", "license.exe": b"b"})], OTHERS)

    def test_the_signing_job_unpacks_only_license_texts(self):
        texts = self.collect([self.crate("one", {"LICENSE": b"a", "third_party/x/LICENSE": b"b"})], OTHERS)
        licenses.verify(texts)

        def archive(*extra):
            path = self.root / "licenses.tar"
            with tarfile.open(path, "w") as file:
                file.add(texts, "licenses")
                for name, kind in extra:
                    member = tarfile.TarInfo(name)
                    member.type, member.linkname, member.size = kind, "LICENSE", 1 if kind == tarfile.REGTYPE else 0
                    file.addfile(member, io.BytesIO(b"x"))
            return path

        output = self.root / "good"
        licenses.unpack(archive(), output)
        read = lambda folder: {path.relative_to(folder): path.read_bytes() for path in folder.rglob("*") if path.is_file()}
        self.assertEqual(read(output), read(texts))
        for index, extra in enumerate([
                ("desktop/packaging/windows/release.py", tarfile.REGTYPE), ("licenses/../LICENSE", tarfile.REGTYPE),
                ("licenses/../../a/LICENSE", tarfile.REGTYPE), ("/licenses/a/LICENSE", tarfile.REGTYPE),
                ("licenses/a/tool.exe", tarfile.REGTYPE), ("licenses/a/LICENSE", tarfile.SYMTYPE),
                ("licenses/a/LICENSE", tarfile.LNKTYPE)]):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                licenses.unpack(archive(extra), self.root / f"bad{index}")
        with self.assertRaises(FileExistsError):
            licenses.unpack(archive(("licenses/one-1.0.0/LICENSE", tarfile.REGTYPE)), self.root / "twice")
        self.assertFalse((self.root / "a").exists())

        (texts / "one-1.0.0/tool.exe").write_bytes(b"MZ")
        with self.assertRaisesRegex(ValueError, "name of a license"):
            licenses.verify(texts)

    def test_the_list_names_the_pinned_velopack(self):
        velopack = json.loads(licenses.LIST.read_bytes())["Velopack"]
        for pin in velopack["texts"]["LICENSE"], velopack["crates"]["lock"]:
            self.assertIn(f"/{stage.TOOL_SOURCE}/", pin["url"])


if __name__ == "__main__":
    unittest.main()

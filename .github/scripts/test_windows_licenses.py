import io
import json
from pathlib import Path
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging/windows"))
import licenses
import stage

OTHERS = {name: {"missing": "why"} for name in licenses.OTHERS}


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
            "Rust standard library/COPYRIGHT-library.html": b"<html>"})
        self.assertEqual(index, OTHERS | {f"{name}-1.0.0": {"source": "registry", "license": "MIT"}
                                          for name in ("one", "two")})

    def test_a_crate_without_a_text_must_be_on_the_list(self):
        crates = [self.crate("bare", {}), self.crate("nested", {"third_party/x/LICENSE": b"x"}),
                  self.crate("source", {"license.rs": b"mod", "src/notice.rs": b"fn"})]
        gaps = r"not in licenses.json: \['bare-1.0.0', 'nested-1.0.0', 'source-1.0.0'\]"
        with self.assertRaisesRegex(ValueError, gaps):
            self.collect(crates, OTHERS)

    def test_an_entry_that_nothing_needs_is_refused(self):
        crate = self.crate("one", {"LICENSE": b"a"})
        with self.assertRaisesRegex(ValueError, r"not needed: \['one-1.0.0'\]"):
            self.collect([crate], OTHERS | {"one-1.0.0": {"missing": "why"}})

    def test_only_plain_texts_with_the_name_of_a_license_are_taken(self):
        for name in ("LICENSE", "license-apache-2.0", "UNLICENSE", "COPYRIGHT-library.html", "LICENSE_MIT.txt"):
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
        text = json.loads(licenses.LIST.read_bytes())["Velopack"]["texts"]["LICENSE"]
        self.assertIn(f"/{stage.TOOL_SOURCE}/", text["url"])


if __name__ == "__main__":
    unittest.main()

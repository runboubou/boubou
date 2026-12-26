"""Verify a tiny unpacked Windows T1 runner without downloads or model imports."""

import hashlib
import io
import json
import os
import shutil
import tarfile
import unittest
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import boubou_speech
import build_inventory
import build_licenses
import build_llama
import build_runtime
import build_wheel_inventory
import parakeet
import pocket
import qwen
import vad
from test_wheel_inventory import TERMS, replace, sha256, snapshot


class InventoryTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.enterContext(patch("socket.socket.connect", side_effect=AssertionError))
        self.sources = self.work / "sources"
        self.sources.mkdir()
        self.root = self.work / "runner"
        self.output = self.work / "review"
        self.python_sources()
        self.packages()
        self.server()
        self.models()

    def install(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return len(data), sha256(data)

    def interpreter(self, files):
        package = self.sources / "python.tar.gz"
        with tarfile.open(package, "w:gz") as archive:
            for name, data in files.items():
                member = tarfile.TarInfo("python/" + name)
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        self.enterContext(patch.object(build_runtime, "PYTHON_SHA256", sha256(package.read_bytes())))

    def python_sources(self):
        files = {
            "python.exe": b"python", "Lib/os.py": b"os", "LICENSE.txt": TERMS,
            "Lib/ctypes/macholib/README.ctypes": b"statement",
            "Lib/idlelib/CREDITS.txt": b"credits", "Lib/idlelib/HISTORY.txt": b"copyright",
            "Lib/idlelib/Icons/README.txt": b"icons", "tcl/tk8.6/images/README": b"logo\r\n",
            "tcl/tk8.6/license.terms": TERMS, "tcl/tk8.6/demos/license.terms": TERMS,
        }
        for name, data in files.items():
            self.install("py/" + name, data)
        self.install("py/python311._pth", b"Lib\nDLLs\ndeps.zip\nLib\\site-packages\n")
        for name in ("Lib/site-packages/pip.py", "Lib/ensurepip/install.py", "Scripts/pip.exe",
                     "vcruntime140.dll", "vcruntime140_1.dll"):
            files[name] = b"old"
        self.python_files = files
        self.interpreter(files)

        package = self.sources / "redist.vsix"
        with zipfile.ZipFile(package, "w") as archive:
            archive.writestr("manifest.json", b'{"version":"14.52.37029"}')
            for name in build_runtime.REDIST:
                data = name.encode()
                folder = "OpenMP" if name == "vcomp140.dll" else "CRT"
                archive.writestr(f"{build_runtime.REDIST_DIR}.{folder}/{name}", data)
                self.install("py/" + name, data)
                if name in build_llama.CRT:
                    self.install("llm/" + name, data)
        self.enterContext(patch.object(build_runtime, "REDIST_SHA256", sha256(package.read_bytes())))
        self.enterContext(patch.dict(build_runtime.REDIST, {n: sha256(n.encode()) for n in build_runtime.REDIST}))

        for key in build_runtime.ARCHIVES:
            name = Path(key).name
            data = name.encode()
            package = self.sources / f"{name}.zip"
            with zipfile.ZipFile(package, "w") as archive:
                archive.writestr(f"{name}/data.json", data)
            self.install(f"py/nltk_data/{key}/data.json", data)
            checksum = sha256(b"data.json" + hashlib.sha256(data).digest())
            self.enterContext(patch.dict(build_runtime.ARCHIVES, {key: sha256(package.read_bytes())}))
            self.enterContext(patch.dict(boubou_speech.DATA, {key: checksum}))

    def crate(self, name, files):
        """Put a crate where `download` finds it."""
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w:gz") as archive:
            for path, content in ({"Cargo.toml": b"", "src/license.rs": b"mod"} | files).items():
                member = tarfile.TarInfo(f"{name}-1.0.0/{path}")
                member.size = len(content)
                archive.addfile(member, io.BytesIO(content))
        pin = build_licenses.crate(name, "1.0.0", sha256(data.getvalue()))
        self.crates[pin["url"]] = data.getvalue()
        return pin

    def packages(self):
        self.wheels = self.work / "wheels"
        self.wheels.mkdir()
        lock = self.work / "requirements.lock"
        deps = self.root / "py/deps.zip"
        with zipfile.ZipFile(deps, "w") as packed, lock.open("w") as pins:
            for name in ("nano_parakeet", "h11"):
                wheel = self.wheels / f"{name}-1-py3-none-any.whl"
                files = {
                    f"{name}-1.dist-info/METADATA": (
                        f"Metadata-Version: 2.4\nName: {name}\nVersion: 1\nLicense-File: LICENSE\n"
                    ).encode(),
                    f"{name}-1.dist-info/WHEEL": b"Tag: py3-none-any\n",
                    f"{name}-1.dist-info/licenses/LICENSE": TERMS,
                }
                if name == "h11":
                    files["h11/__init__.py"] = b"raise AssertionError"
                else:
                    self.crates = {}
                    files["nano_parakeet-1.dist-info/sboms/nano.cyclonedx.json"] = json.dumps({"components": [
                        {"name": "one", "version": "1.0.0", "purl": "pkg:cargo/one@1.0.0", "hashes": [
                            {"alg": "SHA-256", "content": self.crate("one", {"LICENSE-MIT": b"one\r\n"})["sha256"]}]},
                        {"name": "nano", "version": "1", "purl": "pkg:cargo/nano@1?download_url=file://D:\\nano"},
                        {"name": "zlib", "version": "1", "purl": "pkg:generic/zlib@1"}]}).encode()
                    files["nano_parakeet/tokenizer.model"] = b"tokenizer.model"
                    files["nano_parakeet/model.PYD"] = b"native"
                with zipfile.ZipFile(wheel, "w") as archive:
                    for path, data in files.items():
                        archive.writestr(path, data)
                        if path.startswith("h11/"):
                            packed.writestr(path, data)
                        else:
                            self.install(f"py/Lib/site-packages/{path}", data)
                pins.write(f"{name}==1 --hash=sha256:{sha256(wheel.read_bytes())}\n")
        self.enterContext(patch.object(build_wheel_inventory, "LOCK", lock))
        self.enterContext(patch.object(build_runtime, "DEPS_SHA256", sha256(deps.read_bytes())))
        build_runtime.stage_scripts(self.root / "py/Lib/site-packages")

    def server(self):
        server = {name: self.install("llm/" + name, name.encode()) for name in (
            "llama-server.exe", "ggml-cpu-x64.dll", "libomp.dll", "LICENSE-LLVM-OpenMP",
        )}
        cuda = {"cudart.dll": self.install("llm/cudart.dll", b"cuda")}
        crt = {name: (len(name), sha256(name.encode())) for name in build_llama.CRT}
        files = {**server, **cuda, **crt, "LICENSE-llama.cpp": self.install("llm/LICENSE-llama.cpp", TERMS)}
        archives = {
            "server.zip": (1, sha256(b"s"), server, ""),
            "cuda.zip": (1, sha256(b"c"), cuda, ""),
            build_runtime.REDIST_URL: (1, build_runtime.REDIST_SHA256, crt, ""),
        }
        self.enterContext(patch.multiple(build_llama, FILES=files, ARCHIVES=archives, CUDA=cuda))

    def models(self):
        size, digest = self.install("model/" + qwen.NAME, b"GGUF")
        self.enterContext(patch.multiple(qwen, SIZE=size, SHA256=digest))
        converted = {n: self.install(f"stt/{n}", n.encode())[1] for n in parakeet.SHA256}
        self.enterContext(patch.dict(parakeet.SHA256, converted))
        manifest = parakeet.manifest(self.root / "stt")
        self.install("stt/manifest.json", (json.dumps(manifest, indent=2) + "\n").encode())
        tts = {n: (*pin[:2], *self.install("tts/" + n, n.encode())) for n, pin in pocket.FILES.items()}
        self.enterContext(patch.dict(pocket.FILES, tts))
        self.enterContext(patch.dict(vad.FILES, {n: self.install("vad/" + n, n.encode()) for n in vad.FILES}))

    def build(self):
        build_inventory.build(self.wheels, self.sources, self.root, self.output)

    def reject(self, reason):
        with self.assertRaisesRegex((ValueError, FileNotFoundError), reason):
            self.build()
        self.assertFalse(self.output.exists())
        self.assertFalse(list(self.work.glob(".inventory-*")))

    def test_python_selection_and_shared_runtime(self):
        runner = build_inventory.Runner(self.root)
        runner.python(self.sources)
        self.assertNotIn("py/Lib/ensurepip/install.py", runner.entries)
        self.assertEqual(runner.entries["py/python.exe"]["member"], "python/python.exe")
        self.assertEqual(runner.entries["py/python311._pth"]["generated_by"], "build_runtime.py")
        for name in ("vcruntime140.dll", "vcruntime140_1.dll"):
            python = runner.entries["py/" + name]
            server = runner.entries["llm/" + name]
            self.assertEqual(python["owner"], "Visual C++")
            self.assertEqual(python["member"], server["member"])
            self.assertEqual(python["sha256"], server["sha256"])
            self.assertEqual(python["replaces"]["sha256"], sha256(b"old"))
            self.assertNotIn("replaces", server)
        self.assertIn(".OpenMP/", runner.entries["py/vcomp140.dll"]["member"])
        self.assertEqual(runner.entries["py/nltk_data/taggers/averaged_perceptron_tagger_eng/data.json"]["member"],
                         "averaged_perceptron_tagger_eng/data.json")

    def test_sources_are_pinned_and_exhaustive(self):
        for path in self.sources.iterdir():
            data = path.read_bytes()
            path.write_bytes(data + b"changed")
            with self.subTest(name=path.name), self.assertRaisesRegex(ValueError, "SHA-256"):
                build_inventory.Runner(self.root).python(self.sources)
            path.write_bytes(data)
        extra = self.sources / "old.zip"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "sources"):
            build_inventory.Runner(self.root).python(self.sources)
        extra.unlink()
        (self.sources / "redist.vsix").unlink()
        with self.assertRaisesRegex(ValueError, "sources"):
            build_inventory.Runner(self.root).python(self.sources)

    def test_exact_coverage_and_provenance(self):
        self.build()
        data = json.loads((self.output / "inventory.json").read_bytes())
        self.assertEqual((data["profile"], data["review"]), ("T1", "pending"))
        actual = [(e["path"], e["size"], e["sha256"]) for e in data["entries"]]
        self.assertEqual(actual, sorted((p.as_posix(), len(b), sha256(b)) for p, b in snapshot(self.root).items()))
        entries = {item["path"]: item for item in data["entries"]}
        self.assertEqual(data["native_files"], [e for p, e in entries.items()
                                                if Path(p).suffix.lower() in (".exe", ".dll", ".pyd")])
        self.assertEqual(entries["llm/libomp.dll"]["owner"], "LLVM OpenMP")
        self.assertEqual(entries["llm/cudart.dll"]["owner"], "CUDA")
        self.assertEqual(entries["llm/ggml-cpu-x64.dll"]["owner"], "llama.cpp")
        self.assertEqual(entries["llm/LICENSE-llama.cpp"]["source"], build_llama.LICENSE_URL)
        self.assertEqual(entries["py/deps.zip"]["packed"], {"h11-1-py3-none-any.whl": 1})
        self.assertEqual(entries["py/Lib/site-packages/boubou_voice.py"]["source"], "engines/voice.py")
        self.assertEqual(entries["py/Lib/site-packages/boubou_pocket_api.py"]["source"],
                         "engines/pocket_speech.py")
        for name in ("boubou_actions.py", "boubou_decision.py", "boubou_speech_api.py"):
            self.assertEqual(entries[f"py/Lib/site-packages/{name}"]["source"], f"engines/{name}")
        self.assertEqual(entries["stt/tokenizer.model"]["owner"], "nano_parakeet-1-py3-none-any.whl")
        self.assertEqual(entries["stt/tokenizer.model"]["member"], "nano_parakeet/tokenizer.model")
        self.assertIn("converted_by", entries["stt/model.safetensors"])
        components = data["components"]
        self.assertEqual(components[parakeet.MODEL]["sha256"], parakeet.SOURCE_SHA256)
        for name, (_, revision, _, _) in pocket.FILES.items():
            self.assertEqual(components[entries["tts/" + name]["owner"]]["revision"], revision)
        old = self.work / "wheels-only"
        build_wheel_inventory.build(self.wheels, self.root / "py", old)
        self.assertEqual(data["wheels"], json.loads((old / "inventory.json").read_bytes()))

    def test_verbatim_notices_and_pending_gaps_survive_relocation(self):
        before = snapshot(self.work)
        self.build()
        data = json.loads((self.output / "inventory.json").read_bytes())
        components = data["components"]
        self.assertIn("NLTK averaged_perceptron_tagger_eng", data["without_license_file"])
        self.assertIn("CUDA", data["without_license_file"])
        self.assertNotIn("CPython", data["without_license_file"])
        licenses = (
            "py/LICENSE.txt", "py/tcl/tk8.6/license.terms", "py/tcl/tk8.6/demos/license.terms",
            "llm/LICENSE-LLVM-OpenMP", "llm/LICENSE-llama.cpp",
        )
        python_notices = (
            "py/Lib/ctypes/macholib/README.ctypes", "py/Lib/idlelib/CREDITS.txt", "py/Lib/idlelib/HISTORY.txt",
            "py/Lib/idlelib/Icons/README.txt", "py/tcl/tk8.6/images/README",
        )
        self.assertCountEqual([t["path"] for t in components["CPython"]["notice_candidates"]], python_notices)
        for field, names in (("license_files", licenses), ("notice_candidates", python_notices)):
            texts = [t for component in components.values() for t in component[field]]
            self.assertCountEqual([t["path"] for t in texts], names)
            for item in texts:
                self.assertEqual((self.output / "texts" / item["sha256"]).read_bytes(),
                                 (self.root / item["path"]).read_bytes())
        self.assertEqual(len(snapshot(self.output / "texts")), 8)
        first = self.output.rename(self.work / "first")
        self.assertEqual(before, {k: v for k, v in snapshot(self.work).items() if k.parts[0] != "first"})
        self.sources = self.sources.rename(self.work / "sources moved")
        self.root = self.root.rename(self.work / "Moved runner")
        self.build()
        self.assertEqual(snapshot(first), snapshot(self.output))

    def test_changed_files_and_noncanonical_generated_manifest(self):
        for name in (
            "py/Lib/os.py", "py/python311._pth", "py/vcruntime140.dll", "llm/vcruntime140.dll",
            "py/nltk_data/taggers/averaged_perceptron_tagger_eng/data.json", "llm/LICENSE-llama.cpp", "llm/cudart.dll",
            "model/qwen.gguf", "vad/silero.jit", "tts/tokenizer.json", "stt/tokenizer.model",
            "stt/model.safetensors", "py/Lib/site-packages/boubou_runner.py", "py/deps.zip",
        ):
            path = self.root / name
            data = path.read_bytes()
            path.write_bytes(b"!" + data[1:])
            with self.subTest(name=name):
                self.reject("SHA-256|Changed")
            path.write_bytes(data)
        path = self.root / "stt/manifest.json"
        path.write_bytes(path.read_bytes().replace(b"\n", b" "))
        self.reject("SHA-256")

    def test_missing_and_extra_installed_files(self):
        for name in ("py/LICENSE.txt", "py/python.exe", "stt/manifest.json", "tts/alba.safetensors"):
            path = self.root / name
            data = path.read_bytes()
            path.unlink()
            with self.subTest(name=name):
                self.reject("Missing")
            path.write_bytes(data)
        for name in ("py/old.dll", "py/Scripts/pip.exe", "stt/extra", "tts/extra", "vad/extra"):
            self.install(name, b"")
            with self.subTest(name=name):
                self.reject("Unexpected")
            (self.root / name).unlink()

    def test_selected_vsix_members_have_one_windows_name(self):
        package = self.sources / "redist.vsix"
        original = package.read_bytes()
        library = f"{build_runtime.REDIST_DIR}.CRT/MSVCP140.dll"
        for alias in (library, library.replace("/", "\\"), "./manifest.json", "manifest.json."):
            package.write_bytes(original)
            with zipfile.ZipFile(package, "a") as archive:
                archive.writestr(alias, b"alias")
            with self.subTest(alias=alias), patch.object(build_runtime, "REDIST_SHA256", sha256(package.read_bytes())):
                self.reject("ambiguous Visual")

    def test_equal_bytes_cannot_claim_a_generated_file_twice(self):
        self.interpreter({**self.python_files, "python311._pth": (self.root / "py/python311._pth").read_bytes()})
        self.reject("Ambiguous installed file")

    def test_inputs_are_rechecked_after_writing_the_report(self):
        dump = json.dump
        for path in (
            self.root / "py/python.exe", self.sources / "python.tar.gz", self.wheels / "h11-1-py3-none-any.whl",
            self.sources / "extra.zip", self.wheels / "extra.whl",
        ):
            original = path.read_bytes() if path.exists() else None

            def change(*args, **kwargs):
                dump(*args, **kwargs)
                if original is None:
                    path.touch()
                elif os.name == "posix":
                    before = path.stat()
                    path.write_bytes(b"!" + original[1:])
                    os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
                else:
                    path.write_bytes(b"changed")

            with self.subTest(path=path.name), patch("json.dump", change):
                self.reject("changed")
            replace(path, original)

    def test_no_publication_after_replacement_or_interruption(self):
        verify = vad.verify

        def replace(directory):
            verify(directory)
            new = self.work / "replacement"
            new.write_bytes(b"python")
            new.replace(self.root / "py/python.exe")

        with patch.object(vad, "verify", replace):
            self.reject("changed")
        for folder in (self.root / "py", self.sources, self.wheels):
            with self.assertRaisesRegex(ValueError, "outside"):
                build_inventory.build(self.wheels, self.sources, self.root, folder / "new")
            self.assertFalse((folder / "new").exists())
        with patch("json.dump", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.build()
        self.assertFalse(self.output.exists())
        self.assertFalse(list(self.work.glob(".inventory-*")))
        self.output.mkdir()
        with self.assertRaises(FileExistsError):
            self.build()
        self.assertEqual(list(self.output.iterdir()), [])

    def reviewed(self):
        """A list with one text for every gap of the small runner."""
        self.build()
        data = json.loads((self.output / "inventory.json").read_bytes())
        self.enterContext(patch.object(build_licenses, "download", lambda url: self.crates.get(url) or url.encode()))
        reviewed = {name: {"sha256": data["components"][name]["sha256"], "texts": {"LICENSE": {
            "url": f"terms of {name}", "sha256": sha256(f"terms of {name}".encode())}}}
            for name in data["without_license_file"] if name != "BouBou"}
        wheel = "nano_parakeet-1-py3-none-any.whl"
        rust = io.BytesIO()
        with tarfile.open(fileobj=rust, mode="w:xz") as archive:
            member = tarfile.TarInfo("rustc/COPYRIGHT-library.html")
            member.size = 3
            archive.addfile(member, io.BytesIO(b"std"))
        self.crates["rustc.tar.xz"] = rust.getvalue()
        reviewed[wheel] = {"sha256": sha256((self.wheels / wheel).read_bytes()), "texts": {build_licenses.RUST: {
            "url": "rustc.tar.xz", "member": member.name, "sha256": sha256(b"std")}}}
        return reviewed

    def collect(self, reviewed):
        texts = self.work / "licenses"
        ours = self.work / "LICENSE"
        ours.write_bytes(b"ours")
        build_licenses.collect(self.output, reviewed, texts, ours)
        return {path.as_posix(): data for path, data in snapshot(texts).items()}

    def test_licenses_hold_every_upstream_text_unchanged(self):
        reviewed = self.reviewed()
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w") as packed:
            packed.writestr("cuda/LICENSE", b"packed terms\r\n")
        reviewed["CUDA"]["texts"]["LICENSE"] = {"url": "cuda.zip", "member": "cuda/LICENSE",
                                                "sha256": sha256(b"packed terms\r\n")}
        reviewed["llm/libomp.dll"] = {"sha256": sha256(b"libomp.dll"), "texts": {"NOTICE": {
            "url": "note", "sha256": sha256(b"note")}}, "missing": "One text is not clear."}
        self.crates["cuda.zip"] = archive.getvalue()
        files = self.collect(reviewed)
        self.assertEqual(files["BouBou/LICENSE"], b"ours")
        self.assertEqual(files["CPython/py/LICENSE.txt"], TERMS)
        self.assertEqual(files["CUDA/LICENSE"], b"packed terms\r\n")
        self.assertEqual(files["LLVM OpenMP/libomp.dll/NOTICE"], b"note")
        self.assertEqual(files["h11-1/h11-1.dist-info/licenses/LICENSE"], TERMS)
        self.assertEqual(files["nvidia parakeet-tdt-0.6b-v3/LICENSE"], f"terms of {parakeet.MODEL}".encode())
        self.assertEqual({path: data for path, data in files.items() if path.startswith("Rust crates/")},
                         {"Rust crates/one-1.0.0/LICENSE-MIT": b"one\r\n"})
        self.assertEqual(files["nano_parakeet-1/COPYRIGHT-library.html"], b"std")
        index = json.loads(files["components.json"])
        self.assertEqual(index["nano_parakeet-1"]["crates"], ["one-1.0.0"])
        self.assertEqual(index["Rust crates"]["crates"].keys(), {"one-1.0.0"})
        self.assertEqual({path.partition("/")[0] for path in files} - {"components.json"}, index.keys())
        self.assertEqual(index["LLVM OpenMP"]["missing"], {"libomp.dll": "One text is not clear."})
        self.assertEqual(build_licenses.missing(reviewed), ["llm/libomp.dll: One text is not clear."])

    def test_an_unlisted_gap_or_a_removed_text_stops_the_release(self):
        reviewed = self.reviewed()
        for name in reviewed:
            for change, message in (
                ({}, "not in licenses.json"),
                ({name: {**reviewed[name], "sha256": "0" * 64}}, "other bytes"),
                ({name: {"sha256": reviewed[name]["sha256"], "texts": {}}}, "Neither a text nor a reason"),
                ({name: {**reviewed[name], "supplied": ["LICENSE"]}}, "Missing notice"),
            ):
                rest = {key: item for key, item in reviewed.items() if key != name}
                with self.subTest(name=name, message=message), self.assertRaisesRegex(ValueError, message):
                    self.collect({**rest, **change})
                shutil.rmtree(self.work / "licenses", ignore_errors=True)
        with self.assertRaisesRegex(ValueError, "not in the runner: old.whl"):
            self.collect({**reviewed, "old.whl": reviewed["CUDA"]})
        reviewed["CUDA"]["texts"]["LICENSE"]["sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.collect(reviewed)

    def test_a_wheel_without_its_notice_stops_the_release(self):
        reviewed = self.reviewed()
        shutil.rmtree(self.output)
        notice = self.root / "py/Lib/site-packages/h11-1.dist-info/licenses/LICENSE"
        notice.unlink()
        self.reject("Missing installed file: h11-1.dist-info/licenses/LICENSE")

        # The next version of the wheel does not declare a license.
        old = "Metadata-Version: 2.4\nName: h11\nVersion: 1\n"
        wheel = self.wheels / "h11-1-py3-none-any.whl"
        before = sha256(wheel.read_bytes())
        with zipfile.ZipFile(wheel, "w") as archive:
            for name, data in (("METADATA", old), ("WHEEL", "Tag: py3-none-any\n")):
                archive.writestr(f"h11-1.dist-info/{name}", data)
            archive.writestr("h11/__init__.py", b"raise AssertionError")
        self.install("py/Lib/site-packages/h11-1.dist-info/METADATA", old.encode())
        lock = build_wheel_inventory.LOCK
        lock.write_text(lock.read_text().replace(before, sha256(wheel.read_bytes())))
        self.build()
        with self.assertRaisesRegex(ValueError, "not in licenses.json: h11-1-py3-none-any.whl"):
            self.collect(reviewed)
        report = self.output / "inventory.json"
        report.write_text(json.dumps(json.loads(report.read_bytes())["wheels"]))
        with self.assertRaisesRegex(ValueError, "not in licenses.json: h11-1-py3-none-any.whl"):
            build_licenses.check(self.output, reviewed)
        rust = "nano_parakeet-1-py3-none-any.whl"
        build_licenses.check(self.output, {rust: reviewed[rust], wheel.name: {
            "sha256": sha256(wheel.read_bytes()), "missing": "Not clear."}})

    def test_a_crate_without_a_text_must_be_on_the_list(self):
        reviewed = self.reviewed()
        wheel = "h11-1-py3-none-any.whl"
        pin = self.crate("bare", {"vendor/LICENSE": b"of a library in it"})
        lock = f'[[package]]\nname = "bare"\nversion = "1.0.0"\nchecksum = "{pin["sha256"]}"\n'
        self.crates["lock"] = lock.encode()
        entry = {"lock": {"url": "lock", "sha256": sha256(lock.encode())}, "linked": ["bare-1.0.0"]}
        reviewed[wheel] = {"sha256": sha256((self.wheels / wheel).read_bytes()), "crates": entry}
        with self.assertRaisesRegex(ValueError, "not in licenses.json: bare-1.0.0.crate"):
            self.collect(reviewed)
        gap = {"sha256": pin["sha256"], "texts": {"LICENSE": {"url": "bare", "sha256": sha256(b"bare")}}}
        with self.assertRaisesRegex(ValueError, "COPYRIGHT-library.html is not in licenses.json: h11-1"):
            self.collect(reviewed | {"bare-1.0.0.crate": gap})
        reviewed[wheel]["texts"] = reviewed["nano_parakeet-1-py3-none-any.whl"]["texts"]
        with self.assertRaisesRegex(ValueError, "not in the runner: old-1.0.0.crate"):
            self.collect(reviewed | {"bare-1.0.0.crate": gap, "old-1.0.0.crate": gap})
        files = self.collect(reviewed | {"bare-1.0.0.crate": gap})
        self.assertEqual(files["Rust crates/bare-1.0.0/LICENSE"], b"bare")
        self.assertEqual(files["Rust crates/bare-1.0.0/vendor/LICENSE"], b"of a library in it")
        report = self.output / "inventory.json"
        report.write_text(json.dumps(json.loads(report.read_bytes())["wheels"]))
        build_licenses.check(self.output, reviewed | {"bare-1.0.0.crate": gap})

        entry["linked"].append("other-1.0.0")
        with self.assertRaisesRegex(ValueError, "Not in Cargo.lock: .'other-1.0.0'"):
            build_licenses.check(self.output, reviewed)
        self.crates[pin["url"]] = b"changed"
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch: .*/bare-1.0.0.crate"):
            build_licenses.crate_texts({"bare-1.0.0": pin})

    def test_a_crate_gives_only_plain_texts(self):
        self.reviewed()
        for files in ({"license.exe": b"x"}, {"../LICENSE": b"x"}, {"LICENSE": b"MZ"}, {"LICENSE": b""}):
            with self.subTest(files=files), self.assertRaises(ValueError):
                build_licenses.crate_texts({"bad-1.0.0": self.crate("bad", files)})


class ReviewedListTest(unittest.TestCase):
    def test_the_list_names_the_pinned_components(self):
        """A new pin needs a new review. This finds it without the runner."""
        llama, cuda = [digest for _, digest, _, _ in build_llama.ARCHIVES.values()][:2]
        pins = {
            "CPython": build_runtime.PYTHON_SHA256, "Visual C++": build_runtime.REDIST_SHA256,
            **{f"NLTK {Path(name).name}": digest for name, digest in build_runtime.ARCHIVES.items()},
            "llama.cpp": llama, "CUDA": cuda, "Qwen3.5-4B Q4_K_M": qwen.SHA256, parakeet.MODEL: parakeet.SOURCE_SHA256,
            **{f"Pocket TTS {name}": pocket.FILES[name][3] for name in ("model.safetensors", "tokenizer.json")},
            "Pocket TTS voices": pocket.VOICES_SHA256,
            "Silero VAD": vad.FILES[vad.SILERO][1], "Smart Turn": vad.FILES[vad.SMART_TURN][1],
        }
        reviewed = json.loads(build_licenses.LIST.read_bytes())
        self.assertEqual({name: item["sha256"] for name, item in reviewed.items()
                          if not name.endswith((".whl", ".crate")) and not name.startswith("py/")}, pins)
        lock = build_wheel_inventory.LOCK.read_text(encoding="utf-8")
        for name, item in reviewed.items():
            self.assertRegex(item["sha256"], "^[0-9a-f]{64}$")
            if name.endswith(".whl"):
                self.assertIn(item["sha256"], lock)
            for text in item.get("texts", {}).values():
                self.assertRegex(text["url"], "^https://")

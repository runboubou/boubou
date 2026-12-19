import hashlib
import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

import smoke_transcription_api as smoke


class ModelOwners(unittest.TestCase):
    def records(self):
        return [
            {
                "path": f"hub/model/{index}",
                "profiles": [smoke.PROFILE],
                "components": ["stt"],
                "size": 1,
                "sha256": "a" * 64,
            }
            for index in range(10)
        ]

    def test_owner_fields_must_match_manifest_types(self):
        for field, invalid in [("profiles", None), ("profiles", smoke.PROFILE),
                               ("profiles", [smoke.PROFILE, 1]), ("profile", 1)]:
            with self.subTest(field=field, invalid=invalid):
                records = self.records()
                records[0][field] = invalid
                with self.assertRaises(smoke.SmokeError):
                    smoke.selected_models(records)

    def test_missing_empty_and_nullable_single_owner(self):
        records = self.records()
        records[0].pop("profiles")
        records[1]["profiles"] = []
        records[1]["profile"] = None
        records[2]["profile"] = smoke.PROFILE
        self.assertEqual(len(smoke.selected_models(records)), 10)


class CandidatePlatform(unittest.TestCase):
    def test_package_defaults_to_mac_and_requires_exact_selected_version(self):
        with TemporaryDirectory() as directory:
            modules = Path(directory) / "node_modules"
            launcher = modules / "boubou"
            launcher.mkdir(parents=True)
            executable = launcher / "cli.cjs"
            executable.write_text("")
            (launcher / "package.json").write_text(json.dumps({"name": "boubou", "version": "1.2.3"}))
            for platform in ("darwin-arm64", "linux-x64"):
                native = modules / f"boubou-{platform}"
                native.mkdir()
                (native / "package.json").write_text(json.dumps({"name": f"boubou-{platform}", "version": "1.2.3"}))
                (native / "boubou").write_text("")
            self.assertEqual(smoke.package(executable), modules / "boubou-darwin-arm64/qwen")
            self.assertEqual(smoke.package(executable, platform="linux-x64"), modules / "boubou-linux-x64/qwen")
            linux_metadata = modules / "boubou-linux-x64/package.json"
            linux_metadata.write_text(json.dumps({"name": "boubou-linux-x64", "version": "1.2.4"}))
            with self.assertRaises(smoke.SmokeError):
                smoke.package(executable, platform="linux-x64")
            self.assertEqual(smoke.package(executable), modules / "boubou-darwin-arm64/qwen")
            with self.assertRaises(smoke.SmokeError):
                smoke.package(executable, platform="linux-arm64")
            (launcher / "package.json").write_text(json.dumps({"name": "boubou"}))
            with self.assertRaises(smoke.SmokeError):
                smoke.package(executable)

    def test_cold_cache_requires_matching_platform_and_verified_archive(self):
        data = b"synthetic archive"
        digest = hashlib.sha256(data).hexdigest()
        mac = {"sha256": digest, "size": len(data), "min_macos": "15.0"}
        linux = {"sha256": digest, "size": len(data), "min_glibc": "2.39"}
        with TemporaryDirectory() as directory:
            cache = Path(directory)
            self.assertEqual(smoke.cold_cache(cache, mac), cache)
            self.assertEqual(smoke.cold_cache(cache, linux, platform="linux-x64"), cache)
            for runtime, platform in [(linux, "darwin-arm64"), (mac, "linux-x64"),
                                      ({**linux, "min_glibc": None}, "linux-x64"),
                                      ({**linux, "min_macos": "15"}, "linux-x64")]:
                with self.subTest(runtime=runtime, platform=platform), self.assertRaises(smoke.SmokeError):
                    smoke.cold_cache(cache, runtime, platform=platform)
            archive = cache / "qwen" / "runtimes" / digest / "runner.tar.gz"
            archive.parent.mkdir(parents=True)
            archive.write_bytes(data)
            self.assertEqual(smoke.cold_cache(cache, linux, platform="linux-x64"), cache)
            archive.write_bytes(b"x" * len(data))
            with self.assertRaises(smoke.SmokeError):
                smoke.cold_cache(cache, linux, platform="linux-x64")
            archive.write_bytes(data)
            model = cache / "qwen" / "hub" / "unexpected"
            model.parent.mkdir()
            model.write_bytes(b"model")
            with self.assertRaises(smoke.SmokeError):
                smoke.cold_cache(cache, linux, platform="linux-x64")


if __name__ == "__main__":
    unittest.main()

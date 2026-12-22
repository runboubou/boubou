import unittest
from unittest.mock import patch

import reuse_runner as checks

OWN = {"repository": {"id": 1}, "head_repository": {"id": 1}}
FORK, DELETED_FORK = {"head_repository": {"id": 2}}, {"head_repository": None}


class RunnerReuseTests(unittest.TestCase):
    def test_exact_digest_or_only_the_reviewed_legacy_transition_can_reuse(self):
        legacy = {"sources_sha256": "core", "sha256": checks.LEGACY_RUNNER, "url": checks.LEGACY_URL}
        self.assertTrue(checks.compatible_runner(legacy, "full", "core", checks.REUSE_BUILDER, True))
        for change in ({"sources_sha256": "changed-core"}, {"sha256": "changed-archive"}, {"url": "https://example.test/runner"}):
            self.assertFalse(checks.compatible_runner(legacy | change, "full", "core", checks.REUSE_BUILDER, True))
        self.assertFalse(checks.compatible_runner(legacy, "full", "core", "new-builder", True))
        self.assertFalse(checks.compatible_runner(legacy, "full", "core", checks.REUSE_BUILDER, False))
        self.assertTrue(checks.compatible_runner({"sources_sha256": "full"}, "full", "core", "new-builder", False))

    def test_missing_or_failed_published_release_is_not_proof(self):
        build = {"source_commit": "a" * 40, "version": "0.1.0-beta.9"}
        run = {"head_sha": build["source_commit"], "head_branch": "v0.1.0-beta.9", "event": "push",
               "path": ".github/workflows/release.yml", "status": "completed", "conclusion": "success", **OWN}
        with patch.object(checks, "available"), patch.object(checks, "api") as api:
            for runs, expected in [([], False), ([run | {"conclusion": "failure"}], False),
                                   ([run | {"head_sha": "b" * 40}], False), ([run | FORK], False),
                                   ([run | DELETED_FORK, run], True)]:
                api.return_value = {"workflow_runs": runs}
                self.assertEqual(checks.published_release(build), expected)


if __name__ == "__main__":
    unittest.main()

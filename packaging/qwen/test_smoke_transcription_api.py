import unittest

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


if __name__ == "__main__":
    unittest.main()

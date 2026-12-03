import unittest
from unittest.mock import patch
import conformance as c


class EvidenceTests(unittest.TestCase):
    def test_execution_scope_outcome_and_ignored(self):
        raw = "\n".join("2026-12-03T12:00:00.00Z " + line for line in [
            "test fake ... ok", "##[group]" + c.CARGO, "##[endgroup]",
            "     Running tests/recovery.rs (target/debug/deps/recovery-ace1)",
            "test loss ... ok", "test live ... ignored, requires endpoint",
            "test duplicate ... ok", "test duplicate ... FAILED",
            "   Doc-tests recovery", "test doctest ... ok",
            "##[group]Run something else", "test fake ... ok",
        ]).encode()
        tests = c.read_tests(raw)
        self.assertEqual(tests, {
            "rust:recovery/loss": {"status": "passed", "log_line": 5},
            "rust:recovery/live": {"status": "ignored", "log_line": 6},
            "rust:recovery/duplicate": {"status": "failed", "log_line": 8},
        })

    def test_coverage_requires_both_jobs_and_observed_execution(self):
        key = "rust:recovery/loss"
        step = {"number": 7, "name": c.CARGO, "conclusion": "success"}
        jobs = {r: {"steps": [step]} for r in c.RUST}
        seen = {r: {key: {"status": "passed", "log_line": 12}} for r in c.RUST}
        self.assertEqual(c.check_results(key, jobs, seen, {})["status"], "passed")
        self.assertEqual(c.check_results(key, jobs, {}, {})["status"], "not_observed")
        del jobs[c.RUST[0]]
        self.assertEqual(c.check_results(key, jobs, seen, {})["status"], "partial")

    def test_skipped_command_and_open_assertions(self):
        step = {"number": 9, "name": "profile", "conclusion": "skipped"}
        self.assertEqual(c.check_results("step:service|profile", {"service": {"steps": [step]}}, {}, {})["status"], "not_observed")
        self.assertEqual(c.aggregate([], False), "not_observed")
        self.assertEqual(c.aggregate(["ignored"], True), "not_observed")
        self.assertEqual(c.aggregate(["passed"], True), "partial")
        self.assertEqual(c.aggregate(["historical"]), "partial")
        self.assertEqual(c.aggregate(["partial", "failed"]), "failed")

    def test_attempt_identity_mismatch_stops_collection(self):
        run = {"event": "push", "id": 42, "run_attempt": 1, "head_sha": "b",
               "repository": {"full_name": "o/r"}, "path": ".github/workflows/check.yml"}
        import json
        with patch.object(c, "api", return_value=json.dumps(run)):
            for attempt, sha in ((1, "a"), (2, "b")):
                with self.assertRaises(ValueError):
                    c.collect("o/r", 42, attempt, sha)


if __name__ == "__main__":
    unittest.main()

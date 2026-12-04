import json
from pathlib import Path
import tempfile
import unittest

import t10_evidence as t10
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

    def test_workspace_log_command_variants(self):
        for flags in ("", " 2>&1", " --no-fail-fast", " --no-fail-fast 2>&1", " --no-run"):
            with self.subTest(flags=flags):
                raw = (f"timestampZ ##[group]{c.CARGO}{flags}\n"
                       "timestampZ      Running tests/recovery.rs (target/debug/deps/recovery-ace1)\n"
                       "timestampZ test loss ... ok").encode()
                self.assertEqual("rust:recovery/loss" in c.read_tests(raw), flags != " --no-run")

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
        with patch.object(c, "api", return_value=json.dumps(run)):
            for attempt, sha in ((1, "a"), (2, "b")):
                with self.assertRaises(ValueError):
                    c.collect("o/r", 42, attempt, sha)


class LiveEvidenceTests(unittest.TestCase):
    def probe(self, kind, profile):
        return {"provider":kind, "profile":profile, "model":"org/test", "catalog":{"model":"org/test","tools_declared":None}, "tools_executed":0, "seconds":0.25,
                "checks":{"streamed_text":"pass", "structured_tool_call":"pass", "schema_validated":True,
                          "usage_reported":False}}

    def test_snapshot_identity_without_local_path_or_provider_output(self):
        raw = self.probe("mlx", "local")
        revision = "a" * 40
        raw["model"] = "/private/cache/models--org--test/snapshots/" + revision
        raw["catalog"]["model"] = raw["model"]
        raw["unrelated"] = "private data"
        result = t10.clean_result(raw, "mlx", "local", "mlx-lm 0.32.2", revision)
        self.assertEqual(result["model"], "org/test")
        self.assertNotIn("private", json.dumps(result))
        raw["checks"]["usage_reported"] = 1
        with self.assertRaises(ValueError):
            t10.clean_result(raw, "mlx", "local", "mlx-lm 0.32.2", revision)

    def test_backend_and_complete_call_required(self):
        raw = self.probe("mlx", "same")
        with self.assertRaises(ValueError):
            t10.clean_result(raw, "openrouter", "same", "https://openrouter.ai/api/v1", "provider-managed")
        raw["checks"]["schema_validated"] = False
        with self.assertRaises(ValueError):
            t10.clean_result(raw, "mlx", "same", "mlx-lm 0.32.2", "a"*40)

    def test_exact_package_and_distinct_profiles(self):
        package = {"binary_sha256":"a"*64}
        local = t10.clean_result(self.probe("mlx","local"),"mlx","local","mlx-lm 0.32.2","a"*40)
        remote = t10.clean_result(self.probe("openrouter","remote"),"openrouter","remote","https://openrouter.ai/api/v1","provider-managed")
        record = {"format":t10.FORM,"test_id":"T10","actions":{},"package":package,"tested_at":"2020-01-01T00:00:00Z",
                  "host":{"system":"Darwin","machine":"arm64","release":"15.0"},"results":[local,remote]}
        t10.validate(record,package)
        with self.assertRaises(ValueError):
            t10.validate(record,{"binary_sha256":"b"*64})
        record["results"] = [local,local]
        with self.assertRaises(ValueError):
            t10.validate(record,package)

    def test_rejects_zip_from_another_actions_attempt(self):
        job = {"started_at":"2020-01-01T02:00:00Z","completed_at":"2020-01-01T03:00:00Z",
               "steps":[{"name":"Retain unsigned package evidence","conclusion":"success"}]}
        artifact = {"name":t10.ARTIFACT,"id":2,"workflow_run":{"id":1,"head_sha":"candidate"},
                    "created_at":"2020-01-01T02:30:00Z","digest":"sha256:"+"a"*64}
        api = lambda _: json.dumps({"total_count":1,"artifacts":[artifact]})
        args = (api,"o/r",1,"candidate",{"rust (macos-15)":job})
        self.assertEqual(t10.artifact_id(*args,"a"*64),2)
        with self.assertRaises(ValueError):
            t10.artifact_id(*args,"b"*64)
        artifact["created_at"]="2020-01-01T01:30:00Z"
        with self.assertRaises(ValueError):
            t10.artifact_id(*args,"a"*64)

    def test_config_pins_the_live_services(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "models.toml"
            config = '''[models.m]
kind="mlx"
model="a"
endpoint="http://127.0.0.1:8080/v1"
[models.r]
kind="openrouter"
model="b"
endpoint="https://openrouter.ai/api/v1"'''
            path.write_text(config)
            self.assertEqual(t10.check_profiles(path,"m","r"),{"m":"a","r":"b"})
            path.write_text(config.replace("openrouter.ai","localhost"))
            with self.assertRaises(ValueError):
                t10.check_profiles(path,"m","r")


if __name__ == "__main__":
    unittest.main()

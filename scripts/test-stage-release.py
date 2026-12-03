"""Offline rejection tests for candidate selection and evidence staging."""
from contextlib import ExitStack
from copy import deepcopy
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location("stage_release", Path(__file__).with_name("stage-release.py"))
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)
H = "a" * 64
OTHER = "b" * 64
TARGET = "x86_64-unknown-linux-gnu"


class StageTests(unittest.TestCase):
    def attempt(self, **changes):
        repo = {"full_name": stage.REPO}
        data = dict(id=123, run_attempt=2, head_sha=H, path=".github/workflows/check.yml", event="push",
                    status="completed", conclusion="success", head_branch="main", repository=repo,
                    head_repository=repo, html_url="https://github.com/example")
        data.update(changes)
        with patch.object(stage, "api", side_effect=[data, {"total_count": 0, "jobs": []},
                                                      {"total_count": 0, "artifacts": []}]):
            return stage.Attempt(stage.CHECK, "push", 123, 2, H)

    def test_only_exact_successful_main_workflow(self):
        self.assertEqual(self.attempt().attempt, 2)
        for invalid in ({"head_sha": OTHER}, {"run_attempt": 1}, {"conclusion": "failure"},
                        {"path": ".github/workflows/other.yml"}, {"head_repository": {"full_name": "fork/tenon"}},
                        {"event": "pull_request"}, {"id": 122}):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                self.attempt(**invalid)

    def test_artifact_from_previous_attempt_is_rejected(self):
        run = self.attempt()
        run.jobs = [{"name":"producer", "conclusion":"success", "started_at":"2026-12-03T11:01:01Z",
                     "completed_at":"2026-12-03T12:00:00Z", "steps":[{"name":"upload", "conclusion":"success"}]}]
        run.artifacts = [{"workflow_run":{"id":123, "head_sha":H}, "name":"candidate", "expired":False,
                          "created_at":"2026-12-03T11:01:00Z"}]
        with self.assertRaisesRegex(ValueError, "requested attempt"):
            run.download("candidate", "producer", "upload", None)

    def test_archive_materializes_only_expected_files(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for i, name in enumerate(("target/record", "../record", "target/extra")):
                path = root / (str(i) + ".zip")
                with zipfile.ZipFile(path, "w") as out:
                    out.writestr(name, "known bytes")
                with self.subTest(name=name), ExitStack() as stack:
                    if i:
                        stack.enter_context(self.assertRaises(ValueError))
                    stage.extract(path, root / str(i), ["target/record"])
            self.assertEqual((root / "0/record").read_text(), "known bytes")

    def test_target_measured_binary_and_threshold(self):
        append = {"source_commit":H, "samples":100, "test_id":"T03", "os":"linux", "arch":"x86_64",
                  "p95_us":100, "p95_limit_us":250000}
        measurements = {"admission_p95_ms":1, "cancel_to_disposition_ms":2, "server_peak_rss_mib":30,
                        "admission_samples":16, "queue_capacity":2, "saturation_http_status":429,
                        "live_attempts_after_shutdown":0, "cancel_disposition":"cancelled"}
        runtime = {"source_commit":H, "binary_sha256":H, "architecture":"x86_64", "limits":stage.LIMITS,
                   "memory_bytes":1024, "cpu":"test fixture", "measurements":measurements}
        def validate(runtime):
            stage.validate_measurements(append, runtime, H, TARGET, {"executable_sha256":H})
        validate(runtime)
        with self.assertRaises(ValueError):
            validate(dict(runtime, binary_sha256=OTHER))
        with self.assertRaises(ValueError):
            validate(dict(runtime, measurements=dict(measurements, admission_p95_ms=501)))

    def test_triage_binds_every_compiled_finding_and_archive(self):
        finding = ("RUSTSEC-0000-0000", "test-crate", "1.0", "unmaintained")
        audits = {t:(H, OTHER, {finding}) for t in stage.TARGETS}
        triage = stage.triage_template(H, audits)
        with self.assertRaises(ValueError):
            stage.validate_triage(triage, H, audits)
        for row in triage["targets"].values():
            row["findings"][0].update(owner="release owner", reachability="Only in local fixtures", decision="unreachable")
        stage.validate_triage(triage, H, audits)
        for invalid in ({"archive_sha256":OTHER}, {"findings":[]}):
            changed = deepcopy(triage)
            changed["targets"][TARGET].update(invalid)
            with self.assertRaises(ValueError):
                stage.validate_triage(changed, H, audits)

    def test_compiled_vulnerability_blocks_even_with_review(self):
        build = {"native_target":TARGET, "cargo_lock_sha256":H}
        report = {"archive":"package.tar.gz", "archive_sha256":H, "target":TARGET, "lock_sha256":H,
                  "database_commit":H, "scanner":"cargo-audit", "findings":[], "compiled_findings":0}
        self.assertEqual(stage.validate_audit(report, build, "package.tar.gz", H), set())
        report.update(compiled_findings=1, findings=[{"compiled":True, "category":"vulnerability"}])
        with self.assertRaisesRegex(ValueError, "vulnerability"):
            stage.validate_audit(report, build, "package.tar.gz", H)

    def test_current_clean_archive_and_dirty_git_provenance(self):
        for dirty in (False, None):
            self.assertTrue(stage.t10.checked_source(dict(kind="source-archive", archive_sha256=H, dirty=dirty)))
        self.assertTrue(stage.t10.checked_source(dict(kind="git", dirty=False)))
        self.assertFalse(stage.t10.checked_source(dict(kind="source-archive", archive_sha256=H, dirty=True)))
        self.assertFalse(stage.t10.checked_source(dict(kind="source-archive", archive_sha256="bad", dirty=False)))
        self.assertFalse(stage.t10.checked_source(dict(kind="git", dirty=True)))


if __name__ == "__main__":
    unittest.main()

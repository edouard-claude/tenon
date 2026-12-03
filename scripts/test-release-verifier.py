#!/usr/bin/env python3
"""Run negative verification tests against immutable copies of a generated package."""
import hashlib
import errno
import shutil
import importlib.util
import io
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest

sys.dont_write_bytecode = True
MODULE = importlib.util.spec_from_file_location("verify", Path(__file__).with_name("verify-release.py"))
verify = importlib.util.module_from_spec(MODULE)
MODULE.loader.exec_module(verify)
SOURCE = Path(sys.argv[1]).resolve()
sys.argv[1:] = []


class DistributionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.package = Path(temp.name)
        for file in SOURCE.iterdir():
            if file.is_file():
                # Replacements below create new files and preserve the input directory.
                try:
                    (self.package / file.name).hardlink_to(file)
                except OSError as error:
                    if error.errno != errno.EXDEV:
                        raise
                    shutil.copyfile(file, self.package / file.name)

    def replace(self, name, data):
        file = self.package / name
        file.unlink()
        file.write_bytes(data)

    def test_rejects_changed_sidecar(self):
        self.replace(verify.SBOM, b"{}")
        with self.assertRaisesRegex(ValueError, "Checksum mismatch"):
            verify.verify(self.package)

    def test_rejects_commit_or_target_mismatch(self):
        for expected in ({"expected_target": "other"}, {"expected_commit": "other"}, {"expected_version": "other"}):
            with self.subTest(expected=expected), self.assertRaisesRegex(ValueError, "mismatch"):
                verify.verify(self.package, **expected)

    def test_candidate_identity_rejects_dirty_inputs_incomplete_notices_abi_and_version_drift(self):
        evidence = {"version":"1.0.0", "cli_version":"tenon 1.0.0", "source":{"dirty":False},
                    "packages_without_notice_files":[], "native_target":"aarch64-apple-darwin",
                    "native_abi":{"format":"Mach-O", "minimum_macos":"11.0", "needed":["libSystem.B.dylib"]}}
        sbom = {"components":[{"name":n, "bom-ref":f"tenon-workspace:{n}@1.0.0", "version":"1.0.0"}
                              for n in ("tenon", "tenon-web")]}
        verify.candidate_identity(evidence, sbom, "1.0.0", True)
        for patch in ({"cli_version":"tenon 0.1.0"}, {"source":{"dirty":None}},
                      {"packages_without_notice_files":["driver@1"]}, {"native_abi":{"format":"ELF"}}):
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                verify.candidate_identity({**evidence, **patch}, sbom, "1.0.0", True)
        sbom["components"][1]["version"] = "0.1.0"
        with self.assertRaisesRegex(ValueError, "component version"):
            verify.candidate_identity(evidence, sbom, "1.0.0", True)

    def test_signing_requires_release_profile(self):
        metadata = json.loads((self.package / verify.EVIDENCE).read_bytes())
        if metadata["profile"] == "release":
            verify.verify(self.package, release=True)
        else:
            with self.assertRaisesRegex(ValueError, "Release profile required"):
                verify.verify(self.package, release=True)

    def test_rejects_unpaired_signing_inputs(self):
        with self.assertRaisesRegex(ValueError, "Supply both"):
            verify.verify(self.package, keyring=Path("offline.gpg"))

    def test_rejects_traversal_in_rehashed_archive(self):
        sums = (self.package / "SHA256SUMS").read_text()
        name = next(n for n in verify.digest_list(sums) if n.endswith(".tar.gz"))
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz") as archive:
            info = tarfile.TarInfo("tenon/../outside")
            info.mode = 0o644
            archive.addfile(info, io.BytesIO())
        data = stream.getvalue()
        old = verify.digest_list(sums)[name]
        self.replace(name, data)
        self.replace("SHA256SUMS", sums.replace(old, hashlib.sha256(data).hexdigest()).encode())
        with self.assertRaisesRegex(ValueError, "Unsafe member"):
            verify.verify(self.package)


if __name__ == "__main__":
    unittest.main()

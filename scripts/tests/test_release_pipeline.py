#!/usr/bin/env python3
"""Tests for .github/workflows/release-build.yml, verify-release-build.py, and release_pipeline.py."""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "release-build.yml"
VERIFY_BUILD_SCRIPT = ROOT / "scripts" / "ci" / "verify-release-build.py"
PIPELINE_SCRIPT = ROOT / "scripts" / "release_pipeline.py"

_vb_spec = importlib.util.spec_from_file_location("verify_release_build", VERIFY_BUILD_SCRIPT)
assert _vb_spec is not None and _vb_spec.loader is not None
_vb = importlib.util.module_from_spec(_vb_spec)
_vb_spec.loader.exec_module(_vb)

_rp_spec = importlib.util.spec_from_file_location("release_pipeline", PIPELINE_SCRIPT)
assert _rp_spec is not None and _rp_spec.loader is not None
_rp = importlib.util.module_from_spec(_rp_spec)
_rp_spec.loader.exec_module(_rp)

KEY_A = (ROOT / "her" / "release-signing" / "primary.pub").read_text(encoding="utf-8").strip()
KEY_B = (ROOT / "her" / "release-signing" / "backup.pub").read_text(encoding="utf-8").strip()
KEY_C = (ROOT / "her" / "tests" / "fixtures" / "release-signing" / "rotated.pub").read_text(encoding="utf-8").strip()
FAKE_SIG = (
    "untrusted comment: signature from minisign secret key\n"
    "RUQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n"
    "trusted comment: HER release test\n"
    "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB\n"
)


def make_fake_repo(base: Path, *, version: str = "0.1.0", primary: str = KEY_A, backup: str = KEY_B, generation: str = "1") -> Path:
    repo = base / "repo"
    (repo / "her" / "src").mkdir(parents=True)
    (repo / "her" / "release-signing").mkdir(parents=True)
    (repo / "her" / "Cargo.toml").write_text(f'[package]\nname = "her"\nversion = "{version}"\n', encoding="utf-8")
    (repo / "her" / "src" / "release_signature.rs").write_text("const PRODUCTION_PRIMARY: &str = \"\";\n", encoding="utf-8")
    (repo / "her" / "release-signing" / "primary.pub").write_text(primary + "\n", encoding="utf-8")
    (repo / "her" / "release-signing" / "backup.pub").write_text(backup + "\n", encoding="utf-8")
    (repo / "her" / "release-signing" / "trust-generation.txt").write_text(generation + "\n", encoding="utf-8")
    return repo


class WorkflowContractTests(unittest.TestCase):
    def test_release_build_workflow_contract(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflow_dispatch:", text)
        self.assertIn("runs-on: windows-2022", text)
        self.assertIn("HER_REQUIRE_UI_DIST: '1'", text)
        self.assertIn("cargo build --release --locked --bins", text)
        self.assertIn("verify-release-build.py validate-source", text)
        self.assertIn("verify-release-build.py verify-checks", text)
        self.assertIn('verify-release-build.py" write-manifest', text)
        self.assertNotIn("release-test-keys", text)
        self.assertNotIn("gh release create", text)
        self.assertNotIn("gh release edit", text)


class VerifyReleaseBuildTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="her-rel-build-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

    def test_validate_source_accepts_matching_tag_and_real_keys(self):
        repo = make_fake_repo(self.tmp)
        res = _vb.validate_source(repo, "v0.1.0")
        self.assertEqual(res["version"], "0.1.0")
        self.assertEqual(res["trustGeneration"], 1)

    def test_validate_source_rejects_mismatched_version_bad_tag_and_placeholders(self):
        repo = make_fake_repo(self.tmp, version="0.1.0")
        with self.assertRaises(ValueError):
            _vb.validate_source(repo, "v0.1.1")
        with self.assertRaises(ValueError):
            _vb.validate_source(repo, "v01.0.0")
        retired = next(iter(_vb.RETIRED_PLACEHOLDERS))
        repo_bad = make_fake_repo(self.tmp / "bad", primary=retired)
        with self.assertRaises(ValueError):
            _vb.validate_source(repo_bad, "v0.1.0")
        with self.assertRaises(ValueError):
            _vb.validate_source(repo_bad, "v0.1.0", dry_run=True)

    def test_verify_checks_requires_green_gate_and_all_windows_shards(self):
        sha = "a" * 40
        runs = {
            "workflow_runs": [
                {
                    "id": 99,
                    "run_number": 5,
                    "head_sha": sha,
                    "head_branch": "main",
                    "status": "completed",
                    "conclusion": "success",
                    "html_url": "https://github.com/bubbleofmoon/H.E.R./actions/runs/99",
                }
            ]
        }
        good_jobs = {
            "jobs": [
                {"name": "checks-gate", "status": "completed", "conclusion": "success"},
                *[
                    {"name": f"tests (windows-2022, shard {i}/5)", "status": "completed", "conclusion": "success"}
                    for i in range(1, 6)
                ],
            ]
        }
        out = _vb.verify_checks("bubbleofmoon/H.E.R.", sha, runs_data=runs, jobs_data=good_jobs)
        self.assertEqual(out["runId"], 99)

        missing_shard = {"jobs": good_jobs["jobs"][:-1]}
        with self.assertRaises(ValueError):
            _vb.verify_checks("bubbleofmoon/H.E.R.", sha, runs_data=runs, jobs_data=missing_shard)

        failed_gate = {
            "jobs": [
                {"name": "checks-gate", "status": "completed", "conclusion": "failure"},
                *good_jobs["jobs"][1:],
            ]
        }
        with self.assertRaises(ValueError):
            _vb.verify_checks("bubbleofmoon/H.E.R.", sha, runs_data=runs, jobs_data=failed_gate)

    def test_write_manifest_hashes_all_three_images(self):
        repo = make_fake_repo(self.tmp)
        bins = self.tmp / "bins"
        bins.mkdir()
        for name in _vb.IMAGES:
            (bins / name).write_bytes(f"bin-{name}".encode("utf-8"))
        out = self.tmp / "build-manifest.json"
        manifest = _vb.write_manifest(out, repo, "v0.1.0", "b" * 40, "https://example.invalid/run/1", bins)
        self.assertEqual(manifest["tag"], "v0.1.0")
        self.assertEqual(set(manifest["binaries"].keys()), set(_vb.IMAGES))


class ReleasePipelineTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="her-rel-pipe-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.repo = make_fake_repo(self.tmp)
        self.rel = self.tmp / "rel"
        self.rel.mkdir()
        for name in _rp.IMAGES:
            (self.rel / name).write_bytes(f"signed-{name}".encode("utf-8"))
        self.sums = self.rel / "SHA256SUMS"
        self.info = _rp.build_sums(self.repo, "v0.1.0", self.rel, self.sums)
        (self.rel / "SHA256SUMS.minisig").write_text(FAKE_SIG, encoding="utf-8", newline="\n")

    def test_build_sums_writes_lf_no_bom_and_verify_manifest_checks_tamper(self):
        raw = self.sums.read_bytes()
        self.assertFalse(raw.startswith(b"\xef\xbb\xbf"))
        self.assertNotIn(b"\r\n", raw)
        lines = raw.decode("utf-8").splitlines()
        self.assertEqual(lines[0], "# HER-RELEASE v0.1.0 1")
        self.assertEqual(lines[1], f"# HER-KEYS {KEY_A} {KEY_B}")

        with mock.patch.object(_rp, "resolve_minisign", return_value="minisign"), \
             mock.patch.object(_rp, "verify_minisig_any", return_value=KEY_A):
            res = _rp.verify_manifest(self.repo, "v0.1.0", self.rel)
            self.assertEqual(res["generation"], 1)

        # Tamper one executable and confirm checksum mismatch fails.
        (self.rel / "her.exe").write_bytes(b"tampered")
        with self.assertRaises(ValueError):
            _rp.verify_manifest(self.repo, "v0.1.0", self.rel)

    def test_check_rotation_enforces_generation_bump_and_surviving_signer(self):
        prev_sums = self.tmp / "prev-SHA256SUMS"
        prev_sums.write_bytes(self.sums.read_bytes())

        # Same keys, newer tag, same generation -> ok.
        curr = self.tmp / "curr"
        curr.mkdir()
        for name in _rp.IMAGES:
            (curr / name).write_bytes(f"signed-{name}-v2".encode("utf-8"))
        _rp.build_sums(self.repo, "v0.1.1", curr, curr / "SHA256SUMS")
        (curr / "SHA256SUMS.minisig").write_text(FAKE_SIG, encoding="utf-8", newline="\n")
        with mock.patch.object(_rp, "resolve_minisign", return_value="minisign"), \
             mock.patch.object(_rp, "verify_minisig_any", return_value=KEY_A):
            res = _rp.check_rotation(self.repo, curr, prev_sums)
            self.assertFalse(res["rotated"])

        # Same keys with bumped generation -> refused.
        repo_same_bump = make_fake_repo(self.tmp / "same-bump", version="0.1.1", primary=KEY_A, backup=KEY_B, generation="2")
        _rp.build_sums(repo_same_bump, "v0.1.1", curr, curr / "SHA256SUMS")
        with self.assertRaises(ValueError):
            _rp.check_rotation(repo_same_bump, curr, prev_sums)

        # Rotated key without generation bump -> refused.
        repo_rot_bad = make_fake_repo(self.tmp / "rot-bad", version="0.1.1", primary=KEY_C, backup=KEY_B, generation="1")
        _rp.build_sums(repo_rot_bad, "v0.1.1", curr, curr / "SHA256SUMS")
        with self.assertRaises(ValueError):
            _rp.check_rotation(repo_rot_bad, curr, prev_sums)

        # Rotated key with generation bump and surviving key KEY_B -> ok.
        repo_rot_ok = make_fake_repo(self.tmp / "rot-ok", version="0.1.1", primary=KEY_C, backup=KEY_B, generation="2")
        _rp.build_sums(repo_rot_ok, "v0.1.1", curr, curr / "SHA256SUMS")
        with mock.patch.object(_rp, "resolve_minisign", return_value="minisign"), \
             mock.patch.object(_rp, "verify_minisig_any", return_value=KEY_B):
            res = _rp.check_rotation(repo_rot_ok, curr, prev_sums)
            self.assertTrue(res["rotated"])

        # Rotated key where verifier uses non-surviving key -> refused.
        with mock.patch.object(_rp, "resolve_minisign", return_value="minisign"), \
             mock.patch.object(_rp, "verify_minisig_any", side_effect=[KEY_A, KEY_C]):
            with self.assertRaises(ValueError):
                _rp.check_rotation(repo_rot_ok, curr, prev_sums)

    def test_verify_go_ahead_requires_committed_matching_receipt_and_evidence(self):
        vault = self.tmp / "vault"
        vault.mkdir()
        subprocess.run(["git", "init"], cwd=vault, check=True, capture_output=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=vault, check=True, capture_output=True)
        subprocess.run(["git", "config", "user.email", "test@example.invalid"], cwd=vault, check=True, capture_output=True)

        smoke = vault / "smoke" / "v0.1.0.md"
        smoke.parent.mkdir(parents=True)
        smoke.write_text("PASS\n", encoding="utf-8")
        sec = vault / "security" / "pre-v0.1.0-review.md"
        sec.parent.mkdir(parents=True)
        sec.write_text("ALL CLOSED\n", encoding="utf-8")

        sha = "c" * 40
        sums_sha = self.info["sumsSha256"]
        receipt = vault / "releases" / "v0.1.0" / "go-ahead.json"
        receipt.parent.mkdir(parents=True)
        receipt.write_text(
            json.dumps({
                "tag": "v0.1.0",
                "commitSha": sha,
                "sumsSha256": sums_sha,
                "smokeEvidence": "smoke/v0.1.0.md",
                "securityReview": "security/pre-v0.1.0-review.md",
            }),
            encoding="utf-8",
        )

        # Untracked receipt must fail unless allow_dirty=True.
        with self.assertRaises(ValueError):
            _rp.verify_go_ahead(receipt, "v0.1.0", sha, sums_sha, vault)

        subprocess.run(["git", "add", "."], cwd=vault, check=True, capture_output=True)
        subprocess.run(["git", "commit", "-m", "approve v0.1.0"], cwd=vault, check=True, capture_output=True)

        res = _rp.verify_go_ahead(receipt, "v0.1.0", sha, sums_sha, vault)
        self.assertEqual(res["tag"], "v0.1.0")

        # Tamper receipt in working tree -> dirty check fails.
        receipt.write_text(receipt.read_text(encoding="utf-8") + "\n", encoding="utf-8")
        with self.assertRaises(ValueError):
            _rp.verify_go_ahead(receipt, "v0.1.0", sha, sums_sha, vault)

        # Missing securityReview for v0.1.0 -> fails even with allow_dirty=True.
        receipt.write_text(
            json.dumps({
                "tag": "v0.1.0",
                "commitSha": sha,
                "sumsSha256": sums_sha,
                "smokeEvidence": "smoke/v0.1.0.md",
            }),
            encoding="utf-8",
        )
        with self.assertRaises(ValueError):
            _rp.verify_go_ahead(receipt, "v0.1.0", sha, sums_sha, vault, allow_dirty=True)

        # JSON null values for smokeEvidence / securityReview fail identically to missing.
        receipt.write_text(
            json.dumps({
                "tag": "v0.1.0",
                "commitSha": sha,
                "sumsSha256": sums_sha,
                "smokeEvidence": None,
                "securityReview": "security/pre-v0.1.0-review.md",
            }),
            encoding="utf-8",
        )
        with self.assertRaises(ValueError):
            _rp.verify_go_ahead(receipt, "v0.1.0", sha, sums_sha, vault, allow_dirty=True)

        receipt.write_text(
            json.dumps({
                "tag": "v0.1.0",
                "commitSha": sha,
                "sumsSha256": sums_sha,
                "smokeEvidence": "smoke/v0.1.0.md",
                "securityReview": None,
            }),
            encoding="utf-8",
        )
        with self.assertRaises(ValueError):
            _rp.verify_go_ahead(receipt, "v0.1.0", sha, sums_sha, vault, allow_dirty=True)

    def test_select_latest_published_tag_orders_semver_and_skips_non_semver(self):
        tags = [
            {"tagName": "main-deadbeef"},
            {"tagName": "v0.2.0"},
            {"tagName": "v0.10.0"},
            {"tagName": "v0.1.9"},
            {"tagName": "v01.0.0"},
        ]
        self.assertEqual(_rp.select_latest_published_tag(tags), "v0.10.0")
        self.assertIsNone(_rp.select_latest_published_tag([{"tagName": "nightly"}]))

    def test_stage_workflow_branch_check(self):
        ps = shutil.which("powershell.exe") or shutil.which("powershell") or shutil.which("pwsh")
        if os.name == "nt" and ps:
            bin_dir = self.tmp / "ps-shims"
            bin_dir.mkdir(exist_ok=True)
            sentinel = self.tmp / "download-called.txt"
            (bin_dir / "signtool.cmd").write_text("@echo off\r\nexit /b 0\r\n", encoding="utf-8")
            (bin_dir / "minisign.cmd").write_text("@echo off\r\nexit /b 0\r\n", encoding="utf-8")
            gh_cmd = (
                "@echo off\r\n"
                "if \"%1 %2\"==\"release view\" (\r\n"
                "  echo release not found 1>&2\r\n"
                "  exit /b 1\r\n"
                ")\r\n"
                "if \"%1 %2\"==\"run view\" (\r\n"
                "  echo {\"workflowName\":\"release-build\",\"status\":\"completed\",\"conclusion\":\"success\",\"headSha\":\""
                + ("a" * 40)
                + "\",\"headBranch\":\"evil-branch\"}\r\n"
                "  exit /b 0\r\n"
                ")\r\n"
                "if \"%1 %2\"==\"run download\" (\r\n"
                f"  echo called > \"{sentinel}\"\r\n"
                "  exit /b 1\r\n"
                ")\r\n"
                "exit /b 1\r\n"
            )
            (bin_dir / "gh.cmd").write_text(gh_cmd, encoding="utf-8")
            notes = self.tmp / "notes.md"
            notes.write_text("Release notes\n", encoding="utf-8")
            key = self.tmp / "primary.key"
            key.write_text("dummy\n", encoding="utf-8")
            env = os.environ.copy()
            env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
            proc = subprocess.run(
                [
                    ps,
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(ROOT / "scripts" / "release.ps1"),
                    "-Action",
                    "Stage",
                    "-Tag",
                    "v0.1.0",
                    "-RunId",
                    "123",
                    "-CertThumbprint",
                    "0000",
                    "-MinisignKey",
                    str(key),
                    "-MinisignPath",
                    str(bin_dir / "minisign.cmd"),
                    "-NotesFile",
                    str(notes),
                    "-OrchRoot",
                    str(self.tmp / "orch"),
                ],
                capture_output=True,
                text=True,
                env=env,
                timeout=30,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertFalse(sentinel.exists(), "gh run download must not run when headBranch != main")
            combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
            self.assertIn("headBranch", combined)
            self.assertIn("main", combined)

        release_ps1 = (ROOT / "scripts" / "release.ps1").read_text(encoding="utf-8")
        self.assertIn("workflowName,status,conclusion,headSha,headBranch", release_ps1)
        self.assertIn("$runInfo.headBranch -ne 'main'", release_ps1)


if __name__ == "__main__":
    unittest.main()

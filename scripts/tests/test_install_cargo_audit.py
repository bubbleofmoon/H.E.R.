#!/usr/bin/env python3
"""Tests for scripts/ci/install-cargo-audit.py.

Run: python -I scripts/tests/test_install_cargo_audit.py
"""
from __future__ import annotations

import hashlib
import importlib.util
import io
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent.parent
INSTALL_SCRIPT = ROOT / "scripts" / "ci" / "install-cargo-audit.py"


def load_installer():
    spec = importlib.util.spec_from_file_location("install_cargo_audit", INSTALL_SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {INSTALL_SCRIPT}"
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def build_tgz(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as archive:
        for member_name, payload in entries.items():
            info = tarfile.TarInfo(name=member_name)
            info.size = len(payload)
            info.mode = 0o755 if member_name.endswith("cargo-audit") else 0o644
            archive.addfile(info, io.BytesIO(payload))
    return buf.getvalue()


class _FakeResponse:
    def __init__(self, payload: bytes):
        self._payload = payload

    def read(self) -> bytes:
        return self._payload

    def __enter__(self) -> _FakeResponse:
        return self

    def __exit__(self, *_exc) -> None:
        return None


class InstallCargoAuditTests(unittest.TestCase):
    def test_cli_help_and_missing_argument(self):
        help_done = subprocess.run(
            [sys.executable, "-I", str(INSTALL_SCRIPT), "--help"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(help_done.returncode, 0, help_done.stderr)
        self.assertIn("cargo-audit", help_done.stdout)
        self.assertIn("dest", help_done.stdout.lower())

        missing_done = subprocess.run(
            [sys.executable, "-I", str(INSTALL_SCRIPT)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertNotEqual(missing_done.returncode, 0)

    def test_asset_spec_returns_pinned_linux_x86_64_release_and_rejects_others(self):
        mod = load_installer()
        for machine in ("x86_64", "AMD64"):
            asset_name, url, expected_sha = mod.asset_spec(system="Linux", machine=machine)
            self.assertEqual(
                asset_name,
                f"cargo-audit-x86_64-unknown-linux-musl-v{mod.VERSION}.tgz",
            )
            self.assertEqual(
                url,
                f"https://github.com/rustsec/rustsec/releases/download/cargo-audit/v{mod.VERSION}/{asset_name}",
            )
            self.assertRegex(expected_sha, r"^[0-9a-f]{64}$")

        for system, machine in (("Windows", "AMD64"), ("Darwin", "arm64"), ("Linux", "aarch64")):
            with self.subTest(system=system, machine=machine):
                with self.assertRaises(ValueError):
                    mod.asset_spec(system=system, machine=machine)

    def test_verify_sha256_accepts_match_and_rejects_mismatch(self):
        mod = load_installer()
        payload = b"cargo-audit-payload"
        digest = hashlib.sha256(payload).hexdigest()
        mod.verify_sha256(payload, digest)
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            mod.verify_sha256(payload, "0" * 64)

    def test_extract_cargo_audit_binary_handles_nested_member_and_rejects_unsafe(self):
        mod = load_installer()
        tmp = Path(tempfile.mkdtemp(prefix="cargo-audit-extract-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)

        binary_bytes = b"#!/bin/sh\necho ok\n"
        good_archive = tmp / "good.tgz"
        good_archive.write_bytes(
            build_tgz(
                {
                    "cargo-audit-x86_64-unknown-linux-musl-v0.23.0/README.md": b"readme",
                    "cargo-audit-x86_64-unknown-linux-musl-v0.23.0/cargo-audit": binary_bytes,
                }
            )
        )
        out_dir = tmp / "out"
        out_dir.mkdir()
        installed = mod.extract_cargo_audit_binary(good_archive, out_dir)
        self.assertEqual(installed, out_dir / "cargo-audit")
        self.assertEqual(installed.read_bytes(), binary_bytes)
        if os.name != "nt":
            self.assertTrue(bool(installed.stat().st_mode & stat.S_IXUSR))

        traversal_archive = tmp / "traversal.tgz"
        traversal_archive.write_bytes(build_tgz({"../cargo-audit": binary_bytes}))
        with self.assertRaisesRegex(ValueError, "Unsafe archive member"):
            mod.extract_cargo_audit_binary(traversal_archive, out_dir)

        missing_archive = tmp / "missing.tgz"
        missing_archive.write_bytes(build_tgz({"README.md": b"only docs"}))
        with self.assertRaises(FileNotFoundError):
            mod.extract_cargo_audit_binary(missing_archive, out_dir)

    def test_install_cargo_audit_verifies_checksum_before_extraction(self):
        mod = load_installer()
        tmp = Path(tempfile.mkdtemp(prefix="cargo-audit-install-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)

        binary_bytes = b"ELF-fake-binary"
        archive_bytes = build_tgz(
            {
                f"cargo-audit-x86_64-unknown-linux-musl-v{mod.VERSION}/cargo-audit": binary_bytes,
            }
        )
        seen_urls: list[str] = []

        def fake_opener(url: str, timeout: float = 60):
            seen_urls.append(url)
            return _FakeResponse(archive_bytes)

        bad_dest = tmp / "bad"
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            mod.install_cargo_audit(
                bad_dest,
                opener=fake_opener,
                system="Linux",
                machine="x86_64",
            )
        self.assertFalse((bad_dest / "cargo-audit").exists())
        self.assertEqual(len(seen_urls), 1)

        good_dest = tmp / "good"
        actual_sha = hashlib.sha256(archive_bytes).hexdigest()
        with mock.patch.object(mod, "EXPECTED_SHA256", actual_sha):
            installed = mod.install_cargo_audit(
                good_dest,
                opener=fake_opener,
                system="Linux",
                machine="x86_64",
            )
        self.assertEqual(installed, good_dest / "cargo-audit")
        self.assertEqual(installed.read_bytes(), binary_bytes)

    def test_retries_transient_http_and_url_errors_but_fails_fast_on_404(self):
        import urllib.error

        mod = load_installer()
        tmp = Path(tempfile.mkdtemp(prefix="cargo-audit-retry-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)

        binary_bytes = b"ELF-fake-binary"
        archive_bytes = build_tgz(
            {
                f"cargo-audit-x86_64-unknown-linux-musl-v{mod.VERSION}/cargo-audit": binary_bytes,
            }
        )
        actual_sha = hashlib.sha256(archive_bytes).hexdigest()
        sleeps: list[float] = []
        attempts = 0

        def flaky_opener(url: str, timeout: float = 60):
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                raise urllib.error.HTTPError(url, 618, "jwt:expired", {}, None)
            if attempts == 2:
                raise urllib.error.URLError("transient reset")
            return _FakeResponse(archive_bytes)

        with mock.patch.object(mod, "EXPECTED_SHA256", actual_sha):
            installed = mod.install_cargo_audit(
                tmp / "retry",
                opener=flaky_opener,
                system="Linux",
                machine="x86_64",
                sleep=sleeps.append,
            )
        self.assertEqual(attempts, 3)
        self.assertEqual(sleeps, [1.0, 2.0])
        self.assertEqual(installed.read_bytes(), binary_bytes)

        nf_attempts = 0

        def not_found(url: str, timeout: float = 60):
            nonlocal nf_attempts
            nf_attempts += 1
            raise urllib.error.HTTPError(url, 404, "Not Found", {}, None)

        with self.assertRaises(urllib.error.HTTPError):
            mod.install_cargo_audit(
                tmp / "nf",
                opener=not_found,
                system="Linux",
                machine="x86_64",
                sleep=lambda _: None,
            )
        self.assertEqual(nf_attempts, 1)


if __name__ == "__main__":
    unittest.main()

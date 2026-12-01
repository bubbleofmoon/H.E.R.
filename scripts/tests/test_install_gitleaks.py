#!/usr/bin/env python3
"""Tests for scripts/ci/install-gitleaks.py.

Run: python -I scripts/tests/test_install_gitleaks.py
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
import urllib.error

ROOT = Path(__file__).resolve().parent.parent.parent
INSTALL_SCRIPT = ROOT / "scripts" / "ci" / "install-gitleaks.py"


def load_installer():
    spec = importlib.util.spec_from_file_location("install_gitleaks", INSTALL_SCRIPT)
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
            info.mode = 0o755 if member_name.endswith("gitleaks") else 0o644
            archive.addfile(info, io.BytesIO(payload))
    return buf.getvalue()


def build_zip(entries: dict[str, bytes]) -> bytes:
    import zipfile

    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for member_name, payload in entries.items():
            archive.writestr(member_name, payload)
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


class InstallGitleaksTests(unittest.TestCase):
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
        self.assertIn("gitleaks", help_done.stdout.lower())

        missing_done = subprocess.run(
            [sys.executable, "-I", str(INSTALL_SCRIPT)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertNotEqual(missing_done.returncode, 0)

    def test_asset_spec_and_parse_checksum(self):
        mod = load_installer()
        key, name, cs_url, dl_url = mod.asset_spec("Linux")
        self.assertEqual(key, "linux")
        self.assertTrue(name.endswith("_linux_x64.tar.gz"))
        self.assertIn("checksums.txt", cs_url)
        self.assertTrue(dl_url.endswith(name))

        key_w, name_w, _, dl_w = mod.asset_spec("Windows")
        self.assertEqual(key_w, "windows")
        self.assertTrue(name_w.endswith("_windows_x64.zip"))
        self.assertTrue(dl_w.endswith(name_w))

        with self.assertRaises(ValueError):
            mod.asset_spec("Darwin")

        digest = mod.parse_checksum(f"abc123  {name}\ndef456  other.zip\n", name)
        self.assertEqual(digest, "abc123")
        with self.assertRaises(ValueError):
            mod.parse_checksum("def456  other.zip\n", name)

    def test_install_retries_transient_618_and_urlerror_and_extracts_both_formats(self):
        mod = load_installer()
        tmp = Path(tempfile.mkdtemp(prefix="gitleaks-install-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)

        linux_bin = b"#!/bin/sh\necho gitleaks\n"
        linux_tgz = build_tgz({"README.md": b"doc", "gitleaks": linux_bin})
        _, linux_name, cs_url, linux_url = mod.asset_spec("Linux")
        linux_sha = hashlib.sha256(linux_tgz).hexdigest()
        checksum_manifest = f"{linux_sha}  {linux_name}\n".encode("utf-8")

        calls: list[tuple[str, float]] = []
        sleeps: list[float] = []
        attempt_counter = {"archive": 0}

        def flaky_opener(url: str, timeout: float = 60):
            calls.append((url, timeout))
            if url == cs_url:
                return _FakeResponse(checksum_manifest)
            attempt_counter["archive"] += 1
            if attempt_counter["archive"] == 1:
                raise urllib.error.HTTPError(url, 618, "jwt:expired", {}, None)
            if attempt_counter["archive"] == 2:
                raise urllib.error.URLError("temporary reset")
            return _FakeResponse(linux_tgz)

        installed_linux = mod.install_gitleaks(
            tmp / "linux",
            opener=flaky_opener,
            system="Linux",
            sleep=sleeps.append,
        )
        self.assertEqual(installed_linux, (tmp / "linux").resolve() / "gitleaks")
        self.assertEqual(installed_linux.read_bytes(), linux_bin)
        self.assertEqual(sleeps, [1.0, 2.0])
        self.assertEqual(attempt_counter["archive"], 3)
        if os.name != "nt":
            self.assertTrue(bool(installed_linux.stat().st_mode & stat.S_IXUSR))

        win_bin = b"MZ-fake-exe"
        win_zip = build_zip({"gitleaks.exe": win_bin})
        _, win_name, _, win_url = mod.asset_spec("Windows")
        win_sha = hashlib.sha256(win_zip).hexdigest()
        win_manifest = f"{win_sha}  {win_name}\n".encode("utf-8")

        win_calls: list[str] = []

        def win_opener(url: str, timeout: float = 60):
            win_calls.append(url)
            if url == cs_url:
                return _FakeResponse(win_manifest)
            self.assertEqual(url, win_url)
            return _FakeResponse(win_zip)

        installed_win = mod.install_gitleaks(
            tmp / "win",
            opener=win_opener,
            system="Windows",
            sleep=sleeps.append,
        )
        self.assertEqual(installed_win.read_bytes(), win_bin)
        self.assertEqual(win_calls, [cs_url, win_url])

    def test_checksum_mismatch_404_fail_fast_exhaustion_and_unsafe_members(self):
        mod = load_installer()
        tmp = Path(tempfile.mkdtemp(prefix="gitleaks-fail-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)

        calls = 0

        def not_found(url: str, timeout: float = 60):
            nonlocal calls
            calls += 1
            raise urllib.error.HTTPError(url, 404, "Not Found", {}, None)

        with self.assertRaises(urllib.error.HTTPError):
            mod.install_gitleaks(tmp / "nf", opener=not_found, system="Linux", sleep=lambda _: None)
        self.assertEqual(calls, 1)

        exhausted = 0

        def always_503(url: str, timeout: float = 60):
            nonlocal exhausted
            exhausted += 1
            raise urllib.error.HTTPError(url, 503, "Service Unavailable", {}, None)

        with self.assertRaises(urllib.error.HTTPError):
            mod.install_gitleaks(tmp / "exhausted", opener=always_503, system="Linux", sleep=lambda _: None)
        self.assertEqual(exhausted, mod.DEFAULT_ATTEMPTS)

        # Checksum mismatch raises ValueError before creating archive or executable on disk.
        _, linux_name, cs_url, linux_url = mod.asset_spec("Linux")
        bad_manifest = f"{'0' * 64}  {linux_name}\n".encode("utf-8")
        bad_tgz = build_tgz({"gitleaks": b"bad"})

        def bad_checksum_opener(url: str, timeout: float = 60):
            if url == cs_url:
                return _FakeResponse(bad_manifest)
            self.assertEqual(url, linux_url)
            return _FakeResponse(bad_tgz)

        bad_dest = tmp / "bad-sha"
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            mod.install_gitleaks(bad_dest, opener=bad_checksum_opener, system="Linux")
        self.assertFalse((bad_dest / "gitleaks").exists())
        self.assertFalse((bad_dest / linux_name).exists())

        unsafe_zip = tmp / "unsafe.zip"
        unsafe_zip.write_bytes(build_zip({"gitleaks.exe/": b"", "../gitleaks.exe": b"bad"}))
        with self.assertRaisesRegex(ValueError, "Unsafe archive member"):
            mod.extract_gitleaks_binary(unsafe_zip, tmp, "windows")

        drive_zip = tmp / "drive.zip"
        drive_zip.write_bytes(build_zip({"C:/evil/gitleaks.exe": b"bad"}))
        with self.assertRaisesRegex(ValueError, "Unsafe archive member"):
            mod.extract_gitleaks_binary(drive_zip, tmp, "windows")

        unsafe_tgz = tmp / "unsafe.tgz"
        unsafe_tgz.write_bytes(build_tgz({"../gitleaks": b"bad"}))
        with self.assertRaisesRegex(ValueError, "Unsafe archive member"):
            mod.extract_gitleaks_binary(unsafe_tgz, tmp, "linux")


if __name__ == "__main__":
    unittest.main()

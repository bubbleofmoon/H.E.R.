#!/usr/bin/env python3
"""Install pinned gitleaks, verifying the release checksum before extraction."""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
from pathlib import Path, PurePosixPath
import platform
import sys
import tarfile
import time
import urllib.request
import zipfile


def _load_ci_suite():
    if "ci_suite" in sys.modules:
        return sys.modules["ci_suite"]
    suite_path = Path(__file__).resolve().with_name("ci_suite.py")
    spec = importlib.util.spec_from_file_location("ci_suite", suite_path)
    assert spec is not None and spec.loader is not None, f"missing {suite_path}"
    module = importlib.util.module_from_spec(spec)
    sys.modules["ci_suite"] = module
    spec.loader.exec_module(module)
    return module


_CI_SUITE = _load_ci_suite()
RETRYABLE_HTTP_CODES = _CI_SUITE.RETRYABLE_HTTP_CODES
DEFAULT_TIMEOUT = _CI_SUITE.DEFAULT_FETCH_TIMEOUT
DEFAULT_ATTEMPTS = _CI_SUITE.DEFAULT_FETCH_ATTEMPTS
fetch_bytes = _CI_SUITE.fetch_bytes

VERSION = "8.30.0"
BASE_URL = f"https://github.com/gitleaks/gitleaks/releases/download/v{VERSION}/"


def asset_spec(system: str | None = None) -> tuple[str, str, str, str]:
    """Return `(system_key, asset_name, checksums_url, archive_url)` for supported hosts."""
    sys_name = platform.system() if system is None else system
    system_map = {"Windows": "windows", "Linux": "linux"}
    if sys_name not in system_map:
        raise ValueError(f"Unsupported platform for pinned gitleaks: {sys_name}")
    key = system_map[sys_name]
    ext = "zip" if key == "windows" else "tar.gz"
    asset_name = f"gitleaks_{VERSION}_{key}_x64.{ext}"
    return (
        key,
        asset_name,
        BASE_URL + f"gitleaks_{VERSION}_checksums.txt",
        BASE_URL + asset_name,
    )


def parse_checksum(checksums_text: str, asset_name: str) -> str:
    """Extract the expected SHA-256 hex digest for `asset_name` from a checksums manifest."""
    for raw in checksums_text.splitlines():
        parts = raw.split()
        if len(parts) >= 2 and parts[-1] == asset_name:
            return parts[0]
    raise ValueError(f"checksum entry not found for {asset_name}")


def verify_sha256(payload: bytes, expected_hex: str) -> None:
    """Verify SHA-256 hex digest of downloaded archive bytes before writing or extracting."""
    actual = hashlib.sha256(payload).hexdigest()
    if actual != expected_hex.lower():
        raise AssertionError(f"release checksum mismatch: expected {expected_hex}, got {actual}")


def extract_gitleaks_binary(archive_path: Path, dest_dir: Path, system_key: str) -> Path:
    """Extract the `gitleaks` executable from a `.zip` or `.tar.gz` release into `dest_dir`."""
    executable = "gitleaks.exe" if system_key == "windows" else "gitleaks"
    target = dest_dir / executable
    if system_key == "windows":
        with zipfile.ZipFile(archive_path) as zf:
            for member_name in zf.namelist():
                member_path = PurePosixPath(member_name.replace("\\", "/"))
                if member_path.is_absolute() or ".." in member_path.parts:
                    raise ValueError(f"Unsafe archive member: {member_name}")
                if member_path.name == executable:
                    target.write_bytes(zf.read(member_name))
                    return target
    else:
        with tarfile.open(archive_path, "r:gz") as tf:
            for member in tf.getmembers():
                member_path = PurePosixPath(member.name)
                if member_path.is_absolute() or ".." in member_path.parts:
                    raise ValueError(f"Unsafe archive member: {member.name}")
                if member.isfile() and member_path.name == executable:
                    extracted = tf.extractfile(member)
                    if extracted is None:
                        continue
                    target.write_bytes(extracted.read())
                    target.chmod(0o755)
                    return target
    raise FileNotFoundError(f"{executable} binary not found in {archive_path}")


def install_gitleaks(
    dest_dir: Path,
    *,
    opener=urllib.request.urlopen,
    system: str | None = None,
    timeout: float = DEFAULT_TIMEOUT,
    attempts: int = DEFAULT_ATTEMPTS,
    sleep=time.sleep,
) -> Path:
    """Download, checksum-verify, and install pinned `gitleaks` into `dest_dir`."""
    key, asset_name, checksums_url, archive_url = asset_spec(system=system)
    dest = dest_dir.resolve()
    dest.mkdir(parents=True, exist_ok=True)
    checksums_text = fetch_bytes(
        checksums_url, opener=opener, timeout=timeout, attempts=attempts, sleep=sleep
    ).decode("utf-8")
    expected = parse_checksum(checksums_text, asset_name)
    payload = fetch_bytes(
        archive_url, opener=opener, timeout=timeout, attempts=attempts, sleep=sleep
    )
    verify_sha256(payload, expected)
    archive_path = dest / asset_name
    archive_path.write_bytes(payload)
    return extract_gitleaks_binary(archive_path, dest, key)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Install pinned gitleaks for Windows or Linux, verifying SHA-256 before extraction.",
    )
    parser.add_argument("dest_dir", type=Path, help="Destination directory for the gitleaks binary")
    args = parser.parse_args(argv)
    try:
        install_gitleaks(args.dest_dir)
    except (OSError, ValueError, AssertionError, FileNotFoundError, tarfile.TarError, zipfile.BadZipFile) as exc:
        print(f"gitleaks install failed: {exc}", file=sys.stderr)
        return 1
    print(f"Installed gitleaks {VERSION}; SHA256 verified")
    return 0


if __name__ == "__main__":
    sys.exit(main())

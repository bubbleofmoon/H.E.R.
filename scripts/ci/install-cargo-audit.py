#!/usr/bin/env python3
"""Install pinned cargo-audit, verifying the release SHA-256 checksum before extraction."""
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

VERSION = "0.23.0"
TAG = f"cargo-audit/v{VERSION}"
ASSET_NAME = f"cargo-audit-x86_64-unknown-linux-musl-v{VERSION}.tgz"
DOWNLOAD_URL = f"https://github.com/rustsec/rustsec/releases/download/{TAG}/{ASSET_NAME}"
EXPECTED_SHA256 = "4f01c74ed84b2dffd0b1d37012a62cdf2a92c96e25bdf8eec7fcc0d4d3eb7811"


def asset_spec(system: str | None = None, machine: str | None = None) -> tuple[str, str, str]:
    """Return `(asset_name, download_url, expected_sha256)` for supported Linux x86_64 hosts."""
    sys_name = platform.system() if system is None else system
    arch = (platform.machine() if machine is None else machine).lower()
    if sys_name != "Linux" or arch not in ("x86_64", "amd64"):
        raise ValueError(f"Unsupported platform for pinned cargo-audit: {sys_name} {arch}")
    return ASSET_NAME, DOWNLOAD_URL, EXPECTED_SHA256


def verify_sha256(payload: bytes, expected_hex: str) -> None:
    """Verify SHA-256 hex digest of downloaded archive bytes before writing or extracting."""
    actual = hashlib.sha256(payload).hexdigest()
    if actual != expected_hex.lower():
        raise ValueError(f"release checksum mismatch: expected {expected_hex}, got {actual}")


def extract_cargo_audit_binary(archive_path: Path, dest_dir: Path) -> Path:
    """Extract the `cargo-audit` executable from a release tarball into `dest_dir`."""
    with tarfile.open(archive_path, "r:gz") as archive:
        for member in archive.getmembers():
            member_path = PurePosixPath(member.name)
            if member_path.is_absolute() or ".." in member_path.parts:
                raise ValueError(f"Unsafe archive member: {member.name}")
            if member.isfile() and member_path.name == "cargo-audit":
                extracted = archive.extractfile(member)
                if extracted is None:
                    continue
                target = dest_dir / "cargo-audit"
                target.write_bytes(extracted.read())
                target.chmod(0o755)
                return target
    raise FileNotFoundError(f"cargo-audit binary not found in {archive_path}")


def install_cargo_audit(
    dest_dir: Path,
    *,
    opener=urllib.request.urlopen,
    system: str | None = None,
    machine: str | None = None,
    timeout: float = DEFAULT_TIMEOUT,
    attempts: int = DEFAULT_ATTEMPTS,
    sleep=time.sleep,
) -> Path:
    """Download, checksum-verify, and install pinned `cargo-audit` into `dest_dir`."""
    asset_name, url, expected_sha = asset_spec(system=system, machine=machine)
    dest = dest_dir.resolve()
    dest.mkdir(parents=True, exist_ok=True)
    payload = fetch_bytes(url, opener=opener, timeout=timeout, attempts=attempts, sleep=sleep)
    verify_sha256(payload, expected_sha)
    archive_path = dest / asset_name
    archive_path.write_bytes(payload)
    return extract_cargo_audit_binary(archive_path, dest)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Install pinned cargo-audit for Linux x86_64, verifying SHA-256 before extraction.",
    )
    parser.add_argument("dest_dir", type=Path, help="Destination directory for the cargo-audit binary")
    args = parser.parse_args(argv)
    try:
        install_cargo_audit(args.dest_dir)
    except (OSError, ValueError, FileNotFoundError, tarfile.TarError) as exc:
        print(f"cargo-audit install failed: {exc}", file=sys.stderr)
        return 1
    print(f"Installed cargo-audit {VERSION}; SHA256 verified")
    return 0


if __name__ == "__main__":
    sys.exit(main())

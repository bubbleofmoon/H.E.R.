#!/usr/bin/env python3
"""Validate release build inputs, green checks.yml runs, and build manifests."""
from __future__ import annotations

import argparse
import base64
import binascii
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib

IMAGES = ("her.exe", "her-cli.exe", "herupdate.exe")
SHA_RE = re.compile(r"^[0-9a-fA-F]{40}$")
RETIRED_PLACEHOLDERS = {
    "RWQTa6tD0NjcOeAbnrC3D+Fu0ltOpen4f3UOvSCEAiwIy1ZfuYa2Ym4q",
    "RWRnmVNxc6T1QsBywSaaJswThYLVAV/CI+DKOuBYNT46Iuvoiutjl5wX",
}


def parse_version_tag(tag: str) -> tuple[int, int, int]:
    """Parse strict vX.Y.Z tag matching release_store::version."""
    if not tag.startswith("v"):
        raise ValueError("release tag must be vX.Y.Z")
    parts = tag[1:].split(".")
    if len(parts) != 3 or any(
        not part or (len(part) > 1 and part.startswith("0")) or not part.isdigit()
        for part in parts
    ):
        raise ValueError("release tag must be vX.Y.Z")
    return int(parts[0]), int(parts[1]), int(parts[2])


def validate_minisign_pubkey(key: str, label: str) -> str:
    """Validate a single-line base64 Minisign Ed25519 public key."""
    cleaned = key.strip()
    if not cleaned or len(cleaned.splitlines()) != 1:
        raise ValueError(f"{label} must be a single-line Minisign public key")
    try:
        raw = base64.b64decode(cleaned, validate=True)
    except (binascii.Error, ValueError) as exc:
        raise ValueError(f"{label} is not valid base64") from exc
    if len(raw) != 42 or raw[:2] != b"Ed":
        raise ValueError(f"{label} must decode to a 42-byte Ed25519 Minisign public key")
    return cleaned


def load_release_signing_metadata(repo: Path) -> tuple[list[str], int]:
    """Read primary.pub, backup.pub, and trust-generation.txt from her/release-signing."""
    signing_dir = repo / "her" / "release-signing"
    primary_path = signing_dir / "primary.pub"
    backup_path = signing_dir / "backup.pub"
    gen_path = signing_dir / "trust-generation.txt"
    for req in (primary_path, backup_path, gen_path):
        if not req.is_file():
            raise ValueError(f"missing release signing metadata file: {req}")

    primary = validate_minisign_pubkey(primary_path.read_text(encoding="utf-8"), "primary.pub")
    backup = validate_minisign_pubkey(backup_path.read_text(encoding="utf-8"), "backup.pub")
    if primary == backup:
        raise ValueError("primary.pub and backup.pub must be distinct keys")

    gen_raw = gen_path.read_text(encoding="utf-8").strip()
    try:
        generation = int(gen_raw)
    except ValueError as exc:
        raise ValueError("trust-generation.txt must contain an integer >= 1") from exc
    if generation < 1:
        raise ValueError("trust-generation.txt must be >= 1")
    return [primary, backup], generation


def validate_source(repo: Path, tag: str, *, dry_run: bool = False) -> dict[str, object]:
    """Validate tag/Cargo.toml parity and pinned release signing metadata."""
    major, minor, patch = parse_version_tag(tag)
    expected_version = f"{major}.{minor}.{patch}"

    cargo_toml = repo / "her" / "Cargo.toml"
    if not cargo_toml.is_file():
        raise ValueError(f"missing {cargo_toml}")
    parsed = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    pkg_version = str(parsed.get("package", {}).get("version", ""))
    if pkg_version != expected_version:
        raise ValueError(
            f"her/Cargo.toml version ({pkg_version}) does not match tag {tag} ({expected_version})"
        )

    keys, generation = load_release_signing_metadata(repo)
    sig_rs = repo / "her" / "src" / "release_signature.rs"
    if not sig_rs.is_file():
        raise ValueError(f"missing {sig_rs}")
    sig_text = sig_rs.read_text(encoding="utf-8")

    fixture_dir = repo / "her" / "tests" / "fixtures" / "release-signing"
    fixture_keys: set[str] = set()
    if fixture_dir.is_dir():
        for pub in fixture_dir.glob("*.pub"):
            fixture_keys.add(pub.read_text(encoding="utf-8").strip())

    if not dry_run:
        placeholder_marker = "PLACEHOLDER_" + "PRIMARY_REPLACE_BEFORE"
        if placeholder_marker in sig_text or "REPLACE_BEFORE_V0_1_0" in sig_text:
            raise ValueError("release_signature.rs still contains placeholder key symbols")
        for key in keys:
            if key in RETIRED_PLACEHOLDERS:
                raise ValueError("her/release-signing contains a retired placeholder key")
            if key in fixture_keys:
                raise ValueError("her/release-signing contains a test fixture key")

    return {
        "tag": tag,
        "version": expected_version,
        "trustGeneration": generation,
        "keys": keys,
        "dryRun": dry_run,
    }


def _gh_api_json(endpoint: str) -> object:
    proc = subprocess.run(
        ["gh", "api", endpoint],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"gh api {endpoint} failed: {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def verify_checks(
    repo_slug: str,
    sha: str,
    *,
    runs_data: dict[str, object] | None = None,
    jobs_data: dict[str, object] | None = None,
) -> dict[str, object]:
    """Verify checks.yml succeeded on main for exact SHA including all Windows shards."""
    if not SHA_RE.fullmatch(sha):
        raise ValueError(f"commit_sha must be a 40-char hex SHA: {sha!r}")
    sha_norm = sha.lower()

    if runs_data is None:
        runs_data = _gh_api_json(
            f"repos/{repo_slug}/actions/workflows/checks.yml/runs?head_sha={sha_norm}&event=push&per_page=20"
        )

    workflow_runs = runs_data.get("workflow_runs") if isinstance(runs_data, dict) else None
    if not isinstance(workflow_runs, list):
        raise ValueError("invalid workflow runs JSON")

    matching = [
        run
        for run in workflow_runs
        if isinstance(run, dict)
        and str(run.get("head_sha", "")).lower() == sha_norm
        and run.get("head_branch") == "main"
        and run.get("status") == "completed"
        and run.get("conclusion") == "success"
    ]
    if not matching:
        raise ValueError(f"no completed successful checks.yml push run on main for {sha_norm}")

    selected = max(matching, key=lambda r: int(r.get("run_number", 0) or 0))
    run_id = selected.get("id")
    run_url = str(selected.get("html_url", ""))

    if jobs_data is None:
        jobs_data = _gh_api_json(f"repos/{repo_slug}/actions/runs/{run_id}/jobs?per_page=100")

    jobs = jobs_data.get("jobs") if isinstance(jobs_data, dict) else None
    if not isinstance(jobs, list):
        raise ValueError("invalid workflow jobs JSON")

    by_name = {
        str(job.get("name", "")): job
        for job in jobs
        if isinstance(job, dict)
    }
    required_jobs = [
        "checks-gate",
        *(f"tests (windows-2022, shard {shard}/5)" for shard in range(1, 6)),
    ]
    missing_or_failed: list[str] = []
    for name in required_jobs:
        job = by_name.get(name)
        if not job or job.get("status") != "completed" or job.get("conclusion") != "success":
            state = "missing" if not job else f"{job.get('status')}/{job.get('conclusion')}"
            missing_or_failed.append(f"{name}={state}")

    if missing_or_failed:
        raise ValueError(
            "checks.yml run lacks required green jobs: " + ", ".join(missing_or_failed)
        )

    return {
        "runId": run_id,
        "checksUrl": run_url,
        "commitSha": sha_norm,
        "verifiedJobs": required_jobs,
    }


def _tool_version(cmd: list[str]) -> str:
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", check=False)
    except OSError:
        return "unavailable"
    if proc.returncode != 0:
        return "unavailable"
    return proc.stdout.strip().splitlines()[0] if proc.stdout.strip() else "unknown"


def write_manifest(
    out_path: Path,
    repo: Path,
    tag: str,
    sha: str,
    checks_url: str,
    bin_dir: Path,
    *,
    dry_run: bool = False,
) -> dict[str, object]:
    """Hash built binaries and write build-manifest.json."""
    if not SHA_RE.fullmatch(sha):
        raise ValueError(f"commit_sha must be a 40-char hex SHA: {sha!r}")
    meta = validate_source(repo, tag, dry_run=dry_run)

    binaries: dict[str, dict[str, object]] = {}
    for name in IMAGES:
        exe = bin_dir / name
        if not exe.is_file():
            raise ValueError(f"missing built binary: {exe}")
        raw = exe.read_bytes()
        binaries[name] = {
            "sha256": hashlib.sha256(raw).hexdigest(),
            "size": len(raw),
        }

    manifest = {
        "version": 1,
        "tag": tag,
        "commitSha": sha.lower(),
        "checksUrl": checks_url,
        "dryRun": dry_run,
        "trustGeneration": meta["trustGeneration"],
        "keys": meta["keys"],
        "toolchain": {
            "rustc": _tool_version(["rustc", "--version"]),
            "node": _tool_version(["node", "--version"]),
        },
        "binaries": binaries,
    }
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8", newline="\n")
    return manifest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify release build prerequisites and emit build-manifest.json.")
    sub = parser.add_subparsers(dest="command", required=True)

    p_val = sub.add_parser("validate-source")
    p_val.add_argument("--repo", type=Path, required=True)
    p_val.add_argument("--tag", required=True)
    p_val.add_argument("--dry-run", action="store_true")

    p_chk = sub.add_parser("verify-checks")
    p_chk.add_argument("--repo-slug", required=True)
    p_chk.add_argument("--sha", required=True)
    p_chk.add_argument("--runs-json", type=Path, default=None)
    p_chk.add_argument("--jobs-json", type=Path, default=None)
    p_chk.add_argument("--url-only", action="store_true")

    p_man = sub.add_parser("write-manifest")
    p_man.add_argument("--out", type=Path, required=True)
    p_man.add_argument("--repo", type=Path, required=True)
    p_man.add_argument("--tag", required=True)
    p_man.add_argument("--sha", required=True)
    p_man.add_argument("--checks-url", required=True)
    p_man.add_argument("--bin-dir", type=Path, required=True)
    p_man.add_argument("--dry-run", action="store_true")

    args = parser.parse_args(argv)
    try:
        if args.command == "validate-source":
            res = validate_source(args.repo, args.tag, dry_run=args.dry_run)
            print(json.dumps(res))
        elif args.command == "verify-checks":
            runs_data = json.loads(args.runs_json.read_text(encoding="utf-8")) if args.runs_json else None
            jobs_data = json.loads(args.jobs_json.read_text(encoding="utf-8")) if args.jobs_json else None
            res = verify_checks(args.repo_slug, args.sha, runs_data=runs_data, jobs_data=jobs_data)
            print(res["checksUrl"] if args.url_only else json.dumps(res))
        elif args.command == "write-manifest":
            res = write_manifest(
                args.out,
                args.repo,
                args.tag,
                args.sha,
                args.checks_url,
                args.bin_dir,
                dry_run=args.dry_run,
            )
            print(json.dumps(res))
        return 0
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())

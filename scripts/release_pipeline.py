#!/usr/bin/env python3
"""Local release manifest, signature verification, rotation, feed rehearsal, and go-ahead checks."""
from __future__ import annotations

import argparse
from functools import partial
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import shutil
import string
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parent.parent
VERIFY_BUILD_PATH = ROOT / "scripts" / "ci" / "verify-release-build.py"

_spec = importlib.util.spec_from_file_location("verify_release_build", VERIFY_BUILD_PATH)
assert _spec is not None and _spec.loader is not None
_vb = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_vb)

IMAGES = _vb.IMAGES
MAX_CHECKSUM_BYTES = 1024 * 1024
MAX_SIGNATURE_BYTES = 4096
DEFAULT_MINISIGN = Path(r"C:\her-keys\tools\minisign.exe")


def resolve_minisign(explicit: Path | None = None) -> str:
    """Locate minisign/rsign executable without searching repositories."""
    if explicit is not None:
        if not explicit.is_file():
            raise ValueError(f"minisign executable not found: {explicit}")
        return str(explicit)
    for candidate in ("minisign", "rsign"):
        found = shutil.which(candidate)
        if found:
            return found
    if DEFAULT_MINISIGN.is_file():
        return str(DEFAULT_MINISIGN)
    raise ValueError("minisign executable not found on PATH or at C:\\her-keys\\tools\\minisign.exe")


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def build_sums(repo: Path, tag: str, bin_dir: Path, out_path: Path) -> dict[str, object]:
    """Build UTF-8 no-BOM LF SHA256SUMS bound to tag, generation, and pinned keys."""
    _vb.parse_version_tag(tag)
    keys, generation = _vb.load_release_signing_metadata(repo)

    lines = [
        f"# HER-RELEASE {tag} {generation}",
        f"# HER-KEYS {keys[0]} {keys[1]}",
    ]
    binaries: dict[str, dict[str, object]] = {}
    for name in IMAGES:
        exe = bin_dir / name
        if not exe.is_file():
            raise ValueError(f"missing signed image: {exe}")
        raw = exe.read_bytes()
        digest = hashlib.sha256(raw).hexdigest()
        binaries[name] = {"sha256": digest, "size": len(raw)}
        lines.append(f"{digest}  {name}")

    content = "\n".join(lines) + "\n"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(content.encode("utf-8"))

    return {
        "tag": tag,
        "trustGeneration": generation,
        "keys": keys,
        "sumsSha256": hashlib.sha256(content.encode("utf-8")).hexdigest(),
        "binaries": binaries,
    }


def parse_sums_bytes(raw: bytes) -> dict[str, object]:
    """Parse SHA256SUMS headers and image hashes matching release_store/release_signature."""
    if len(raw) > MAX_CHECKSUM_BYTES:
        raise ValueError("SHA256SUMS exceeds 1 MiB bound")
    text = raw.decode("utf-8")
    if text.startswith("\ufeff"):
        text = text[1:]

    release_headers: list[str] = []
    key_headers: list[str] = []
    hashes: dict[str, str] = {}

    for line in text.splitlines():
        if line.startswith("# HER-RELEASE "):
            release_headers.append(line[len("# HER-RELEASE "):])
        elif line.startswith("# HER-KEYS "):
            key_headers.append(line[len("# HER-KEYS "):])
        elif line.strip():
            parts = line.split(None, 1)
            if len(parts) != 2:
                raise ValueError("invalid SHA256SUMS line")
            digest, name = parts[0], parts[1].strip().lstrip("*")
            if len(digest) != 64 or any(c not in string.hexdigits for c in digest):
                raise ValueError(f"invalid SHA-256 digest in SHA256SUMS: {name}")
            if not name or name in hashes:
                raise ValueError(f"duplicate or empty entry in SHA256SUMS: {name}")
            hashes[name] = digest.lower()

    if len(release_headers) != 1:
        raise ValueError("SHA256SUMS must have exactly one # HER-RELEASE header")
    rel_parts = release_headers[0].split(" ", 1)
    if len(rel_parts) != 2:
        raise ValueError("invalid # HER-RELEASE header")
    tag = rel_parts[0]
    _vb.parse_version_tag(tag)
    try:
        generation = int(rel_parts[1])
    except ValueError as exc:
        raise ValueError("invalid generation in # HER-RELEASE header") from exc
    if generation < 1:
        raise ValueError("trust generation must be >= 1")

    if len(key_headers) != 1:
        raise ValueError("SHA256SUMS must have exactly one # HER-KEYS header")
    keys = key_headers[0].split()
    if len(keys) != 2 or keys[0] == keys[1]:
        raise ValueError("# HER-KEYS must contain two distinct keys")
    keys = [_vb.validate_minisign_pubkey(keys[0], "key0"), _vb.validate_minisign_pubkey(keys[1], "key1")]

    if set(hashes.keys()) != set(IMAGES):
        raise ValueError("SHA256SUMS must cover exactly her.exe, her-cli.exe, and herupdate.exe")

    return {
        "tag": tag,
        "generation": generation,
        "keys": keys,
        "hashes": hashes,
    }


def verify_minisig_any(
    sums_path: Path,
    sig_path: Path,
    keys: list[str],
    minisign_exe: str,
) -> str:
    """Verify SHA256SUMS.minisig against at least one public key via minisign -V."""
    sig_raw = sig_path.read_bytes()
    if len(sig_raw) > MAX_SIGNATURE_BYTES:
        raise ValueError("SHA256SUMS.minisig exceeds 4 KiB bound")
    try:
        sig_text = sig_raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ValueError("SHA256SUMS.minisig must be UTF-8") from exc
    if len(sig_text.splitlines()) != 4 or not sig_text.startswith("untrusted comment: "):
        raise ValueError("SHA256SUMS.minisig format is invalid")

    errors: list[str] = []
    for key in keys:
        proc = subprocess.run(
            [minisign_exe, "-V", "-P", key, "-m", str(sums_path), "-x", str(sig_path)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        if proc.returncode == 0:
            return key
        msg = (proc.stderr or proc.stdout).strip()
        errors.append(msg or f"exit {proc.returncode}")
    raise ValueError("Minisign verification failed against all candidate keys: " + "; ".join(errors))


def verify_manifest(
    repo: Path,
    tag: str,
    release_dir: Path,
    *,
    minisign_exe: str | None = None,
) -> dict[str, object]:
    """Verify SHA256SUMS headers, image SHA-256s, and detached Minisign signature."""
    expected_keys, expected_gen = _vb.load_release_signing_metadata(repo)
    sums_path = release_dir / "SHA256SUMS"
    sig_path = release_dir / "SHA256SUMS.minisig"
    if not sums_path.is_file() or not sig_path.is_file():
        raise ValueError("release directory must contain SHA256SUMS and SHA256SUMS.minisig")

    parsed = parse_sums_bytes(sums_path.read_bytes())
    if parsed["tag"] != tag:
        raise ValueError(f"SHA256SUMS tag ({parsed['tag']}) does not match {tag}")
    if parsed["generation"] != expected_gen:
        raise ValueError(
            f"SHA256SUMS generation ({parsed['generation']}) does not match trust-generation.txt ({expected_gen})"
        )
    if parsed["keys"] != expected_keys:
        raise ValueError("SHA256SUMS # HER-KEYS does not match her/release-signing/")

    hashes: dict[str, str] = parsed["hashes"]  # type: ignore[assignment]
    for name in IMAGES:
        exe = release_dir / name
        if not exe.is_file():
            raise ValueError(f"missing release image: {exe}")
        actual = sha256_file(exe)
        if actual != hashes[name]:
            raise ValueError(f"checksum mismatch for {name}: expected {hashes[name]}, got {actual}")

    exe_path = resolve_minisign(Path(minisign_exe) if minisign_exe else None)
    signer = verify_minisig_any(sums_path, sig_path, expected_keys, exe_path)

    return {
        "tag": tag,
        "generation": expected_gen,
        "keys": expected_keys,
        "verifiedByKey": signer,
        "sumsSha256": sha256_file(sums_path),
    }


def check_rotation(
    repo: Path,
    release_dir: Path,
    prev_sums_path: Path,
    *,
    minisign_exe: str | None = None,
) -> dict[str, object]:
    """Verify monotonic version, generation, and surviving transition signer on key rotation."""
    prev = parse_sums_bytes(prev_sums_path.read_bytes())
    sums_path = release_dir / "SHA256SUMS"
    sig_path = release_dir / "SHA256SUMS.minisig"
    curr = parse_sums_bytes(sums_path.read_bytes())

    prev_ver = _vb.parse_version_tag(str(prev["tag"]))
    curr_ver = _vb.parse_version_tag(str(curr["tag"]))
    if curr_ver <= prev_ver:
        raise ValueError(f"candidate version {curr['tag']} must be strictly newer than {prev['tag']}")

    prev_gen = int(prev["generation"])  # type: ignore[arg-type]
    curr_gen = int(curr["generation"])  # type: ignore[arg-type]
    if curr_gen < prev_gen:
        raise ValueError(f"trust generation regressed from {prev_gen} to {curr_gen}")

    expected_keys, expected_gen = _vb.load_release_signing_metadata(repo)
    if curr["keys"] != expected_keys or curr_gen != expected_gen:
        raise ValueError("candidate SHA256SUMS does not match her/release-signing/")

    rotated = curr["keys"] != prev["keys"]
    if rotated and curr_gen <= prev_gen:
        raise ValueError(
            f"keys changed from previous release {prev['tag']} but trust generation stayed at {curr_gen}"
        )
    if not rotated and curr_gen != prev_gen:
        raise ValueError(
            f"trust-generation.txt must stay at {prev_gen} when signing keys did not change (got {curr_gen})"
        )

    exe_path = resolve_minisign(Path(minisign_exe) if minisign_exe else None)
    prev_signer = verify_minisig_any(sums_path, sig_path, list(prev["keys"]), exe_path)  # type: ignore[arg-type]
    curr_signer = verify_minisig_any(sums_path, sig_path, list(curr["keys"]), exe_path)  # type: ignore[arg-type]
    if prev_signer != curr_signer and rotated:
        # Both sets can verify independently with different keys only if two signatures existed,
        # which Minisign does not support in one file; keep explicit check for clarity.
        raise ValueError("transition signature must verify under a surviving key present in both sets")

    return {
        "previousTag": prev["tag"],
        "previousGeneration": prev_gen,
        "currentTag": curr["tag"],
        "currentGeneration": curr_gen,
        "rotated": rotated,
        "verifiedByKey": curr_signer,
    }


class _FeedHandler(BaseHTTPRequestHandler):
    def __init__(self, payloads: dict[str, bytes], *args, **kwargs):
        self.payloads = payloads
        super().__init__(*args, **kwargs)

    def do_GET(self) -> None:
        body = self.payloads.get(self.path)
        if body is None:
            self.send_response(404)
            self.send_header("Content-Length", "2")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(b"{}")
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream" if not self.path.startswith("/feed") else "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args) -> None:  # noqa: A003
        return


def _tamper_minisig_bytes(raw: bytes) -> bytes:
    """Flip one bit in the Ed25519 signature payload (line 2) while keeping valid 4-line syntax."""
    lines = raw.decode("utf-8").splitlines(keepends=True)
    if len(lines) != 4:
        raise ValueError("unexpected SHA256SUMS.minisig line count")
    sig_line = lines[1].rstrip("\r\n")
    eol = lines[1][len(sig_line):]
    idx = len(sig_line) // 2
    replacement = "A" if sig_line[idx] != "A" else "B"
    lines[1] = sig_line[:idx] + replacement + sig_line[idx + 1:] + eol
    return "".join(lines).encode("utf-8")


def rehearse_feed(release_dir: Path, tag: str) -> dict[str, object]:
    """Run positive release install and negative tampered-signature refusal via signed her-cli.exe."""
    _vb.parse_version_tag(tag)
    assets_names = [*IMAGES, "SHA256SUMS", "SHA256SUMS.minisig"]
    files: dict[str, bytes] = {}
    for name in assets_names:
        path = release_dir / name
        if not path.is_file():
            raise ValueError(f"missing asset for feed rehearsal: {path}")
        files[name] = path.read_bytes()

    with tempfile.TemporaryDirectory(prefix="her-release-rehearsal-") as tmp:
        root = Path(tmp)
        install_pos = root / "install-pos"
        install_neg = root / "install-neg"
        runtime_root = root / "runtime"
        for inst in (install_pos, install_neg):
            bootstrap_cli = inst / "releases" / "bootstrap" / "her-cli.exe"
            bootstrap_cli.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(release_dir / "her-cli.exe", bootstrap_cli)

        (runtime_root / "config").mkdir(parents=True, exist_ok=True)
        (runtime_root / "data").mkdir(parents=True, exist_ok=True)
        (runtime_root / "resources").mkdir(parents=True, exist_ok=True)
        (runtime_root / "data" / "social-v2.json").write_text("{}", encoding="utf-8")
        (runtime_root / "dependencies.json").write_text(
            '{"onebot":"http://127.0.0.1:1","model":"http://127.0.0.1:1"}',
            encoding="utf-8",
        )

        payloads: dict[str, bytes] = {}
        server = ThreadingHTTPServer(("127.0.0.1", 0), partial(_FeedHandler, payloads))
        port = server.server_address[1]
        base = f"http://127.0.0.1:{port}"

        good_assets = [
            {"name": name, "browser_download_url": f"{base}/good/{name}"}
            for name in assets_names
        ]
        bad_assets = [
            {
                "name": name,
                "browser_download_url": f"{base}/bad/{name}" if name == "SHA256SUMS.minisig" else f"{base}/good/{name}",
            }
            for name in assets_names
        ]
        for name, data in files.items():
            payloads[f"/good/{name}"] = data
        payloads["/bad/SHA256SUMS.minisig"] = _tamper_minisig_bytes(files["SHA256SUMS.minisig"])
        payloads["/feed-good"] = json.dumps([
            {"tag_name": tag, "draft": False, "prerelease": False, "assets": good_assets}
        ]).encode("utf-8")
        payloads["/feed-bad"] = json.dumps([
            {"tag_name": tag, "draft": False, "prerelease": False, "assets": bad_assets}
        ]).encode("utf-8")

        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            base_env = {k: v for k, v in os.environ.items() if k != "HER_INSTALL_ROOT"}

            # 1. Negative rehearsal in a clean install root: 1-byte tampered SHA256SUMS.minisig must be refused.
            neg_env = {**base_env, "HER_INSTALL_ROOT": str(install_neg)}
            (runtime_root / "config" / "config.json").write_text(
                json.dumps({
                    "consoleToken": "rehearsal-token",
                    "update": {"policy": "notify", "feedUrl": f"{base}/feed-bad"},
                }),
                encoding="utf-8",
            )
            neg = subprocess.run(
                [str(install_neg / "releases" / "bootstrap" / "her-cli.exe"), "release", "check", "--runtime-root", str(runtime_root)],
                env=neg_env,
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=60,
                check=False,
            )
            if neg.returncode == 0:
                raise RuntimeError("negative tampered-signature rehearsal unexpectedly succeeded")
            if "signature" not in (neg.stderr + neg.stdout).lower():
                raise RuntimeError(
                    f"negative rehearsal exited {neg.returncode} without signature refusal: {neg.stderr}"
                )

            # 2. Positive rehearsal: signed her-cli.exe installs all 5 assets from loopback GitHub feed shape.
            pos_env = {**base_env, "HER_INSTALL_ROOT": str(install_pos)}
            (runtime_root / "config" / "config.json").write_text(
                json.dumps({
                    "consoleToken": "rehearsal-token",
                    "update": {"policy": "notify", "feedUrl": f"{base}/feed-good"},
                }),
                encoding="utf-8",
            )
            pos = subprocess.run(
                [str(install_pos / "releases" / "bootstrap" / "her-cli.exe"), "release", "install", "--runtime-root", str(runtime_root)],
                env=pos_env,
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=120,
                check=False,
            )
            if pos.returncode != 0:
                raise RuntimeError(
                    f"positive feed rehearsal failed (exit {pos.returncode}): stdout={pos.stdout} stderr={pos.stderr}"
                )
            installed_dir = install_pos / "releases" / tag
            for name, expected_bytes in files.items():
                installed_file = installed_dir / name
                if not installed_file.is_file() or installed_file.read_bytes() != expected_bytes:
                    raise RuntimeError(f"installed asset mismatch after positive rehearsal: {installed_file}")

            return {
                "tag": tag,
                "positiveInstall": "ok",
                "negativeTamperedSignature": "refused",
            }
        finally:
            server.shutdown()
            server.server_close()


def select_latest_published_tag(releases: object) -> str | None:
    """Return the highest vX.Y.Z semver tag from a list of GitHub release dicts."""
    if not isinstance(releases, list):
        raise ValueError("published releases list must be a JSON array")
    versions: list[tuple[tuple[int, int, int], str]] = []
    for item in releases:
        if not isinstance(item, dict):
            continue
        raw_tag = item.get("tagName")
        if not isinstance(raw_tag, str) or not raw_tag:
            continue
        try:
            ver = _vb.parse_version_tag(raw_tag)
        except ValueError:
            continue
        versions.append((ver, raw_tag))
    if not versions:
        return None
    versions.sort(key=lambda pair: pair[0])
    return versions[-1][1]


def _resolve_vault_file(vault_root: Path, raw_path: object, label: str) -> Path:
    if raw_path is None:
        raw_str = ""
    elif isinstance(raw_path, str):
        raw_str = raw_path
    else:
        raise ValueError(f"{label} must be a string path")
    if not raw_str.strip():
        raise ValueError(f"missing {label} path")
    candidate = Path(raw_str)
    resolved = candidate.resolve() if candidate.is_absolute() else (vault_root / candidate).resolve()
    vault_resolved = vault_root.resolve()
    if resolved != vault_resolved and vault_resolved not in resolved.parents:
        raise ValueError(f"{label} must stay inside vault root ({vault_resolved}): {resolved}")
    if not resolved.is_file() or resolved.stat().st_size == 0:
        raise ValueError(f"{label} file missing or empty: {resolved}")
    return resolved


def verify_go_ahead(
    receipt_path: Path,
    tag: str,
    sha: str,
    sums_sha256: str,
    vault_root: Path,
    *,
    allow_dirty: bool = False,
) -> dict[str, object]:
    """Validate committed vault Release go-ahead receipt against tag, commit, manifest, and evidence."""
    if not receipt_path.is_file():
        raise ValueError(f"missing vault go-ahead receipt: {receipt_path}")
    data = json.loads(receipt_path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError("go-ahead receipt must be a JSON object")

    if data.get("tag") != tag:
        raise ValueError(f"go-ahead tag ({data.get('tag')}) does not match {tag}")
    commit_val = data.get("commitSha")
    if not isinstance(commit_val, str) or commit_val.lower() != sha.lower():
        raise ValueError(f"go-ahead commitSha ({commit_val}) does not match {sha}")
    sums_val = data.get("sumsSha256")
    if not isinstance(sums_val, str) or sums_val.lower() != sums_sha256.lower():
        raise ValueError("go-ahead sumsSha256 does not match staged/draft SHA256SUMS")

    smoke = _resolve_vault_file(vault_root, data.get("smokeEvidence"), "smokeEvidence")
    security_raw = data.get("securityReview")
    if security_raw is None:
        security_str = ""
    elif isinstance(security_raw, str):
        security_str = security_raw
    else:
        raise ValueError("securityReview must be a string path")

    security_path: str | None = None
    if tag == "v0.1.0" or security_str.strip():
        sec = _resolve_vault_file(vault_root, security_str, "securityReview")
        security_path = str(sec)

    if not allow_dirty:
        rel_receipt = receipt_path.resolve().relative_to(vault_root.resolve()).as_posix()
        tracked = subprocess.run(
            ["git", "-C", str(vault_root), "ls-files", "--error-unmatch", rel_receipt],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        if tracked.returncode != 0:
            raise ValueError(f"go-ahead receipt is not committed/tracked in vault: {rel_receipt}")
        status = subprocess.run(
            ["git", "-C", str(vault_root), "status", "--porcelain", "--", rel_receipt],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        if status.returncode != 0 or status.stdout.strip():
            raise ValueError(f"go-ahead receipt has uncommitted changes in vault: {rel_receipt}")

    return {
        "tag": tag,
        "commitSha": sha.lower(),
        "sumsSha256": sums_sha256.lower(),
        "smokeEvidence": str(smoke),
        "securityReview": security_path,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Local release pipeline helpers.")
    sub = parser.add_subparsers(dest="command", required=True)

    p_sums = sub.add_parser("build-sums")
    p_sums.add_argument("--repo", type=Path, required=True)
    p_sums.add_argument("--tag", required=True)
    p_sums.add_argument("--bin-dir", type=Path, required=True)
    p_sums.add_argument("--out", type=Path, required=True)

    p_ver = sub.add_parser("verify-manifest")
    p_ver.add_argument("--repo", type=Path, required=True)
    p_ver.add_argument("--tag", required=True)
    p_ver.add_argument("--dir", type=Path, required=True)
    p_ver.add_argument("--minisign", default=None)

    p_rot = sub.add_parser("check-rotation")
    p_rot.add_argument("--repo", type=Path, required=True)
    p_rot.add_argument("--dir", type=Path, required=True)
    p_rot.add_argument("--prev-sums", type=Path, required=True)
    p_rot.add_argument("--minisign", default=None)

    p_reh = sub.add_parser("rehearse-feed")
    p_reh.add_argument("--dir", type=Path, required=True)
    p_reh.add_argument("--tag", required=True)

    p_go = sub.add_parser("verify-go-ahead")
    p_go.add_argument("--receipt", type=Path, required=True)
    p_go.add_argument("--tag", required=True)
    p_go.add_argument("--sha", required=True)
    p_go.add_argument("--sums-sha256", required=True)
    p_go.add_argument("--vault-root", type=Path, required=True)
    p_go.add_argument("--allow-dirty", action="store_true")

    p_lat = sub.add_parser("latest-published-tag")
    p_lat.add_argument("--tags-json", type=Path, default=None)

    args = parser.parse_args(argv)
    try:
        if args.command == "build-sums":
            res = build_sums(args.repo, args.tag, args.bin_dir, args.out)
        elif args.command == "verify-manifest":
            res = verify_manifest(args.repo, args.tag, args.dir, minisign_exe=args.minisign)
        elif args.command == "check-rotation":
            res = check_rotation(args.repo, args.dir, args.prev_sums, minisign_exe=args.minisign)
        elif args.command == "rehearse-feed":
            res = rehearse_feed(args.dir, args.tag)
        elif args.command == "verify-go-ahead":
            res = verify_go_ahead(
                args.receipt,
                args.tag,
                args.sha,
                args.sums_sha256,
                args.vault_root,
                allow_dirty=args.allow_dirty,
            )
        elif args.command == "latest-published-tag":
            raw_json = args.tags_json.read_text(encoding="utf-8") if args.tags_json else sys.stdin.read()
            res = {"tag": select_latest_published_tag(json.loads(raw_json))}
        else:
            raise ValueError(f"unknown command: {args.command}")
        print(json.dumps(res))
        return 0
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())

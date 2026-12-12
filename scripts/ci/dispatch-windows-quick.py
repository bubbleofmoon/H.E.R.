#!/usr/bin/env python3
"""Dispatch affected Windows quick.yml batches and wait through scripts/ci-wait.py.

Usage:
  python -I scripts/ci/dispatch-windows-quick.py --ref her/<n>-<slug> [--include-console-ui] [--dry-run]
"""
from __future__ import annotations

import argparse
from collections.abc import Callable, Sequence
from dataclasses import dataclass
import importlib.util
import math
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
AFFECTED_SCRIPT = ROOT / "scripts" / "ci" / "affected-targets.py"
CI_SUITE_SCRIPT = ROOT / "scripts" / "ci" / "ci_suite.py"
CI_WAIT_SCRIPT = ROOT / "scripts" / "ci-wait.py"


def _load_ci_suite():
    spec = importlib.util.spec_from_file_location("ci_suite", CI_SUITE_SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {CI_SUITE_SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


DEFAULT_REPO = _load_ci_suite().DEFAULT_REPO
MAX_TIMEOUT = 86400
MAX_DISPATCH_ATTEMPTS = 3
RUN_URL_RE = re.compile(r"/actions/runs/([0-9]+)")
VALID_LABEL_RE = re.compile(r"[A-Za-z0-9._:/-]{1,64}")
_TRANSIENT_DISPATCH_MARKERS: tuple[str, ...] = (
    "tls handshake timeout",
    "unexpected eof",
    "connection reset",
    "connection aborted",
    "remote disconnected",
    "temporary failure",
    "timed out",
    "timeout",
    "service unavailable",
    "http 500",
    "http 502",
    "http 503",
    "http 504",
)


def _is_transient_dispatch_error(output: str) -> bool:
    """Return True when a failed `gh workflow run` call reflects a transient transport/5xx error."""
    lowered = output.lower()
    return any(marker in lowered for marker in _TRANSIENT_DISPATCH_MARKERS)


@dataclass(frozen=True)
class DispatchSpec:
    os_name: str
    target: str
    label: str


def _load_affected_targets():
    spec = importlib.util.spec_from_file_location("affected_targets", AFFECTED_SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {AFFECTED_SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


def build_dispatches(
    paths: Sequence[str],
    *,
    root: Path = ROOT,
    base: str = "origin/main",
    batch_minutes: float = 18.0,
    max_targets: int = 7,
    include_console_ui: bool = False,
) -> list[DispatchSpec]:
    """Compute bounded quick.yml dispatch specs for changed paths."""
    mod = _load_affected_targets()
    resolved_paths = list(paths) if paths else mod.changed_files_from_git(root, base)
    targets = mod.affected_targets(resolved_paths, root=root, windows_only=True)
    batches = mod.pack_batches(targets, max_minutes=batch_minutes, max_targets=max_targets)

    specs: list[DispatchSpec] = []
    for idx, batch in enumerate(batches, 1):
        specs.append(DispatchSpec(os_name="windows", target=",".join(batch), label=f"win-{idx}"))

    if include_console_ui:
        specs.append(DispatchSpec(os_name="linux", target="console_ui", label="ui-linux"))
        specs.append(DispatchSpec(os_name="windows", target="console_ui", label="ui-windows"))
    return specs


def parse_run_id(output: str) -> str | None:
    """Extract numeric Actions run id from `gh workflow run` output."""
    match = RUN_URL_RE.search(output)
    return match.group(1) if match else None


def _default_runner(cmd: Sequence[str], cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        list(cmd),
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )


def dispatch_and_wait(
    specs: Sequence[DispatchSpec],
    *,
    ref: str,
    repo: str = DEFAULT_REPO,
    timeout: int = 7200,
    wait: bool = True,
    dry_run: bool = False,
    wait_label: str = "win-quick",
    root: Path = ROOT,
    runner: Callable[[Sequence[str], Path], subprocess.CompletedProcess[str]] = _default_runner,
    sleep: Callable[[float], None] = time.sleep,
) -> int:
    """Dispatch each quick.yml batch and wait for all run IDs via scripts/ci-wait.py."""
    if not specs:
        print("no affected windows targets")
        return 0
    if not VALID_LABEL_RE.fullmatch(wait_label):
        print(f"invalid wait label: {wait_label!r}", file=sys.stderr)
        return 2

    if dry_run:
        for spec in specs:
            print(
                f"[dry-run] {spec.label}: gh workflow run quick.yml -R {repo} "
                f"--ref {ref} -f os={spec.os_name} -f target={spec.target}"
            )
        return 0

    run_ids: list[str] = []
    for idx, spec in enumerate(specs):
        if idx > 0:
            sleep(1.5)
        cmd = [
            "gh",
            "workflow",
            "run",
            "quick.yml",
            "-R",
            repo,
            "--ref",
            ref,
            "-f",
            f"os={spec.os_name}",
            "-f",
            f"target={spec.target}",
        ]
        done = runner(cmd, root)
        combined = f"{done.stdout or ''}\n{done.stderr or ''}".strip()
        attempt = 1
        while done.returncode != 0 and attempt < MAX_DISPATCH_ATTEMPTS and _is_transient_dispatch_error(combined):
            delay = 2.0 * (2 ** (attempt - 1))
            print(
                f"transient error dispatching {spec.label} (attempt {attempt}/{MAX_DISPATCH_ATTEMPTS}); retrying in {delay:.0f}s",
                file=sys.stderr,
                flush=True,
            )
            sleep(delay)
            done = runner(cmd, root)
            combined = f"{done.stdout or ''}\n{done.stderr or ''}".strip()
            attempt += 1
        if done.returncode != 0:
            print(f"failed to dispatch {spec.label} ({spec.target}): {combined}", file=sys.stderr, flush=True)
            return 1
        run_id = parse_run_id(combined)
        if not run_id:
            print(f"dispatch {spec.label} succeeded without a run URL: {combined}", file=sys.stderr, flush=True)
            return 1
        print(f"dispatched {spec.label} os={spec.os_name} run={run_id} target={spec.target}", flush=True)
        run_ids.append(run_id)

    if not wait:
        return 0

    wait_cmd = [
        sys.executable,
        "-I",
        str(CI_WAIT_SCRIPT),
        "--repo",
        repo,
        "--workflow",
        "quick.yml",
        "--label",
        wait_label,
        "--timeout",
        str(timeout),
    ]
    for run_id in run_ids:
        wait_cmd.extend(["--run", run_id])
    waited = runner(wait_cmd, root)
    if waited.stdout:
        print(waited.stdout, end="" if waited.stdout.endswith("\n") else "\n")
    if waited.stderr:
        print(waited.stderr, end="" if waited.stderr.endswith("\n") else "\n", file=sys.stderr)
    return waited.returncode


def main(argv: list[str] | None = None) -> int:
    # Match ci-wait.py even when Windows redirects the launcher to a legacy code page.
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")

    parser = argparse.ArgumentParser(description="Dispatch affected Windows quick.yml batches and wait via ci-wait.py.")
    parser.add_argument("paths", nargs="*", help="Explicit repo-relative paths (omit to diff against --base)")
    parser.add_argument("--ref", required=True, help="Branch or git ref to pass to `gh workflow run --ref`")
    parser.add_argument("--base", default="origin/main", help="Git ref to diff against when PATHS is omitted")
    parser.add_argument("--batch-minutes", type=float, default=18.0, help="Weight budget per batch in minutes (default: 18)")
    parser.add_argument("--max-targets", type=int, default=7, help="Maximum targets per batch (default: 7)")
    parser.add_argument("--repo", default=DEFAULT_REPO, help="GitHub repository owner/name")
    parser.add_argument("--timeout", type=int, default=7200, help="Wait timeout in seconds (default: 7200)")
    parser.add_argument("--label", default="win-quick", help="Summary label for ci-wait.py")
    parser.add_argument("--include-console-ui", action="store_true", help="Also dispatch quick.yml console_ui on linux and windows")
    parser.add_argument("--dry-run", action="store_true", help="Print planned dispatches without calling gh or waiting")
    parser.add_argument("--no-wait", action="store_true", help="Dispatch workflows and exit without waiting")
    args = parser.parse_args(argv)

    if not math.isfinite(args.batch_minutes) or args.batch_minutes <= 0:
        parser.error("--batch-minutes must be a finite positive number")
    if args.max_targets < 1:
        parser.error("--max-targets must be >= 1")
    if not (0 <= args.timeout <= MAX_TIMEOUT):
        parser.error("--timeout must be 0 to 86400 seconds")
    if not VALID_LABEL_RE.fullmatch(args.label):
        parser.error("--label must match [A-Za-z0-9._:/-]{1,64}")

    specs = build_dispatches(
        args.paths,
        root=ROOT,
        base=args.base,
        batch_minutes=args.batch_minutes,
        max_targets=args.max_targets,
        include_console_ui=args.include_console_ui,
    )
    return dispatch_and_wait(
        specs,
        ref=args.ref,
        repo=args.repo,
        timeout=args.timeout,
        wait=not args.no_wait,
        dry_run=args.dry_run,
        wait_label=args.label,
        root=ROOT,
    )


if __name__ == "__main__":
    sys.exit(main())

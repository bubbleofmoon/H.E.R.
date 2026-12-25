#!/usr/bin/env python3
"""Run repository checks and all scripts/tests/test_*.py suites in parallel.

Enforces completeness against scripts/tests/test_*.py on disk so a newly added
test suite cannot go unrun (exits 2 on mismatch).
"""
from __future__ import annotations

import argparse
from collections.abc import Sequence
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
import os
from pathlib import Path
import subprocess
import sys
import time
sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_suite  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_TIMEOUT = 900

HEAVY_TEST_SUITES: tuple[str, ...] = (
    "test_pre_push_hook.py",
    "test_ci_wait.py",
    "test_gh_public.py",
    "test_scan_public.py",
    "test_strip_history.py",
    "test_checks_workflow.py",
    "test_merge_check.py",
)

FAST_TEST_SUITES: tuple[str, ...] = (
    "test_cargo_slot.py",
    "test_check_invariants.py",
    "test_check_repo.py",
    "test_ci_suite.py",
    "test_codex_task.py",
    "test_dispatch_windows_quick.py",
    "test_gh_public_py.py",
    "test_install_cargo_audit.py",
    "test_install_gitleaks.py",
    "test_lifecycle_layout.py",
    "test_lockfile_exceptions.py",
    "test_quick_workflow.py",
    "test_recall_checkpoints.py",
    "test_recall_intent.py",
    "test_recall_abstention.py",
    "test_recall_cost.py",
    "test_recall_reuse.py",
    "test_recall_paired.py",
    "test_release_pipeline.py",
    "test_run_scans.py",
    "test_snowluma_export.py",
    "test_summarize_failed_run.py",
)

TEST_SUITES: tuple[str, ...] = HEAVY_TEST_SUITES + FAST_TEST_SUITES

REPO_CHECK_SUITES: tuple[str, ...] = (
    "scripts/check-repo.py",
    "scripts/check-invariants.py",
    "scripts/tests/test_affected_targets.py",
)

# Longest-Processing-Time-First order so heavy subprocess suites start immediately.
SUITES: tuple[str, ...] = (
    *(f"scripts/tests/{name}" for name in HEAVY_TEST_SUITES),
    *REPO_CHECK_SUITES,
    *(f"scripts/tests/{name}" for name in FAST_TEST_SUITES),
)


@dataclass(frozen=True)
class SuiteResult:
    rel: str
    returncode: int
    elapsed: float
    stdout: str
    stderr: str
    timed_out: bool = False


def discover_test_suites(tests_dir: Path) -> list[str]:
    """Return sorted test_*.py filenames present directly under tests_dir."""
    if not tests_dir.is_dir():
        return []
    return sorted(path.name for path in tests_dir.glob("test_*.py") if path.is_file())


def check_completeness(
    root: Path,
    test_suites: Sequence[str] = TEST_SUITES,
    heavy_suites: Sequence[str] = HEAVY_TEST_SUITES,
    repo_check_suites: Sequence[str] = REPO_CHECK_SUITES,
) -> list[str]:
    """Return problem descriptions if TEST_SUITES, REPO_CHECK_SUITES, HEAVY_TEST_SUITES, and disk test_*.py diverge."""
    problems: list[str] = []
    seen: set[str] = set()
    for name in test_suites:
        if name in seen:
            problems.append(f"scripts/tests/{name}: listed more than once in TEST_SUITES")
        seen.add(name)

    heavy_seen: set[str] = set()
    for name in heavy_suites:
        if name in heavy_seen:
            problems.append(f"scripts/tests/{name}: listed more than once in HEAVY_TEST_SUITES")
        heavy_seen.add(name)
        if name not in seen:
            problems.append(f"scripts/tests/{name}: listed in HEAVY_TEST_SUITES but missing from TEST_SUITES")

    repo_seen: set[str] = set()
    repo_test_seen: set[str] = set()
    for rel in repo_check_suites:
        if rel in repo_seen:
            problems.append(f"{rel}: listed more than once in REPO_CHECK_SUITES")
        repo_seen.add(rel)
        if rel.startswith("scripts/tests/"):
            name = rel[len("scripts/tests/"):]
            if name in seen:
                problems.append(f"{rel}: listed in both TEST_SUITES and REPO_CHECK_SUITES")
            repo_test_seen.add(name)

    combined = seen | repo_test_seen
    on_disk = set(discover_test_suites(root / "scripts" / "tests"))
    for name in sorted(on_disk - combined):
        problems.append(f"scripts/tests/{name}: not in TEST_SUITES or REPO_CHECK_SUITES")
    for name in sorted(seen - on_disk):
        problems.append(f"scripts/tests/{name}: listed in TEST_SUITES but missing")
    for name in sorted(repo_test_seen - on_disk):
        problems.append(f"scripts/tests/{name}: listed in REPO_CHECK_SUITES but missing")
    return problems


def _decode_output(data: str | bytes | None) -> str:
    if data is None:
        return ""
    if isinstance(data, bytes):
        return data.decode("utf-8", errors="replace")
    return data


def child_environment(source=None):
    env = os.environ if source is None else source
    return ci_suite.windows_slot_environment(env) if os.name == "nt" else dict(env)


def _run_one_suite(rel: str, root: Path, timeout: float, environment=None) -> SuiteResult:
    path = root / rel
    started = time.monotonic()
    try:
        done = subprocess.run(
            [sys.executable, "-I", str(path)],
            cwd=root,
            env=environment,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )
        return SuiteResult(
            rel=rel,
            returncode=done.returncode,
            elapsed=time.monotonic() - started,
            stdout=done.stdout,
            stderr=done.stderr,
        )
    except subprocess.TimeoutExpired as exc:
        stderr = _decode_output(exc.stderr)
        if stderr and not stderr.endswith("\n"):
            stderr += "\n"
        stderr += f"TIMEOUT: killed after {timeout}s\n"
        return SuiteResult(
            rel=rel,
            returncode=124,
            elapsed=time.monotonic() - started,
            stdout=_decode_output(exc.stdout),
            stderr=stderr,
            timed_out=True,
        )
    except OSError as exc:
        return SuiteResult(
            rel=rel,
            returncode=127,
            elapsed=time.monotonic() - started,
            stdout="",
            stderr=f"{type(exc).__name__}: {exc}\n",
        )


_UNSET = object()


def default_jobs(cpu_count: int | None | object = _UNSET) -> int:
    """Return default worker count capped at 4 so 2-4 vCPU runners avoid subprocess thrashing."""
    count = os.cpu_count() if cpu_count is _UNSET else cpu_count
    valid = count if isinstance(count, int) and not isinstance(count, bool) and count > 0 else 2
    return min(4, valid)


def format_result(res: SuiteResult, timeout: float) -> str:
    """Format one summary line for a completed suite."""
    if res.returncode == 0:
        return f"PASS {res.rel} ({res.elapsed:.2f}s)"
    if res.timed_out:
        return f"FAIL {res.rel} (exit {res.returncode}, TIMEOUT after {timeout}s, {res.elapsed:.2f}s)"
    return f"FAIL {res.rel} (exit {res.returncode}, {res.elapsed:.2f}s)"


def select_suites(only: str | None, all_suites: Sequence[str] = SUITES) -> list[str]:
    """Filter `all_suites` by a comma-separated list of basenames or relative paths in LPT order."""
    if only is None:
        return list(all_suites)
    if not only.strip():
        raise ValueError("--only requires one or more comma-separated suite names")
    tokens = [part.strip().replace("\\", "/") for part in only.split(",")]
    if any(not token for token in tokens):
        raise ValueError("--only entries must be non-empty")

    selected: set[str] = set()
    for token in tokens:
        matched = [rel for rel in all_suites if rel == token or Path(rel).name == token]
        if not matched:
            raise ValueError(f"unknown suite in --only: {token}")
        selected.update(matched)
    return [rel for rel in all_suites if rel in selected]


def run_suites(
    suites: Sequence[str],
    root: Path,
    *,
    jobs: int | None = None,
    timeout: float = DEFAULT_TIMEOUT,
    environment=None,
) -> int:
    """Execute suites concurrently, streaming each result on completion, and return 0 iff all pass."""
    if not suites:
        print("Ran 0 suites in 0.00s; failures: none", flush=True)
        return 0

    worker_cap = jobs if jobs is not None else default_jobs()
    max_workers = max(1, min(len(suites), worker_cap))
    started = time.monotonic()

    failed: list[str] = []
    results_count = 0
    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        futures = [pool.submit(_run_one_suite, rel, root, timeout, environment) for rel in suites]
        for future in as_completed(futures):
            res = future.result()
            results_count += 1
            print(format_result(res, timeout), flush=True)
            if res.returncode == 0:
                continue
            failed.append(res.rel)
            for label, text in (("stdout", res.stdout), ("stderr", res.stderr)):
                if text:
                    print(f"  --- {label} ---", flush=True)
                    for line in text.splitlines():
                        print(f"  {line}", flush=True)

    total = time.monotonic() - started
    summary = ", ".join(sorted(failed)) or "none"
    print(f"Ran {results_count} suites in {total:.2f}s; failures: {summary}", flush=True)
    return 1 if failed else 0


def main(argv: list[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")

    parser = argparse.ArgumentParser(description="Run repository checks and script test suites in parallel.")
    parser.add_argument("--list", action="store_true", help="Print the ordered suite list and exit")
    parser.add_argument("--only", default=None, help="Comma-separated suite basenames or paths to run")
    parser.add_argument(
        "--repo-only",
        action="store_true",
        help="Run only repository tree checks (check-repo.py, check-invariants.py, test_affected_targets.py)",
    )
    parser.add_argument("--jobs", type=int, default=None, help="Maximum concurrent suites")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT, help="Per-suite timeout in seconds")
    args = parser.parse_args(argv)

    if args.repo_only and args.only is not None:
        parser.error("--repo-only and --only cannot be combined")
    if args.jobs is not None and args.jobs < 1:
        parser.error("--jobs must be >= 1")
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")

    problems = check_completeness(ROOT)
    for required_script in REPO_CHECK_SUITES:
        if not (ROOT / required_script).is_file():
            problems.append(f"{required_script}: missing on disk")
    if problems:
        print("\n".join(problems), file=sys.stderr, flush=True)
        return 2

    if args.repo_only:
        suites = list(REPO_CHECK_SUITES)
    else:
        try:
            suites = select_suites(args.only, SUITES)
        except ValueError as exc:
            parser.error(str(exc))

    if args.list:
        for rel in suites:
            print(rel)
        return 0

    return run_suites(suites, ROOT, jobs=args.jobs, timeout=args.timeout, environment=child_environment())


if __name__ == "__main__":
    sys.exit(main())

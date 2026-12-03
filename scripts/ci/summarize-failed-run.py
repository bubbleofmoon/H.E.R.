#!/usr/bin/env python3
"""Summarize failed tests, panics, and assertions from a failed GitHub Actions run log.

Usage:
  python -I scripts/ci/summarize-failed-run.py <run-id> [--repo bubbleofmoon/H.E.R.] [--max-lines 200]
  python -I scripts/ci/summarize-failed-run.py --log-file <path> [--max-lines 200]
"""
from __future__ import annotations

import argparse
from collections import defaultdict
from collections.abc import Callable, Sequence
import importlib.util
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
CI_SUITE_SCRIPT = ROOT / "scripts" / "ci" / "ci_suite.py"


def _load_ci_suite():
    spec = importlib.util.spec_from_file_location("ci_suite", CI_SUITE_SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {CI_SUITE_SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


DEFAULT_REPO = _load_ci_suite().DEFAULT_REPO
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
STAMP_RE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z ?")
NOISE_PREFIXES = (
    "Current runner version:",
    "Runner Image",
    "Hosted Compute Agent",
    "Version:",
    "Commit:",
    "Build Date:",
    "Worker ID:",
    "Region:",
    "Cloud:",
    "Operating System",
    "Ubuntu",
    "Image:",
    "Included Software:",
    "Image Release:",
    "GITHUB_TOKEN",
    "Contents:",
    "Metadata:",
    "Secret source:",
    "Cache ",
    "Prepare ",
    "Getting action",
    "Download action",
    "Complete job",
    "Post job",
    "Cleaning up orphan",
    "##[group]",
    "##[endgroup]",
    "##[warning]",
    "Uploaded bytes",
    "Finished uploading",
    "SHA256 digest",
    "Finalizing artifact",
    "Artifact ",
    "Downloading artifact",
)


def _clean_message(raw_line: str) -> tuple[str, str]:
    line = raw_line.lstrip("\ufeff").rstrip("\r\n")
    parts = line.split("\t", 2)
    if len(parts) == 3:
        job, _step, rest = parts
    else:
        job, rest = "run", line
    rest = rest.lstrip("\ufeff")
    rest = ANSI_RE.sub("", rest)
    rest = STAMP_RE.sub("", rest)
    return job.strip() or "run", rest


def _is_noise(msg: str) -> bool:
    stripped = msg.strip()
    if stripped.startswith(NOISE_PREFIXES):
        return True
    # Filter raw YAML/shell script echoed lines (`  echo "FAIL: ..."`, `if [...]`, `fi`).
    if stripped.startswith(('echo "FAIL:', "echo 'FAIL:", "if [", "if [[")) or stripped == "fi":
        return True
    return False


def summarize_log(log_text: str, *, max_lines: int = 200) -> str:
    """Extract concise failure headings, panics, and assertions grouped by job."""
    if max_lines < 1:
        raise ValueError("max_lines must be >= 1")

    by_job: dict[str, list[str]] = defaultdict(list)
    seen_per_job: dict[str, set[str]] = defaultdict(set)
    context_remaining: dict[str, int] = defaultdict(int)
    in_unlisted: dict[str, bool] = defaultdict(bool)

    def push(job: str, line: str) -> None:
        if line not in seen_per_job[job] or line.startswith("  "):
            by_job[job].append(line)
            seen_per_job[job].add(line)

    for raw in log_text.splitlines():
        job, msg = _clean_message(raw)
        if not msg.strip() or _is_noise(msg):
            context_remaining[job] = 0
            in_unlisted[job] = False
            continue

        if msg.startswith("UNLISTED FAILURES"):
            push(job, msg)
            in_unlisted[job] = True
            context_remaining[job] = 0
            continue

        if in_unlisted[job]:
            if msg.startswith("  "):
                push(job, msg)
                continue
            in_unlisted[job] = False

        if context_remaining[job] > 0:
            if msg.startswith(("failures:", "test result:", "thread '", "---- ", "Completed ", "EXIT ")):
                context_remaining[job] = 0
            else:
                push(job, f"  {msg.strip()}")
                context_remaining[job] -= 1
                continue

        if (
            "panicked at " in msg
            or ": test result: FAILED" in msg
            or msg.startswith(("test result: FAILED", "Completed ", "FAIL:", "##[error]", "error:", "error[E"))
            or re.match(r"^test \S+ \.\.\. FAILED$", msg)
        ):
            push(job, msg)
            if "panicked at " in msg:
                context_remaining[job] = 6

    out_lines: list[str] = []
    for job, entries in by_job.items():
        if not entries:
            continue
        out_lines.append(f"=== {job} ===")
        out_lines.extend(entries)

    if not out_lines:
        return "no failure lines found in log"

    if len(out_lines) > max_lines:
        kept = out_lines[: max_lines - 1]
        kept.append(f"... (truncated to {max_lines} lines; total {len(out_lines)} lines)")
        return "\n".join(kept)
    return "\n".join(out_lines)


def _default_runner(cmd: Sequence[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        list(cmd),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )


def load_and_summarize(
    *,
    run_id: str | None = None,
    log_file: Path | None = None,
    repo: str = DEFAULT_REPO,
    max_lines: int = 200,
    runner: Callable[[Sequence[str]], subprocess.CompletedProcess[str]] = _default_runner,
) -> tuple[int, str]:
    if log_file is not None:
        if not log_file.is_file():
            return 2, f"log file not found: {log_file}"
        text = log_file.read_text(encoding="utf-8", errors="replace")
        return 0, summarize_log(text, max_lines=max_lines)

    assert run_id is not None
    done = runner(["gh", "run", "view", run_id, "-R", repo, "--log-failed"])
    if done.returncode != 0:
        err = (done.stderr or done.stdout or "gh run view failed").strip()
        return 1, err
    return 0, summarize_log(done.stdout or "", max_lines=max_lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Summarize failures from a failed GitHub Actions run log.")
    parser.add_argument("run_id", nargs="?", help="Numeric GitHub Actions run ID")
    parser.add_argument("--log-file", type=Path, help="Read saved `--log-failed` file instead of calling gh")
    parser.add_argument("--repo", default=DEFAULT_REPO, help="GitHub repository owner/name")
    parser.add_argument("--max-lines", type=int, default=200, help="Maximum summary lines to print (default: 200)")
    args = parser.parse_args(argv)

    if args.max_lines < 1:
        parser.error("--max-lines must be >= 1")
    if bool(args.run_id) == bool(args.log_file):
        parser.error("provide exactly one of <run-id> or --log-file <path>")
    if args.run_id and not re.fullmatch(r"[0-9]+", args.run_id):
        parser.error("<run-id> must be numeric")

    code, output = load_and_summarize(
        run_id=args.run_id,
        log_file=args.log_file,
        repo=args.repo,
        max_lines=args.max_lines,
    )
    stream = sys.stdout if code == 0 else sys.stderr
    print(output, file=stream)
    return code


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Public posting guard for gh issue/pr create, comment, and pr edit.

Parses arguments once, scans the body file and every --title/--label value
through scripts/scan-public.py before invoking gh with the rebuilt arguments.
Launchers (scripts/gh-public.sh and scripts/gh-public.ps1) delegate here.
"""
from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

PUBLIC_REPO = "bubbleofmoon/" + "H.E.R."
SCAN_SCRIPT = Path(__file__).resolve().with_name("scan-public.py")
ASCII_DIGITS = re.compile(r"^[0-9]+$")


class Refusal(Exception):
    """Structured invocation refusal carrying a fixed kind and 1-based argument position."""

    def __init__(self, kind: str, position: int) -> None:
        super().__init__(kind)
        self.kind = kind
        self.position = position


@dataclass(frozen=True)
class LauncherSpec:
    """Entrypoint mode controlling multiline handling, usage text, and Windows gh stub lookup."""

    name: str
    usage_script: str
    allow_multiline: bool
    prefer_bash_stub: bool


LAUNCHERS: dict[str, LauncherSpec] = {
    "sh": LauncherSpec(name="sh", usage_script="scripts/gh-public.sh", allow_multiline=True, prefer_bash_stub=True),
    # PowerShell 5.1 cannot pass a newline inside one native argument, so keep parity across PS callers.
    "ps1": LauncherSpec(name="ps1", usage_script="scripts/gh-public.ps1", allow_multiline=False, prefer_bash_stub=False),
    "py": LauncherSpec(name="py", usage_script="scripts/gh-public.py", allow_multiline=True, prefer_bash_stub=False),
}


@dataclass(frozen=True)
class FieldValue:
    """Published metadata field (--title or --label) with its argument position and text."""

    kind: str
    position: int
    text: str


@dataclass(frozen=True)
class ParsedCall:
    command_word: str
    subcommand: str
    number: str
    body: str
    body_position: int
    draft: bool
    fields: tuple[FieldValue, ...]


def _resolve_existing_file(path_value: str) -> str:
    if not path_value or not os.path.isfile(path_value):
        return ""
    return os.path.realpath(path_value)


def _comparable_path(resolved: str) -> str:
    return os.path.normcase(resolved) if os.name == "nt" else resolved


def _consume_split_value(argv: Sequence[str], idx: int, refusal_kind: str, refusal_pos: int | None = None) -> tuple[str, int, int]:
    if idx + 1 >= len(argv):
        pos = idx + 2 if refusal_pos is None else refusal_pos
        raise Refusal(refusal_kind, pos)
    return argv[idx + 1], idx + 2, idx + 2


def parse_args(argv: Sequence[str], *, allow_multiline: bool) -> ParsedCall:
    """Validate and parse gh posting arguments without invoking any external commands."""
    if not argv:
        raise Refusal("usage", 0)

    body: str | None = None
    body_key: str | None = None
    body_position = 0
    body_options = 0
    command_word = ""
    subcommand = ""
    number = ""
    repo_seen = 0
    draft_seen = 0
    title_seen = False
    fields: list[FieldValue] = []

    def record_body(value: str, pos: int) -> None:
        nonlocal body, body_key, body_position, body_options
        body_position = pos
        if value == "-":
            raise Refusal("body-source", body_position)
        resolved = _resolve_existing_file(value)
        if not resolved:
            raise Refusal("missing-file", body_position)
        comparable = _comparable_path(resolved)
        if body is None:
            body = resolved
            body_key = comparable
        elif comparable != body_key:
            raise Refusal("body-file-mismatch", body_position)
        body_options += 1

    def record_repo(value: str, pos: int) -> None:
        nonlocal repo_seen
        if value != PUBLIC_REPO:
            raise Refusal("repository-selector", pos)
        repo_seen += 1

    def record_field(kind: str, value: str, flag_pos: int, value_pos: int) -> None:
        nonlocal title_seen
        if not value:
            raise Refusal("unsupported-argument", value_pos)
        if kind == "title":
            if title_seen:
                raise Refusal("unsupported-argument", flag_pos)
            title_seen = True
        if not allow_multiline and ("\n" in value or "\r" in value):
            raise Refusal("unsupported-argument", value_pos)
        fields.append(FieldValue(kind=kind, position=value_pos, text=value))

    i = 0
    while i < len(argv):
        position = i + 1
        token = argv[i]
        next_i = i + 1

        if token == "--body-file":
            value, value_pos, next_i = _consume_split_value(argv, i, "missing-body-file", 0)
            record_body(value, value_pos)
        elif token.startswith("--body-file="):
            record_body(token[len("--body-file="):], position)
        elif token in ("--repo", "-R"):
            value, value_pos, next_i = _consume_split_value(argv, i, "repository-selector", 0)
            record_repo(value, value_pos)
        elif token.startswith("--repo="):
            record_repo(token[len("--repo="):], position)
        elif token.startswith("-R="):
            record_repo(token[len("-R="):], position)
        elif token.startswith("-R") and len(token) > 2:
            record_repo(token[2:], position)
        elif token in ("--title", "--label"):
            value, value_pos, next_i = _consume_split_value(argv, i, "unsupported-argument")
            record_field(token[2:], value, position, value_pos)
        elif token.startswith(("--title=", "--label=")):
            flag, _, value = token[2:].partition("=")
            record_field(flag, value, position, position)
        elif token == "--draft":
            draft_seen += 1
            if draft_seen > 1:
                raise Refusal("unsupported-argument", position)
        elif token.startswith(("http://", "https://")) or "github.com/" in token:
            if f"github.com/{PUBLIC_REPO}/" in token:
                raise Refusal("unsupported-argument", position)
            raise Refusal("repository-url", position)
        elif token.startswith("-"):
            raise Refusal("unsupported-argument", position)
        elif not command_word:
            if token not in ("issue", "pr"):
                raise Refusal("unsupported-command", position)
            command_word = token
        elif not subcommand:
            if token in ("create", "comment") or (token == "edit" and command_word == "pr"):
                subcommand = token
            else:
                raise Refusal("unsupported-command", position)
        elif not ASCII_DIGITS.fullmatch(token) or number:
            raise Refusal("unsupported-argument", position)
        else:
            number = token

        i = next_i

    if body_options < 1 or body is None:
        raise Refusal("missing-body-file", 0)
    if not command_word or not subcommand:
        raise Refusal("unsupported-command", 0)
    if repo_seen < 1:
        raise Refusal("repository-selector", 0)
    if draft_seen > 0 and (command_word != "pr" or subcommand != "create"):
        raise Refusal("unsupported-argument", 0)
    if subcommand == "edit" and any(field.kind == "label" for field in fields):
        raise Refusal("unsupported-argument", 0)
    if subcommand in ("comment", "edit") and not number:
        raise Refusal("unsupported-argument", 0)
    if subcommand == "create" and (number or not title_seen):
        raise Refusal("unsupported-argument" if number else "missing-title", 0)

    return ParsedCall(
        command_word=command_word,
        subcommand=subcommand,
        number=number,
        body=body,
        body_position=body_position,
        draft=draft_seen > 0,
        fields=tuple(fields),
    )


def _find_windows_bash(path_env: str | None) -> str | None:
    for name in ("bash", "sh"):
        found = shutil.which(name, path=path_env)
        if found:
            lowered = found.replace("/", "\\").lower()
            if "\\windows\\system32\\" not in lowered and "\\windowsapps\\" not in lowered:
                return found
    for env_var, default in (("ProgramFiles", r"C:\Program Files"), ("ProgramFiles(x86)", r"C:\Program Files (x86)")):
        base = Path(os.environ.get(env_var, default))
        candidate = base / "Git" / "usr" / "bin" / "bash.exe"
        if candidate.is_file():
            return str(candidate)
    return None


def resolve_gh_command(launcher: LauncherSpec | str, path_env: str | None = None) -> list[str] | None:
    """Resolve the gh executable (or Windows bash stub for the sh launcher) along PATH."""
    spec = launcher if isinstance(launcher, LauncherSpec) else LAUNCHERS[launcher]
    effective_path = os.environ.get("PATH", "") if path_env is None else path_env
    if os.name != "nt":
        found = shutil.which("gh", path=effective_path)
        return [found] if found else None

    raw_pathext = os.environ.get("PATHEXT", ".COM;.EXE;.BAT;.CMD")
    other_exts: list[str] = []
    for ext in raw_pathext.split(";"):
        ext_clean = ext.strip()
        if not ext_clean:
            continue
        if not ext_clean.startswith("."):
            ext_clean = "." + ext_clean
        if ext_clean.lower() not in (".exe", ".com"):
            other_exts.append(ext_clean)

    for raw_entry in effective_path.split(os.pathsep):
        entry = raw_entry.strip().strip('"')
        if not entry:
            continue
        directory = Path(entry)
        if not directory.is_dir():
            continue

        for exe_ext in (".exe", ".com"):
            candidate = directory / f"gh{exe_ext}"
            if candidate.is_file():
                return [str(candidate)]

        if spec.prefer_bash_stub:
            script_stub = directory / "gh"
            if script_stub.is_file():
                try:
                    with script_stub.open("rb") as fh:
                        if fh.read(2) == b"#!":
                            bash = _find_windows_bash(effective_path)
                            if bash:
                                return [bash, str(script_stub)]
                except OSError:
                    pass

        for ext in other_exts:
            candidate = directory / f"gh{ext.lower()}"
            if candidate.is_file():
                return [str(candidate)]
            if ext.lower() != ext:
                alt = directory / f"gh{ext}"
                if alt.is_file():
                    return [str(alt)]

    found = shutil.which("gh", path=effective_path)
    return [found] if found else None


def _select_launcher(raw_argv: Sequence[str]) -> tuple[LauncherSpec, list[str] | None]:
    if len(raw_argv) >= 3 and raw_argv[0] == "--launcher" and raw_argv[1] == "sh" and raw_argv[2] == "--":
        return LAUNCHERS["sh"], list(raw_argv[3:])
    if len(raw_argv) == 3 and raw_argv[0] == "--launcher" and raw_argv[1] == "ps1" and raw_argv[2] == "--argv-json-stdin":
        return LAUNCHERS["ps1"], None
    return LAUNCHERS["py"], list(raw_argv)


def _read_json_argv_stdin() -> list[str]:
    raw_text = sys.stdin.buffer.read().decode("utf-8-sig", errors="strict")
    if not raw_text.strip():
        raise Refusal("usage", 0)
    parsed = json.loads(raw_text)
    if not isinstance(parsed, list) or not all(isinstance(item, str) for item in parsed):
        raise Refusal("usage", 0)
    return parsed


def _scan_body_and_fields(parsed: ParsedCall) -> int:
    with open(parsed.body, "rb") as body_fh:
        body_run = subprocess.run(
            [sys.executable, "-I", str(SCAN_SCRIPT), "--stdin"],
            stdin=body_fh,
            check=False,
        )
    if body_run.returncode != 0:
        return _print_scan_refusal(body_run.returncode, "body-file", parsed.body_position)

    for field in parsed.fields:
        field_run = subprocess.run(
            [sys.executable, "-I", str(SCAN_SCRIPT), "--stdin"],
            input=(field.text + "\n").encode("utf-8"),
            check=False,
        )
        if field_run.returncode != 0:
            return _print_scan_refusal(field_run.returncode, field.kind, field.position)
    return 0


def _print_scan_refusal(code: int, field: str, position: int) -> int:
    if code == 3:
        print(
            f"gh-public: refusal=scanner-missing field={field} argument-position={position} "
            "(set HER_GITLEAKS to the pinned gitleaks: docs/agents/rust-validation.md)",
            file=sys.stderr,
        )
        return 3
    print(f"gh-public: refusal=scan-findings field={field} argument-position={position}", file=sys.stderr)
    print("gh-public: refused (public scan findings above; matched text is never shown)", file=sys.stderr)
    return 1


def _build_gh_argv(parsed: ParsedCall) -> list[str]:
    argv = [parsed.command_word, parsed.subcommand]
    if parsed.number:
        argv.append(parsed.number)
    argv.extend(["--repo", PUBLIC_REPO, "--body-file", parsed.body])
    if parsed.draft:
        argv.append("--draft")
    for field_kind in ("title", "label"):
        for field in parsed.fields:
            if field.kind == field_kind:
                argv.extend([f"--{field_kind}", field.text])
    return argv


def main(argv: Sequence[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")

    raw_argv = list(sys.argv[1:] if argv is None else argv)
    spec, direct_argv = _select_launcher(raw_argv)
    try:
        user_argv = _read_json_argv_stdin() if direct_argv is None else direct_argv
        parsed = parse_args(user_argv, allow_multiline=spec.allow_multiline)
    except (ValueError, UnicodeDecodeError, Refusal) as exc:
        kind = exc.kind if isinstance(exc, Refusal) else "usage"
        position = exc.position if isinstance(exc, Refusal) else 0
        print(f"gh-public: refusal={kind} argument-position={position}", file=sys.stderr)
        print(
            f"usage: {spec.usage_script} --body-file <file> issue create|comment / pr create|comment|edit ... -R {PUBLIC_REPO}",
            file=sys.stderr,
        )
        return 2

    scan_code = _scan_body_and_fields(parsed)
    if scan_code != 0:
        return scan_code

    gh_cmd = resolve_gh_command(spec)
    if gh_cmd is None:
        gh_code = 127
    else:
        gh_run = subprocess.run([*gh_cmd, *_build_gh_argv(parsed)], stdin=subprocess.DEVNULL, check=False)
        gh_code = gh_run.returncode

    if gh_code != 0:
        print(
            f"gh-public: refusal=gh-failed exit={gh_code} "
            "(the scan passed and gh failed: the text may or may not be on GitHub, check before retrying)",
            file=sys.stderr,
        )
        return 4
    return 0


if __name__ == "__main__":
    sys.exit(main())

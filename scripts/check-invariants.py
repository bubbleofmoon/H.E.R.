#!/usr/bin/env python3
"""Check static Rust architectural invariants in non-test code under her/src.

Enforces:
1. mode-string-comparison: no == or != against raw mode strings outside her/src/mode.rs.
2. owner-qq-direct-read: no ad-hoc JSON indexing/get/pointer reads of "ownerQQ"
   outside her/src/config.rs, her/src/config_tx.rs, and her/src/settings/registry/access.rs.
3. memory-db-direct-open: no Connection::open* on memory.db outside her/src/memory.rs
   and her/src/backup.rs.

Run: python -I scripts/check-invariants.py [--root PATH]
"""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parent.parent

MODE_ALLOWLIST = frozenset({"her/src/mode.rs"})
OWNER_QQ_ALLOWLIST = frozenset({
    "her/src/config.rs",
    "her/src/config_tx.rs",
    "her/src/settings/registry/access.rs",
})
MEMORY_DB_OPEN_ALLOWLIST = frozenset({
    "her/src/memory.rs",
    "her/src/backup.rs",
})

MODE_EQ_RE = re.compile(
    r'(?:==|!=)\s*"(?:chat|reserved|reserved2|closed-agent)"'
    r'|"(?:chat|reserved|reserved2|closed-agent)"\s*(?:==|!=)'
)
OWNER_QQ_READ_RE = re.compile(
    r'(?:\.get\(\s*"ownerQQ"\s*\)|\[\s*"ownerQQ"\s*\]|\.pointer\(\s*"/ownerQQ"\s*\))'
)
CONN_OPEN_RE = re.compile(r"\bConnection::open\w*\s*\(")
MEMORY_DB_CTX_RE = re.compile(r"memory\.db|RuntimeArea::Memory|\bmemory_db_path\b")
CFG_TEST_RE = re.compile(r"#\[\s*cfg\s*\(\s*(?:test|all\([^)]*\btest\b[^)]*\))\s*\)\s*\]")
_ITEM_OR_STMT_START_RE = re.compile(
    r"(?:(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+|extern\s+(?:\"[^\"]*\"\s+)?|default\s+)*"
    r"(?:fn|struct|enum|trait|impl|mod|type|use|const|static|macro_rules\s*!)\b)"
    r"|\b(?:let|if|match|for|while|loop)\b|\{"
)


def is_test_file(rel_posix: str) -> bool:
    """Return True if a Rust source path is a dedicated test file or inside tests/."""
    return (
        rel_posix.endswith("_tests.rs")
        or rel_posix.endswith("/tests.rs")
        or "/tests/" in rel_posix
    )


def _match_raw_string(text: str, pos: int) -> int | None:
    """If text[pos:] begins a Rust raw string (r#*"..."#* or br#*"..."#*), return end index."""
    n = len(text)
    i = pos
    if i < n and text[i] == "b":
        i += 1
    if i >= n or text[i] != "r":
        return None
    i += 1
    hashes = 0
    while i < n and text[i] == "#":
        hashes += 1
        i += 1
    if i >= n or text[i] != '"':
        return None
    i += 1
    closing = '"' + ("#" * hashes)
    end = text.find(closing, i)
    if end == -1:
        return n
    return end + len(closing)


def _match_string_literal(text: str, pos: int) -> int | None:
    """If text[pos:] begins a Rust string or byte string literal, return end index after closing quote."""
    n = len(text)
    i = pos
    if i < n and text[i] == "b":
        i += 1
    if i >= n or text[i] != '"':
        return None
    i += 1
    while i < n:
        if text[i] == "\\":
            i += 2
        elif text[i] == '"':
            return i + 1
        else:
            i += 1
    return n


def _match_char_literal(text: str, pos: int) -> int | None:
    """If text[pos:] begins a Rust char/byte literal ('a', '\\'', '}', b'{', '\\u{7b}'), return end index."""
    n = len(text)
    i = pos
    if i < n and text[i] == "b":
        i += 1
    if i >= n or text[i] != "'":
        return None
    j = i + 1
    if j >= n:
        return None
    if text[j] == "\\":
        j += 1
        if j >= n or text[j] == "\n":
            return None
        # Consume the escaped character unconditionally (handles '\'' and '\\') before scanning for closing '.
        escaped = text[j]
        j += 1
        if j < n and text[j] == "'":
            return j + 1
        if escaped in ("x", "u"):
            limit = min(n, j + 12)
            while j < limit and text[j] not in ("'", "\n"):
                j += 1
            if j < n and text[j] == "'":
                return j + 1
        return None
    if j + 1 < n and text[j] not in ("'", "\n") and text[j + 1] == "'":
        return j + 2
    return None


def strip_comments_preserving_lines(text: str) -> str:
    """Replace Rust // and /* ... */ comments with spaces while keeping newlines and literals intact."""
    n = len(text)
    out: list[str] = []
    i = 0
    while i < n:
        ch = text[i]
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            out.extend((" ", " "))
            i += 2
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    out.extend((" ", " "))
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    out.extend((" ", " "))
                    i += 2
                elif text[i] == "\n":
                    out.append("\n")
                    i += 1
                else:
                    out.append(" ")
                    i += 1
            continue
        if ch in ("r", "b"):
            raw_end = _match_raw_string(text, i)
            if raw_end is not None:
                out.append(text[i:raw_end])
                i = raw_end
                continue
        if ch in ("'", "b"):
            char_end = _match_char_literal(text, i)
            if char_end is not None:
                out.append(text[i:char_end])
                i = char_end
                continue
        if ch == '"' or (ch == "b" and i + 1 < n and text[i + 1] == '"'):
            str_end = _match_string_literal(text, i)
            assert str_end is not None
            out.append(text[i:str_end])
            i = str_end
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _skip_leading_attrs_and_ws(text: str, pos: int) -> int:
    """Skip whitespace and stacked #[...] outer attributes before a cfg(test)-annotated construct."""
    n = len(text)
    i = pos
    while i < n:
        if text[i].isspace():
            i += 1
            continue
        if text[i] == "#" and i + 1 < n and text[i + 1] == "[":
            depth = 0
            while i < n:
                if text[i] in ("r", "b"):
                    raw_end = _match_raw_string(text, i)
                    if raw_end is not None:
                        i = raw_end
                        continue
                if text[i] in ("'", "b"):
                    char_end = _match_char_literal(text, i)
                    if char_end is not None:
                        i = char_end
                        continue
                if text[i] == '"' or (text[i] == "b" and i + 1 < n and text[i + 1] == '"'):
                    str_end = _match_string_literal(text, i)
                    assert str_end is not None
                    i = str_end
                    continue
                if text[i] == "[":
                    depth += 1
                elif text[i] == "]":
                    depth -= 1
                    if depth == 0:
                        i += 1
                        break
                i += 1
            continue
        break
    return i


def _skip_cfg_test_item(text: str, pos: int) -> int:
    """Given index right after `#[cfg(test)]`, advance past only that annotated item/field/param."""
    n = len(text)
    i = _skip_leading_attrs_and_ws(text, pos)
    is_item_or_stmt = bool(_ITEM_OR_STMT_START_RE.match(text, i))
    brace_depth = 0
    paren_bracket_depth = 0
    angle_depth = 0
    saw_brace = False
    while i < n:
        ch = text[i]
        if ch in ("r", "b"):
            raw_end = _match_raw_string(text, i)
            if raw_end is not None:
                i = raw_end
                continue
        if ch in ("'", "b"):
            char_end = _match_char_literal(text, i)
            if char_end is not None:
                i = char_end
                continue
        if ch == '"' or (ch == "b" and i + 1 < n and text[i + 1] == '"'):
            str_end = _match_string_literal(text, i)
            assert str_end is not None
            i = str_end
            continue
        # Multi-char operators that contain '<' or '>' are never generic delimiters.
        if i + 1 < n and text[i : i + 2] in ("->", "=>", "<<", ">>", "<=", ">=", "<-"):
            if text[i : i + 2] == "=>" and paren_bracket_depth == 0 and brace_depth == 0:
                angle_depth = 0
            i += 2
            continue
        if ch == "<" and not saw_brace:
            angle_depth += 1
        elif ch == ">" and not saw_brace and angle_depth > 0:
            angle_depth -= 1
        elif ch in ("(", "["):
            paren_bracket_depth += 1
        elif ch in (")", "]"):
            if paren_bracket_depth > 0:
                paren_bracket_depth -= 1
            else:
                # Hit enclosing ')' or ']' at depth 0 (e.g., last #[cfg(test)] fn param): preserve delimiter.
                return i
        elif ch == "{":
            brace_depth += 1
            saw_brace = True
            angle_depth = 0
        elif ch == "}":
            if brace_depth > 0:
                brace_depth -= 1
                if saw_brace and brace_depth == 0:
                    return i + 1
            else:
                # Hit enclosing '}' at depth 0 (e.g., last #[cfg(test)] enum variant/struct field): preserve '}'.
                return i
        elif (
            ch == ","
            and not is_item_or_stmt
            and not saw_brace
            and brace_depth == 0
            and paren_bracket_depth == 0
            and angle_depth == 0
        ):
            return i + 1
        elif ch == ";" and not saw_brace and brace_depth == 0 and paren_bracket_depth == 0:
            return i + 1
        i += 1
    return n


def _cfg_test_attribute_spans(uncommented: str) -> list[tuple[int, int]]:
    """Return `(start, end)` spans of top-level `#[cfg(test)]` attributes outside string/char literals."""
    spans: list[tuple[int, int]] = []
    n = len(uncommented)
    i = 0
    while i < n:
        ch = uncommented[i]
        if ch in ("r", "b"):
            raw_end = _match_raw_string(uncommented, i)
            if raw_end is not None:
                i = raw_end
                continue
        if ch in ("'", "b"):
            char_end = _match_char_literal(uncommented, i)
            if char_end is not None:
                i = char_end
                continue
        if ch == '"' or (ch == "b" and i + 1 < n and uncommented[i + 1] == '"'):
            str_end = _match_string_literal(uncommented, i)
            assert str_end is not None
            i = str_end
            continue
        if ch == "#":
            m = CFG_TEST_RE.match(uncommented, i)
            if m:
                spans.append((m.start(), m.end()))
                i = m.end()
                continue
        i += 1
    return spans


def extract_non_test_lines(text: str) -> list[tuple[int, str]]:
    """Return `(line_no, code_line)` pairs for non-test, uncommented Rust source."""
    uncommented = strip_comments_preserving_lines(text)
    chunks: list[str] = []
    pos = 0
    for attr_start, attr_end in _cfg_test_attribute_spans(uncommented):
        if attr_start < pos:
            continue
        chunks.append(uncommented[pos:attr_start])
        end = _skip_cfg_test_item(uncommented, attr_end)
        skipped = uncommented[attr_start:end]
        # Replace skipped item with newlines only so 1-based line numbers remain exact.
        chunks.append("\n" * skipped.count("\n"))
        pos = end
    chunks.append(uncommented[pos:])
    filtered = "".join(chunks)
    return [(idx, line) for idx, line in enumerate(filtered.splitlines(), 1)]


def scan_repository(root: Path = ROOT) -> list[str]:
    """Scan non-test Rust files under root/her/src and return formatted invariant findings."""
    src_root = root / "her" / "src"
    if not src_root.is_dir():
        return []
    findings: list[str] = []
    for path in sorted(src_root.rglob("*.rs")):
        if not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if is_test_file(rel):
            continue
        lines = extract_non_test_lines(path.read_text(encoding="utf-8", errors="replace"))
        for idx, (lineno, line) in enumerate(lines):
            if rel not in MODE_ALLOWLIST and MODE_EQ_RE.search(line):
                findings.append(
                    f"{rel}:{lineno}: mode-string-comparison: raw mode string comparison belongs in her/src/mode.rs"
                )
            if rel not in OWNER_QQ_ALLOWLIST and OWNER_QQ_READ_RE.search(line):
                findings.append(
                    f"{rel}:{lineno}: owner-qq-direct-read: read ownerQQ via config::owner_id / config_tx / settings registry"
                )
            if rel not in MEMORY_DB_OPEN_ALLOWLIST and CONN_OPEN_RE.search(line):
                window = "\n".join(wline for _, wline in lines[max(0, idx - 12) : min(len(lines), idx + 7)])
                if MEMORY_DB_CTX_RE.search(window):
                    findings.append(
                        f"{rel}:{lineno}: memory-db-direct-open: open memory.db only via her/src/memory.rs or her/src/backup.rs"
                    )
    return findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Scan her/src for static architectural invariant violations.")
    parser.add_argument("--root", type=Path, default=ROOT, help="Repository root directory")
    args = parser.parse_args(argv)

    findings = scan_repository(args.root.resolve())
    for finding in findings:
        print(finding)
    print(f"Invariant scan: {len(findings)} findings")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())

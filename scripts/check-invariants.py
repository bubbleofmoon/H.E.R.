#!/usr/bin/env python3
"""Check static Rust architectural invariants and panic/unsafe ratchet in non-test code.

Enforces:
1. mode-string-comparison: no == or != against raw mode strings outside her/src/mode.rs.
2. owner-qq-direct-read: no ad-hoc JSON indexing/get/pointer reads of "ownerQQ"
   outside her/src/config.rs, her/src/config_tx.rs, and her/src/settings/registry/access.rs.
3. memory-db-direct-open: no Connection::open* on memory.db outside her/src/memory.rs
   and her/src/backup.rs.
4. evolution-db-direct-open: no Connection::open* on evolution.db / evolution_db_path
   outside her/src/evolution_store.rs and her/src/backup.rs.
5. inbound-db-direct-open: no Connection::open* or open_sqlite_read_only on inbound.db
   outside her/src/inbound.rs, her/src/backup.rs, and her/src/eval/dream_rsi.rs.
6. conversations-db-direct-open: no Connection::open* or open_sqlite_read_only on
   conversations.db outside her/src/harness/store.rs, her/src/turn_ledger.rs,
   her/src/backup.rs, her/src/restore.rs, her/src/report.rs, her/src/faithfulness.rs,
   her/src/faithfulness/model_fixture.rs, her/src/persona_suggestions.rs, and
   her/src/eval/dream_rsi.rs.
7. send-outbox-direct-path: no send-outbox.jsonl path literal in non-test her/src/
   outside her/src/send_outbox.rs.
8. no-reqwest-blocking: no reqwest::blocking in non-test Rust sources under
   her/src, her-memory/src, and her-voice/src.
9. no-upward-console-import: no console::, console_agent, console_reply, or
   console_voice references in lower-layer modules (briefing, faithfulness, eval,
   runtime, voice_delivery, wake_snapshot, reply_timing).
10. no-regression-gate-caller-cycle: no persona_suggestions, playbook, or hand_skills
    module references in non-test code under her/src/regression_gate/.
11. shrinking per-file ratchet (scripts/invariants-ratchet.json) across her/src,
    her-memory/src, and her-voice/src for non-test `.unwrap()`, `.expect()`, and
    undocumented `unsafe {` blocks (blocks lacking a `SAFETY:` comment on the same
    line or within 5 preceding lines).

Path-tracking scope for DB direct-open checks:
- Exact straight-line folding for same-scope `let` bindings followed solely by
  literal `push`/`set_file_name`/`set_extension` mutations with no braces between
  binding and `Connection::open*`.
- Conservative bounded deduplicated fallback across branches, matches, closures,
  macros, non-literal helpers, and shadowing (capped literal stem/extension
  combinations; prefers rare conservative flags over false negatives).

Run: python -I scripts/check-invariants.py [--root PATH] [--update-ratchet]
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path, PurePosixPath
import re
import sys
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
RUST_SCAN_ROOTS = ("her/src", "her-memory/src", "her-voice/src")
RATCHET_REL = "scripts/invariants-ratchet.json"
RATCHET_METRICS = ("unwrap", "expect", "undocumented_unsafe")
SAFETY_LOOKBACK_LINES = 5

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
EVOLUTION_DB_OPEN_ALLOWLIST = frozenset({
    "her/src/evolution_store.rs",
    "her/src/backup.rs",
})
INBOUND_DB_OPEN_ALLOWLIST = frozenset({
    "her/src/inbound.rs",
    "her/src/backup.rs",
    "her/src/eval/dream_rsi.rs",
})
CONVERSATIONS_DB_OPEN_ALLOWLIST = frozenset({
    "her/src/harness/store.rs",
    "her/src/turn_ledger.rs",
    "her/src/backup.rs",
    "her/src/restore.rs",
    "her/src/report.rs",
    "her/src/faithfulness.rs",
    "her/src/faithfulness/model_fixture.rs",
    "her/src/persona_suggestions.rs",
    "her/src/eval/dream_rsi.rs",
})
SEND_OUTBOX_ALLOWLIST = frozenset({
    "her/src/send_outbox.rs",
})
UPWARD_CONSOLE_RESTRICTED_FILES = frozenset({
    "her/src/briefing.rs",
    "her/src/faithfulness.rs",
    "her/src/runtime.rs",
    "her/src/voice_delivery.rs",
    "her/src/wake_snapshot.rs",
    "her/src/reply_timing.rs",
})
UPWARD_CONSOLE_RESTRICTED_PREFIX = "her/src/eval/"
REGRESSION_GATE_PREFIX = "her/src/regression_gate/"

MODE_STRING = r'"(?:chatonly|chat|mimic|reserved2|simulation|reserved|closed-agent)"'
MODE_EQ_RE = re.compile(rf'(?:==|!=)\s*{MODE_STRING}|{MODE_STRING}\s*(?:==|!=)')
OWNER_QQ_READ_RE = re.compile(
    r'(?:\.get\(\s*"ownerQQ"\s*\)|\[\s*"ownerQQ"\s*\]|\.pointer\(\s*"/ownerQQ"\s*\))'
)
CONN_OPEN_RE = re.compile(r"\b(?:Connection\s*::\s*open\w*|open_sqlite_read_only)\s*\(")
MEMORY_DB_CTX_RE = re.compile(r"memory\.db|RuntimeArea::Memory|\bmemory_db_path\b")
EVOLUTION_DB_CTX_RE = re.compile(r"evolution\.db|\bevolution_db_path\b")
INBOUND_DB_CTX_RE = re.compile(r"inbound\.db")
CONVERSATIONS_DB_CTX_RE = re.compile(r"conversations\.db|\b(?:crate::harness::)?store::DB\b")
SEND_OUTBOX_LITERAL_RE = re.compile(r'send-outbox\.jsonl"')
DB_CONST_RE = re.compile(
    r'\bconst\s+([A-Z][A-Z0-9_]*)\s*:\s*[^=]+=\s*"[^"]*(memory\.db|evolution\.db|inbound\.db|conversations\.db)"'
)
STORE_DB_USE_RE = re.compile(
    r"\buse\s+crate::harness::store::(?:\{([^}]*)\}|(DB(?:\s+as\s+[A-Za-z_][A-Za-z0-9_]*)?))\s*;"
)
_ITEM_FN_HEADER_RE = re.compile(
    r"(?:^|\n)[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+)*fn\s+[A-Za-z_][A-Za-z0-9_]*"
)
_LET_BINDING_START_RE = re.compile(
    r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)"
)
_LET_TUPLE_START_RE = re.compile(
    r"\blet\s+\(([^()]+)\)"
)
_ASSIGN_RE = re.compile(
    r"(?<![=!<>])\b([A-Za-z_][A-Za-z0-9_]*)\s*=(?![=>])"
)
_PATH_MUT_RE = re.compile(
    r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\.\s*(push|set_file_name|set_extension)\s*\("
)
_WITH_EXT_RE = re.compile(r"\.\s*with_extension\s*\(")
_IDENT_RE = re.compile(r"\b([A-Za-z_][A-Za-z0-9_]*)\b")
_RAW_EVIDENCE_TOKEN_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*")
_SIMPLE_INIT_RE = re.compile(
    r"^\s*(?:&\s*)?"
    r"(?:(?:std::path::)?(?:PathBuf::from|Path::new)\s*\(\s*(?:(?:b?r#*\"[^\"]*\"#*|b?\"(?:\\.|[^\"\\])*\")\s*)?\)"
    r"|[A-Za-z_][A-Za-z0-9_]*(?:\s*\.\s*to_path_buf\s*\(\s*\))?)"
    r"(?:\s*\.\s*(?:join\s*\(\s*(?:b?r#*\"[^\"]*\"#*|b?\"(?:\\.|[^\"\\])*\")\s*\)"
    r"|to_path_buf\s*\(\s*\)|clone\s*\(\s*\)|as_path\s*\(\s*\)|to_owned\s*\(\s*\)))*"
    r"\s*$"
)
_MAX_FALLBACK_STEMS = 64
_MAX_FALLBACK_EXTS = 16
_MAX_EXT_STRIP_STEPS = 3


def _find_call_args_end(text: str, open_paren_idx: int) -> int:
    depth = 0
    i = open_paren_idx
    n = len(text)
    while i < n:
        lit_end = _match_any_literal(text, i)
        if lit_end is not None:
            i = lit_end
            continue
        if text[i] == "(":
            depth += 1
        elif text[i] == ")":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return min(n, open_paren_idx + 240)


def _collect_store_db_aliases(text: str) -> set[str]:
    aliases: set[str] = set()
    for m in STORE_DB_USE_RE.finditer(text):
        spec = m.group(1) if m.group(1) is not None else m.group(2)
        for item in spec.split(","):
            entry = item.strip()
            am = re.fullmatch(r"DB(?:\s+as\s+([A-Za-z_][A-Za-z0-9_]*))?", entry)
            if am:
                aliases.add(am.group(1) or "DB")
    return aliases


def _find_stmt_end(text: str, start: int, *, stop_at_arm: bool = False) -> int:
    i = start
    n = len(text)
    depth = 0
    while i < n:
        lit_end = _match_any_literal(text, i)
        if lit_end is not None:
            i = lit_end
            continue
        ch = text[i]
        if ch in "({[":
            depth += 1
        elif ch in ")}]":
            if stop_at_arm and ch == "}" and depth == 0:
                return i
            depth = max(0, depth - 1)
        elif depth == 0 and (ch == ";" or (stop_at_arm and ch == ",")):
            return i
        i += 1
    return n


def _find_let_eq(masked: str, start: int) -> int | None:
    """Linear-time scan past optional `: Type` annotation to top-level `=`; None if absent."""
    n = len(masked)
    i = start
    while i < n and masked[i].isspace():
        i += 1
    if i >= n:
        return None
    if masked[i] == ":":
        i += 1
        depth = 0
        while i < n:
            ch = masked[i]
            if ch in "([{<":
                depth += 1
            elif ch in ")]}>":
                depth = max(0, depth - 1)
            elif depth == 0:
                if ch == "=":
                    return i if (i + 1 >= n or masked[i + 1] not in ("=", ">")) else None
                if ch == ";":
                    return None
            i += 1
        return None
    if masked[i] == "=" and (i + 1 >= n or masked[i + 1] not in ("=", ">")):
        return i
    return None


class _VarEvent(NamedTuple):
    pos: int
    end_pos: int
    kind: str  # "let" | "let_tuple" | "assign" | "mut"
    name: str
    method: str
    raw: str
    masked: str
    conditional_let: bool = False


def _rust_set_extension(path: PurePosixPath, ext: str) -> PurePosixPath | None:
    name = path.name
    if not name or name in (".", ".."):
        return path
    if "/" in ext:
        return None
    dot = name.rfind(".")
    stem = name[:dot] if dot > 0 else name
    new_name = stem if not ext else f"{stem}.{ext}"
    try:
        return path.with_name(new_name)
    except ValueError:
        return None


def _decode_string_token(token: str) -> str | None:
    first_q = token.find('"')
    last_q = token.rfind('"')
    if first_q == -1 or last_q <= first_q:
        return None
    return token[first_q + 1 : last_q]


def _extract_string_literals(raw: str) -> list[str]:
    lits: list[str] = []
    i = 0
    n = len(raw)
    while i < n:
        lit_end = _match_any_literal(raw, i)
        if lit_end is not None:
            decoded = _decode_string_token(raw[i:lit_end])
            if decoded is not None:
                lits.append(decoded)
            i = lit_end
            continue
        i += 1
    return lits


def _extract_evidence_tokens(raw: str, masked: str) -> set[str]:
    """Extract deduplicated string literals and identifier/qualified-path tokens (avoids nested-slice bloat)."""
    out: set[str] = {f'"{lit}"' for lit in _extract_string_literals(raw)}
    out.update(_RAW_EVIDENCE_TOKEN_RE.findall(masked))
    return out


def _is_single_string_arg(raw: str) -> str | None:
    if len(raw) < 2 or raw[0] != "(" or raw[-1] != ")":
        return None
    inner = raw[1:-1].strip()
    if not inner:
        return None
    lit_end = _match_any_literal(inner, 0)
    if lit_end != len(inner):
        return None
    return _decode_string_token(inner)


def _brace_depths(masked: str) -> tuple[list[int], list[int]]:
    n = len(masked)
    depths: list[int] = [0] * (n + 1)
    d = 0
    for idx, ch in enumerate(masked):
        depths[idx] = d
        if ch == "{":
            d += 1
        elif ch == "}":
            d = max(0, d - 1)
    depths[n] = d
    suffix_min: list[int] = [0] * (n + 1)
    suffix_min[n] = d
    for idx in range(n - 1, -1, -1):
        suffix_min[idx] = depths[idx] if depths[idx] < suffix_min[idx + 1] else suffix_min[idx + 1]
    return depths, suffix_min


def _same_scope_to_call(pos: int, depths: list[int], suffix_min: list[int]) -> bool:
    call_depth = depths[-1]
    return depths[pos] == call_depth and suffix_min[pos] >= call_depth


def _preceded_by_cond_kw(masked: str, pos: int) -> bool:
    i = pos - 1
    while i >= 0 and masked[i].isspace():
        i -= 1
    if i < 0:
        return False
    end = i + 1
    while i >= 0 and (masked[i].isalnum() or masked[i] == "_"):
        i -= 1
    return masked[i + 1 : end] in ("if", "while")


def _changes_file_name(seg: str) -> bool:
    return PurePosixPath(seg) != PurePosixPath(".")


def _loop_end_per_pos(masked: str) -> list[int]:
    """Return outermost enclosing loop close-brace index (or len(masked) if unclosed) per index, else -1."""
    n = len(masked)
    out = [-1] * (n + 1)
    # Unified delimiter stack: (delim_ch, open_idx, is_loop_body, saved_pending_mode)
    # pending_mode: None | "for_wait_in" | "while_wait_eq" | "ready"
    stack: list[tuple[str, int, bool, str | None]] = []
    pending_mode: str | None = None
    prev_sig = ""
    prev_word = ""
    i = 0
    while i < n:
        ch = masked[i]
        if ch.isspace():
            i += 1
            continue
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (masked[j].isalnum() or masked[j] == "_"):
                j += 1
            word = masked[i:j]
            k = j
            while k < n and masked[k].isspace():
                k += 1
            next_ch = masked[k] if k < n else ""
            if pending_mode == "for_wait_in" and word == "in":
                pending_mode = "ready"
            elif word in ("for", "while", "loop"):
                at_stmt_start = (
                    prev_sig in ("", ";", "{", "}", "=", "=>", "|", "(", "[", ",", "!", ":")
                    or prev_word in ("else", "return", "break", "async", "unsafe", "move")
                )
                is_hrtb = word == "for" and next_ch == "<"
                if at_stmt_start and not is_hrtb:
                    if word == "loop":
                        pending_mode = "ready"
                    elif word == "for":
                        pending_mode = "for_wait_in"
                    else:
                        is_while_let = (
                            masked[k : k + 3] == "let"
                            and (k + 3 >= n or not (masked[k + 3].isalnum() or masked[k + 3] == "_"))
                        )
                        pending_mode = "while_wait_eq" if is_while_let else "ready"
            prev_word = word
            prev_sig = word[-1]
            i = j
            continue
        if i + 1 < n and masked[i : i + 2] == "=>":
            prev_sig = "=>"
            prev_word = ""
            i += 2
            continue
        if ch in ("(", "["):
            stack.append((ch, i, False, pending_mode))
            pending_mode = None
        elif ch in (")", "]"):
            expected = "(" if ch == ")" else "["
            if stack and stack[-1][0] == expected:
                _, _, _, pending_mode = stack.pop()
        elif ch == ";":
            pending_mode = None
        elif ch == "=" and pending_mode == "while_wait_eq":
            if (i == 0 or masked[i - 1] not in ("=", "!", "<", ">")) and (i + 1 >= n or masked[i + 1] not in ("=", ">")):
                pending_mode = "ready"
        elif ch == "{":
            is_loop_body = pending_mode == "ready"
            stack.append(("{", i, is_loop_body, None if is_loop_body else pending_mode))
            pending_mode = None
        elif ch == "}":
            if stack and stack[-1][0] == "{":
                _, open_idx, is_loop, pending_mode = stack.pop()
                if is_loop:
                    for k in range(open_idx, i + 1):
                        if out[k] == -1 or i + 1 > out[k]:
                            out[k] = i + 1
        prev_sig = ch
        prev_word = ""
        i += 1
    for delim, open_idx, is_loop, _ in stack:
        if delim == "{" and is_loop:
            for k in range(open_idx, n + 1):
                out[k] = n
    return out


def _is_standalone_stmt(prefix_masked: str, ev: _VarEvent) -> bool:
    before = prefix_masked[: ev.pos].rstrip()
    if before and before[-1] not in (";", "{", "}"):
        return False
    after = prefix_masked[ev.end_pos :].lstrip()
    return after.startswith(";")


def _eval_straight_line(fwd: list[_VarEvent]) -> set[str] | None:
    """Fold a straight-line same-scope `let` + literal mutations; return None to fall back."""
    if not _SIMPLE_INIT_RE.match(fwd[0].raw):
        return None
    init_lits = _extract_string_literals(fwd[0].raw)
    if init_lits:
        cur = PurePosixPath(init_lits[0])
        for seg in init_lits[1:]:
            cur = cur / seg
        has_concrete_base = any(_changes_file_name(seg) for seg in init_lits)
        keep_init_raw = not has_concrete_base
    else:
        cur = PurePosixPath("_")
        keep_init_raw = True
        has_concrete_base = False
    for ev in fwd[1:]:
        arg = _is_single_string_arg(ev.raw)
        if arg is None:
            return None
        try:
            if ev.method == "push":
                cur = cur / arg
                if _changes_file_name(arg):
                    has_concrete_base = True
            elif ev.method == "set_file_name":
                if not arg or arg in (".", ".."):
                    return None
                cur = cur.parent / arg
                keep_init_raw = False
                has_concrete_base = True
            elif ev.method == "set_extension":
                if not has_concrete_base:
                    return None
                updated = _rust_set_extension(cur, arg)
                if updated is None:
                    return None
                cur = updated
            else:
                return None
        except ValueError:
            return None
    result = {f'"{cur.as_posix()}"'}
    if keep_init_raw:
        result.update(_extract_evidence_tokens(fwd[0].raw, fwd[0].masked))
    return result


def _pool_conservative_fallback(all_events: list[_VarEvent], args_raw: str, args_masked: str) -> set[str]:
    """Emit deduplicated token evidence plus bounded pooled stem x extension combinations."""
    out: set[str] = set(_extract_evidence_tokens(args_raw, args_masked))
    stems: list[str] = []
    seen_stems: set[str] = set()
    exts: list[str] = []
    seen_exts: set[str] = set()

    def add_stem(lit: str) -> None:
        if lit not in seen_stems and len(stems) < _MAX_FALLBACK_STEMS:
            seen_stems.add(lit)
            stems.append(lit)

    def add_ext(lit: str) -> None:
        if lit not in seen_exts and len(exts) < _MAX_FALLBACK_EXTS:
            seen_exts.add(lit)
            exts.append(lit)

    ext_arg_idents: set[str] = set()

    def scan_with_ext(raw_s: str, mask_s: str) -> None:
        for wm in _WITH_EXT_RE.finditer(mask_s):
            open_idx = wm.end() - 1
            end_idx = _find_call_args_end(raw_s, open_idx)
            ext_arg_idents.update(_IDENT_RE.findall(mask_s[open_idx:end_idx]))
            for lit in _extract_string_literals(raw_s[open_idx:end_idx]):
                add_ext(lit)

    scan_with_ext(args_raw, args_masked)
    for lit in _extract_string_literals(args_raw):
        add_stem(lit)

    for ev in all_events:
        if ev.kind == "mut" and ev.method == "set_extension":
            ext_arg_idents.update(_IDENT_RE.findall(ev.masked))
        else:
            scan_with_ext(ev.raw, ev.masked)

    for ev in all_events:
        out.update(_extract_evidence_tokens(ev.raw, ev.masked))
        lits = _extract_string_literals(ev.raw)
        if ev.kind == "mut" and ev.method == "set_extension":
            for lit in lits:
                add_ext(lit)
        else:
            for lit in lits:
                add_stem(lit)
            if ev.kind in ("let", "assign", "let_tuple") and ev.name in ext_arg_idents:
                for lit in lits:
                    add_ext(lit)

    # If any empty extension (`set_extension("")`) was seen, also add iteratively stripped stems.
    if "" in seen_exts:
        for stem in list(stems):
            cur = PurePosixPath(stem)
            for _ in range(_MAX_EXT_STRIP_STEPS):
                stripped = _rust_set_extension(cur, "")
                if stripped is None or stripped == cur:
                    break
                cur = stripped
                text = cur.as_posix()
                out.add(f'"{text}"')
                add_stem(text)

    for stem in stems:
        base = PurePosixPath(stem)
        for ext in exts:
            updated = _rust_set_extension(base, ext)
            if updated is not None:
                out.add(f'"{updated.as_posix()}"')
    return out


def _scoped_db_context(
    non_test_code: str, masked_code: str, call_start: int, open_paren_idx: int
) -> str:
    """Return call arguments plus transitively referenced local path bindings and mutations."""
    args_end = _find_call_args_end(non_test_code, open_paren_idx)
    args_text = non_test_code[open_paren_idx:args_end]
    masked_args = masked_code[open_paren_idx:args_end]

    line_start = call_start
    newlines = 0
    while line_start > 0 and newlines < 40:
        line_start -= 1
        if masked_code[line_start] == "\n":
            newlines += 1
    masked_prefix = masked_code[line_start:call_start]
    trim = 0
    last_fn = -1
    for fm in _ITEM_FN_HEADER_RE.finditer(masked_prefix):
        last_fn = fm.start()
    if last_fn != -1:
        trim = last_fn
    else:
        last_close = masked_prefix.rfind("\n}")
        if last_close != -1:
            trim = last_close + 2
    scope_start = line_start + trim
    prefix_raw = non_test_code[scope_start:call_start]
    prefix_masked = masked_code[scope_start:call_start]
    depths, suffix_min = _brace_depths(prefix_masked)
    loop_ends = _loop_end_per_pos(prefix_masked)

    events: list[_VarEvent] = []
    let_eq_positions: set[int] = set()
    for lm in _LET_BINDING_START_RE.finditer(prefix_masked):
        eq_pos = _find_let_eq(prefix_masked, lm.end())
        if eq_pos is None:
            continue
        let_eq_positions.add(eq_pos)
        rhs_start = eq_pos + 1
        rhs_end = _find_stmt_end(prefix_raw, rhs_start)
        if rhs_end >= len(prefix_raw):
            continue
        is_cond = _preceded_by_cond_kw(prefix_masked, lm.start())
        events.append(
            _VarEvent(lm.start(), rhs_end, "let", lm.group(1), "", prefix_raw[rhs_start:rhs_end], prefix_masked[rhs_start:rhs_end], is_cond)
        )
    for tm in _LET_TUPLE_START_RE.finditer(prefix_masked):
        eq_pos = _find_let_eq(prefix_masked, tm.end())
        if eq_pos is None:
            continue
        let_eq_positions.add(eq_pos)
        rhs_start = eq_pos + 1
        rhs_end = _find_stmt_end(prefix_raw, rhs_start)
        if rhs_end >= len(prefix_raw):
            continue
        is_cond = _preceded_by_cond_kw(prefix_masked, tm.start())
        raw_rhs = prefix_raw[rhs_start:rhs_end]
        mask_rhs = prefix_masked[rhs_start:rhs_end]
        for name in _IDENT_RE.findall(tm.group(1)):
            if name != "_":
                events.append(_VarEvent(tm.start(), rhs_end, "let_tuple", name, "", raw_rhs, mask_rhs, is_cond))
    for am in _ASSIGN_RE.finditer(prefix_masked):
        if (am.end() - 1) in let_eq_positions:
            continue
        rhs_start = am.end()
        rhs_end = _find_stmt_end(prefix_raw, rhs_start, stop_at_arm=True)
        if rhs_end >= len(prefix_raw):
            continue
        events.append(
            _VarEvent(am.start(), rhs_end, "assign", am.group(1), "", prefix_raw[rhs_start:rhs_end], prefix_masked[rhs_start:rhs_end])
        )
    for pm in _PATH_MUT_RE.finditer(prefix_masked):
        open_idx = pm.end() - 1
        end_idx = _find_call_args_end(prefix_raw, open_idx)
        events.append(
            _VarEvent(pm.start(), end_idx, "mut", pm.group(1), pm.group(2), prefix_raw[open_idx:end_idx], prefix_masked[open_idx:end_idx])
        )
    events.sort(key=lambda item: item.pos, reverse=True)

    # Position-bounded fixed-point reverse dependency closure:
    # prevents later shadows/mutations from overwriting earlier reads while still
    # capturing inner mutations inside block initializers (`let q = { p.set_extension("db"); p };`).
    max_pos: dict[str, int] = {name: len(prefix_raw) for name in _IDENT_RE.findall(masked_args)}
    loop_extended: set[str] = set()
    selected: dict[int, _VarEvent] = {}
    ev_idents = [frozenset(_IDENT_RE.findall(ev.masked)) for ev in events]
    changed = True
    while changed:
        changed = False
        cur_max = dict(max_pos)
        cur_shadowed: dict[str, int] = {}
        for idx, ev in enumerate(events):
            limit = cur_max.get(ev.name)
            if limit is None or ev.pos >= limit:
                continue
            shadow_pos = cur_shadowed.get(ev.name)
            if ev.name not in loop_extended and shadow_pos is not None and ev.pos < shadow_pos:
                continue
            if idx not in selected:
                selected[idx] = ev
                refs = ev_idents[idx]
                in_loop_end = loop_ends[ev.pos]
                for ref in refs:
                    if ref == ev.name:
                        bound = ev.pos
                    elif in_loop_end != -1 and in_loop_end > ev.end_pos:
                        bound = in_loop_end
                        if ref not in loop_extended:
                            loop_extended.add(ref)
                            changed = True
                    else:
                        bound = ev.end_pos
                    if bound > max_pos.get(ref, -1):
                        max_pos[ref] = bound
                        changed = True
            else:
                refs = ev_idents[idx]
            if (
                ev.kind == "let"
                and not ev.conditional_let
                and ev.name not in refs
                and ev.name not in loop_extended
                and _same_scope_to_call(ev.pos, depths, suffix_min)
            ):
                prev_shadow = cur_shadowed.get(ev.name)
                if prev_shadow is None or ev.pos > prev_shadow:
                    cur_shadowed[ev.name] = ev.pos

    per_var_events: dict[str, list[_VarEvent]] = {}
    for ev in sorted(selected.values(), key=lambda item: item.pos):
        per_var_events.setdefault(ev.name, []).append(ev)

    out: set[str] = set()
    fallback_events: list[_VarEvent] = []
    for fwd in per_var_events.values():
        if not any(ev.kind == "mut" for ev in fwd):
            fallback_events.extend(fwd)
            continue
        if (
            len(fwd) >= 2
            and fwd[0].name not in loop_extended
            and fwd[0].kind == "let"
            and not fwd[0].conditional_let
            and all(ev.kind == "mut" and _is_standalone_stmt(prefix_masked, ev) for ev in fwd[1:])
            and _same_scope_to_call(fwd[0].pos, depths, suffix_min)
            and "{" not in prefix_masked[fwd[0].pos :]
            and "}" not in prefix_masked[fwd[0].pos :]
        ):
            folded = _eval_straight_line(fwd)
            if folded is not None:
                out.update(folded)
                continue
        fallback_events.extend(fwd)

    out.update(_pool_conservative_fallback(fallback_events, args_text, masked_args))
    return "\n".join([args_text, *sorted(out)])
REQWEST_BLOCKING_RE = re.compile(r"\breqwest\s*::\s*blocking\b")
UPWARD_CONSOLE_RE = re.compile(r"\b(?:console::|console_(?:agent|reply|voice)\b)")
REGRESSION_GATE_CYCLE_RE = re.compile(r"\b(?:persona_suggestions|playbook|hand_skills)\b")
UNWRAP_RE = re.compile(r"\.unwrap\s*\(")
EXPECT_RE = re.compile(r"\.expect\s*\(")
UNSAFE_BLOCK_RE = re.compile(r"\bunsafe\s*\{")
SAFETY_COMMENT_RE = re.compile(r"\bSAFETY:")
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


def _match_any_literal(text: str, pos: int) -> int | None:
    """If text[pos:] begins a Rust raw/normal/byte string or char literal, return end index."""
    ch = text[pos]
    at_prefix_boundary = pos == 0 or not (text[pos - 1].isalnum() or text[pos - 1] == "_")
    if at_prefix_boundary and ch in ("r", "b"):
        raw_end = _match_raw_string(text, pos)
        if raw_end is not None:
            return raw_end
    if ch == "'" or (at_prefix_boundary and ch == "b"):
        char_end = _match_char_literal(text, pos)
        if char_end is not None:
            return char_end
    if ch == '"' or (at_prefix_boundary and ch == "b" and pos + 1 < len(text) and text[pos + 1] == '"'):
        return _match_string_literal(text, pos)
    return None


def _split_code_and_comments(text: str) -> tuple[str, str]:
    """Split Rust source into `(code_only, comments_only)` while preserving 1-based line numbers."""
    n = len(text)
    code_out: list[str] = []
    comment_out: list[str] = []
    i = 0
    while i < n:
        ch = text[i]
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                code_out.append(" ")
                comment_out.append(text[i])
                i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            code_out.extend((" ", " "))
            comment_out.extend((" ", " "))
            i += 2
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    code_out.extend((" ", " "))
                    comment_out.extend((" ", " "))
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    code_out.extend((" ", " "))
                    comment_out.extend((" ", " "))
                    i += 2
                elif text[i] == "\n":
                    code_out.append("\n")
                    comment_out.append("\n")
                    i += 1
                else:
                    code_out.append(" ")
                    comment_out.append(text[i])
                    i += 1
            continue
        lit_end = _match_any_literal(text, i)
        if lit_end is not None:
            lit = text[i:lit_end]
            code_out.append(lit)
            comment_out.append("".join("\n" if c == "\n" else " " for c in lit))
            i = lit_end
            continue
        code_out.append(ch)
        comment_out.append("\n" if ch == "\n" else " ")
        i += 1
    return "".join(code_out), "".join(comment_out)


def strip_comments_preserving_lines(text: str) -> str:
    """Replace Rust // and /* ... */ comments with spaces while keeping newlines and literals intact."""
    code_only, _ = _split_code_and_comments(text)
    return code_only


def mask_literals_preserving_lines(text: str) -> str:
    """Replace Rust string, raw-string, and char literals with spaces while keeping newlines intact."""
    n = len(text)
    out: list[str] = []
    i = 0
    while i < n:
        lit_end = _match_any_literal(text, i)
        if lit_end is not None:
            out.append("".join("\n" if c == "\n" else " " for c in text[i:lit_end]))
            i = lit_end
            continue
        out.append(text[i])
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


def _strip_cfg_test_items(uncommented: str) -> str:
    """Remove #[cfg(test)] items while preserving exact 1-based line numbers."""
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
    return "".join(chunks)


def extract_non_test_lines(text: str) -> list[tuple[int, str]]:
    """Return `(line_no, code_line)` pairs for non-test, uncommented Rust source."""
    filtered = _strip_cfg_test_items(strip_comments_preserving_lines(text))
    return [(idx, line) for idx, line in enumerate(filtered.splitlines(), 1)]


def _iter_non_test_rust_files(root: Path) -> list[tuple[str, Path]]:
    """Return sorted `(rel_posix, path)` pairs for non-test Rust sources across workspace crates."""
    collected: list[tuple[str, Path]] = []
    for crate_src in RUST_SCAN_ROOTS:
        src_root = root / crate_src
        if not src_root.is_dir():
            continue
        for path in src_root.rglob("*.rs"):
            if not path.is_file():
                continue
            rel = path.relative_to(root).as_posix()
            if is_test_file(rel):
                continue
            collected.append((rel, path))
    collected.sort(key=lambda item: item[0])
    return collected


def _count_ratchet_from_masked(masked_code: str, comment_lines: list[str]) -> dict[str, list[int]]:
    """Return 1-based line numbers for each ratchet metric given pre-masked code and comments."""
    unwrap_lines = [masked_code.count("\n", 0, m.start()) + 1 for m in UNWRAP_RE.finditer(masked_code)]
    expect_lines = [masked_code.count("\n", 0, m.start()) + 1 for m in EXPECT_RE.finditer(masked_code)]
    undocumented_unsafe_lines: list[int] = []
    for m in UNSAFE_BLOCK_RE.finditer(masked_code):
        lineno = masked_code.count("\n", 0, m.start()) + 1
        start_idx = max(0, lineno - 1 - SAFETY_LOOKBACK_LINES)
        window = "\n".join(comment_lines[start_idx:lineno])
        if not SAFETY_COMMENT_RE.search(window):
            undocumented_unsafe_lines.append(lineno)

    return {
        "unwrap": unwrap_lines,
        "expect": expect_lines,
        "undocumented_unsafe": undocumented_unsafe_lines,
    }


def _collect_file_ratchet_lines(raw_text: str) -> dict[str, list[int]]:
    """Return 1-based line numbers for each ratchet metric in non-test Rust code."""
    code_only, comments_only = _split_code_and_comments(raw_text)
    non_test_code = _strip_cfg_test_items(code_only)
    masked = mask_literals_preserving_lines(non_test_code)
    return _count_ratchet_from_masked(masked, comments_only.splitlines())


def load_ratchet(root: Path) -> dict[str, dict[str, int]]:
    """Load per-file ratchet baselines under root; missing file defaults to empty baseline."""
    ratchet_path = root / RATCHET_REL
    if not ratchet_path.is_file():
        return {}
    raw = json.loads(ratchet_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{RATCHET_REL} must contain a JSON object")
    baseline: dict[str, dict[str, int]] = {}
    for rel, counts in raw.items():
        if not isinstance(rel, str) or not isinstance(counts, dict):
            raise ValueError(f"{RATCHET_REL}: invalid entry for {rel!r}")
        baseline[rel] = {metric: int(counts.get(metric, 0)) for metric in RATCHET_METRICS}
    return baseline


def write_ratchet(root: Path) -> Path:
    """Scan non-test Rust sources under root and write sorted non-zero ratchet counts."""
    entries: dict[str, dict[str, int]] = {}
    for rel, path in _iter_non_test_rust_files(root):
        raw_text = path.read_text(encoding="utf-8", errors="replace")
        metric_lines = _collect_file_ratchet_lines(raw_text)
        counts = {metric: len(metric_lines[metric]) for metric in RATCHET_METRICS}
        if any(counts[metric] > 0 for metric in RATCHET_METRICS):
            entries[rel] = counts
    ratchet_path = root / RATCHET_REL
    ratchet_path.parent.mkdir(parents=True, exist_ok=True)
    ratchet_path.write_text(json.dumps(entries, indent=2) + "\n", encoding="utf-8", newline="\n")
    return ratchet_path


def _is_upward_console_restricted(rel: str) -> bool:
    return rel in UPWARD_CONSOLE_RESTRICTED_FILES or rel.startswith(UPWARD_CONSOLE_RESTRICTED_PREFIX)


def scan_repository(root: Path = ROOT) -> list[str]:
    """Scan non-test Rust files under workspace crates and return invariant findings."""
    findings: list[str] = []
    baseline = load_ratchet(root)
    for rel, path in _iter_non_test_rust_files(root):
        raw_text = path.read_text(encoding="utf-8", errors="replace")
        code_only, comments_only = _split_code_and_comments(raw_text)
        non_test_code = _strip_cfg_test_items(code_only)
        masked_code = mask_literals_preserving_lines(non_test_code)
        masked_lines = [(idx, line) for idx, line in enumerate(masked_code.splitlines(), 1)]

        for lineno, line in masked_lines:
            if REQWEST_BLOCKING_RE.search(line):
                findings.append(
                    f"{rel}:{lineno}: no-reqwest-blocking: reqwest::blocking is banned in non-test sources; use async reqwest"
                )

        if rel.startswith("her/src/"):
            lines = [(idx, line) for idx, line in enumerate(non_test_code.splitlines(), 1)]
            db_consts: dict[str, str] = {}
            for cm in DB_CONST_RE.finditer(non_test_code):
                db_consts[cm.group(1)] = cm.group(2)
            for alias in _collect_store_db_aliases(masked_code):
                db_consts[alias] = "conversations.db"
            for idx, (lineno, line) in enumerate(lines):
                if rel not in MODE_ALLOWLIST and MODE_EQ_RE.search(line):
                    findings.append(
                        f"{rel}:{lineno}: mode-string-comparison: raw mode string comparison belongs in her/src/mode.rs"
                    )
                if rel not in OWNER_QQ_ALLOWLIST and OWNER_QQ_READ_RE.search(line):
                    findings.append(
                        f"{rel}:{lineno}: owner-qq-direct-read: read ownerQQ via config::owner_id / config_tx / settings registry"
                    )
                if rel not in SEND_OUTBOX_ALLOWLIST and SEND_OUTBOX_LITERAL_RE.search(line):
                    findings.append(
                        f"{rel}:{lineno}: send-outbox-direct-path: reference send-outbox.jsonl only via her/src/send_outbox.rs (ISOLATED_OUTBOX_FILE / send_outbox APIs)"
                    )

            for m in CONN_OPEN_RE.finditer(masked_code):
                lineno = masked_code.count("\n", 0, m.start()) + 1
                open_paren = m.end() - 1
                ctx = _scoped_db_context(non_test_code, masked_code, m.start(), open_paren)
                const_hits = {
                    db_name for ident, db_name in db_consts.items()
                    if re.search(rf"\b{re.escape(ident)}\b", ctx)
                }
                if rel not in MEMORY_DB_OPEN_ALLOWLIST and (MEMORY_DB_CTX_RE.search(ctx) or "memory.db" in const_hits):
                    findings.append(
                        f"{rel}:{lineno}: memory-db-direct-open: open memory.db only via her/src/memory.rs or her/src/backup.rs"
                    )
                if rel not in EVOLUTION_DB_OPEN_ALLOWLIST and (EVOLUTION_DB_CTX_RE.search(ctx) or "evolution.db" in const_hits):
                    findings.append(
                        f"{rel}:{lineno}: evolution-db-direct-open: open evolution.db only via her/src/evolution_store.rs or her/src/backup.rs"
                    )
                if rel not in INBOUND_DB_OPEN_ALLOWLIST and (INBOUND_DB_CTX_RE.search(ctx) or "inbound.db" in const_hits):
                    findings.append(
                        f"{rel}:{lineno}: inbound-db-direct-open: open inbound.db only via her/src/inbound.rs (Journal / SharedJournal) or her/src/backup.rs"
                    )
                if rel not in CONVERSATIONS_DB_OPEN_ALLOWLIST and (CONVERSATIONS_DB_CTX_RE.search(ctx) or "conversations.db" in const_hits):
                    findings.append(
                        f"{rel}:{lineno}: conversations-db-direct-open: open conversations.db only via her/src/harness/store.rs, her/src/turn_ledger.rs, or audited maintenance/diagnostic allowlist modules"
                    )

            check_console = _is_upward_console_restricted(rel)
            check_reg_cycle = rel.startswith(REGRESSION_GATE_PREFIX)
            if check_console or check_reg_cycle:
                for lineno, line in masked_lines:
                    if check_console and UPWARD_CONSOLE_RE.search(line):
                        findings.append(
                            f"{rel}:{lineno}: no-upward-console-import: lower-layer module must not reference console adapters"
                        )
                    if check_reg_cycle and REGRESSION_GATE_CYCLE_RE.search(line):
                        findings.append(
                            f"{rel}:{lineno}: no-regression-gate-caller-cycle: regression_gate must not import persona_suggestions, playbook, or hand_skills"
                        )

        file_baseline = baseline.get(rel, {})
        metric_lines = _count_ratchet_from_masked(masked_code, comments_only.splitlines())
        for metric in RATCHET_METRICS:
            occur_lines = metric_lines[metric]
            actual = len(occur_lines)
            allowed = file_baseline.get(metric, 0)
            if actual > allowed:
                first_line = occur_lines[0]
                lines_csv = ", ".join(str(n) for n in occur_lines)
                findings.append(
                    f"{rel}:{first_line}: ratchet-{metric}: found {actual} > baseline {allowed} (lines: {lines_csv})"
                )
    return findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Scan her/src and her-memory/src for static invariant violations.")
    parser.add_argument("--root", type=Path, default=ROOT, help="Repository root directory")
    parser.add_argument(
        "--update-ratchet",
        action="store_true",
        help="Recompute and write scripts/invariants-ratchet.json from current non-test sources",
    )
    args = parser.parse_args(argv)
    resolved_root = args.root.resolve()

    if args.update_ratchet:
        ratchet_path = write_ratchet(resolved_root)
        print(f"Updated ratchet: {ratchet_path.relative_to(resolved_root).as_posix()}")

    findings = scan_repository(resolved_root)
    for finding in findings:
        print(finding)
    print(f"Invariant scan: {len(findings)} findings")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())

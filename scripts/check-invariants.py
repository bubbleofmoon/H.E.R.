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


class _PathVal(NamedTuple):
    paths: frozenset[PurePosixPath]
    raws: frozenset[str]


_EMPTY_VAL = _PathVal(frozenset(), frozenset())


class _Tok(NamedTuple):
    kind: str  # "STR" | "CHAR" | "IDENT" | "PUNCT"
    text: str
    raw: str


_TWO_CHAR_PUNCT = frozenset({"=>", "::", "==", "!=", "<=", ">=", "&&", "||", "->"})
_ONE_CHAR_PUNCT = frozenset("{}()[];,.=&*?!:<>|")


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


def _tokenize_rust(code: str) -> list[_Tok]:
    toks: list[_Tok] = []
    i = 0
    n = len(code)
    while i < n:
        ch = code[i]
        if ch.isspace():
            i += 1
            continue
        lit_end = _match_any_literal(code, i)
        if lit_end is not None:
            raw = code[i:lit_end]
            first_q = raw.find('"')
            last_q = raw.rfind('"')
            if first_q != -1 and last_q > first_q:
                toks.append(_Tok("STR", raw[first_q + 1 : last_q], raw))
            else:
                toks.append(_Tok("CHAR", raw, raw))
            i = lit_end
            continue
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (code[j].isalnum() or code[j] == "_"):
                j += 1
            word = code[i:j]
            toks.append(_Tok("IDENT", word, word))
            i = j
            continue
        two = code[i : i + 2]
        if two in _TWO_CHAR_PUNCT:
            toks.append(_Tok("PUNCT", two, two))
            i += 2
            continue
        if ch in _ONE_CHAR_PUNCT:
            toks.append(_Tok("PUNCT", ch, ch))
        i += 1
    return toks


def _merge_vals(vals: list[_PathVal]) -> _PathVal:
    paths: set[PurePosixPath] = set()
    raws: set[str] = set()
    for v in vals:
        paths.update(v.paths)
        raws.update(v.raws)
    return _PathVal(frozenset(paths), frozenset(raws))


def _merge_envs(envs: list[dict[str, _PathVal]]) -> dict[str, _PathVal]:
    keys: set[str] = set()
    for env in envs:
        keys.update(env.keys())
    merged: dict[str, _PathVal] = {}
    for k in keys:
        merged[k] = _merge_vals([env[k] for env in envs if k in env])
    return merged


def _skip_balanced_toks(toks: list[_Tok], i: int, open_p: str, close_p: str) -> tuple[int, bool]:
    depth = 0
    n = len(toks)
    while i < n:
        if toks[i].kind == "PUNCT":
            if toks[i].text == open_p:
                depth += 1
            elif toks[i].text == close_p:
                depth -= 1
                if depth == 0:
                    return i + 1, False
        i += 1
    return n, True


def _skip_header_to_brace(toks: list[_Tok], i: int) -> tuple[int, bool]:
    """Advance past condition/scrutinee/loop header to `{` at balanced `()[]` depth 0."""
    pdepth = 0
    n = len(toks)
    while i < n:
        t = toks[i]
        if t.kind == "PUNCT":
            if t.text in ("(", "["):
                pdepth += 1
            elif t.text in (")", "]"):
                pdepth = max(0, pdepth - 1)
            elif t.text == "{" and pdepth == 0:
                return i, False
        i += 1
    return n, True


def _find_fn_body_start(masked_code: str, fn_end: int, call_start: int) -> int | None:
    """Advance past a function signature to its opening `{` + 1."""
    i = fn_end
    paren = 0
    bracket = 0
    angle = 0
    while i < call_start:
        ch = masked_code[i]
        if i + 1 < call_start and masked_code[i : i + 2] in ("->", "=>", "<<", ">>", "<=", ">="):
            i += 2
            continue
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "<" and paren == 0 and bracket == 0:
            angle += 1
        elif ch == ">" and paren == 0 and bracket == 0 and angle > 0:
            angle -= 1
        elif ch == ";" and paren == 0 and bracket == 0 and angle == 0:
            return None
        elif ch == "{" and paren == 0 and bracket == 0 and angle == 0:
            return i + 1
        i += 1
    return None


class _PathEvaluator:
    """Small conservative recursive-descent evaluator for Rust path bindings and mutations."""

    def __init__(self, toks: list[_Tok], env: dict[str, _PathVal]) -> None:
        self.toks = toks
        self.env = env

    def _at(self, i: int) -> _Tok | None:
        return self.toks[i] if i < len(self.toks) else None

    def _is_punct(self, i: int, ch: str) -> bool:
        t = self._at(i)
        return t is not None and t.kind == "PUNCT" and t.text == ch

    def _is_ident(self, i: int, word: str | None = None) -> bool:
        t = self._at(i)
        return t is not None and t.kind == "IDENT" and (word is None or t.text == word)

    def _clone_env(self) -> dict[str, _PathVal]:
        return dict(self.env)

    def eval_block(self, i: int, *, stop_at_brace: bool) -> tuple[_PathVal, int, bool]:
        n = len(self.toks)
        last = _EMPTY_VAL
        while i < n:
            if stop_at_brace and self._is_punct(i, "}"):
                return last, i + 1, False
            if self._is_punct(i, ";"):
                i += 1
                continue
            if self._is_ident(i, "let"):
                last, i, trunc = self._eval_let(i + 1)
                if trunc:
                    return last, i, True
                continue
            if self._is_ident(i) and self._is_punct(i + 1, "="):
                name = self.toks[i].text
                val, next_i, trunc = self._eval_expr(i + 2)
                self.env[name] = val
                last = val
                i = next_i
                if trunc:
                    return last, i, True
                if self._is_punct(i, ";"):
                    i += 1
                continue
            prev_i = i
            last, i, trunc = self._eval_expr(i)
            if trunc:
                return last, i, True
            if self._is_punct(i, ";"):
                i += 1
            elif i == prev_i:
                i += 1
        return last, n, stop_at_brace

    def _eval_let(self, i: int) -> tuple[_PathVal, int, bool]:
        if self._is_ident(i, "mut"):
            i += 1
        if not self._is_ident(i):
            return self._eval_expr(i)
        name = self.toks[i].text
        i += 1
        n = len(self.toks)
        depth = 0
        while i < n:
            t = self.toks[i]
            if t.kind == "PUNCT":
                if t.text in ("(", "[", "<"):
                    depth += 1
                elif t.text in (")", "]", ">"):
                    depth = max(0, depth - 1)
                elif t.text == "=" and depth == 0:
                    val, next_i, trunc = self._eval_expr(i + 1)
                    self.env[name] = val
                    return val, next_i, trunc
                elif t.text == ";" and depth == 0:
                    return _EMPTY_VAL, i + 1, False
            i += 1
        return _EMPTY_VAL, n, True

    def _eval_call_args(self, i: int) -> tuple[list[_PathVal], int, bool]:
        """Given index right after `(`, evaluate comma-separated argument expressions."""
        args: list[_PathVal] = []
        n = len(self.toks)
        while i < n:
            if self._is_punct(i, ")"):
                return args, i + 1, False
            if self._is_punct(i, ","):
                i += 1
                continue
            prev_i = i
            val, i, trunc = self._eval_expr(i)
            args.append(val)
            if trunc:
                return args, i, True
            if self._is_punct(i, ","):
                i += 1
            elif i == prev_i:
                i += 1
        return args, n, True

    def _eval_if(self, i: int) -> tuple[_PathVal, int, bool]:
        base_env = self._clone_env()
        arm_envs: list[dict[str, _PathVal]] = []
        arm_vals: list[_PathVal] = []
        exhaustive = False
        while True:
            brace_i, trunc = _skip_header_to_brace(self.toks, i)
            if trunc:
                return _EMPTY_VAL, brace_i, True
            self.env = dict(base_env)
            val, next_i, trunc = self.eval_block(brace_i + 1, stop_at_brace=True)
            if trunc:
                return val, next_i, True
            arm_envs.append(self.env)
            arm_vals.append(val)
            if self._is_ident(next_i, "else"):
                if self._is_ident(next_i + 1, "if"):
                    i = next_i + 2
                    continue
                if self._is_punct(next_i + 1, "{"):
                    self.env = dict(base_env)
                    else_val, after_else, trunc = self.eval_block(next_i + 2, stop_at_brace=True)
                    if trunc:
                        return else_val, after_else, True
                    arm_envs.append(self.env)
                    arm_vals.append(else_val)
                    exhaustive = True
                    next_i = after_else
            self.env = _merge_envs(arm_envs if exhaustive else [base_env, *arm_envs])
            return _merge_vals(arm_vals), next_i, False

    def _eval_match(self, i: int) -> tuple[_PathVal, int, bool]:
        brace_i, trunc = _skip_header_to_brace(self.toks, i)
        if trunc:
            return _EMPTY_VAL, brace_i, True
        base_env = self._clone_env()
        arm_envs: list[dict[str, _PathVal]] = []
        arm_vals: list[_PathVal] = []
        i = brace_i + 1
        n = len(self.toks)
        while i < n:
            if self._is_punct(i, "}"):
                if arm_envs:
                    self.env = _merge_envs(arm_envs)
                else:
                    self.env = base_env
                return _merge_vals(arm_vals), i + 1, False
            if self._is_punct(i, ","):
                i += 1
                continue
            # Skip pattern and optional `if` guard until `=>` at bracket depth 0.
            pdepth = 0
            arrow_i = -1
            while i < n:
                t = self.toks[i]
                if t.kind == "PUNCT":
                    if t.text in ("(", "[", "{"):
                        pdepth += 1
                    elif t.text in (")", "]", "}"):
                        if t.text == "}" and pdepth == 0:
                            break
                        pdepth = max(0, pdepth - 1)
                    elif t.text == "=>" and pdepth == 0:
                        arrow_i = i
                        break
                i += 1
            if arrow_i == -1:
                if self._is_punct(i, "}"):
                    if arm_envs:
                        self.env = _merge_envs(arm_envs)
                    else:
                        self.env = base_env
                    return _merge_vals(arm_vals), i + 1, False
                self.env = _merge_envs(arm_envs) if arm_envs else base_env
                return _merge_vals(arm_vals), n, True
            self.env = dict(base_env)
            body_i = arrow_i + 1
            if self._is_punct(body_i, "{"):
                val, next_i, trunc = self.eval_block(body_i + 1, stop_at_brace=True)
            else:
                val, next_i, trunc = self._eval_expr(body_i)
            if trunc:
                return val, next_i, True
            arm_envs.append(self.env)
            arm_vals.append(val)
            i = next_i + 1 if self._is_punct(next_i, ",") else next_i
        self.env = _merge_envs(arm_envs) if arm_envs else base_env
        return _merge_vals(arm_vals), n, True

    def _eval_loop(self, i: int) -> tuple[_PathVal, int, bool]:
        brace_i, trunc = _skip_header_to_brace(self.toks, i)
        if trunc:
            return _EMPTY_VAL, brace_i, True
        base_env = self._clone_env()
        self.env = dict(base_env)
        val, next_i, trunc = self.eval_block(brace_i + 1, stop_at_brace=True)
        if trunc:
            return val, next_i, True
        self.env = _merge_envs([base_env, self.env])
        return val, next_i, False

    def _eval_expr(self, i: int) -> tuple[_PathVal, int, bool]:
        val, var_name, i, trunc = self._eval_primary(i)
        if trunc:
            return val, i, True
        n = len(self.toks)
        while i < n:
            if self._is_punct(i, "?"):
                i += 1
                continue
            if self._is_punct(i, ".") and self._is_ident(i + 1):
                method = self.toks[i + 1].text
                i += 2
                if not self._is_punct(i, "("):
                    var_name = None
                    continue
                args, next_i, trunc = self._eval_call_args(i + 1)
                if trunc:
                    return val, next_i, True
                i = next_i
                arg_val = _merge_vals(args) if args else _EMPTY_VAL
                if method == "join" and args:
                    first = args[0]
                    combined_paths = (
                        frozenset(b / s for b in val.paths for s in first.paths)
                        if (val.paths and first.paths)
                        else (first.paths or val.paths)
                    )
                    val = _PathVal(combined_paths, val.raws | arg_val.raws)
                    var_name = None
                elif method in ("push", "set_file_name", "set_extension", "with_file_name", "with_extension") and args:
                    arg = args[0]
                    bases = val.paths or frozenset({PurePosixPath("_")})
                    if method == "push":
                        if arg.paths:
                            new_paths = frozenset(b / s for b in bases for s in arg.paths)
                            val = _PathVal(new_paths, val.raws | arg.raws)
                        else:
                            val = _PathVal(val.paths, val.raws | arg.raws)
                    elif method in ("set_file_name", "with_file_name"):
                        if arg.paths:
                            new_p_set: set[PurePosixPath] = set()
                            all_valid = not arg.raws
                            for s in arg.paths:
                                s_str = s.as_posix()
                                if not s_str or s_str in (".", ".."):
                                    all_valid = False
                                    new_p_set.update(bases)
                                    continue
                                for b in bases:
                                    try:
                                        new_p_set.add(b.parent / s_str)
                                    except ValueError:
                                        all_valid = False
                                        new_p_set.add(b)
                            new_raws = frozenset() if all_valid else (val.raws | arg.raws)
                            val = _PathVal(frozenset(new_p_set), new_raws)
                        else:
                            val = _PathVal(val.paths, val.raws | arg.raws)
                    else:  # set_extension / with_extension
                        if arg.paths:
                            new_p_set = set()
                            kept_raws: set[str] = set(val.raws | arg.raws)
                            for s in arg.paths:
                                ext_str = "" if s == PurePosixPath("") else s.as_posix()
                                for b in bases:
                                    updated = _rust_set_extension(b, ext_str)
                                    if updated is None:
                                        new_p_set.add(b)
                                    else:
                                        new_p_set.add(updated)
                            val = _PathVal(frozenset(new_p_set), frozenset(kept_raws))
                        else:
                            val = _PathVal(val.paths, val.raws | arg.raws)
                    if method in ("push", "set_file_name", "set_extension") and var_name is not None:
                        self.env[var_name] = val
                    elif method in ("with_file_name", "with_extension"):
                        var_name = None
                elif method in ("to_path_buf", "clone", "as_path", "to_owned", "as_ref", "unwrap", "expect"):
                    val = _PathVal(val.paths, val.raws | (arg_val.raws if method != "expect" else frozenset()))
                    var_name = None
                else:
                    val = _PathVal(val.paths, val.raws | arg_val.raws)
                    var_name = None
                continue
            break
        return val, i, False

    def _eval_primary(self, i: int) -> tuple[_PathVal, str | None, int, bool]:
        if i >= len(self.toks):
            return _EMPTY_VAL, None, i, True
        t = self.toks[i]
        if t.kind == "PUNCT" and t.text in ("&", "*"):
            return self._eval_primary(i + 1)
        if t.kind == "IDENT" and t.text == "mut":
            return self._eval_primary(i + 1)
        if t.kind == "STR":
            return _PathVal(frozenset({PurePosixPath(t.text)}), frozenset()), None, i + 1, False
        if t.kind == "IDENT":
            if t.text == "if":
                val, next_i, trunc = self._eval_if(i + 1)
                return val, None, next_i, trunc
            if t.text == "match":
                val, next_i, trunc = self._eval_match(i + 1)
                return val, None, next_i, trunc
            if t.text in ("for", "while", "loop"):
                val, next_i, trunc = self._eval_loop(i + 1)
                return val, None, next_i, trunc
            parts = [t.text]
            j = i + 1
            while self._is_punct(j, "::") and self._is_ident(j + 1):
                parts.append(self.toks[j + 1].text)
                j += 2
            path_text = "::".join(parts)
            # Macro invocation like `format!(...)` or `matches!(...)`.
            if self._is_punct(j, "!"):
                j += 1
                if self._is_punct(j, "("):
                    args, next_j, trunc = self._eval_call_args(j + 1)
                    if trunc:
                        return _EMPTY_VAL, None, next_j, True
                    return _PathVal(frozenset(), frozenset({path_text}) | _merge_vals(args).raws), None, next_j, False
                if self._is_punct(j, "["):
                    next_j, trunc = _skip_balanced_toks(self.toks, j, "[", "]")
                    return _PathVal(frozenset(), frozenset({path_text})), None, next_j, trunc
                if self._is_punct(j, "{"):
                    next_j, trunc = _skip_balanced_toks(self.toks, j, "{", "}")
                    return _PathVal(frozenset(), frozenset({path_text})), None, next_j, trunc
                return _PathVal(frozenset(), frozenset({path_text})), None, j, False
            # Struct literal like `Foo { a: 1 }`.
            if self._is_punct(j, "{"):
                next_j, trunc = _skip_balanced_toks(self.toks, j, "{", "}")
                return _PathVal(frozenset(), frozenset({path_text})), None, next_j, trunc
            # Function or constructor call.
            if self._is_punct(j, "("):
                args, next_j, trunc = self._eval_call_args(j + 1)
                if trunc:
                    return _EMPTY_VAL, None, next_j, True
                if path_text in ("PathBuf::from", "Path::new", "std::path::PathBuf::from", "std::path::Path::new") and args:
                    return args[0], None, next_j, False
                merged_raws = set(_merge_vals(args).raws)
                merged_raws.add(path_text)
                return _PathVal(frozenset(), frozenset(merged_raws)), None, next_j, False
            if len(parts) == 1:
                if path_text in self.env:
                    return self.env[path_text], path_text, j, False
                return _PathVal(frozenset(), frozenset({path_text})), path_text, j, False
            return _PathVal(frozenset(), frozenset({path_text})), None, j, False
        if t.kind == "PUNCT" and t.text == "(":
            inner_vals: list[_PathVal] = []
            j = i + 1
            while j < len(self.toks):
                if self._is_punct(j, ")"):
                    return _merge_vals(inner_vals), None, j + 1, False
                if self._is_punct(j, ","):
                    j += 1
                    continue
                prev_j = j
                v, j, trunc = self._eval_expr(j)
                inner_vals.append(v)
                if trunc:
                    return _merge_vals(inner_vals), None, j, True
                if self._is_punct(j, ","):
                    j += 1
                elif j == prev_j:
                    j += 1
            return _merge_vals(inner_vals), None, len(self.toks), True
        if t.kind == "PUNCT" and t.text == "{":
            val, next_i, trunc = self.eval_block(i + 1, stop_at_brace=True)
            return val, None, next_i, trunc
        return _EMPTY_VAL, None, i + 1, False


def _scoped_db_context(
    non_test_code: str, masked_code: str, call_start: int, open_paren_idx: int
) -> str:
    """Return call arguments plus conservatively evaluated path values for local bindings."""
    args_end = _find_call_args_end(non_test_code, open_paren_idx)
    args_text = non_test_code[open_paren_idx:args_end]

    line_start = call_start
    newlines = 0
    while line_start > 0 and newlines < 40:
        line_start -= 1
        if masked_code[line_start] == "\n":
            newlines += 1
    masked_prefix = masked_code[line_start:call_start]
    scope_start = line_start
    last_fn = None
    for fm in _ITEM_FN_HEADER_RE.finditer(masked_prefix):
        last_fn = fm
    if last_fn is not None:
        body_start = _find_fn_body_start(masked_code, line_start + last_fn.end(), call_start)
        scope_start = body_start if body_start is not None else (line_start + last_fn.start())
    else:
        last_close = masked_prefix.rfind("\n}")
        if last_close != -1:
            scope_start = line_start + last_close + 2

    prefix_toks = _tokenize_rust(non_test_code[scope_start:call_start])
    evaluator = _PathEvaluator(prefix_toks, {})
    evaluator.eval_block(0, stop_at_brace=False)

    arg_toks = _tokenize_rust(args_text)
    arg_eval = _PathEvaluator(arg_toks, evaluator.env)
    arg_val, _, _ = arg_eval._eval_expr(0)

    chunks = [args_text]
    for p in sorted(arg_val.paths, key=lambda item: item.as_posix()):
        chunks.append(f'"{p.as_posix()}"')
    chunks.extend(sorted(arg_val.raws))
    return "\n".join(chunks)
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

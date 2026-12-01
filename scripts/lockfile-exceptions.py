#!/usr/bin/env python3
"""Print (or append with --write) reviewed .public-scan.json entries for lockfile checksum lines.

Supports only Cargo.lock (`checksum = "<64-hex>"`) and package-lock.json
(`"integrity": "sha(256|384|512)-..."`) so arbitrary digit runs cannot be rubber-stamped.
Never prints matched digit runs or raw file lines.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

DIGIT_RUN = re.compile(r'[0-9]{7,}')
CARGO_CHECKSUM_LINE = re.compile(r'^\s*checksum\s*=\s*"[0-9a-fA-F]{64}"\s*$')
NPM_INTEGRITY_LINE = re.compile(r'^\s*"integrity"\s*:\s*"sha(?:256|384|512)-[A-Za-z0-9+/=]+",?\s*$')

LOCKFILE_RULES = {
    'Cargo.lock': (CARGO_CHECKSUM_LINE, 'Cargo.lock package checksum'),
    'package-lock.json': (NPM_INTEGRITY_LINE, 'package-lock.json integrity hash'),
}


def hyphenated_sha256(line: str) -> str:
    """Return hyphenated 4-char hex chunks matching .public-scan.json conventions."""
    digest = hashlib.sha256(line.encode('utf-8')).hexdigest()
    return '-'.join(digest[i:i + 4] for i in range(0, len(digest), 4))


def collect_missing_entries(root: Path, rel_paths: list[str], existing_keys: set[tuple[str, str, str]]) -> list[dict[str, str]]:
    """Scan lockfile checksum/integrity lines and return missing numeric_exceptions entries."""
    entries: list[dict[str, str]] = []
    seen = set(existing_keys)
    for rel_arg in rel_paths:
        rel_path = Path(rel_arg).as_posix().lstrip('./')
        name = Path(rel_path).name
        if name not in LOCKFILE_RULES:
            raise ValueError(f'unsupported path {rel_arg!r}: expected Cargo.lock or package-lock.json')
        target = (root / rel_path).resolve()
        try:
            target.relative_to(root.resolve())
        except ValueError as exc:
            raise ValueError(f'path {rel_arg!r} escapes root') from exc
        if not target.is_file():
            raise ValueError(f'missing lockfile {rel_path}')

        pattern, reason = LOCKFILE_RULES[name]
        text = target.read_text(encoding='utf-8-sig')
        for line in text.splitlines():
            if not pattern.match(line):
                continue
            digits = list(DIGIT_RUN.finditer(line))
            if not digits:
                continue
            line_hash = hyphenated_sha256(line)
            digest_norm = line_hash.replace('-', '')
            for match in digits:
                value = '-'.join(match.group())
                key = (rel_path, value, digest_norm)
                if key in seen:
                    continue
                seen.add(key)
                entries.append({
                    'path': rel_path,
                    'value': value,
                    'line_sha256': line_hash,
                    'reason': reason,
                })
    return entries


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument('--write', action='store_true', help='append missing entries to .public-scan.json')
    parser.add_argument('paths', nargs='+', help='repo-relative Cargo.lock or package-lock.json paths')
    args = parser.parse_args()

    root = args.root.resolve()
    config_path = root / '.public-scan.json'
    config: dict = {}
    newline = '\r\n'
    trailing_nl = True
    if config_path.is_file():
        raw = config_path.read_bytes()
        newline = '\r\n' if b'\r\n' in raw else '\n'
        trailing_nl = raw.endswith(b'\n')
        config = json.loads(raw.decode('utf-8'))

    existing_list = list(config.get('numeric_exceptions', []))
    existing_keys = {
        (item['path'], item['value'], item['line_sha256'].replace('-', ''))
        for item in existing_list
    }

    try:
        missing = collect_missing_entries(root, args.paths, existing_keys)
    except ValueError as err:
        print(f'lockfile-exceptions: {err}', file=sys.stderr)
        return 2

    if args.write and missing:
        config['numeric_exceptions'] = existing_list + missing
        rendered = json.dumps(config, indent=2, ensure_ascii=False)
        if trailing_nl:
            rendered += '\n'
        rendered = rendered.replace('\n', newline)
        config_path.write_bytes(rendered.encode('utf-8'))

    print(json.dumps(missing, indent=2, ensure_ascii=False))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())

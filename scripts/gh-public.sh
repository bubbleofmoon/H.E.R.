#!/usr/bin/env bash
# Launcher for scripts/gh-public.py (the public posting guard).
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
py=python
command -v python >/dev/null 2>&1 || py=python3
exec "$py" -I "$here/gh-public.py" --launcher sh -- "$@"

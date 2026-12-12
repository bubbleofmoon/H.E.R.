#!/usr/bin/env bash
# Runs one Codex CLI task (plan, implementation, fix or investigation) and writes receipts next to the prompt:
#   <name>.report.md (last message), <name>.out.log, <name>.err.log, <name>.exit.txt (numeric code, "timeout",
# or "no-report" / "quota" when no report was written; the latter two exit non-zero).
# usage: scripts/codex-task.sh <name> <workdir> <prompt-file> [model] [effort] [sandbox] [timeout-minutes] [add-dir...]
# Omit the model or pass an empty argument to use the configured Codex model.
# Effort defaults to high, sandbox to read-only and timeout to 360 minutes. The sandbox accepts read-only, workspace-write or bypass.
# workspace-write writes only <workdir> and the add-dirs (neither /tmp nor $TMPDIR: the caller points TMPDIR at a
# writable add-dir) and gets loopback/network access.
set -uo pipefail
name=$1 workdir=$2 prompt=$(realpath -- "$3") model=${4:-} effort=${5:-high} sandbox=${6:-read-only} minutes=${7:-360}
case "$sandbox" in read-only|workspace-write|bypass) ;; *) echo "codex-task: sandbox must be read-only, workspace-write or bypass: $sandbox" >&2; exit 64 ;; esac
shift $(( $# < 7 ? $# : 7 ))
out=$(dirname -- "$prompt")
rm -f -- "$out/$name.report.md" "$out/$name.exit.txt"
args=(exec --skip-git-repo-check)
if [ -n "$model" ]; then args+=(-m "$model"); fi
args+=(-c "model_reasoning_effort=\"$effort\"" -C "$workdir" --color never -o "$out/$name.report.md")
if [ "$sandbox" = bypass ]; then
  args+=(--dangerously-bypass-approvals-and-sandbox)
else
  args+=(-s "$sandbox")
fi
if [ "$sandbox" = workspace-write ]; then
  args+=(-c 'sandbox_workspace_write.network_access=true' -c 'sandbox_workspace_write.exclude_slash_tmp=true'
         -c 'sandbox_workspace_write.exclude_tmpdir_env_var=true')
  for d in "$@"; do args+=(--add-dir "$d"); done
fi
start_iso=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
SECONDS=0
nice -n 10 timeout --kill-after=60 "$((minutes * 60))" codex "${args[@]}" - < "$prompt" > "$out/$name.out.log" 2> "$out/$name.err.log"
code=$?
elapsed_min=$(awk -v s="$SECONDS" 'BEGIN { printf "%.2f", s / 60 }')
if [ "$code" -eq 124 ] || [ "$code" -eq 137 ]; then
  outcome=timeout
  echo timeout > "$out/$name.exit.txt"
elif [ ! -s "$out/$name.report.md" ]; then
  # A run that left no report produced nothing: never a pass, whatever codex exited with.
  if grep -q 'hit your usage limit' "$out/$name.err.log"; then outcome=quota; else outcome=no-report; fi
  echo "$outcome" > "$out/$name.exit.txt"
  [ "$code" -eq 0 ] && code=1
else
  outcome=$code
  echo "$code" > "$out/$name.exit.txt"
fi
usage_script=${HER_USAGE_SCRIPT:-/root/her-vault/scripts/agent_usage.py}
if [ -f "$usage_script" ] && command -v python3 >/dev/null 2>&1; then
  python3 -I "$usage_script" record-codex \
    --host linux \
    --name "$name" \
    --model "${model:-configured}" \
    --effort "$effort" \
    --outcome "$outcome" \
    --start "$start_iso" \
    --minutes "$elapsed_min" \
    --err-log "$out/$name.err.log" \
    --out-log "$out/$name.out.log" >/dev/null 2>&1 || true
fi
exit "$code"

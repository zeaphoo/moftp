#!/usr/bin/env bash
# Differential test against real lftp 4.9.3 (WBS T12.4, TEST_FIXTURES.md §5).
#
# Same pyftpdlib server (S1), same deterministic dataset, two independent
# local trees ($ROOT/diff/lftp and $ROOT/diff/moftp).  Compares:
#   1. canonical file-tree manifest (type/mode/size/SHA256/symlink target)
#   2. mirror --dry-run action sets (normalized)
#   3. script exit codes
#   4. ls -l / du -a output (whitespace/time normalized)
# Writes a human-readable report to $ROOT/diff/report.txt.
#
# Enable explicitly with MOFTP_DIFF_LFTP=1 (TEST_FIXTURES.md §6); if the
# server matrix is not running, this script starts and stops it via trap.

set -Eeuo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
MATRIX="$SCRIPT_DIR/server_matrix.sh"
ROOT="${MOFTP_TEST_ROOT:-/tmp/moftp}"
DIFF="$ROOT/diff"
REPORT="$DIFF/report.txt"

if [[ "${MOFTP_DIFF_LFTP:-0}" != "1" ]]; then
  echo "diff_vs_lftp: set MOFTP_DIFF_LFTP=1 to enable differential test" >&2
  exit 0
fi
command -v lftp >/dev/null || { echo "diff_vs_lftp: lftp not installed" >&2; exit 2; }
command -v python3 >/dev/null || { echo "diff_vs_lftp: python3 required" >&2; exit 2; }

STARTED_MATRIX=0
cleanup() {
  if [[ "$STARTED_MATRIX" == "1" ]]; then
    "$MATRIX" stop >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT INT TERM

if [[ ! -f "$ROOT/state/env" ]]; then
  "$MATRIX" start >/dev/null
  STARTED_MATRIX=1
fi
set -a
# shellcheck disable=SC1090
source "$ROOT/state/env"
set +a

MOFTP="$REPO_ROOT/target/debug/moftp"
[[ -x "$MOFTP" ]] || cargo build --workspace --manifest-path "$REPO_ROOT/Cargo.toml"

rm -rf "$DIFF"
mkdir -p "$DIFF/lftp_home" "$DIFF/moftp_home"
export HOME="$ROOT/home"
unset SSH_AUTH_SOCK || true

# Normalize dry-run output into comparable action tuples (verb, target-path):
# URL-decodes paths, strips credentials/local roots, drops chmod -f lines
# (lftp emits them, moftp does not) and ignores option spelling (-e/-p).
normalize_plan() {
  local file="$1" local_root="$2" out="$3"
  python3 - "$file" "$local_root" "$out" <<'PY'
import re, sys, urllib.parse
src, local_root, out = sys.argv[1], sys.argv[2], sys.argv[3]
lines = []
for line in open(src, encoding="utf-8", errors="replace"):
    line = line.strip()
    if not line or line.startswith(("WARN", "WARNING")):
        continue
    # `get` dry-run target may contain unencoded spaces, so split with a max
    # of 4 fields to keep the URL (last field) intact.
    parts = line.split(None, 4)
    verb = parts[0]
    if verb == "chmod":
        continue  # lftp emits chmod -f lines; moftp omits them from --dry-run
    if verb == "get":
        m = re.match(r"^get\b.*?\s-O\s+\S+\s+(.+)$", line)
        target = m.group(1) if m else parts[-1]
    elif verb in ("mkdir", "rm", "ln"):
        target = parts[-1]
    else:
        continue
    target = urllib.parse.unquote(target)
    target = target.replace(local_root, "<LOCAL>")
    target = re.sub(r"://[^/@\s]+@", "://<CRED>@", target)
    lines.append(f"{verb} {target}")
open(out, "w", encoding="utf-8").write("\n".join(sorted(set(lines))) + ("\n" if lines else ""))
PY
}

normalize_listing() {
  local file="$1" out="$2"
  # Strip date/time columns and collapse whitespace for ls -l / du -a comparison.
  python3 - "$file" "$out" <<'PY'
import re, sys
src, out = sys.argv[1], sys.argv[2]
lines = []
for line in open(src, encoding="utf-8", errors="replace"):
    line = line.strip()
    if line.startswith(("WARN", " WARNING")):
        continue
    # du -ab / ls -l comparison ignores owner columns, date/time, leading ./
    # and symlink arrow text (server MLSD may omit OS.unix=slink facts).
    m = re.match(r"^(\d+)\s+\./?(.*)$", line)
    if m:
        lines.append(f"DU {m.group(2).strip()} {m.group(1)}")
        continue
    parts = line.split()
    if len(parts) >= 6 and re.match(r"^[-dlbcps?][rwxstST?\-]{9}", parts[0]):
        size = parts[4]
        name = parts[-1] if "->" in parts else parts[-1]
        name = name.lstrip("/")
        # lftp symlink line: `... 10 <TIME> link.txt -> README.txt`
        if "->" in parts:
            arrow = parts.index("->")
            name = parts[arrow - 1].lstrip("/")
        lines.append(f"LS {name} {size} {parts[0][0]}")
open(out, "w", encoding="utf-8").write("\n".join(sorted(set(lines))) + ("\n" if lines else ""))
PY
}

run_client() {
  local client="$1" bin="$2" local="$3"
  "$MATRIX" reset S1 >/dev/null
  rm -rf "$local"
  mkdir -p "$local/get" "$local/mget" "$local/pget" "$local/mirror_down" "$local/mput_src"
  printf 'mput-1\n' > "$local/mput_src/one.dat"
  printf 'mput-2\n' > "$local/mput_src/two.dat"
  printf 'upload-payload\n' > "$local/upload.txt"

  local script="
set cmd:fail-exit yes
open $MOFTP_TEST_S1_URL
ls -l
du -ab
mkdir -p mput_remote
get README.txt -o $local/get/README.txt
get \"hello world.txt\" -o \"$local/get/hello world.txt\"
mget sub1/*.txt -O $local/mget
put $local/upload.txt -o upload.txt
mput $local/mput_src/*.dat -O mput_remote
pget -n 4 big.bin -o $local/pget/big.bin
mirror --exclude-glob=*.log --exclude-glob=.hidden -P 3 . $local/mirror_down
exit 0
"
  local code=0
  if [[ "$client" == "lftp" ]]; then
    LFTP_HOME="$DIFF/lftp_home" HOME="$DIFF/lftp_home" "$bin" -c "$script" \
      > "$DIFF/$client.stdout" 2> "$DIFF/$client.stderr" || code=$?
  else
    HOME="$DIFF/moftp_home" XDG_CONFIG_HOME="$DIFF/moftp_home/.config" \
      XDG_DATA_HOME="$DIFF/moftp_home/.local/share" \
      MOFTP_SYSTEM_RC="$DIFF/moftp_home/no-rc.conf" \
      "$bin" --norc -c "$script" > "$DIFF/$client.stdout" 2> "$DIFF/$client.stderr" || code=$?
  fi
  echo "$code" > "$DIFF/$client.code"

  # Compare both fresh-target dry-run actions and post-mirror (empty) actions.
  local fresh_script="
set cmd:fail-exit yes
open $MOFTP_TEST_S1_URL
mirror --exclude-glob=*.log --exclude-glob=.hidden --dry-run . $local/dry_target
exit 0
"
  local dry_script="
set cmd:fail-exit yes
open $MOFTP_TEST_S1_URL
mirror --exclude-glob=*.log --exclude-glob=.hidden --dry-run . $local/mirror_down
exit 0
"
  local run_as
  if [[ "$client" == "lftp" ]]; then
    run_as() { LFTP_HOME="$DIFF/lftp_home" HOME="$DIFF/lftp_home" "$bin" -c "$1"; }
  else
    run_as() { HOME="$DIFF/moftp_home" XDG_CONFIG_HOME="$DIFF/moftp_home/.config" \
      XDG_DATA_HOME="$DIFF/moftp_home/.local/share" \
      MOFTP_SYSTEM_RC="$DIFF/moftp_home/no-rc.conf" "$bin" --norc -c "$1"; }
  fi
  run_as "$fresh_script" > "$DIFF/$client.dryrun_fresh" 2>/dev/null || true
  run_as "$dry_script" > "$DIFF/$client.dryrun" 2>/dev/null || true
  normalize_plan "$DIFF/$client.dryrun_fresh" "$local" "$DIFF/$client.plan_fresh"
  normalize_plan "$DIFF/$client.dryrun" "$local" "$DIFF/$client.plan"
  # Compare only `ls -l` and `du -ab` lines (progress/echo lines excluded).
  grep -E '^([-dl][rwx-]{9}|[0-9]+\t)' "$DIFF/$client.stdout" > "$DIFF/$client.listing.raw" || true
  normalize_listing "$DIFF/$client.listing.raw" "$DIFF/$client.listing"
  python3 "$SCRIPT_DIR/fixtures/make_tree.py" "$local" --manifest-only \
    --manifest "$DIFF/$client.manifest" >/dev/null
}

run_client lftp "$(command -v lftp)" "$DIFF/lftp"
run_client moftp "$MOFTP" "$DIFF/moftp"

# Restore S1 fixture after the two runs.
"$MATRIX" reset S1 >/dev/null

diff_status=0
{
  echo "=== lftp vs moftp differential report ==="
  echo "lftp:     $(lftp --version | head -1)"
  echo "moftp:   $($MOFTP --version)"
  echo "server:   S1 pyftpdlib (ftp://127.0.0.1:$MOFTP_PORT_S1)"
  echo
  echo "--- 1. File-tree SHA256 manifest ---"
  if diff -u "$DIFF/lftp.manifest" "$DIFF/moftp.manifest" > "$DIFF/manifest.diff"; then
    echo "PASS: identical canonical manifests ($(grep -c . "$DIFF/lftp.manifest") entries)"
  else
    echo "DIFF (see manifest.diff):"
    cat "$DIFF/manifest.diff"
    diff_status=1
  fi
  echo
  echo "--- 2. mirror --dry-run action sets (normalized) ---"
  if diff -u "$DIFF/lftp.plan_fresh" "$DIFF/moftp.plan_fresh" > "$DIFF/plan_fresh.diff"; then
    echo "PASS: fresh target action sets identical ($(grep -c . "$DIFF/lftp.plan_fresh") actions)"
  else
    echo "DIFF on fresh target (see plan_fresh.diff):"
    cat "$DIFF/plan_fresh.diff"
    diff_status=1
  fi
  if diff -u "$DIFF/lftp.plan" "$DIFF/moftp.plan" > "$DIFF/plan.diff"; then
    echo "PASS: post-mirror action sets identical ($(grep -c . "$DIFF/lftp.plan") actions)"
  else
    echo "DIFF on post-mirror target (see plan.diff):"
    cat "$DIFF/plan.diff"
    diff_status=1
  fi
  echo
  echo "--- 3. Script exit codes ---"
  echo "lftp=$(cat "$DIFF/lftp.code") moftp=$(cat "$DIFF/moftp.code")"
  if [[ "$(cat "$DIFF/lftp.code")" == "$(cat "$DIFF/moftp.code")" ]]; then
    echo "PASS"
  else
    echo "DIFF"
    diff_status=1
  fi
  echo
  echo "--- 4. ls -l / du -a normalized output ---"
  if diff -u "$DIFF/lftp.listing" "$DIFF/moftp.listing" > "$DIFF/listing.diff"; then
    echo "PASS: identical normalized listings"
  else
    echo "DIFF (informational; symlink facts and default ls -a differ, see COMPATIBILITY.md):"
    head -n 40 "$DIFF/listing.diff"
  fi
  echo
  echo "--- Client stderr (for diagnostics) ---"
  echo "lftp stderr:"; tail -n 5 "$DIFF/lftp.stderr"
  echo "moftp stderr:"; grep -v 'WARN.*transfer stream dropped' "$DIFF/moftp.stderr" | tail -n 5
} | tee "$REPORT"

echo "diff_vs_lftp: report=$REPORT status=$diff_status" >&2
exit "$diff_status"

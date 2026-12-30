#!/usr/bin/env bash
# Test server matrix orchestrator (docs/TEST_FIXTURES.md §1, WBS T12.1).
#
# Servers:
#   S1  pyftpdlib standard (FEAT/MLSD/SIZE/MDTM/REST/EPSV/PASV)
#   S2  pyftpdlib degraded (no MLSD/REST/SIZE/MDTM, mixed LIST)
#   S3  fault-injection TCP proxy in front of S1
#   S4  pyftpdlib TLS explicit (substitute for vsftpd)
#   S5  pyftpdlib TLS implicit (substitute for pure-ftpd --tls=2)
#   S6  isolated OpenSSH sshd (publickey; password auth marked SKIP)
#
# Usage:
#   tests/server_matrix.sh start [S1 S2 ...]   # start servers, leave running
#   tests/server_matrix.sh stop                # kill all children, remove ROOT
#   tests/server_matrix.sh status              # show matrix status + URLs
#   tests/server_matrix.sh env                 # sourceable environment exports
#   tests/server_matrix.sh run <command...>    # start, trap-cleanup, run command
#   tests/server_matrix.sh fixture <dir>       # generate §2 dataset only
#
# Environment:
#   MOFTP_TEST_ROOT         default /tmp/moftp (removed on stop)
#   MOFTP_TEST_AUTO_PORTS   1 = always auto-allocate free ports
#   MOFTP_PORT_S1..S6       override individual fixed ports
#   MOFTP_S3_DROP_AFTER / MOFTP_S3_DROP_RESPONSE_AFTER / MOFTP_S3_DISABLE_CMD
#   MOFTP_TEST_KEEP         1 = keep ROOT on stop (debugging)
#   MOFTP_TEST_SERVERS      used by cargo tests to enable server tests

set -Eeuo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
ROOT="${MOFTP_TEST_ROOT:-/tmp/moftp}"
STATE="$ROOT/state"
LOGS="$ROOT/logs"
ENV_FILE="$STATE/env"
ALL_IDS=(S1 S2 S3 S4 S5 S6)
DEFAULT_PORTS=(21001 21002 21003 21004 21005 22001)

USER_NAME="${USER:-$(id -un)}"
FTP_USER="testuser"
FTP_PASS="testpass"

# ---------- helpers ----------

die() { echo "server_matrix: $*" >&2; exit 1; }
info() { echo "server_matrix: $*" >&2; }

port_env_name() { echo "MOFTP_PORT_$1"; }

port_in_use() {
  python3 - "$1" <<'PY'
import socket, sys
p = int(sys.argv[1])
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    s.bind(("127.0.0.1", p))
except OSError:
    sys.exit(0)  # in use
finally:
    s.close()
sys.exit(1)     # free
PY
}

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

port_alive() {
  python3 - "$1" <<'PY'
import socket, sys
s = socket.socket()
s.settimeout(0.35)
try:
    s.connect(("127.0.0.1", int(sys.argv[1])))
except OSError:
    sys.exit(1)
finally:
    s.close()
sys.exit(0)
PY
}

has_pyftpdlib() { python3 -c 'import pyftpdlib, pyftpdlib.authorizers' 2>/dev/null; }
has_pyopenssl() { python3 -c 'import OpenSSL.SSL; from pyftpdlib.handlers.ftps.control import TLS_FTPHandler' 2>/dev/null; }
has_sshd() { [[ -x /usr/sbin/sshd && -x /usr/lib/openssh/sftp-server && -x /usr/bin/ssh-keygen ]]; }

available() {
  case "$1" in
    S1|S2|S3) has_pyftpdlib ;;
    S4|S5) has_pyftpdlib && has_pyopenssl ;;
    S6) has_sshd ;;
    *) return 1 ;;
  esac
}

unavailable_reason() {
  case "$1" in
    S1|S2|S3) has_pyftpdlib || echo "pyftpdlib unavailable" ;;
    S4|S5)
      if ! has_pyftpdlib; then echo "pyftpdlib unavailable"
      elif ! has_pyopenssl; then echo "pyOpenSSL unavailable (S4/S5 TLS SKIP)"
      fi ;;
    S6) has_sshd || echo "isolated sshd unavailable" ;;
  esac
}

resolve_ports() {
  mkdir -p "$STATE" "$LOGS"
  : > "$ENV_FILE"
  local i id var port fallback
  for i in "${!ALL_IDS[@]}"; do
    id="${ALL_IDS[$i]}"
    var="$(port_env_name "$id")"
    port="${!var:-${DEFAULT_PORTS[$i]}}"
    if [[ "${MOFTP_TEST_AUTO_PORTS:-0}" == "1" ]] || port_in_use "$port"; then
      fallback="$(free_port)"
      info "port $port for $id busy (or auto-ports requested); using $fallback"
      port="$fallback"
    fi
    printf '%s=%s\n' "$var" "$port" >> "$ENV_FILE"
  done
  # shellcheck disable=SC1090
  source "$ENV_FILE"
}

write_env() {
  cat >> "$ENV_FILE" <<EOF
MOFTP_TEST_ROOT=$ROOT
MOFTP_TEST_HOME=$ROOT/home
MOFTP_TEST_CA=$STATE/cert.pem
MOFTP_TEST_SSH_KEY=$ROOT/sftp/etc/client_key
MOFTP_TEST_KNOWN_HOSTS=$ROOT/home/.ssh/known_hosts
MOFTP_TEST_USER=$FTP_USER
MOFTP_TEST_PASS=$FTP_PASS
MOFTP_TEST_SFTP_USER=$USER_NAME
MOFTP_TEST_FIXTURE=$ROOT/tree
MOFTP_TEST_MANIFEST=$ROOT/tree.manifest
MOFTP_TEST_SHA256=$ROOT/tree.sha256
MOFTP_TEST_S3_LOG=$LOGS/s3.log
MOFTP_TEST_S1_URL=ftp://$FTP_USER:$FTP_PASS@127.0.0.1:$MOFTP_PORT_S1
MOFTP_TEST_S2_URL=ftp://$FTP_USER:$FTP_PASS@127.0.0.1:$MOFTP_PORT_S2
MOFTP_TEST_S3_URL=ftp://$FTP_USER:$FTP_PASS@127.0.0.1:$MOFTP_PORT_S3
MOFTP_TEST_S4_URL=ftpes://$FTP_USER:$FTP_PASS@127.0.0.1:$MOFTP_PORT_S4
MOFTP_TEST_S5_URL=ftps://$FTP_USER:$FTP_PASS@127.0.0.1:$MOFTP_PORT_S5
MOFTP_TEST_S6_URL=sftp://$USER_NAME@127.0.0.1:$MOFTP_PORT_S6
EOF
}

pid_file() { echo "$STATE/$1.pid"; }

kill_tree() {
  local pid="$1" id="${2:-}"
  [[ -n "$pid" && "$pid" =~ ^[0-9]+$ ]] || return 0
  # Kill process group first (setsid children), then the PID itself.
  kill -TERM -- "-$pid" 2>/dev/null || true
  kill -TERM "$pid" 2>/dev/null || true
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.05
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -KILL -- "-$pid" 2>/dev/null || true
    kill -KILL "$pid" 2>/dev/null || true
  fi
  # OpenSSH forks session children into their own process groups.
  if [[ "$id" == "S6" && -f "$LOGS/s6.log" ]]; then
    local child
    while read -r child; do
      [[ "$child" =~ ^[0-9]+$ ]] && kill -KILL -- "-$child" 2>/dev/null || true
    done < <(sed -n 's/.*User child is on pid \([0-9]*\).*/\1/p' "$LOGS/s6.log" | sort -u)
  fi
}

do_stop() {
  local id file pid
  if [[ -d "$STATE" ]]; then
    for id in "${ALL_IDS[@]}"; do
      file="$(pid_file "$id")"
      if [[ -f "$file" ]]; then
        pid="$(cat "$file" 2>/dev/null || true)"
        kill_tree "$pid" "$id"
        rm -f "$file"
      fi
    done
  fi
  # Sweep any orphaned processes launched with our state tag.
  if [[ -f "$STATE/children.list" ]]; then
    while read -r pid; do
      kill_tree "$pid"
    done < "$STATE/children.list"
  fi
  if [[ "${MOFTP_TEST_KEEP:-0}" != "1" ]]; then
    # Clients (e.g. lftp without unix.mode facts) may leave 000-mode dirs.
    chmod -R u+rwx "$ROOT" 2>/dev/null || true
    rm -rf "$ROOT"
  fi
}

cleanup_partial() {
  info "cleaning up test servers"
  do_stop
}
trap '' EXIT

start_one() {
  local id="$1" cmd=() log="$LOGS/$id.log" pid
  local port_var="MOFTP_PORT_$id"
  local port="${!port_var}"
  [[ -f "$(pid_file "$id")" ]] && return 0
  : > "$log"
  case "$id" in
    S1)
      cmd=(python3 "$SCRIPT_DIR/servers/pyftpd_std.py"
           --port "$MOFTP_PORT_S1" --root "$ROOT/s1_root"
           --user "$FTP_USER" --pass "$FTP_PASS")
      ;;
    S2)
      cmd=(python3 "$SCRIPT_DIR/servers/pyftpd_legacy.py"
           --port "$MOFTP_PORT_S2" --root "$ROOT/s2_root"
           --user "$FTP_USER" --pass "$FTP_PASS"
           --no-mlsd --no-rest --no-size --no-mdtm)
      ;;
    S3)
      local pxy=()
      [[ -n "${MOFTP_S3_DROP_AFTER:-}" ]] && pxy+=(--drop-after "$MOFTP_S3_DROP_AFTER")
      [[ -n "${MOFTP_S3_DROP_RESPONSE_AFTER:-}" ]] && pxy+=(--drop-response-after "$MOFTP_S3_DROP_RESPONSE_AFTER")
      [[ -n "${MOFTP_S3_DISABLE_CMD:-}" ]] && pxy+=(--disable-cmd "$MOFTP_S3_DISABLE_CMD")
      [[ -n "${MOFTP_S3_LATENCY:-}" ]] && pxy+=(--latency "$MOFTP_S3_LATENCY")
      cmd=(python3 "$SCRIPT_DIR/servers/fault_proxy.py"
           --listen "$MOFTP_PORT_S3" --upstream "$MOFTP_PORT_S1"
           --log "$LOGS/s3.log" "${pxy[@]}")
      ;;
    S4)
      cmd=(python3 "$SCRIPT_DIR/servers/pyftpd_tls.py"
           --mode explicit --port "$MOFTP_PORT_S4" --root "$ROOT/s4_root"
           --user "$FTP_USER" --pass "$FTP_PASS"
           --cert "$STATE/cert.pem" --key "$STATE/key.pem")
      ;;
    S5)
      cmd=(python3 "$SCRIPT_DIR/servers/pyftpd_tls.py"
           --mode implicit --port "$MOFTP_PORT_S5" --root "$ROOT/s5_root"
           --user "$FTP_USER" --pass "$FTP_PASS"
           --cert "$STATE/cert.pem" --key "$STATE/key.pem")
      ;;
    S6)
      setup_sshd
      cmd=(/usr/sbin/sshd -f "$ROOT/sftp/etc/sshd_config" -D -e)
      ;;
    *) die "unknown server id '$id'" ;;
  esac

  setsid "${cmd[@]}" </dev/null >>"$log" 2>&1 &
  pid=$!
  echo "$pid" >> "$STATE/children.list"
  local tries=0
  while ! port_alive "$port"; do
    if ! kill -0 "$pid" 2>/dev/null; then
      info "$id exited early; log tail:"
      tail -n 15 "$log" >&2 || true
      return 1
    fi
    tries=$((tries + 1))
    [[ $tries -ge 100 ]] && { info "$id did not listen on port $port"; return 1; }
    sleep 0.05
  done
  echo "$pid" > "$(pid_file "$id")"
  info "$id started pid=$pid port=$port"
}

setup_sshd() {
  local sf="$ROOT/sftp" home="$ROOT/home"
  local etc="$sf/etc" rundir="$sf/run" homeuser="$sf/home/$USER_NAME"
  mkdir -p "$etc" "$rundir" "$homeuser/.ssh" "$home/.ssh"
  [[ -f "$etc/host_key" ]] || ssh-keygen -q -t ed25519 -N '' -f "$etc/host_key"
  [[ -f "$etc/client_key" ]] || ssh-keygen -q -t ed25519 -N '' -f "$etc/client_key"
  chmod 600 "$etc/host_key" "$etc/client_key"
  cp "$etc/client_key.pub" "$homeuser/.ssh/authorized_keys"
  cp "$etc/client_key" "$home/.ssh/id_ed25519"
  cp "$etc/client_key.pub" "$home/.ssh/id_ed25519.pub"
  chmod 600 "$home/.ssh/id_ed25519"
  # known_hosts from the generated host public key (port is non-standard).
  local keytype keydata
  read -r keytype keydata _ < "$etc/host_key.pub"
  printf '[127.0.0.1]:%s %s %s\n' "$MOFTP_PORT_S6" "$keytype" "$keydata" > "$home/.ssh/known_hosts"
  cp "$home/.ssh/known_hosts" "$etc/known_hosts"
  cat > "$etc/sshd_config" <<EOF
Port $MOFTP_PORT_S6
ListenAddress 127.0.0.1
HostKey $etc/host_key
PidFile $rundir/sshd.pid
UsePAM no
PasswordAuthentication no
PubkeyAuthentication yes
KbdInteractiveAuthentication no
PermitRootLogin no
Subsystem sftp /usr/lib/openssh/sftp-server -d $ROOT/s6_root
AuthorizedKeysFile $homeuser/.ssh/authorized_keys
ChrootDirectory none
StrictModes no
AllowUsers $USER_NAME
MaxAuthTries 6
LogLevel VERBOSE
EOF
}

setup_fixture() {
  mkdir -p "$ROOT" "$STATE" "$LOGS"
  python3 "$SCRIPT_DIR/fixtures/make_tree.py" "$ROOT/tree" \
    --manifest "$ROOT/tree.manifest" --sha256 "$ROOT/tree.sha256"
  for id in S1 S2 S4 S5 S6; do
    local dir="$ROOT/$(echo "$id" | tr '[:upper:]' '[:lower:]')_root"
    mkdir -p "$dir"
    cp -a "$ROOT/tree/." "$dir/"
  done
  mkdir -p "$ROOT/home" "$ROOT/out"
  # Self-signed certificate for S4/S5 (CN=localhost, SAN=127.0.0.1).
  if has_pyopenssl && [[ ! -f "$STATE/cert.pem" ]]; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
      -keyout "$STATE/key.pem" -out "$STATE/cert.pem" \
      -subj '/CN=localhost' \
      -addext 'basicConstraints=critical,CA:FALSE' \
      -addext 'keyUsage=digitalSignature,keyEncipherment' \
      -addext 'extendedKeyUsage=serverAuth' \
      -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' \
      >/dev/null 2>&1 || true
  fi
}

do_start() {
  local ids=("$@")
  if [[ ${#ids[@]} -eq 0 ]]; then
    ids=("${ALL_IDS[@]}")
  fi
  for id in "${ids[@]}"; do
    case "$id" in
      S1|S2|S3|S4|S5|S6) ;;
      *) die "unknown server id '$id' (expected S1..S6)" ;;
    esac
  done
  has_pyftpdlib || die "python3 pyftpdlib is required"
  do_stop
  setup_fixture
  resolve_ports
  # S3 depends on S1; start S1 first regardless of argument order.
  local ordered=() id
  for id in "${ids[@]}"; do [[ "$id" == "S1" ]] && ordered+=(S1); done
  for id in "${ids[@]}"; do [[ "$id" != "S1" ]] && ordered+=("$id"); done
  for id in "${ordered[@]}"; do
    if ! available "$id"; then
      info "SKIP $id: $(unavailable_reason "$id")"
      continue
    fi
    if ! start_one "$id"; then
      cleanup_partial
      die "failed to start $id (see $LOGS/$id.log)"
    fi
  done
  write_env
  do_status
}

do_reset() {
  local ids=("$@")
  [[ ${#ids[@]} -gt 0 ]] || ids=(${ALL_IDS[@]})
  for id in "${ids[@]}"; do
    case "$id" in
      S1|S2|S4|S5|S6)
        local dir="$ROOT/$(echo "$id" | tr '[:upper:]' '[:lower:]')_root"
        rm -rf "$dir"
        mkdir -p "$dir"
        cp -a "$ROOT/tree/." "$dir/"
        info "reset $id fixture root"
        ;;
      S3)
        : > "$LOGS/s3.log"
        info "reset S3 proxy log"
        ;;
    esac
  done
}

do_status() {
  local id var port pid alive state url
  printf '%-4s %-8s %-10s %-8s %s\n' ID PORT PID STATE URL
  for id in "${ALL_IDS[@]}"; do
    var="$(port_env_name "$id")"
    port=""
    # Read from env file (which records the actual chosen ports).
    if [[ -f "$ENV_FILE" ]]; then
      local saved
      saved="$(sed -n "s/^${var}=//p" "$ENV_FILE" | tail -n1 || true)"
      [[ -n "$saved" ]] && port="$saved"
    fi
    if [[ -z "$port" ]]; then
      case "$id" in
        S1) port="${MOFTP_PORT_S1:-21001}" ;;
        S2) port="${MOFTP_PORT_S2:-21002}" ;;
        S3) port="${MOFTP_PORT_S3:-21003}" ;;
        S4) port="${MOFTP_PORT_S4:-21004}" ;;
        S5) port="${MOFTP_PORT_S5:-21005}" ;;
        S6) port="${MOFTP_PORT_S6:-22001}" ;;
      esac
    fi
    pid="$(cat "$(pid_file "$id")" 2>/dev/null || echo '-')"
    if port_alive "$port"; then alive=RUNNING; else alive=STOPPED; fi
    if [[ "$alive" == STOPPED ]] && ! available "$id"; then state="SKIP:$(unavailable_reason "$id")"; else state="-"; fi
    case "$id" in
      S4) url="ftpes://$FTP_USER:***@127.0.0.1:$port" ;;
      S5) url="ftps://$FTP_USER:***@127.0.0.1:$port" ;;
      S6) url="sftp://$USER_NAME@127.0.0.1:$port" ;;
      *) url="ftp://$FTP_USER:***@127.0.0.1:$port" ;;
    esac
    printf '%-4s %-8s %-10s %-8s %s\n' "$id" "$port" "$pid" "$alive${state:+ $state}" "$url"
  done
}

cmd="${1:-help}"
shift || true
case "$cmd" in
  start)
    trap cleanup_partial ERR INT TERM
    do_start "$@"
    trap - ERR INT TERM
    ;;
  stop)
    trap - EXIT
    do_stop
    info "stopped"
    ;;
  status)
    do_status
    ;;
  reset)
    [[ -d "$ROOT/tree" ]] || die "no matrix running (run 'start' first)"
    do_reset "$@"
    ;;
  env)
    [[ -f "$ENV_FILE" ]] || die "no running matrix (run 'start' first)"
    sed 's/^/export /' "$ENV_FILE"
    ;;
  run)
    trap cleanup_partial EXIT INT TERM
    do_start
    set -a
    # shellcheck disable=SC1090
    source "$ENV_FILE"
    set +a
    export MOFTP_TEST_SERVERS=1
    "$@"
    ;;
  fixture)
    [[ $# -eq 1 ]] || die "usage: fixture <dir>"
    python3 "$SCRIPT_DIR/fixtures/make_tree.py" "$1" \
      --manifest "$1.manifest" --sha256 "$1.sha256"
    ;;
  help|-h|--help)
    sed -n '2,20p' "${BASH_SOURCE[0]}"
    ;;
  *)
    die "unknown subcommand '$cmd' (start|stop|status|env|run|fixture|help)"
    ;;
esac

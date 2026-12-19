#!/usr/bin/env bash
set -euo pipefail

# Install autodroid-cloud.service for systemd.
# Uses a single optional .env file for DB secrets and Environment= for defaults.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEFAULT_REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

SERVICE_NAME="autodroid-cloud.service"
REPO_DIR="$DEFAULT_REPO_DIR"
BIN_PATH=""
ENV_FILE=""
UNIT_PATH="/etc/systemd/system/$SERVICE_NAME"
SERVICE_USER="main-server"
BIND_HOST="127.0.0.1"
BIND_PORT="8113"
DRY_RUN=false
NO_START=false

log_info() { printf '[INFO] %s\n' "$*"; }
log_err() { printf '[ERROR] %s\n' "$*" >&2; }

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Options:
  --repo-dir DIR      Repository root (default: $DEFAULT_REPO_DIR).
  --bin PATH          Path to autodroid-cloud binary (default: <repo-dir>/target/release/autodroid-cloud).
  --env-file PATH     Path to optional .env file (default: <repo-dir>/.env).
  --unit-path PATH    Systemd unit path (default: $UNIT_PATH).
  --user USER         Linux user to run service (default: $SERVICE_USER).
  --host HOST         Default bind host (default: $BIND_HOST).
  --port PORT         Default bind port (default: $BIND_PORT).
  --no-start          Enable unit without starting immediately.
  --dry-run           Print rendered unit without writing or calling systemctl.
  -h, --help          Show this help message and exit.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --repo-dir) [[ $# -ge 2 ]] || { log_err "--repo-dir requires a value."; exit 1; }; REPO_DIR="$2"; shift 2 ;;
        --repo-dir=*) REPO_DIR="${1#*=}"; shift ;;
        --bin) [[ $# -ge 2 ]] || { log_err "--bin requires a value."; exit 1; }; BIN_PATH="$2"; shift 2 ;;
        --bin=*) BIN_PATH="${1#*=}"; shift ;;
        --env-file) [[ $# -ge 2 ]] || { log_err "--env-file requires a value."; exit 1; }; ENV_FILE="$2"; shift 2 ;;
        --env-file=*) ENV_FILE="${1#*=}"; shift ;;
        --unit-path) [[ $# -ge 2 ]] || { log_err "--unit-path requires a value."; exit 1; }; UNIT_PATH="$2"; shift 2 ;;
        --unit-path=*) UNIT_PATH="${1#*=}"; shift ;;
        --user) [[ $# -ge 2 ]] || { log_err "--user requires a value."; exit 1; }; SERVICE_USER="$2"; shift 2 ;;
        --user=*) SERVICE_USER="${1#*=}"; shift ;;
        --host) [[ $# -ge 2 ]] || { log_err "--host requires a value."; exit 1; }; BIND_HOST="$2"; shift 2 ;;
        --host=*) BIND_HOST="${1#*=}"; shift ;;
        --port) [[ $# -ge 2 ]] || { log_err "--port requires a value."; exit 1; }; BIND_PORT="$2"; shift 2 ;;
        --port=*) BIND_PORT="${1#*=}"; shift ;;
        --no-start) NO_START=true; shift ;;
        --dry-run) DRY_RUN=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) log_err "Unknown option: $1"; usage >&2; exit 1 ;;
    esac
done

if ! [[ "$BIND_PORT" =~ ^[0-9]+$ ]] || (( BIND_PORT < 1 || BIND_PORT > 65535 )); then
    log_err "Invalid --port '$BIND_PORT'. Expected an integer between 1 and 65535."
    exit 1
fi

[[ -n "$BIN_PATH" ]] || BIN_PATH="$REPO_DIR/target/release/autodroid-cloud"
[[ -n "$ENV_FILE" ]] || ENV_FILE="$REPO_DIR/.env"

UNIT_CONTENT="$(cat <<EOF
[Unit]
Description=AutoDroid v2 Asodya Cloud Management API
After=network-online.target postgresql.service
Wants=network-online.target

[Service]
Type=simple
User=$SERVICE_USER
WorkingDirectory=$REPO_DIR
# Non-secret defaults. Leave HOST and PORT unset in .env when sharing one .env with engine.
Environment=HOST=$BIND_HOST
Environment=PORT=$BIND_PORT
EnvironmentFile=-$ENV_FILE
ExecStart=$BIN_PATH
Restart=on-failure
RestartSec=5
StandardOutput=journal
StandardError=journal
SyslogIdentifier=autodroid-cloud
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF
)"

if [[ "$DRY_RUN" == true ]]; then
    log_info "[dry-run] Would write $UNIT_PATH:"
    printf '%s\n' "$UNIT_CONTENT"
    log_info "[dry-run] Would run: systemctl daemon-reload"
    if [[ "$NO_START" == true ]]; then
        log_info "[dry-run] Would run: systemctl enable $SERVICE_NAME"
    else
        log_info "[dry-run] Would run: systemctl enable --now $SERVICE_NAME"
    fi
    exit 0
fi

if [[ ! -x "$BIN_PATH" ]]; then
    log_err "Binary not found or not executable: $BIN_PATH"
    log_err "Build it first with: nice -n 10 cargo build --release --bin autodroid-cloud --jobs 3"
    exit 1
fi

if [[ "$(id -u)" -ne 0 ]]; then
    log_err "Root privileges are required to install $UNIT_PATH. Rerun with sudo."
    exit 1
fi

printf '%s\n' "$UNIT_CONTENT" > "$UNIT_PATH"
chmod 0644 "$UNIT_PATH"
log_info "Installed unit file: $UNIT_PATH"

systemctl daemon-reload
if [[ "$NO_START" == true ]]; then
    systemctl enable "$SERVICE_NAME"
    log_info "Enabled $SERVICE_NAME without starting."
else
    systemctl enable --now "$SERVICE_NAME"
    log_info "Enabled and started $SERVICE_NAME."
fi

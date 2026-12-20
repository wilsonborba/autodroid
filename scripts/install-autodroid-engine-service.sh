#!/usr/bin/env bash
set -euo pipefail

# Install autodroid-engine.service for systemd.
# Uses a single optional .env file for secrets and Environment= for defaults.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEFAULT_REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

SERVICE_NAME="autodroid-engine.service"
REPO_DIR="$DEFAULT_REPO_DIR"
BIN_PATH=""
ENV_FILE=""
CONFIG_PATH=""
UNIT_PATH="/etc/systemd/system/$SERVICE_NAME"
TARGET_OS="auto"
SERVICE_USER="main-server"
BIND_HOST="0.0.0.0"
BIND_PORT="7777"
DRY_RUN=false
NO_START=false

log_info() { printf '[INFO] %s\n' "$*"; }
log_err() { printf '[ERROR] %s\n' "$*" >&2; }

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Options:
  --repo-dir DIR      Repository root (default: $DEFAULT_REPO_DIR).
  --bin PATH          Path to autodroid-engine binary (default: <repo-dir>/target/release/autodroid-engine).
  --env-file PATH     Path to optional .env file (default: <repo-dir>/.env).
  --config PATH       Optional path to non-secret engine.conf.
  --unit-path PATH    Service file destination path.
  --os OS             Target OS service manager: auto, linux, darwin, freebsd (default: auto).
  --user USER         Service user (default: $SERVICE_USER).
  --host HOST         Default bind host (default: $BIND_HOST).
  --port PORT         Default bind port (default: $BIND_PORT).
  --no-start          Enable service without starting immediately.
  --dry-run           Print rendered service definition without writing or activating.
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
        --config) [[ $# -ge 2 ]] || { log_err "--config requires a value."; exit 1; }; CONFIG_PATH="$2"; shift 2 ;;
        --config=*) CONFIG_PATH="${1#*=}"; shift ;;
        --unit-path) [[ $# -ge 2 ]] || { log_err "--unit-path requires a value."; exit 1; }; UNIT_PATH="$2"; shift 2 ;;
        --unit-path=*) UNIT_PATH="${1#*=}"; shift ;;
        --os) [[ $# -ge 2 ]] || { log_err "--os requires a value."; exit 1; }; TARGET_OS="$2"; shift 2 ;;
        --os=*) TARGET_OS="${1#*=}"; shift ;;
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

if [[ "$TARGET_OS" == "auto" ]]; then
    case "$(uname -s)" in
        Linux) TARGET_OS="linux" ;;
        Darwin) TARGET_OS="darwin" ;;
        FreeBSD) TARGET_OS="freebsd" ;;
        *) TARGET_OS="linux" ;;
    esac
fi

[[ -n "$BIN_PATH" ]] || BIN_PATH="$REPO_DIR/target/release/autodroid-engine"
[[ -n "$ENV_FILE" ]] || ENV_FILE="$REPO_DIR/.env"

if [[ "$TARGET_OS" == "darwin" ]]; then
    [[ "$UNIT_PATH" != "/etc/systemd/system/$SERVICE_NAME" ]] || UNIT_PATH="${HOME:-/tmp}/Library/LaunchAgents/com.asodya.autodroid-engine.plist"
    UNIT_CONTENT="$(cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.asodya.autodroid-engine</string>
    <key>ProgramArguments</key>
    <array>
        <string>$BIN_PATH</string>
    </array>
    <key>WorkingDirectory</key>
    <string>$REPO_DIR</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOST</key>
        <string>$BIND_HOST</string>
        <key>PORT</key>
        <string>$BIND_PORT</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>
EOF
)"
    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would write macOS launchd plist $UNIT_PATH:"
        printf '%s\n' "$UNIT_CONTENT"
        exit 0
    fi
    mkdir -p "$(dirname "$UNIT_PATH")"
    printf '%s\n' "$UNIT_CONTENT" > "$UNIT_PATH"
    chmod 0644 "$UNIT_PATH"
    log_info "Installed launchd plist: $UNIT_PATH"
    if [[ "$NO_START" != true ]]; then
        launchctl load -w "$UNIT_PATH" || true
    fi
    exit 0
fi

if [[ "$TARGET_OS" == "freebsd" ]]; then
    [[ "$UNIT_PATH" != "/etc/systemd/system/$SERVICE_NAME" ]] || UNIT_PATH="/usr/local/etc/rc.d/autodroid_engine"
    UNIT_CONTENT="$(cat <<EOF
#!/bin/sh
# PROVIDE: autodroid_engine
# REQUIRE: NETWORKING
# KEYWORD: shutdown

. /etc/rc.subr

name="autodroid_engine"
rcvar="autodroid_engine_enable"

load_rc_config \$name
: \${autodroid_engine_enable:="NO"}
: \${autodroid_engine_user:="$SERVICE_USER"}

pidfile="/var/run/\${name}.pid"
command="/usr/sbin/daemon"
procname="$BIN_PATH"
command_args="-f -p \${pidfile} -u \${autodroid_engine_user} \${procname}"
export HOST="$BIND_HOST"
export PORT="$BIND_PORT"

run_rc_command "\$1"
EOF
)"
    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would write FreeBSD rc.d script $UNIT_PATH:"
        printf '%s\n' "$UNIT_CONTENT"
        exit 0
    fi
    if [[ "$(id -u)" -ne 0 ]]; then
        log_err "Root privileges are required to install $UNIT_PATH. Rerun with sudo."
        exit 1
    fi
    printf '%s\n' "$UNIT_CONTENT" > "$UNIT_PATH"
    chmod 0755 "$UNIT_PATH"
    log_info "Installed FreeBSD rc.d script: $UNIT_PATH"
    sysrc autodroid_engine_enable=YES || true
    if [[ "$NO_START" != true ]]; then
        service autodroid_engine start
    fi
    exit 0
fi

CONFIG_ENV_LINE=""
if [[ -n "$CONFIG_PATH" ]]; then
    CONFIG_ENV_LINE="Environment=AUTODROID_CONFIG_PATH=$CONFIG_PATH"
fi

UNIT_CONTENT="$(cat <<EOF
[Unit]
Description=AutoDroid v2 Local Device Automation Engine
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$SERVICE_USER
WorkingDirectory=$REPO_DIR
# Non-secret defaults. Leave HOST and PORT unset in .env when sharing one .env with cloud.
Environment=HOST=$BIND_HOST
Environment=PORT=$BIND_PORT
${CONFIG_ENV_LINE:+$CONFIG_ENV_LINE
}EnvironmentFile=-$ENV_FILE
ExecStart=$BIN_PATH
Restart=on-failure
RestartSec=5
TimeoutStopSec=45
KillMode=control-group
StandardOutput=journal
StandardError=journal
SyslogIdentifier=autodroid-engine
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
    log_err "Build it first with: nice -n 10 cargo build --release --bin autodroid-engine --jobs 3"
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

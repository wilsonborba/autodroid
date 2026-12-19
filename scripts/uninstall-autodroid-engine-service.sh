#!/usr/bin/env bash
set -euo pipefail

# Uninstall autodroid-engine.service from systemd.

SERVICE_NAME="autodroid-engine.service"
UNIT_PATH="/etc/systemd/system/$SERVICE_NAME"
DRY_RUN=false

log_info() { printf '[INFO] %s\n' "$*"; }
log_err() { printf '[ERROR] %s\n' "$*" >&2; }

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Options:
  --unit-path PATH    Systemd unit path (default: $UNIT_PATH).
  --dry-run           Print actions without changing systemd state.
  -h, --help          Show this help message and exit.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --unit-path) [[ $# -ge 2 ]] || { log_err "--unit-path requires a value."; exit 1; }; UNIT_PATH="$2"; shift 2 ;;
        --unit-path=*) UNIT_PATH="${1#*=}"; shift ;;
        --dry-run) DRY_RUN=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) log_err "Unknown option: $1"; usage >&2; exit 1 ;;
    esac
done

if [[ "$DRY_RUN" == true ]]; then
    log_info "[dry-run] Would stop and disable $SERVICE_NAME"
    log_info "[dry-run] Would remove $UNIT_PATH"
    log_info "[dry-run] Would run: systemctl daemon-reload"
    exit 0
fi

if [[ "$(id -u)" -ne 0 ]]; then
    log_err "Root privileges are required to remove $UNIT_PATH. Rerun with sudo."
    exit 1
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl stop "$SERVICE_NAME" || true
    systemctl disable "$SERVICE_NAME" || true
fi

if [[ -f "$UNIT_PATH" ]]; then
    rm -f "$UNIT_PATH"
    log_info "Removed $UNIT_PATH"
else
    log_info "Unit file not present: $UNIT_PATH"
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload
fi

log_info "Uninstalled $SERVICE_NAME."

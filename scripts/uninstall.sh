#!/usr/bin/env bash
set -euo pipefail

# AutoDroid v2 clean uninstaller.
# Removes AutoDroid-managed ADB ONLY when adb_managed=true and the path is
# inside the AutoDroid managed directory. Never deletes a reused system ADB.

SCRIPT_NAME="$(basename "$0")"
CONFIG_DIR="${AUTODROID_CONFIG_DIR:-}"
CONFIG_FILE=""
INSTALL_DIR="${AUTODROID_HOME:-}"
ENV_FILE=""
PURGE_DATA=false
DRY_RUN=false
ASSUME_YES=false

CFG_INSTALL_DIR=""
CFG_ENV_FILE=""
CFG_ADB_PATH=""
CFG_ADB_MANAGED="false"

log_info() {
    printf '[INFO] %s\n' "$*"
}

log_warn() {
    printf '[WARN] %s\n' "$*" >&2
}

log_err() {
    printf '[ERROR] %s\n' "$*" >&2
}

usage() {
    cat <<EOF
Usage: $SCRIPT_NAME [options]

Options:
  --config FILE         Path to engine.conf.
  --config-dir DIR      Directory containing engine.conf.
  --install-dir DIR     AutoDroid managed install directory fallback.
  --purge-data          Remove var/ (including default browser profiles) and .env.
  --dry-run             Print actions without deleting files or stopping services.
  --yes, -y             Skip confirmation prompt.
  -h, --help            Show this help message and exit.
EOF
}

parse_args() {
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --config)
                [[ $# -ge 2 ]] || { log_err "--config requires a value."; exit 1; }
                CONFIG_FILE="$2"
                shift 2
                ;;
            --config=*)
                CONFIG_FILE="${1#*=}"
                shift
                ;;
            --config-dir)
                [[ $# -ge 2 ]] || { log_err "--config-dir requires a value."; exit 1; }
                CONFIG_DIR="$2"
                shift 2
                ;;
            --config-dir=*)
                CONFIG_DIR="${1#*=}"
                shift
                ;;
            --install-dir)
                [[ $# -ge 2 ]] || { log_err "--install-dir requires a value."; exit 1; }
                INSTALL_DIR="$2"
                shift 2
                ;;
            --install-dir=*)
                INSTALL_DIR="${1#*=}"
                shift
                ;;
            --purge-data)
                PURGE_DATA=true
                shift
                ;;
            --dry-run)
                DRY_RUN=true
                shift
                ;;
            --yes|-y)
                ASSUME_YES=true
                shift
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                log_err "Unknown option: $1"
                usage >&2
                exit 1
                ;;
        esac
    done
}

resolve_config_file() {
    if [[ -n "$CONFIG_FILE" ]]; then
        CONFIG_DIR="$(dirname "$CONFIG_FILE")"
        return 0
    fi

    if [[ -z "$CONFIG_DIR" ]]; then
        if [[ "$(id -u)" -eq 0 ]]; then
            CONFIG_DIR="/etc/autodroid"
        else
            CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME:-/tmp}/.config}/autodroid"
        fi
    fi

    CONFIG_FILE="$CONFIG_DIR/engine.conf"
}

load_config_safely() {
    if [[ ! -f "$CONFIG_FILE" ]]; then
        log_warn "Config file not found at $CONFIG_FILE. Using fallback paths only."
        return 0
    fi

    local line key value
    while IFS= read -r line || [[ -n "$line" ]]; do
        case "$line" in
            ""|\#*) continue ;;
        esac
        if [[ "$line" != *=* ]]; then
            continue
        fi
        key="${line%%=*}"
        value="${line#*=}"
        case "$key" in
            install_dir) CFG_INSTALL_DIR="$value" ;;
            env_file) CFG_ENV_FILE="$value" ;;
            adb_path) CFG_ADB_PATH="$value" ;;
            adb_managed) CFG_ADB_MANAGED="$value" ;;
            *) ;;
        esac
    done < "$CONFIG_FILE"
}

confirm_uninstall() {
    if [[ "$ASSUME_YES" == true ]] || [[ "$DRY_RUN" == true ]]; then
        return 0
    fi
    if [[ ! -t 0 ]]; then
        log_err "Non-interactive uninstall requires --yes or --dry-run."
        exit 1
    fi

    local reply
    read -r -p "Remove AutoDroid installation at $INSTALL_DIR? [y/N]: " reply || reply=""
    case "$reply" in
        y|Y|yes|YES) return 0 ;;
        *)
            log_info "Uninstall cancelled."
            exit 0
            ;;
    esac
}

stop_systemd_service() {
    local unit_path="/etc/systemd/system/autodroid-engine.service"
    if [[ ! -f "$unit_path" ]]; then
        return 0
    fi

    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would stop, disable, and remove $unit_path"
        return 0
    fi

    if ! command -v systemctl >/dev/null 2>&1; then
        log_warn "systemctl not found; leaving $unit_path in place."
        return 0
    fi

    if [[ "$(id -u)" -eq 0 ]]; then
        systemctl stop autodroid-engine.service || true
        systemctl disable autodroid-engine.service || true
        rm -f "$unit_path"
        systemctl daemon-reload || true
        log_info "Stopped and removed $unit_path."
    else
        log_warn "Non-root uninstall: run 'sudo systemctl disable --now autodroid-engine.service && sudo rm -f $unit_path && sudo systemctl daemon-reload' to remove the service."
    fi
}

remove_managed_adb() {
    local managed_dir="$INSTALL_DIR/bin/platform-tools"

    if [[ "$CFG_ADB_MANAGED" != "true" ]]; then
        if [[ -n "$CFG_ADB_PATH" ]]; then
            log_info "Preserving reused system ADB at $CFG_ADB_PATH (adb_managed=$CFG_ADB_MANAGED)."
        else
            log_info "No AutoDroid-managed ADB recorded; nothing to remove."
        fi
        return 0
    fi

    if [[ -z "$CFG_ADB_PATH" ]]; then
        log_warn "adb_managed=true but adb_path is empty; skipping ADB removal."
        return 0
    fi

    case "$CFG_ADB_PATH" in
        "$managed_dir"/*) ;;
        *)
            log_warn "Refusing to remove ADB path '$CFG_ADB_PATH' because it is outside '$managed_dir'."
            return 0
            ;;
    esac

    if [[ -z "$INSTALL_DIR" || "$INSTALL_DIR" == "/" || "$INSTALL_DIR" == "${HOME:-}" ]]; then
        log_warn "Refusing to remove managed ADB from unsafe install_dir '$INSTALL_DIR'."
        return 0
    fi

    if [[ -d "$managed_dir" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would remove AutoDroid-managed ADB directory $managed_dir"
        else
            rm -rf "$managed_dir"
            log_info "Removed AutoDroid-managed ADB directory $managed_dir"
        fi
    else
        log_info "Managed ADB directory already absent: $managed_dir"
    fi
}

remove_config_and_data() {
    local bin_dir="$INSTALL_DIR/bin"
    local var_dir="$INSTALL_DIR/var"
    local cache_dir="$INSTALL_DIR/.cache"

    # The installer may share bin/ with a browser the user chose to reuse.
    # Only remove the dedicated directory created by browser-install.sh.
    local browser_dir="$bin_dir/browser"
    if [[ -L "$bin_dir" || -L "$browser_dir" ]]; then
        log_warn "Preserving linked browser directory $browser_dir."
    elif [[ -f "$browser_dir/.autodroid-managed" && ! -L "$browser_dir/.autodroid-managed" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would remove AutoDroid-managed browser $browser_dir"
        else
            rm -rf "$browser_dir"
            log_info "Removed AutoDroid-managed browser $browser_dir"
        fi
    elif [[ -d "$browser_dir" ]]; then
        log_info "Preserving unmanaged browser directory $browser_dir."
    fi

    if [[ -d "$bin_dir" && ! -L "$bin_dir" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would remove AutoDroid binaries from $bin_dir"
        else
            rm -f "$bin_dir/autodroid-engine" "$bin_dir/autodroid-cloud"
            rmdir "$bin_dir" 2>/dev/null || true
            log_info "Removed AutoDroid binaries from $bin_dir"
        fi
    fi

    if [[ -d "$cache_dir" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would remove cache directory $cache_dir"
        else
            rm -rf "$cache_dir"
        fi
    fi

    if [[ -f "$CONFIG_FILE" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would remove config file $CONFIG_FILE"
        else
            rm -f "$CONFIG_FILE"
            log_info "Removed config file $CONFIG_FILE"
        fi
    fi

    if [[ "$PURGE_DATA" == true ]]; then
        if [[ -d "$var_dir" ]]; then
            if [[ "$DRY_RUN" == true ]]; then
                log_info "[dry-run] Would purge data directory $var_dir"
            else
                rm -rf "$var_dir"
                log_info "Purged data directory $var_dir"
            fi
        fi

        if [[ -n "$ENV_FILE" && -f "$ENV_FILE" ]]; then
            if [[ "$DRY_RUN" == true ]]; then
                log_info "[dry-run] Would purge environment file $ENV_FILE"
            else
                rm -f "$ENV_FILE"
                log_info "Purged environment file $ENV_FILE"
            fi
        fi

        if [[ -d "$INSTALL_DIR" && "$DRY_RUN" == false ]]; then
            rmdir "$INSTALL_DIR" 2>/dev/null || true
        fi
    else
        log_info "Preserved user data (pass --purge-data to remove $var_dir and $ENV_FILE)."
    fi

    if [[ -d "$CONFIG_DIR" && "$DRY_RUN" == false ]]; then
        rmdir "$CONFIG_DIR" 2>/dev/null || true
    fi

    if [[ -f "/etc/udev/rules.d/51-android.rules" ]]; then
        log_info "Note: /etc/udev/rules.d/51-android.rules was left in place. Remove it manually if no longer needed."
    fi
}

main() {
    parse_args "$@"
    resolve_config_file
    load_config_safely

    if [[ -z "$INSTALL_DIR" ]]; then
        if [[ -n "$CFG_INSTALL_DIR" ]]; then
            INSTALL_DIR="$CFG_INSTALL_DIR"
        elif [[ "$(id -u)" -eq 0 ]]; then
            INSTALL_DIR="/opt/autodroid"
        else
            INSTALL_DIR="${HOME:-/tmp}/.local/share/autodroid"
        fi
    fi

    if [[ -n "$CFG_ENV_FILE" ]]; then
        ENV_FILE="$CFG_ENV_FILE"
    else
        ENV_FILE="$INSTALL_DIR/.env"
    fi

    confirm_uninstall
    stop_systemd_service
    remove_managed_adb
    remove_config_and_data

    log_info "AutoDroid v2 uninstall completed."
}

main "$@"

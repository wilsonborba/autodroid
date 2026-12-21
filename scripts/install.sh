#!/usr/bin/env bash
set -euo pipefail

# AutoDroid v2 guided cross-OS installer (Linux, macOS, FreeBSD).
# Detects or installs ADB, writes non-secret config to engine.conf,
# keeps secrets strictly in .env (mode 0600), and prints or applies
# Linux USB udev rules when authorized.

SCRIPT_NAME="$(basename "$0")"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
DEFAULT_CLOUD_URL="https://api.asodya.com/apps/autodroid/v1"
PLATFORM_TOOLS_LINUX_URL="https://dl.google.com/android/repository/platform-tools-latest-linux.zip"
PLATFORM_TOOLS_DARWIN_URL="https://dl.google.com/android/repository/platform-tools-latest-darwin.zip"

NON_INTERACTIVE=false
DRY_RUN=false
SKIP_UDEV=false
ADB_MODE="auto"
BROWSER_MODE=""
BROWSER_PATH=""
BROWSER_ENABLED=false
BROWSER_MANAGED=false
DEFER_BROWSER_CHECK=false
BROWSER_ONLY=false
FULL_INSTALL_REQUESTED=false
CLOUD_MODE="standalone"
CLOUD_BASE_URL="${AUTODROID_CLOUD_URL:-$DEFAULT_CLOUD_URL}"
INSTALL_DIR="${AUTODROID_HOME:-}"
CONFIG_DIR="${AUTODROID_CONFIG_DIR:-}"
ENV_FILE="${AUTODROID_ENV_FILE:-}"
SERVICE_USER="${AUTODROID_SERVICE_USER:-$(id -un)}"
BIND_HOST="${AUTODROID_HOST:-0.0.0.0}"
BIND_PORT="${AUTODROID_PORT:-7777}"
CLI_CLOUD_MODE_SET=false
CLI_ADB_MODE_SET=false

TMP_DIR=""

cleanup() {
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT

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
  --non-interactive, --yes, -y   Run without prompts using defaults.
  --adb-mode MODE                ADB strategy: auto, reuse, or managed (default: auto).
  --browser-mode MODE            off, reuse or managed. Omit to keep prior settings (new: off).
  --browser-path FILE            Absolute Chrome/Chromium executable (implies reuse).
  --defer-browser-check          Stage reuse/managed, disabled until a verified rerun.
  --install-dir DIR              AutoDroid managed install directory.
  --config-dir DIR               Directory for non-secret engine.conf.
  --env-file FILE                Path to secret .env file (default: <install-dir>/.env).
  --cloud-mode MODE              Setup mode: standalone or enroll (default: standalone).
  --cloud-url URL                Asodya cloud API base URL (default: $DEFAULT_CLOUD_URL).
  --service-user USER            User that runs autodroid-engine (default: current user).
  --host HOST                    Engine bind host (default: 0.0.0.0).
  --port PORT                    Engine bind port (default: 7777).
  --skip-udev                    Skip Linux udev rule setup.
  --dry-run                      Print actions without downloading or changing files.
  -h, --help                     Show this help message and exit.

On an existing engine, the browser menu or browser flags update only the browser.
Specify ADB, cloud, host, port or service-user options for a full install.
EOF
}

parse_args() {
    while [[ $# -gt 0 ]]; do
        case "${1%%=*}" in
            --adb-mode|--cloud-mode|--cloud-url|--host|--port|--service-user) FULL_INSTALL_REQUESTED=true ;;
        esac
        case "$1" in
            --non-interactive|--yes|-y)
                NON_INTERACTIVE=true
                shift
                ;;
            --dry-run)
                DRY_RUN=true
                shift
                ;;
            --skip-udev)
                SKIP_UDEV=true
                shift
                ;;
            --browser-mode|--browser-path)
                [[ $# -ge 2 && -n "$2" ]] || { log_err "$1 requires a value."; exit 1; }
                if [[ "$1" == --browser-mode ]]; then BROWSER_MODE="$2"; else BROWSER_PATH="$2"; fi
                shift 2
                ;;
            --browser-mode=?*) BROWSER_MODE="${1#*=}"; shift ;;
            --browser-path=?*) BROWSER_PATH="${1#*=}"; shift ;;
            --defer-browser-check) DEFER_BROWSER_CHECK=true; shift ;;
            --adb-mode)
                [[ $# -ge 2 ]] || { log_err "--adb-mode requires a value."; exit 1; }
                ADB_MODE="$2"
                CLI_ADB_MODE_SET=true
                shift 2
                ;;
            --adb-mode=*)
                ADB_MODE="${1#*=}"
                CLI_ADB_MODE_SET=true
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
            --config-dir)
                [[ $# -ge 2 ]] || { log_err "--config-dir requires a value."; exit 1; }
                CONFIG_DIR="$2"
                shift 2
                ;;
            --config-dir=*)
                CONFIG_DIR="${1#*=}"
                shift
                ;;
            --env-file)
                [[ $# -ge 2 ]] || { log_err "--env-file requires a value."; exit 1; }
                ENV_FILE="$2"
                shift 2
                ;;
            --env-file=*)
                ENV_FILE="${1#*=}"
                shift
                ;;
            --cloud-mode)
                [[ $# -ge 2 ]] || { log_err "--cloud-mode requires a value."; exit 1; }
                CLOUD_MODE="$2"
                CLI_CLOUD_MODE_SET=true
                shift 2
                ;;
            --cloud-mode=*)
                CLOUD_MODE="${1#*=}"
                CLI_CLOUD_MODE_SET=true
                shift
                ;;
            --cloud-url)
                [[ $# -ge 2 ]] || { log_err "--cloud-url requires a value."; exit 1; }
                CLOUD_BASE_URL="$2"
                shift 2
                ;;
            --cloud-url=*)
                CLOUD_BASE_URL="${1#*=}"
                shift
                ;;
            --service-user)
                [[ $# -ge 2 ]] || { log_err "--service-user requires a value."; exit 1; }
                SERVICE_USER="$2"
                shift 2
                ;;
            --service-user=*)
                SERVICE_USER="${1#*=}"
                shift
                ;;
            --host)
                [[ $# -ge 2 ]] || { log_err "--host requires a value."; exit 1; }
                BIND_HOST="$2"
                shift 2
                ;;
            --host=*)
                BIND_HOST="${1#*=}"
                shift
                ;;
            --port)
                [[ $# -ge 2 ]] || { log_err "--port requires a value."; exit 1; }
                BIND_PORT="$2"
                shift 2
                ;;
            --port=*)
                BIND_PORT="${1#*=}"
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

    case "$ADB_MODE" in
        auto|reuse|managed) ;;
        *)
            log_err "Invalid --adb-mode '$ADB_MODE'. Expected: auto, reuse, or managed."
            exit 1
            ;;
    esac

    if [[ -n "$BROWSER_PATH" ]]; then
        BROWSER_MODE="${BROWSER_MODE:-reuse}"
        if [[ "$BROWSER_MODE" != reuse || "$BROWSER_PATH" != /* || "$BROWSER_PATH" == *[[:cntrl:]]* ]]; then
            log_err "--browser-path requires an absolute executable path and --browser-mode reuse."
            exit 1
        fi
    fi
    case "$BROWSER_MODE" in
        ""|off|reuse|managed) ;;
        *) log_err "Invalid --browser-mode. Expected off, reuse or managed."; exit 1 ;;
    esac
    if [[ "$DEFER_BROWSER_CHECK" == true && "$BROWSER_MODE" != reuse && "$BROWSER_MODE" != managed ]]; then
        log_err "--defer-browser-check requires --browser-mode reuse or managed."
        exit 1
    fi

    case "$CLOUD_MODE" in
        standalone|enroll) ;;
        *)
            log_err "Invalid --cloud-mode '$CLOUD_MODE'. Expected: standalone or enroll."
            exit 1
            ;;
    esac

    if ! [[ "$BIND_PORT" =~ ^[0-9]+$ ]] || (( BIND_PORT < 1 || BIND_PORT > 65535 )); then
        log_err "Invalid --port '$BIND_PORT'. Expected an integer between 1 and 65535."
        exit 1
    fi
}

detect_platform() {
    local raw_os raw_arch
    raw_os="$(uname -s)"
    raw_arch="$(uname -m)"

    case "$raw_os" in
        Linux)
            OS_KEY="linux"
            OS_DISPLAY="Linux"
            ;;
        Darwin)
            OS_KEY="darwin"
            OS_DISPLAY="macOS"
            ;;
        FreeBSD)
            OS_KEY="freebsd"
            OS_DISPLAY="FreeBSD"
            ;;
        *)
            log_err "Unsupported operating system: $raw_os. Supported: Linux, macOS, FreeBSD."
            exit 1
            ;;
    esac

    case "$raw_arch" in
        x86_64|amd64)
            ARCH_KEY="x86_64"
            ;;
        arm64|aarch64)
            ARCH_KEY="arm64"
            ;;
        *)
            ARCH_KEY="$raw_arch"
            log_warn "Unrecognized CPU architecture '$raw_arch'. Managed ADB downloads may not match this host."
            ;;
    esac

    log_info "Detected platform: $OS_DISPLAY ($ARCH_KEY)"
}

read_setting() {
    awk -v key="$1" '$0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
        sub(/^[^=]*=[[:space:]]*/, "")
        sub(/[[:space:]]*$/, "")
        gsub(/^"|"$/, "")
        print
        exit
    }' "$CONFIG_DIR/engine.conf"
}

resolve_default_paths() {
    local uid
    uid="$(id -u)"

    if [[ -z "$INSTALL_DIR" ]]; then
        if [[ "$uid" -eq 0 ]]; then
            INSTALL_DIR="/opt/autodroid"
        else
            INSTALL_DIR="${HOME:-/tmp}/.local/share/autodroid"
        fi
    fi

    if [[ -z "$CONFIG_DIR" ]]; then
        if [[ "$uid" -eq 0 ]]; then
            CONFIG_DIR="/etc/autodroid"
        else
            CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME:-/tmp}/.config}/autodroid"
        fi
    fi

    if [[ -z "$ENV_FILE" ]]; then
        ENV_FILE="$INSTALL_DIR/.env"
    fi

    CONFIG_FILE="$CONFIG_DIR/engine.conf"
    if [[ "$FULL_INSTALL_REQUESTED" == false && -f "$CONFIG_FILE" &&
          ( -n "$BROWSER_MODE" || ( "$NON_INTERACTIVE" == false && -t 0 && "$OS_KEY" != freebsd ) ) ]]; then
        BROWSER_ONLY=true
        local configured_dir configured_user
        configured_dir="$(read_setting install_dir)"
        configured_user="$(read_setting service_user)"
        INSTALL_DIR="${configured_dir:-$INSTALL_DIR}"
        SERVICE_USER="${configured_user:-$SERVICE_USER}"
    fi
    MANAGED_TOOLS_DIR="$INSTALL_DIR/bin/platform-tools"
    MANAGED_ADB_PATH="$MANAGED_TOOLS_DIR/adb"
}

prompt_yes_no() {
    local question="$1"
    local default_answer="$2"
    local reply

    if [[ "$NON_INTERACTIVE" == true ]] || [[ ! -t 0 ]]; then
        [[ "$default_answer" == "y" ]]
        return
    fi

    if [[ "$default_answer" == "y" ]]; then
        read -r -p "$question [Y/n]: " reply || reply=""
        reply="${reply:-y}"
    else
        read -r -p "$question [y/N]: " reply || reply=""
        reply="${reply:-n}"
    fi

    case "$reply" in
        y|Y|yes|YES) return 0 ;;
        *) return 1 ;;
    esac
}

compute_sha256() {
    local file_path="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file_path" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file_path" | awk '{print $1}'
    elif command -v sha256 >/dev/null 2>&1; then
        sha256 -q "$file_path"
    else
        printf 'unavailable'
    fi
}

check_adb_candidate() {
    local candidate="$1"
    local version_output help_output first_line

    if [[ ! -f "$candidate" ]]; then
        return 1
    fi
    if [[ ! -x "$candidate" ]]; then
        ADB_REJECT_REASON="$candidate is not executable"
        return 1
    fi

    if ! version_output="$("$candidate" version 2>&1)"; then
        ADB_REJECT_REASON="$candidate failed to execute 'adb version' (incompatible OS/arch or broken binary)"
        return 1
    fi

    first_line="$(printf '%s\n' "$version_output" | head -n 1 | tr -d '\r')"
    if [[ -z "$first_line" ]] || ! printf '%s\n' "$version_output" | grep -qiE 'android debug bridge|version'; then
        ADB_REJECT_REASON="$candidate did not return a valid ADB version string"
        return 1
    fi

    help_output="$("$candidate" --help 2>&1 || true)"
    DETECTED_ADB_WIFI_PAIRING=false
    if printf '%s\n' "$help_output" | grep -qiE '(^|[[:space:]])pair([[:space:]]|$)'; then
        DETECTED_ADB_WIFI_PAIRING=true
    fi

    DETECTED_ADB_PATH="$candidate"
    DETECTED_ADB_VERSION="$first_line"
    return 0
}

detect_existing_adb() {
    local -a candidates=()
    local path_adb c seen item

    DETECTED_ADB_PATH=""
    DETECTED_ADB_VERSION=""
    DETECTED_ADB_WIFI_PAIRING=false
    ADB_REJECT_REASON=""

    path_adb="$(command -v adb 2>/dev/null || true)"
    [[ -n "$path_adb" ]] && candidates+=("$path_adb")
    [[ -n "${ANDROID_HOME:-}" ]] && candidates+=("${ANDROID_HOME}/platform-tools/adb")
    [[ -n "${ANDROID_SDK_ROOT:-}" ]] && candidates+=("${ANDROID_SDK_ROOT}/platform-tools/adb")
    [[ -n "${HOME:-}" ]] && candidates+=("${HOME}/Android/Sdk/platform-tools/adb")
    [[ -n "${HOME:-}" ]] && candidates+=("${HOME}/Library/Android/sdk/platform-tools/adb")

    local -a unique_candidates=()
    for c in "${candidates[@]+"${candidates[@]}"}"; do
        seen=false
        for item in "${unique_candidates[@]+"${unique_candidates[@]}"}"; do
            if [[ "$item" == "$c" ]]; then
                seen=true
                break
            fi
        done
        if [[ "$seen" == false ]]; then
            unique_candidates+=("$c")
        fi
    done

    for c in "${unique_candidates[@]+"${unique_candidates[@]}"}"; do
        if check_adb_candidate "$c"; then
            return 0
        fi
    done

    return 1
}

is_inside_managed_dir() {
    local path="$1"
    case "$path" in
        "$MANAGED_TOOLS_DIR"/*) return 0 ;;
        *) return 1 ;;
    esac
}

install_managed_adb() {
    local url=""

    case "$OS_KEY" in
        linux)
            if [[ "$ARCH_KEY" != "x86_64" ]]; then
                log_warn "Google provides official Linux platform-tools binaries for x86_64 only."
                log_info "On Linux $ARCH_KEY, falling back to system package manager or PATH check for adb."
                if [[ "$DRY_RUN" == true ]]; then
                    FINAL_ADB_PATH="${MANAGED_ADB_PATH}"
                    FINAL_ADB_MANAGED=true
                    FINAL_ADB_VERSION="dry-run-linux-${ARCH_KEY}-pkg"
                    FINAL_ADB_WIFI_PAIRING=true
                    log_info "[dry-run] Would install system adb package on Linux $ARCH_KEY (apt/dnf/pacman/apk) or verify PATH adb."
                    return 0
                fi

                local pkg_installed=false
                if command -v apt-get >/dev/null 2>&1; then
                    if [[ "$(id -u)" -eq 0 ]]; then
                        apt-get update && apt-get install -y adb && pkg_installed=true || true
                    elif command -v sudo >/dev/null 2>&1; then
                        sudo apt-get update && sudo apt-get install -y adb && pkg_installed=true || true
                    fi
                elif command -v dnf >/dev/null 2>&1; then
                    if [[ "$(id -u)" -eq 0 ]]; then
                        dnf install -y android-tools && pkg_installed=true || true
                    elif command -v sudo >/dev/null 2>&1; then
                        sudo dnf install -y android-tools && pkg_installed=true || true
                    fi
                elif command -v pacman >/dev/null 2>&1; then
                    if [[ "$(id -u)" -eq 0 ]]; then
                        pacman -Sy --noconfirm android-tools && pkg_installed=true || true
                    elif command -v sudo >/dev/null 2>&1; then
                        sudo pacman -Sy --noconfirm android-tools && pkg_installed=true || true
                    fi
                elif command -v apk >/dev/null 2>&1; then
                    if [[ "$(id -u)" -eq 0 ]]; then
                        apk add --no-cache android-tools && pkg_installed=true || true
                    elif command -v sudo >/dev/null 2>&1; then
                        sudo apk add --no-cache android-tools && pkg_installed=true || true
                    fi
                fi

                local sys_adb
                sys_adb="$(command -v adb 2>/dev/null || true)"
                if [[ -n "$sys_adb" ]] && check_adb_candidate "$sys_adb"; then
                    FINAL_ADB_PATH="$DETECTED_ADB_PATH"
                    FINAL_ADB_MANAGED=false
                    FINAL_ADB_VERSION="$DETECTED_ADB_VERSION"
                    FINAL_ADB_WIFI_PAIRING="$DETECTED_ADB_WIFI_PAIRING"
                    log_info "Using system ADB on Linux $ARCH_KEY (pkg_installed=$pkg_installed): $FINAL_ADB_PATH"
                    return 0
                fi

                log_err "Unable to install or locate a working adb binary for Linux $ARCH_KEY."
                log_err "Install your distribution adb package (e.g. sudo apt install -y adb) and rerun with --adb-mode reuse."
                exit 1
            fi
            url="$PLATFORM_TOOLS_LINUX_URL"
            ;;
        darwin)
            url="$PLATFORM_TOOLS_DARWIN_URL"
            ;;
        freebsd)
            log_info "Google does not publish an official FreeBSD platform-tools zip."
            log_info "FreeBSD uses the system package manager: pkg install -y android-tools"
            if [[ "$DRY_RUN" == true ]]; then
                FINAL_ADB_PATH="/usr/local/bin/adb"
                FINAL_ADB_MANAGED=false
                FINAL_ADB_VERSION="dry-run-freebsd-pkg"
                FINAL_ADB_WIFI_PAIRING=true
                log_info "[dry-run] Would run: pkg install -y android-tools (managed by pkg, not deleted by uninstall.sh)."
                return 0
            fi
            if ! command -v pkg >/dev/null 2>&1; then
                log_err "FreeBSD 'pkg' command not found. Install android-tools manually and rerun with --adb-mode reuse."
                exit 1
            fi
            if [[ "$(id -u)" -eq 0 ]]; then
                pkg install -y android-tools
            elif command -v sudo >/dev/null 2>&1; then
                sudo pkg install -y android-tools
            else
                log_err "Root privileges are required to run 'pkg install -y android-tools'."
                exit 1
            fi
            if ! check_adb_candidate "$(command -v adb 2>/dev/null || printf '/usr/local/bin/adb')"; then
                log_err "FreeBSD android-tools installation finished, but adb could not be verified."
                exit 1
            fi
            FINAL_ADB_PATH="$DETECTED_ADB_PATH"
            FINAL_ADB_MANAGED=false
            FINAL_ADB_VERSION="$DETECTED_ADB_VERSION"
            FINAL_ADB_WIFI_PAIRING="$DETECTED_ADB_WIFI_PAIRING"
            return 0
            ;;
    esac

    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would download platform-tools from $url"
        log_info "[dry-run] Would verify archive integrity and SHA-256 checksum"
        log_info "[dry-run] Would install AutoDroid-managed ADB to $MANAGED_ADB_PATH"
        FINAL_ADB_PATH="$MANAGED_ADB_PATH"
        FINAL_ADB_MANAGED=true
        FINAL_ADB_VERSION="dry-run-managed"
        FINAL_ADB_WIFI_PAIRING=true
        return 0
    fi

    if ! command -v curl >/dev/null 2>&1; then
        log_err "'curl' is required to download Android platform-tools."
        exit 1
    fi
    if ! command -v unzip >/dev/null 2>&1; then
        log_err "'unzip' is required to extract Android platform-tools."
        exit 1
    fi

    mkdir -p "$INSTALL_DIR/.cache" "$INSTALL_DIR/bin"
    TMP_DIR="$(mktemp -d "$INSTALL_DIR/.cache/install-XXXXXX")"
    local archive_path="$TMP_DIR/platform-tools.zip"
    local extract_dir="$TMP_DIR/extract"
    mkdir -p "$extract_dir"

    log_info "Downloading Android platform-tools from $url ..."
    curl -fsSL -o "$archive_path" "$url"

    if [[ ! -s "$archive_path" ]]; then
        log_err "Downloaded platform-tools archive is empty."
        exit 1
    fi

    local checksum
    checksum="$(compute_sha256 "$archive_path")"
    log_info "Archive SHA-256: $checksum"

    log_info "Verifying archive integrity..."
    unzip -tq "$archive_path" >/dev/null

    log_info "Extracting platform-tools into $MANAGED_TOOLS_DIR ..."
    unzip -q -o "$archive_path" -d "$extract_dir"

    if [[ ! -f "$extract_dir/platform-tools/adb" ]]; then
        log_err "Extracted archive does not contain platform-tools/adb."
        exit 1
    fi

    rm -rf "$MANAGED_TOOLS_DIR"
    mv "$extract_dir/platform-tools" "$MANAGED_TOOLS_DIR"
    chmod +x "$MANAGED_ADB_PATH"

    if ! check_adb_candidate "$MANAGED_ADB_PATH"; then
        log_err "Managed ADB installation failed verification: ${ADB_REJECT_REASON:-unknown error}"
        exit 1
    fi

    FINAL_ADB_PATH="$DETECTED_ADB_PATH"
    FINAL_ADB_MANAGED=true
    FINAL_ADB_VERSION="$DETECTED_ADB_VERSION"
    FINAL_ADB_WIFI_PAIRING="$DETECTED_ADB_WIFI_PAIRING"
    log_info "Installed AutoDroid-managed ADB: $FINAL_ADB_PATH ($FINAL_ADB_VERSION)"
}

resolve_adb() {
    local found_usable=false
    if detect_existing_adb; then
        found_usable=true
        log_info "Found existing ADB: $DETECTED_ADB_PATH"
        log_info "ADB version: $DETECTED_ADB_VERSION"
        log_info "OS/arch compatibility: compatible ($OS_DISPLAY/$ARCH_KEY)"
        if [[ "$DETECTED_ADB_WIFI_PAIRING" == true ]]; then
            log_info "Wi-Fi pairing support: available ('pair' command detected)"
        else
            log_warn "Wi-Fi pairing support: not detected in 'adb --help'. Older ADB versions may lack wireless pairing."
        fi
    else
        if [[ -n "$ADB_REJECT_REASON" ]]; then
            log_warn "Existing ADB is unusable: $ADB_REJECT_REASON"
        else
            log_info "No existing ADB binary was found in PATH or standard SDK locations."
        fi
    fi

    case "$ADB_MODE" in
        reuse)
            if [[ "$found_usable" == false ]]; then
                log_err "ADB reuse was requested (--adb-mode reuse), but no usable ADB was found."
                exit 1
            fi
            FINAL_ADB_PATH="$DETECTED_ADB_PATH"
            FINAL_ADB_VERSION="$DETECTED_ADB_VERSION"
            FINAL_ADB_WIFI_PAIRING="$DETECTED_ADB_WIFI_PAIRING"
            if is_inside_managed_dir "$FINAL_ADB_PATH"; then
                FINAL_ADB_MANAGED=true
            else
                FINAL_ADB_MANAGED=false
            fi
            log_info "Reusing existing ADB: $FINAL_ADB_PATH (managed=$FINAL_ADB_MANAGED)"
            ;;
        managed)
            log_info "Installing AutoDroid-managed ADB as requested (--adb-mode managed)."
            install_managed_adb
            ;;
        auto)
            if [[ "$found_usable" == true ]]; then
                local use_existing=true
                if [[ "$CLI_ADB_MODE_SET" == false && "$NON_INTERACTIVE" == false && -t 0 ]]; then
                    if ! prompt_yes_no "Reuse existing ADB at $DETECTED_ADB_PATH? (Recommended)" "y"; then
                        use_existing=false
                    fi
                fi

                if [[ "$use_existing" == true ]]; then
                    FINAL_ADB_PATH="$DETECTED_ADB_PATH"
                    FINAL_ADB_VERSION="$DETECTED_ADB_VERSION"
                    FINAL_ADB_WIFI_PAIRING="$DETECTED_ADB_WIFI_PAIRING"
                    if is_inside_managed_dir "$FINAL_ADB_PATH"; then
                        FINAL_ADB_MANAGED=true
                    else
                        FINAL_ADB_MANAGED=false
                    fi
                    log_info "Reusing existing ADB: $FINAL_ADB_PATH (managed=$FINAL_ADB_MANAGED)"
                else
                    install_managed_adb
                fi
            else
                log_info "Installing AutoDroid-managed ADB because no usable ADB was detected."
                install_managed_adb
            fi
            ;;
    esac
}

configure_linux_udev() {
    if [[ "$OS_KEY" != "linux" ]]; then
        return 0
    fi
    if [[ "$SKIP_UDEV" == true ]]; then
        log_info "Skipping Linux USB udev configuration (--skip-udev)."
        return 0
    fi

    local rule_file="/etc/udev/rules.d/51-android.rules"
    local target_group="plugdev"
    if ! getent group plugdev >/dev/null 2>&1; then
        target_group="$(id -gn "$SERVICE_USER" 2>/dev/null || printf '%s' "$SERVICE_USER")"
    fi

    local rule_content
    rule_content="$(cat <<EOF
# AutoDroid v2 Android USB access rules
SUBSYSTEM=="usb", ATTR{idVendor}=="18d1", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="04e8", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="2717", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="2a70", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="12d1", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="22b8", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="0fce", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="1004", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="0b05", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="22d9", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="2d95", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="2c3f", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="05c6", MODE="0660", GROUP="$target_group"
SUBSYSTEM=="usb", ATTR{idVendor}=="0e8d", MODE="0660", GROUP="$target_group"
EOF
)"

    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would write Linux USB udev rules to $rule_file (group: $target_group)"
        log_info "[dry-run] Would run: udevadm control --reload-rules && udevadm trigger"
        return 0
    fi

    if [[ "$(id -u)" -eq 0 ]]; then
        printf '%s\n' "$rule_content" > "$rule_file"
        chmod 0644 "$rule_file"
        if [[ "$target_group" == "plugdev" ]] && id "$SERVICE_USER" >/dev/null 2>&1; then
            usermod -aG plugdev "$SERVICE_USER" || true
        fi
        if command -v udevadm >/dev/null 2>&1; then
            udevadm control --reload-rules || true
            udevadm trigger || true
        fi
        log_info "Configured Linux USB udev rules at $rule_file (group: $target_group)."
    else
        log_info "Non-root install: Linux USB udev rules were not modified."
        log_info "To grant USB access to '$SERVICE_USER', run as root:"
        log_info "  sudo tee $rule_file >/dev/null <<'RULES'"
        printf '%s\n' "$rule_content"
        log_info "RULES"
        if [[ "$target_group" == "plugdev" ]]; then
            log_info "  sudo usermod -aG plugdev $SERVICE_USER"
        fi
        log_info "  sudo udevadm control --reload-rules && sudo udevadm trigger"
    fi
}

verify_adb_user_access() {
    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would verify '$SERVICE_USER' can execute $FINAL_ADB_PATH"
        return 0
    fi

    if [[ "$(id -u)" -eq 0 ]] && [[ "$SERVICE_USER" != "root" ]] && id "$SERVICE_USER" >/dev/null 2>&1; then
        if command -v runuser >/dev/null 2>&1; then
            if runuser -u "$SERVICE_USER" -- "$FINAL_ADB_PATH" version >/dev/null 2>&1; then
                log_info "Verified '$SERVICE_USER' can execute $FINAL_ADB_PATH."
            else
                log_warn "User '$SERVICE_USER' could not execute $FINAL_ADB_PATH. Check directory permissions."
            fi
        elif su -s /bin/sh "$SERVICE_USER" -c "'$FINAL_ADB_PATH' version" >/dev/null 2>&1; then
            log_info "Verified '$SERVICE_USER' can execute $FINAL_ADB_PATH."
        else
            log_warn "User '$SERVICE_USER' could not execute $FINAL_ADB_PATH. Check directory permissions."
        fi
    else
        if [[ -x "$FINAL_ADB_PATH" ]]; then
            log_info "Verified current user can execute $FINAL_ADB_PATH."
        else
            log_warn "ADB binary at $FINAL_ADB_PATH is not executable by the current user."
        fi
    fi
}

select_cloud_mode() {
    if [[ "$CLI_CLOUD_MODE_SET" == false && "$NON_INTERACTIVE" == false && -t 0 ]]; then
        if prompt_yes_no "Enroll this engine with Asodya cloud ($CLOUD_BASE_URL)?" "n"; then
            CLOUD_MODE="enroll"
        else
            CLOUD_MODE="standalone"
        fi
    fi
    log_info "Cloud mode: $CLOUD_MODE"
}

# Never source engine.conf. Keep existing browser keys unchanged on upgrades.
write_browser_config() {
    local old=/dev/null
    if [[ -f "$CONFIG_FILE" ]]; then old="$CONFIG_FILE"; fi
    awk -v mode="$BROWSER_MODE" -v targeted="$BROWSER_ONLY" '
        /^[[:space:]]*browser_[[:alnum:]_]+[[:space:]]*=/ {
            if (mode != "" && $0 ~ /^[[:space:]]*browser_enabled[[:space:]]*=/) next
            if ((mode == "reuse" || mode == "managed") &&
                $0 ~ /^[[:space:]]*browser_(managed|executable)[[:space:]]*=/) next
            print
            next
        }
        targeted == "true" { print }
    ' "$old"
    if [[ -z "$BROWSER_MODE" ]] && grep -Eq '^[[:space:]]*browser_enabled[[:space:]]*=' "$old"; then
        return 0
    fi
    printf 'browser_enabled=%s\n' "$BROWSER_ENABLED"
    if [[ "$BROWSER_MODE" == managed || "$BROWSER_MODE" == reuse ]]; then
        printf 'browser_executable=%s\nbrowser_managed=%s\n' "$BROWSER_PATH" "$BROWSER_MANAGED"
        if ! grep -Eq '^[[:space:]]*browser_profile_root[[:space:]]*=' "$old"; then
            printf 'browser_profile_root=%s/var/browser-profiles\n' "$INSTALL_DIR"
        fi
        if ! grep -Eq '^[[:space:]]*browser_upload_root[[:space:]]*=' "$old"; then
            printf 'browser_upload_root=%s/var/browser-uploads\n' "$INSTALL_DIR"
        fi
    fi
}

check_browser_control() {
    local engine="" candidate result marker="AutoDroid browser control verified."
    for candidate in "$REPO_DIR/target/release/autodroid-engine" "$REPO_DIR/bin/autodroid-engine" \
                     "$REPO_DIR/autodroid-engine" "$INSTALL_DIR/bin/autodroid-engine"; do
        if [[ -f "$candidate" && -x "$candidate" ]]; then engine="$candidate"; break; fi
    done
    local installed="$INSTALL_DIR/bin/autodroid-engine"
    if [[ "$BROWSER_ONLY" == true && -f "$installed" && -x "$installed" ]] && LC_ALL=C grep -aFq "$marker" "$installed"; then
        engine="$installed"
    fi
    # Older engines silently start the normal service on unknown arguments.
    if [[ -z "$engine" ]] || ! LC_ALL=C grep -aFq "$marker" "$engine"; then
        log_err "Browser verification requires a compatible autodroid-engine. Install a current release or build with cargo build --release --bin autodroid-engine."
        exit 1
    fi
    log_info "Testing browser control in a temporary profile. A window will open briefly."
    if ! result="$("$engine" --check-browser "$BROWSER_PATH")" || [[ "$result" != *"$marker"* ]]; then
        if [[ "$BROWSER_MODE" == managed && "$OS_KEY" == linux && -r /proc/sys/kernel/apparmor_restrict_unprivileged_userns ]] &&
           [[ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns)" == 1 ]]; then
            log_warn "This host restricts user namespaces. If the dedicated Chrome cannot start its sandbox, choose --browser-mode reuse with your distribution's Chrome or Chromium."
        fi
        log_err "Browser control verification failed. Check desktop access and Chrome dependencies, or retry with --defer-browser-check to leave browser automation disabled."
        exit 1
    fi
    if [[ "$BROWSER_ONLY" == true && "$engine" != "$installed" ]]; then
        replace_binary "$engine" autodroid-engine
    fi
    log_info "$marker"
    BROWSER_ENABLED=true
}

resolve_browser() {
    local detected="" answer=""
    if [[ -z "$BROWSER_MODE" && ( "$NON_INTERACTIVE" == true || ! -t 0 ) ]]; then
        log_info "Browser setup unchanged (default: off)."
        return 0
    fi
    if [[ "$BROWSER_MODE" == off ]]; then log_info "Browser automation disabled."; return 0; fi
    if [[ "$OS_KEY" == freebsd ]]; then
        if [[ -z "$BROWSER_MODE" ]]; then log_info "Skipping optional browser setup on FreeBSD."; return 0; fi
        log_err "Browser automation supports Linux and macOS. Use --browser-mode off on FreeBSD."
        exit 1
    fi
    # shellcheck source=browser-install.sh
    source "$SCRIPT_DIR/browser-install.sh"
    if [[ -z "$BROWSER_MODE" ]]; then
        detected="$(detect_browser)" || detected=""
        if [[ "$BROWSER_ONLY" == true ]]; then
            log_info "Existing engine detected. Only browser settings will change. Use --adb-mode auto for a full install."
        fi
        printf '\nOptional browser automation (visible Chrome or Chromium)\n'
        printf '  Enter  Keep current settings (new installation: off)\n'
        printf '  1      Turn off browser automation\n'
        printf '  2      Reuse %s\n' "${detected:-an existing executable by absolute path}"
        printf '  3      Download a dedicated browser for AutoDroid\n'
        read -r -p "Choose browser setup [Enter/1/2/3]: " answer || answer=""
        case "$answer" in
            "") return 0 ;;
            1|off) BROWSER_MODE=off; return 0 ;;
            2|reuse)
                BROWSER_MODE=reuse
                BROWSER_PATH="$detected"
                if [[ -z "$BROWSER_PATH" ]]; then
                    read -r -p "Absolute Chrome/Chromium executable path: " BROWSER_PATH || BROWSER_PATH=""
                fi
                ;;
            3|managed) BROWSER_MODE=managed ;;
            *) log_err "Invalid browser selection. Choose Enter, 1, 2 or 3."; exit 1 ;;
        esac
    fi
    if [[ "$DRY_RUN" == false && "$DEFER_BROWSER_CHECK" == false ]]; then
        if [[ "$(id -u)" == 0 || "$(id -un)" != "$SERVICE_USER" ||
              ( "$OS_KEY" == linux && -z "${DISPLAY:-}" && -z "${WAYLAND_DISPLAY:-}" ) ]]; then
            log_err "Run as the non-root desktop user who runs the engine, in a graphical session (Linux: DISPLAY or WAYLAND_DISPLAY). To stage disabled, pass --defer-browser-check."
            exit 1
        fi
    fi
    if [[ "$BROWSER_MODE" == managed ]]; then
        BROWSER_MANAGED=true
        BROWSER_PATH="$(install_managed_browser)" || { log_err "Managed browser setup failed. Try --browser-mode reuse with an installed Chrome or Chromium."; exit 1; }
    elif [[ -z "$BROWSER_PATH" ]]; then
        BROWSER_PATH="$(detect_browser)" || { log_err "No usable Chrome or Chromium found. Supply --browser-path or choose --browser-mode managed."; exit 1; }
    fi
    if [[ "$BROWSER_PATH" != /* || "$BROWSER_PATH" == *[[:cntrl:]]* ]]; then
        log_err "Expected an absolute browser executable path."
        exit 1
    fi
    log_info "Browser mode: $BROWSER_MODE ($BROWSER_PATH)"
    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] browser_executable=$BROWSER_PATH browser_managed=$BROWSER_MANAGED"
        if [[ "$DEFER_BROWSER_CHECK" == true ]]; then
            log_info "[dry-run] browser_enabled=false (check deferred)"
        else
            log_info "[dry-run] Would run autodroid-engine --check-browser before writing browser_enabled=true"
        fi
        return 0
    fi
    if ! browser_version "$BROWSER_PATH" >/dev/null; then
        log_err "Cannot run Chrome or Chromium at '$BROWSER_PATH'. Check the executable, its libraries and host architecture."
        exit 1
    fi
    if [[ "$DEFER_BROWSER_CHECK" == true ]]; then
        log_warn "Browser check deferred. Automation remains disabled. Rerun this installer with the same browser selection in a graphical session without --defer-browser-check."
        return 0
    fi
    check_browser_control
    log_info "Browser support requires loopback API access or AUTODROID_LOCAL_TOKEN. Run the engine in this desktop session."
}

write_config_and_env() {
    local enrollment_token=""

    if [[ "$CLOUD_MODE" == "enroll" && "$NON_INTERACTIVE" == false && -t 0 && "$DRY_RUN" == false ]]; then
        read -r -s -p "Optional Asodya cloud enrollment token (leave blank to set later in .env): " enrollment_token || enrollment_token=""
        printf '\n'
    fi

    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would write non-secret config to $CONFIG_FILE"
        log_info "[dry-run]   install_dir=$INSTALL_DIR"
        log_info "[dry-run]   avd_home=$INSTALL_DIR/avd"
        log_info "[dry-run]   config_dir=$CONFIG_DIR"
        log_info "[dry-run]   env_file=$ENV_FILE"
        log_info "[dry-run]   service_user=$SERVICE_USER"
        log_info "[dry-run]   host=$BIND_HOST"
        log_info "[dry-run]   port=$BIND_PORT"
        log_info "[dry-run]   adb_path=$FINAL_ADB_PATH"
        log_info "[dry-run]   adb_managed=$FINAL_ADB_MANAGED"
        log_info "[dry-run]   cloud_mode=$CLOUD_MODE"
        log_info "[dry-run]   cloud_base_url=$CLOUD_BASE_URL"
        log_info "[dry-run] Would ensure secret env file exists at $ENV_FILE with mode 0600"
        return 0
    fi

    mkdir -p "$INSTALL_DIR/var" "$INSTALL_DIR/avd" "$CONFIG_DIR" "$(dirname "$ENV_FILE")"

    local tmp_conf
    tmp_conf="$(mktemp "$CONFIG_DIR/.engine.conf.XXXXXX")"
    cat > "$tmp_conf" <<EOF
# AutoDroid v2 non-secret runtime configuration.
# Store secrets and tokens strictly in the .env file (mode 0600).
install_dir=$INSTALL_DIR
avd_home=$INSTALL_DIR/avd
config_dir=$CONFIG_DIR
env_file=$ENV_FILE
service_user=$SERVICE_USER
host=$BIND_HOST
port=$BIND_PORT
os=$OS_KEY
arch=$ARCH_KEY
adb_path=$FINAL_ADB_PATH
adb_managed=$FINAL_ADB_MANAGED
adb_version=$FINAL_ADB_VERSION
adb_wifi_pairing=$FINAL_ADB_WIFI_PAIRING
cloud_mode=$CLOUD_MODE
cloud_base_url=$CLOUD_BASE_URL
EOF
    write_browser_config >> "$tmp_conf"
    chmod 0644 "$tmp_conf"
    mv "$tmp_conf" "$CONFIG_FILE"
    log_info "Wrote non-secret config to $CONFIG_FILE"

    if [[ ! -f "$ENV_FILE" ]]; then
        local old_umask
        old_umask="$(umask)"
        umask 077
        cat > "$ENV_FILE" <<EOF
# AutoDroid v2 secret runtime environment (mode 0600).
# Never commit this file or store secret values in engine.conf.
AUTODROID_ENV=production
HOST=$BIND_HOST
PORT=$BIND_PORT
# AUTODROID_SQLITE_PATH=$INSTALL_DIR/var/autodroid_engine.db
# DATABASE_URL=
# DB_HOST=
# DB_PORT=5432
# DB_USER=
# DB_PASSWORD=
# DB_NAME=
# DB_SSLMODE=prefer
# AUTODROID_CLOUD_ENROLLMENT_TOKEN=
EOF
        umask "$old_umask"
        chmod 0600 "$ENV_FILE"
        log_info "Created secret environment file at $ENV_FILE (mode 0600)."
    else
        chmod 0600 "$ENV_FILE"
        log_info "Preserved existing environment file at $ENV_FILE (mode 0600)."
    fi

    if [[ -n "$enrollment_token" ]]; then
        local tmp_env
        local old_umask
        old_umask="$(umask)"
        umask 077
        tmp_env="$(mktemp "$(dirname "$ENV_FILE")/.env.XXXXXX")"
        grep -v '^AUTODROID_CLOUD_ENROLLMENT_TOKEN=' "$ENV_FILE" > "$tmp_env" || true
        printf 'AUTODROID_CLOUD_ENROLLMENT_TOKEN=%s\n' "$enrollment_token" >> "$tmp_env"
        umask "$old_umask"
        chmod 0600 "$tmp_env"
        mv "$tmp_env" "$ENV_FILE"
        log_info "Stored cloud enrollment token in $ENV_FILE (mode 0600)."
    elif [[ "$CLOUD_MODE" == "enroll" ]]; then
        log_info "Cloud enrollment selected. Set AUTODROID_CLOUD_ENROLLMENT_TOKEN in $ENV_FILE or enroll via $CLOUD_BASE_URL."
    fi
}

# Replace the directory entry atomically so running processes retain the original executable.
replace_binary() {
    local src="$1" name="$2" bin_dir="$INSTALL_DIR/bin" staged
    mkdir -p "$bin_dir"
    staged="$(mktemp "$bin_dir/.$name.XXXXXX")"
    if ! cp "$src" "$staged" || ! chmod 0755 "$staged" || ! mv -f "$staged" "$bin_dir/$name"; then
        unlink "$staged"
        log_err "Could not install $bin_dir/$name."
        exit 1
    fi
    log_info "Installed binary: $bin_dir/$name"
}

update_browser_only() {
    if [[ -z "$BROWSER_MODE" ]]; then
        log_info "Existing configuration unchanged."
        return 0
    fi
    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Would update only browser settings in $CONFIG_FILE"
        return 0
    fi
    local staged
    staged="$(mktemp "$CONFIG_DIR/.engine.conf.XXXXXX")"
    cp -p "$CONFIG_FILE" "$staged"
    write_browser_config > "$staged"
    mv -f "$staged" "$CONFIG_FILE"
    log_info "Updated browser settings in $CONFIG_FILE. Restart the engine when ready to apply them."
}

install_service_binaries() {
    local bin_dir="$INSTALL_DIR/bin"
    local installed_any=false
    local binary_name src candidate

    for binary_name in autodroid-engine autodroid-cloud; do
        src=""
        for candidate in \
            "$REPO_DIR/target/release/$binary_name" \
            "$REPO_DIR/bin/$binary_name" \
            "$REPO_DIR/$binary_name"
        do
            if [[ -f "$candidate" && -x "$candidate" ]]; then
                src="$candidate"
                break
            fi
        done

        if [[ -n "$src" ]]; then
            installed_any=true
            if [[ "$DRY_RUN" == true ]]; then
                log_info "[dry-run] Would copy $src to $bin_dir/$binary_name"
            else
                replace_binary "$src" "$binary_name"
            fi
        fi
    done

    if [[ "$installed_any" == false ]]; then
        log_info "No prebuilt autodroid-engine/autodroid-cloud binaries found under $REPO_DIR/target/release or $REPO_DIR/bin; build with 'cargo build --release' when ready."
    fi
}

render_launchd_plist() {
    local engine_bin="$INSTALL_DIR/bin/autodroid-engine"
    cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.asodya.autodroid-engine</string>
    <key>ProgramArguments</key>
    <array>
        <string>$engine_bin</string>
    </array>
    <key>WorkingDirectory</key>
    <string>$INSTALL_DIR</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOST</key>
        <string>$BIND_HOST</string>
        <key>PORT</key>
        <string>$BIND_PORT</string>
        <key>AUTODROID_CONFIG_PATH</key>
        <string>$CONFIG_FILE</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>$INSTALL_DIR/var/autodroid-engine.log</string>
    <key>StandardErrorPath</key>
    <string>$INSTALL_DIR/var/autodroid-engine.err.log</string>
</dict>
</plist>
EOF
}

render_freebsd_rcd() {
    local engine_bin="$INSTALL_DIR/bin/autodroid-engine"
    cat <<EOF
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
procname="$engine_bin"
command_args="-f -p \${pidfile} -u \${autodroid_engine_user} \${procname}"
export HOST="$BIND_HOST"
export PORT="$BIND_PORT"
export AUTODROID_CONFIG_PATH="$CONFIG_FILE"

run_rc_command "\$1"
EOF
}

write_platform_service_templates() {
    if [[ "$OS_KEY" == "darwin" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would write macOS launchd plist template to $INSTALL_DIR/share/com.asodya.autodroid-engine.plist"
        else
            mkdir -p "$INSTALL_DIR/share"
            render_launchd_plist > "$INSTALL_DIR/share/com.asodya.autodroid-engine.plist"
            chmod 0644 "$INSTALL_DIR/share/com.asodya.autodroid-engine.plist"
            log_info "Wrote macOS launchd template: $INSTALL_DIR/share/com.asodya.autodroid-engine.plist"
        fi
    elif [[ "$OS_KEY" == "freebsd" ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            log_info "[dry-run] Would write FreeBSD rc.d script template to $INSTALL_DIR/share/autodroid_engine"
        else
            mkdir -p "$INSTALL_DIR/share"
            render_freebsd_rcd > "$INSTALL_DIR/share/autodroid_engine"
            chmod 0755 "$INSTALL_DIR/share/autodroid_engine"
            log_info "Wrote FreeBSD rc.d template: $INSTALL_DIR/share/autodroid_engine"
        fi
    fi
}

main() {
    parse_args "$@"
    detect_platform
    resolve_default_paths
    resolve_browser
    if [[ "$BROWSER_ONLY" == true ]]; then
        update_browser_only
        return 0
    fi
    install_service_binaries
    resolve_adb
    configure_linux_udev
    verify_adb_user_access
    select_cloud_mode
    write_config_and_env
    write_platform_service_templates

    log_info "AutoDroid v2 installation completed."
    log_info "Summary: adb_path=$FINAL_ADB_PATH adb_managed=$FINAL_ADB_MANAGED cloud_mode=$CLOUD_MODE"
}

main "$@"

#!/usr/bin/env bash
set -euo pipefail

# Package AutoDroid v2 release tarball and SHA-256 checksums into .cache/dist/.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

TARGET_DIR="$REPO_DIR/target/release"
OUT_DIR="$REPO_DIR/.cache/dist"
ARCHIVE_NAME="autodroid-linux-x64.tar.gz"
SKIP_BUILD=false
DRY_RUN=false
STAGING_DIR=""

cleanup() {
    if [[ -n "$STAGING_DIR" && -d "$STAGING_DIR" ]]; then
        rm -rf "$STAGING_DIR"
    fi
}
trap cleanup EXIT

log_info() { printf '[INFO] %s\n' "$*"; }
log_err() { printf '[ERROR] %s\n' "$*" >&2; }

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Options:
  --target-dir DIR      Directory containing built binaries (default: $TARGET_DIR).
  --out-dir DIR         Output directory for archive and SHA256SUMS (default: $OUT_DIR).
  --archive-name NAME   Archive filename (default: $ARCHIVE_NAME).
  --skip-build          Skip cargo release build and package existing binaries.
  --dry-run             Print packaging steps without building or writing files.
  -h, --help            Show this help message and exit.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target-dir) [[ $# -ge 2 ]] || { log_err "--target-dir requires a value."; exit 1; }; TARGET_DIR="$2"; shift 2 ;;
        --target-dir=*) TARGET_DIR="${1#*=}"; shift ;;
        --out-dir) [[ $# -ge 2 ]] || { log_err "--out-dir requires a value."; exit 1; }; OUT_DIR="$2"; shift 2 ;;
        --out-dir=*) OUT_DIR="${1#*=}"; shift ;;
        --archive-name) [[ $# -ge 2 ]] || { log_err "--archive-name requires a value."; exit 1; }; ARCHIVE_NAME="$2"; shift 2 ;;
        --archive-name=*) ARCHIVE_NAME="${1#*=}"; shift ;;
        --skip-build) SKIP_BUILD=true; shift ;;
        --dry-run) DRY_RUN=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) log_err "Unknown option: $1"; usage >&2; exit 1 ;;
    esac
done

compute_checksum_line() {
    local archive_file="$1"
    local base_name="$2"
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$(dirname "$archive_file")" && sha256sum "$base_name")
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$(dirname "$archive_file")" && shasum -a 256 "$base_name")
    elif command -v sha256 >/dev/null 2>&1; then
        printf '%s  %s\n' "$(sha256 -q "$archive_file")" "$base_name"
    else
        log_err "No SHA-256 tool found (expected sha256sum, shasum, or sha256)."
        exit 1
    fi
}

main() {
    local archive_path="$OUT_DIR/$ARCHIVE_NAME"
    local sums_path="$OUT_DIR/SHA256SUMS"

    if [[ "$DRY_RUN" == true ]]; then
        if [[ "$SKIP_BUILD" == false ]]; then
            log_info "[dry-run] Would run: nice -n 10 cargo build --release --bins --jobs 3"
        fi
        log_info "[dry-run] Would stage autodroid-engine, autodroid-cloud, scripts/install.sh, scripts/browser-install.sh, scripts/uninstall.sh, migrations/, openapi.json, .env.example, README.md"
        log_info "[dry-run] Would create $archive_path"
        log_info "[dry-run] Would write and verify $sums_path"
        exit 0
    fi

    if [[ "$SKIP_BUILD" == false ]]; then
        log_info "Building release binaries..."
        (cd "$REPO_DIR" && nice -n 10 cargo build --release --bins --jobs 3)
    fi

    local engine_bin="$TARGET_DIR/autodroid-engine"
    local cloud_bin="$TARGET_DIR/autodroid-cloud"
    [[ -x "$engine_bin" ]] || { log_err "Missing executable: $engine_bin"; exit 1; }
    [[ -x "$cloud_bin" ]] || { log_err "Missing executable: $cloud_bin"; exit 1; }

    mkdir -p "$OUT_DIR"
    STAGING_DIR="$(mktemp -d "$OUT_DIR/.staging-XXXXXX")"
    local pkg_root="$STAGING_DIR/autodroid"
    mkdir -p "$pkg_root/scripts" "$pkg_root/migrations"

    cp "$engine_bin" "$pkg_root/autodroid-engine"
    cp "$cloud_bin" "$pkg_root/autodroid-cloud"
    chmod 0755 "$pkg_root/autodroid-engine" "$pkg_root/autodroid-cloud"

    cp "$REPO_DIR/scripts/browser-install.sh" "$pkg_root/scripts/browser-install.sh"
    cp "$REPO_DIR/scripts/install.sh" "$pkg_root/scripts/install.sh"
    cp "$REPO_DIR/scripts/uninstall.sh" "$pkg_root/scripts/uninstall.sh"
    chmod 0755 "$pkg_root/scripts/install.sh" "$pkg_root/scripts/uninstall.sh"

    cp "$REPO_DIR/openapi.json" "$pkg_root/openapi.json"
    cp -R "$REPO_DIR/migrations/." "$pkg_root/migrations/"
    [[ -f "$REPO_DIR/.env.example" ]] && cp "$REPO_DIR/.env.example" "$pkg_root/.env.example"
    [[ -f "$REPO_DIR/README.md" ]] && cp "$REPO_DIR/README.md" "$pkg_root/README.md"

    tar -czf "$archive_path" -C "$STAGING_DIR" autodroid
    compute_checksum_line "$archive_path" "$ARCHIVE_NAME" > "$sums_path"

    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$OUT_DIR" && sha256sum -c "$(basename "$sums_path")")
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$OUT_DIR" && shasum -a 256 -c "$(basename "$sums_path")")
    fi

    log_info "Packaged release archive: $archive_path"
    log_info "Checksum file: $sums_path"
}

main

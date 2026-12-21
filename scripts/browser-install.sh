#!/usr/bin/env bash
# Sourced by install.sh. Keep stdout reserved for the selected binary or version.

browser_version() {
    local binary="$1" version
    [[ -f "$binary" && -x "$binary" ]] || return 1
    version="$("$binary" --version 2>/dev/null)" || return 1
    # Chrome adds trailing whitespace on some builds and vendor tags on others.
    local format='^(Google Chrome( for Testing)?|Chromium|Chrome) ([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+)([[:space:]]|$)'
    [[ "$version" =~ $format ]] || return 1
    printf '%s\n' "${BASH_REMATCH[3]}"
}

detect_browser() {
    local name path
    for name in google-chrome google-chrome-stable chromium chromium-browser; do
        path="$(type -P "$name")" || continue
        if [[ "$path" == /* ]] && browser_version "$path" >/dev/null; then
            printf '%s\n' "$path"
            return 0
        fi
    done
    if [[ "$OS_KEY" == darwin ]]; then
        for path in "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
                    "/Applications/Chromium.app/Contents/MacOS/Chromium" \
                    "$HOME/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
                    "$HOME/Applications/Chromium.app/Contents/MacOS/Chromium"; do
            if browser_version "$path" >/dev/null; then
                printf '%s\n' "$path"
                return 0
            fi
        done
    fi
    return 1
}

# A subshell keeps the lock and staging cleanup independent of the main installer.
install_managed_browser() (
    local platform binary="chrome" root lock stage="" tool version url target installed
    case "$OS_KEY/$ARCH_KEY" in
        linux/x86_64) platform=linux64 ;;
        linux/arm64) platform=linux-arm64 ;;
        darwin/x86_64) platform=mac-x64 ;;
        darwin/arm64) platform=mac-arm64 ;;
        *)
            log_err "Managed Chrome is unavailable for $OS_KEY/$ARCH_KEY. Use an installed Chromium browser on a supported host."
            return 1
            ;;
    esac
    if [[ "$OS_KEY" == darwin ]]; then
        binary="Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
    fi
    root="$INSTALL_DIR/bin/browser"
    [[ "$root" == /* ]] || root="$PWD/$root"
    if [[ "$DRY_RUN" == true ]]; then
        printf '[dry-run] Would install stable Chrome for Testing (%s) under %s\n' "$platform" "$root" >&2
        printf '%s/stable/%s\n' "$root" "$binary"
        return 0
    fi
    for tool in curl unzip; do
        if ! command -v "$tool" >/dev/null; then
            log_err "Managed Chrome requires $tool. Install it or select an existing browser."
            return 1
        fi
    done

    # Resolve the official stable version. Only numeric components enter the archive URL.
    local -a download=(curl -q -fsS --proto '=https' --connect-timeout 15 --retry 2)
    version="$("${download[@]}" --max-time 60 https://googlechromelabs.github.io/chrome-for-testing/LATEST_RELEASE_STABLE)" || {
        log_err "Could not determine the stable Chrome version. Check connectivity or reuse an installed browser."
        return 1
    }
    if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        log_err "Chrome for Testing returned an invalid stable version."
        return 1
    fi
    mkdir -p "$(dirname "$root")" || return 1
    lock="$root.install-lock"
    if ! mkdir "$lock" 2>/dev/null; then
        log_err "Could not acquire $lock. Check permissions or wait for the other installation."
        return 1
    fi
    trap 'if [[ -n "$stage" ]]; then rm -rf "$stage"; fi; rmdir "$lock"' EXIT
    trap 'exit 1' HUP INT TERM

    if [[ -L "$root" || ( -e "$root" && ! -f "$root/.autodroid-managed" ) ]]; then
        log_err "Refusing to replace an unmanaged browser directory at $root."
        return 1
    fi
    if [[ ! -d "$root" ]]; then
        mkdir "$root" || return 1
        touch "$root/.autodroid-managed" || return 1
    fi
    target="$root/$version-$platform"
    if [[ -e "$target" || -L "$target" ]]; then
        if [[ ! -L "$target" ]] && installed="$(browser_version "$target/$binary")" && [[ "$installed" == "$version" ]]; then
            printf '%s\n' "$target/$binary"
            return 0
        fi
        log_err "The managed installation at $target failed its version check. Repair it or select an existing browser."
        return 1
    fi

    stage="$(mktemp -d "$root/.install-XXXXXXXX")" || return 1
    url="https://storage.googleapis.com/chrome-for-testing-public/$version/$platform/chrome-$platform.zip"
    printf 'Downloading Chrome for Testing %s (%s)\n' "$version" "$platform" >&2
    "${download[@]}" --max-time 600 "$url" -o "$stage/browser.zip" || {
        log_err "Could not download Chrome for Testing for $platform. Check connectivity or reuse an installed browser."
        return 1
    }
    unzip -q "$stage/browser.zip" -d "$stage" >&2 || {
        log_err "Could not extract the Chrome for Testing archive."
        return 1
    }
    if ! installed="$(browser_version "$stage/chrome-$platform/$binary")" || [[ "$installed" != "$version" ]]; then
        log_err "Chrome failed its version check. Check browser system dependencies or reuse an installed browser."
        return 1
    fi
    # Publish only the complete, tested directory. An earlier version can stay in use.
    mv "$stage/chrome-$platform" "$target" || return 1
    printf '%s\n' "$target/$binary"
)

#!/usr/bin/env bash
set -euo pipefail

APP_NAME="plenka"
APP_ID="com.nskier.plenka"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DESKTOP_TEMPLATE="$SCRIPT_DIR/data/$APP_ID.desktop.in"
ICON_SOURCE="$SCRIPT_DIR/data/icons/hicolor/scalable/apps/$APP_ID.svg"

MODE=""
PREFIX=""
UNINSTALL=0
SKIP_BUILD=0
PROFILE="release"
BINARY_PATH=""
ALLOW_SUDO=1

usage() {
    cat <<'EOF'
Usage: ./install.sh [OPTIONS]

Build and install Plenka along with its desktop entry and Jellyfin icon.

Install scope (pick one; defaults to --user, or --global when run as root):
  --user              Install for the current user (~/.local/bin and XDG_DATA_HOME)
  --global, --system  Install system-wide (/usr/local/bin and /usr/local/share)
  --prefix DIR        Install under a custom prefix (DIR/bin and DIR/share)

Other options:
  --uninstall         Remove installed binary, desktop file, and icon for the chosen scope
  --skip-build        Skip `cargo build` and install an existing binary
  --debug             Build/install the debug binary instead of release
  --binary PATH       Install a specific prebuilt binary (implies --skip-build)
  --no-sudo           Never invoke sudo automatically for non-writable destinations
  -h, --help          Show this help message

Environment:
  DESTDIR             Staging root prepended to installation paths (for packaging)
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --user)
            MODE="user"
            shift
            ;;
        --global|--system)
            MODE="global"
            shift
            ;;
        --prefix)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "error: --prefix requires a directory argument" >&2
                exit 1
            fi
            MODE="prefix"
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            MODE="prefix"
            PREFIX="${1#*=}"
            if [[ -z "$PREFIX" ]]; then
                echo "error: --prefix requires a non-empty directory" >&2
                exit 1
            fi
            shift
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --debug)
            PROFILE="debug"
            shift
            ;;
        --binary)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "error: --binary requires a file path" >&2
                exit 1
            fi
            BINARY_PATH="$2"
            SKIP_BUILD=1
            shift 2
            ;;
        --binary=*)
            BINARY_PATH="${1#*=}"
            SKIP_BUILD=1
            shift
            ;;
        --no-sudo)
            ALLOW_SUDO=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [[ -z "$MODE" ]]; then
    if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
        MODE="global"
    else
        MODE="user"
    fi
fi

case "$MODE" in
    user)
        if [[ -z "${HOME:-}" ]]; then
            echo "error: HOME is not set; use --prefix or --global" >&2
            exit 1
        fi
        BIN_DIR="$HOME/.local/bin"
        DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
        ;;
    global)
        BIN_DIR="/usr/local/bin"
        DATA_DIR="/usr/local/share"
        ;;
    prefix)
        PREFIX="${PREFIX%/}"
        [[ -z "$PREFIX" ]] && PREFIX="/"
        BIN_DIR="$PREFIX/bin"
        DATA_DIR="$PREFIX/share"
        ;;
esac

DESTDIR="${DESTDIR:-}"
TARGET_BIN_DIR="${DESTDIR}${BIN_DIR}"
TARGET_DATA_DIR="${DESTDIR}${DATA_DIR}"
TARGET_APPS_DIR="$TARGET_DATA_DIR/applications"
TARGET_ICON_DIR="$TARGET_DATA_DIR/icons/hicolor/scalable/apps"

INSTALLED_BIN="$TARGET_BIN_DIR/$APP_NAME"
INSTALLED_DESKTOP="$TARGET_APPS_DIR/$APP_ID.desktop"
INSTALLED_ICON="$TARGET_ICON_DIR/$APP_ID.svg"
RUNTIME_EXEC="$BIN_DIR/$APP_NAME"

nearest_existing_dir() {
    local dir="$1"
    while [[ ! -e "$dir" && "$dir" != "/" && "$dir" != "." ]]; do
        dir="$(dirname -- "$dir")"
    done
    printf '%s\n' "$dir"
}

needs_elevation() {
    if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
        return 1
    fi
    local d
    for d in "$TARGET_BIN_DIR" "$TARGET_APPS_DIR" "$TARGET_ICON_DIR"; do
        local probe
        probe="$(nearest_existing_dir "$d")"
        if [[ ! -w "$probe" ]]; then
            return 0
        fi
    done
    return 1
}

ELEVATE=()
if needs_elevation; then
    if [[ "$ALLOW_SUDO" -eq 1 ]] && command -v sudo >/dev/null 2>&1; then
        ELEVATE=(sudo)
    else
        echo "error: destination is not writable ($TARGET_BIN_DIR / $TARGET_DATA_DIR)." >&2
        echo "Re-run with sudo, or install locally with --user or a writable --prefix." >&2
        exit 1
    fi
fi

run_privileged() {
    if [[ ${#ELEVATE[@]} -gt 0 ]]; then
        "${ELEVATE[@]}" "$@"
    else
        "$@"
    fi
}

refresh_caches() {
    if [[ -n "$DESTDIR" ]]; then
        return
    fi
    if command -v update-desktop-database >/dev/null 2>&1 && [[ -d "$TARGET_APPS_DIR" ]]; then
        run_privileged update-desktop-database -q "$TARGET_APPS_DIR" || true
    fi
    local icon_root="$TARGET_DATA_DIR/icons/hicolor"
    if [[ -d "$icon_root" ]]; then
        if command -v gtk4-update-icon-cache >/dev/null 2>&1; then
            run_privileged gtk4-update-icon-cache -q -f -t "$icon_root" || true
        elif command -v gtk-update-icon-cache >/dev/null 2>&1; then
            run_privileged gtk-update-icon-cache -q -f -t "$icon_root" || true
        fi
    fi
}

if [[ "$UNINSTALL" -eq 1 ]]; then
    echo "Uninstalling $APP_NAME ($MODE scope)..."
    for path in "$INSTALLED_BIN" "$INSTALLED_DESKTOP" "$INSTALLED_ICON"; do
        if [[ -e "$path" || -L "$path" ]]; then
            run_privileged rm -f -- "$path"
            echo "  removed $path"
        fi
    done
    refresh_caches
    echo "Done."
    exit 0
fi

if [[ ! -f "$DESKTOP_TEMPLATE" ]]; then
    echo "error: missing desktop template: $DESKTOP_TEMPLATE" >&2
    exit 1
fi
if [[ ! -f "$ICON_SOURCE" ]]; then
    echo "error: missing icon file: $ICON_SOURCE" >&2
    exit 1
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    if ! command -v cargo >/dev/null 2>&1; then
        echo "error: cargo not found in PATH (install Rust or pass --binary PATH)" >&2
        exit 1
    fi
    echo "Building $APP_NAME ($PROFILE)..."
    if [[ "$PROFILE" == "release" ]]; then
        cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml"
    else
        cargo build --manifest-path "$SCRIPT_DIR/Cargo.toml"
    fi
fi

if [[ -z "$BINARY_PATH" ]]; then
    BINARY_PATH="$SCRIPT_DIR/target/$PROFILE/$APP_NAME"
fi

if [[ ! -x "$BINARY_PATH" ]]; then
    echo "error: executable binary not found at $BINARY_PATH" >&2
    exit 1
fi

# Format Exec= per the Freedesktop Desktop Entry Specification.
format_desktop_exec() {
    local p="$1"
    if [[ "$p" =~ [[:space:]\"\'\`\\\$\<\>\~\|\&\;\*\?\#\(\)] ]]; then
        local escaped="${p//\\/\\\\}"
        escaped="${escaped//\"/\\\"}"
        escaped="${escaped//\`/\\\`}"
        escaped="${escaped//\$/\\\$}"
        printf '"%s"' "$escaped"
    else
        printf '%s' "$p"
    fi
}

TMP_DIR="$(mktemp -d)"
trap 'rm -rf -- "$TMP_DIR"' EXIT
TMP_DESKTOP="$TMP_DIR/$APP_ID.desktop"

EXEC_VALUE="$(format_desktop_exec "$RUNTIME_EXEC")"
while IFS= read -r line || [[ -n "$line" ]]; do
    printf '%s\n' "${line//@EXEC@/$EXEC_VALUE}"
done < "$DESKTOP_TEMPLATE" > "$TMP_DESKTOP"

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$TMP_DESKTOP"
fi

echo "Installing $APP_NAME ($MODE scope)..."
run_privileged install -d -m 755 "$TARGET_BIN_DIR" "$TARGET_APPS_DIR" "$TARGET_ICON_DIR"
run_privileged install -m 755 "$BINARY_PATH" "$INSTALLED_BIN"
run_privileged install -m 644 "$TMP_DESKTOP" "$INSTALLED_DESKTOP"
run_privileged install -m 644 "$ICON_SOURCE" "$INSTALLED_ICON"

refresh_caches

echo "Installed:"
echo "  binary:  $INSTALLED_BIN"
echo "  desktop: $INSTALLED_DESKTOP"
echo "  icon:    $INSTALLED_ICON"

if [[ "$MODE" == "user" && -z "$DESTDIR" && ":$PATH:" != *":$BIN_DIR:"* ]]; then
    echo ""
    echo "Note: $BIN_DIR is not in your PATH. Add it to launch '$APP_NAME' from a terminal."
fi

if ! command -v mpv >/dev/null 2>&1; then
    echo ""
    echo "Note: 'mpv' was not found in PATH. Install mpv to play videos."
fi

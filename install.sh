#!/bin/sh
# Installs autopilot for the current user. No root rights are needed.
#
#   curl -fsSL https://github.com/kasaiarashi/autopilot-ai/releases/latest/download/install.sh | sh
#
# Options (environment variables):
#   AUTOPILOT_VERSION        a release tag such as v0.1.0 (default: the latest)
#   AUTOPILOT_INSTALL_DIR    default: $HOME/.local/bin
#   AUTOPILOT_NO_PATH        set to 1 to leave the shell profiles alone
#   AUTOPILOT_NO_INTEGRATE   set to 1 to install no skill into agent CLIs
#   AUTOPILOT_DOWNLOAD_BASE  another place that holds the release files
set -eu

REPO="kasaiarashi/autopilot-ai"

fail() {
    echo "autopilot install: $*" >&2
    exit 1
}

download() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 -o "$2" "$1" || fail "cannot download $1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1" || fail "cannot download $1"
    else
        fail "curl or wget is needed"
    fi
}

checksum() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    else
        fail "sha256sum or shasum is needed to check the download"
    fi
}

add_to_path() {
    dir="$1"
    case ":$PATH:" in
        *":$dir:"*) return 0 ;;
    esac
    line="export PATH=\"$dir:\$PATH\" # added by autopilot"
    set -- "$HOME/.profile"
    case "${SHELL:-}" in
        */zsh) set -- "$@" "$HOME/.zshrc" ;;
        */bash) set -- "$@" "$HOME/.bashrc" ;;
        */fish)
            echo "Add it to your PATH: fish_add_path $dir"
            return 0
            ;;
    esac
    for file in "$@"; do
        if ! grep -qF "$line" "$file" 2>/dev/null; then
            printf '\n%s\n' "$line" >>"$file"
        fi
    done
    echo "Added $dir to your PATH. Open a new terminal to use it."
}

# Everything runs from main, so that a cut-off download of this script does nothing.
main() {
    case "$(uname -s)" in
        Linux) os="unknown-linux-musl" ;;
        Darwin) os="apple-darwin" ;;
        *) fail "unsupported system $(uname -s) (on Windows use install.ps1)" ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) cpu="x86_64" ;;
        arm64 | aarch64) cpu="aarch64" ;;
        *) fail "unsupported processor $(uname -m)" ;;
    esac
    archive="autopilot-$cpu-$os.tar.gz"
    version="${AUTOPILOT_VERSION:-latest}"
    if [ "$version" = "latest" ]; then
        base="https://github.com/$REPO/releases/latest/download"
    else
        base="https://github.com/$REPO/releases/download/$version"
    fi
    base="${AUTOPILOT_DOWNLOAD_BASE:-$base}"
    install_dir="${AUTOPILOT_INSTALL_DIR:-$HOME/.local/bin}"

    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    echo "Downloading $archive ($version)..."
    download "$base/$archive" "$work/$archive"
    download "$base/SHA256SUMS" "$work/SHA256SUMS"
    expected=$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1 }' "$work/SHA256SUMS")
    [ -n "$expected" ] || fail "SHA256SUMS has no entry for $archive"
    [ "$(checksum "$work/$archive")" = "$expected" ] || fail "the checksum of $archive does not match; nothing was installed"

    tar -xzf "$work/$archive" -C "$work" autopilot
    mkdir -p "$install_dir"
    # A rename replaces the program safely, also while a worker runs the old one.
    cp "$work/autopilot" "$install_dir/.autopilot.new"
    chmod 755 "$install_dir/.autopilot.new"
    mv -f "$install_dir/.autopilot.new" "$install_dir/autopilot"
    echo "Installed $("$install_dir/autopilot" --version) in $install_dir"

    if [ "${AUTOPILOT_NO_PATH:-}" != "1" ]; then
        add_to_path "$install_dir"
    fi
    if [ "${AUTOPILOT_NO_INTEGRATE:-}" != "1" ]; then
        "$install_dir/autopilot" integrate --detected ||
            echo "Some skills were not installed; run: autopilot integrate"
    fi
    echo "Next: autopilot doctor"
}

main

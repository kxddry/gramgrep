#!/usr/bin/env bash
# bash install.sh [--uninstall]  (TDOTME_VERSION=X.Y.Z pins a release)
set -euo pipefail

main() (
    set -euo pipefail
    umask 077
    dir=${TDOTME_BIN_DIR:-"$HOME/.local/bin"}
    dest="$dir/tdotme"
    if [[ "$dir" != /* || -L "$dest" || -d "$dest" ]]; then
        echo "Unsafe installation path: $dest" >&2
        exit 1
    fi
    if [[ $# == 1 && $1 == --uninstall ]]; then
        rm -f -- "$dest"
        exit 0
    elif [[ $# != 0 ]]; then
        echo 'Usage: bash install.sh [--uninstall]' >&2
        exit 2
    fi

    case "$(uname -m)" in
        arm64|aarch64) arch=aarch64 ;;
        x86_64|amd64) arch=x86_64 ;;
        *) echo 'Unsupported CPU' >&2; exit 1 ;;
    esac
    case "$(uname -s)" in
        Darwin) target=apple-darwin ;;
        Linux) target=unknown-linux-gnu ;;
        *) echo 'Use install.ps1 on Windows' >&2; exit 1 ;;
    esac
    asset="tdotme-$arch-$target"
    releases=https://github.com/kxddry/tg-mcp/releases
    base="$releases/latest/download"
    if [[ -n ${TDOTME_VERSION:-} ]]; then
        [[ "$TDOTME_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 2
        base="$releases/download/tdotme-v$TDOTME_VERSION"
    fi

    mkdir -p "$dir"
    tmp="$(mktemp -d "$dir/.tdotme.XXXXXXXX")"
    trap 'rm -rf -- "$tmp"' EXIT
    curl -q --proto '=https' -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"
    expected="$(awk -v name="$asset" 'NF == 2 && $2 == name {print $1}' "$tmp/SHA256SUMS")"
    [[ "$expected" =~ ^[0-9a-f]{64}$ ]] || { echo "Missing or invalid checksum for $asset" >&2; exit 1; }
    curl -q --proto '=https' -fsSL "$base/$asset" -o "$tmp/tdotme"
    if command -v sha256sum >/dev/null; then
        actual="$(sha256sum < "$tmp/tdotme")"
    else
        actual="$(shasum -a 256 < "$tmp/tdotme")"
    fi
    [[ "${actual%% *}" == "$expected" ]] || { echo 'Checksum mismatch' >&2; exit 1; }
    chmod 755 "$tmp/tdotme"
    mv -f "$tmp/tdotme" "$dest"
    printf 'Installed %s\nRun "%s" setup\n' "$dest" "$dest"
)
main "$@"

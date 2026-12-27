#!/usr/bin/env bash
# bash install.sh [--uninstall]  (TDOTME_VERSION=X.Y.Z pins a release)
set -euo pipefail

tdotme_sha256() {
    local digest
    if command -v sha256sum >/dev/null; then
        digest="$(sha256sum < "$1")" || return 1
    else
        digest="$(shasum -a 256 < "$1")" || return 1
    fi
    printf '%s' "${digest%% *}"
}

tdotme_check_destination() {
    local dest="$1" receipt="$2" digest
    if [[ -L "$dest" || -L "$receipt" ]]; then
        echo "Refusing a linked installation or receipt: $dest" >&2
        exit 1
    fi
    if [[ ! -e "$dest" && ! -e "$receipt" ]]; then
        return
    fi
    if [[ -f "$dest" && -f "$receipt" && "$(wc -c < "$receipt")" -eq 64 ]]; then
        digest="$(tdotme_sha256 "$dest")" || exit 1
        if [[ "$digest" == "$(< "$receipt")" ]]; then
            return
        fi
    fi
    echo "Unmanaged or changed installation, leaving $dest and $receipt untouched" >&2
    exit 1
}

main() (
    set -euo pipefail
    umask 077
    dir=${TDOTME_BIN_DIR:-"$HOME/.local/bin"}
    dest="$dir/tdotme"
    receipt="$dir/.tdotme.sha256"
    if [[ "$dir" != /* ]]; then
        echo "Unsafe installation path: $dest" >&2
        exit 1
    fi
    tdotme_check_destination "$dest" "$receipt"
    if [[ $# == 1 && $1 == --uninstall ]]; then
        rm -f -- "$dest" "$receipt"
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
    [[ -s "$tmp/tdotme" ]] || { echo 'Empty release binary' >&2; exit 1; }
    actual="$(tdotme_sha256 "$tmp/tdotme")"
    [[ "$actual" == "$expected" ]] || { echo 'Checksum mismatch' >&2; exit 1; }
    chmod 755 "$tmp/tdotme"
    printf '%s' "$expected" > "$tmp/receipt"
    tdotme_check_destination "$dest" "$receipt"
    mv -f "$tmp/tdotme" "$dest"
    mv -f "$tmp/receipt" "$receipt"
    printf 'Installed %s\nRun "%s" setup\n' "$dest" "$dest"
)
main "$@"

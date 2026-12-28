#!/usr/bin/env bash
# bash install.sh [--local-asr] [--no-setup] | --uninstall  (TDOTME_VERSION=X.Y.Z pins a release)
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
    local dest="$1" receipt="$2" digest record size
    if [[ -L "$dest" || -L "$receipt" ]]; then
        echo "Refusing a linked installation or receipt: $dest" >&2
        exit 1
    fi
    if [[ ! -e "$dest" && ! -e "$receipt" ]]; then
        return
    fi
    if [[ -f "$dest" && -f "$receipt" ]]; then
        size="$(wc -c < "$receipt")" || exit 1
        digest="$(tdotme_sha256 "$dest")" || exit 1
        for record in "$digest" "$digest  local-asr"; do
            if [[ "$size" -eq ${#record} && "$(< "$receipt")" == "$record" ]]; then
                printf '%s' "$record"
                return
            fi
        done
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
    previous="$(tdotme_check_destination "$dest" "$receipt")" || exit 1
    if [[ $# == 1 && $1 == --uninstall ]]; then
        rm -f -- "$dest" "$receipt"
        exit 0
    fi
    local_asr=false
    no_setup=false
    for opt in "$@"; do
        case "$opt" in
            --local-asr) local_asr=true ;;
            --no-setup) no_setup=true ;;
            *) echo 'Usage: bash install.sh [--local-asr] [--no-setup] | --uninstall' >&2; exit 2 ;;
        esac
    done
    setup=false
    # A piped installer consumes stdin. Only prompt on a first install with
    # a controlling terminal, and let the wizard read directly from it.
    if [[ "$no_setup" == false && ! -e "$dest" && -t 1 && -t 2 ]] && { true </dev/tty; } 2>/dev/null; then
        setup=true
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
    suffix=''
    if [[ "$local_asr" == true || "$previous" == *'  local-asr' ]]; then
        asset="tdotme-local-$arch-$target"
        suffix='  local-asr'
    fi
    releases=https://github.com/kxddry/tdotme/releases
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
    printf '%s%s' "$expected" "$suffix" > "$tmp/receipt"
    current="$(tdotme_check_destination "$dest" "$receipt")" || exit 1
    [[ "$current" == "$previous" ]] || { echo 'Installation changed during download' >&2; exit 1; }
    mv -f "$tmp/tdotme" "$dest"
    mv -f "$tmp/receipt" "$receipt"
    printf 'Installed %s\n' "$dest"
    if [[ ":${PATH:-}:" != *":$dir:"* ]]; then
        printf "To use tdotme in this shell, run\n  export PATH=%q:\"\$PATH\"\n" "$dir"
    fi
    if [[ "$setup" == true ]]; then
        "$dest" setup </dev/tty
    else
        printf 'To configure a client, run\n  %q setup\n' "$dest"
    fi
)
main "$@"

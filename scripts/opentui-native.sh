#!/bin/sh
# Install the OpenTUI native archive the `opencode` client links against.
#
# `opentui-sys` links a static archive but never downloads one: it reads
# `OPENTUI_LIB_DIR` (`.opentui/current/host` in this repository) and fails
# when the directory is missing. This script installs the Cargo.lock-pinned
# tag under `.opentui/<tag>/host` and points the stable `.opentui/current`
# symlink at it, filling the directory from OpenTUI's release zip, checked
# against the sha256 table below and cached under
# `$XDG_CACHE_HOME/opencode/opentui-native`, so a rebuild or a second checkout
# needs no network.
#
# Usage: scripts/opentui-native.sh [--force] [--print-table]
#
# `--print-table` prints the sha256 table rows for the tag and exits.
#
# The tag is the `opentui-sys` version Cargo.lock resolves; `--force` reinstalls
# a directory that is already current.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

force=false
print_table=false
for argument in "$@"; do
    case "$argument" in
        --force) force=true ;;
        --print-table) print_table=true ;;
        -h | --help)
            printf 'usage: %s [--force] [--print-table]\n' "$0"
            exit 0
            ;;
        *)
            printf '%s: unknown argument `%s`\n' "$0" "$argument" >&2
            exit 2
            ;;
    esac
done

fail() {
    printf 'opentui-native: %s\n' "$1" >&2
    exit 1
}

# The crates.io release Cargo.lock resolves, e.g. `v0.9.15`.
version=$(awk '
    /^\[\[package\]\]$/ { name = "" }
    /^name = "/ {
        name = $0
        sub(/^name = "/, "", name)
        sub(/"$/, "", name)
    }
    /^version = "/ && name == "opentui-sys" {
        version = $0
        sub(/^version = "/, "", version)
        sub(/"$/, "", version)
        print version
        exit
    }
' "$root/Cargo.lock")
[ -n "$version" ] || fail "Cargo.lock resolves no opentui-sys package"
tag="v$version"

if [ "$print_table" = true ]; then
    command -v gh >/dev/null 2>&1 || fail "gh is required to print the table"
    commit=$(gh api "repos/anomalyco/opentui/commits/$tag" --jq .sha) ||
        fail "cannot read the commit for OpenTUI $tag"
    assets=$(gh api "repos/anomalyco/opentui/releases/tags/$tag" --jq '.assets[] | "\(.name) \(.digest)"') ||
        fail "cannot read OpenTUI release $tag"
    for platform in darwin-arm64 darwin-x64 linux-arm64 linux-arm64-musl linux-x64 linux-x64-musl; do
        zip=opentui-native-$tag-$platform.zip
        digest=$(printf '%s\n' "$assets" | awk -v name="$zip" '$1 == name { print $2; exit }')
        case "$digest" in
            sha256:*) sha256=${digest#sha256:} ;;
            *) fail "OpenTUI release $tag has no sha256 digest for $zip" ;;
        esac
        printf '    %s/%s)\n        commit=%s\n        sha256=%s\n        ;;\n' "$tag" "$platform" "$commit" "$sha256"
    done
    exit 0
fi

target=${OPENTUI_TARGET:-$(rustc -vV | awk '/^host: /{ print $2 }')}
[ -n "$target" ] || fail "rustc did not report a host target; set OPENTUI_TARGET"

case "$target" in
    aarch64-apple-darwin) platform=darwin-arm64 archive=libopentui.a ;;
    x86_64-apple-darwin) platform=darwin-x64 archive=libopentui.a ;;
    x86_64-unknown-linux-gnu) platform=linux-x64 archive=libopentui.a ;;
    aarch64-unknown-linux-gnu) platform=linux-arm64 archive=libopentui.a ;;
    x86_64-unknown-linux-musl) platform=linux-x64-musl archive=libopentui.a ;;
    aarch64-unknown-linux-musl) platform=linux-arm64-musl archive=libopentui.a ;;
    *) fail "no OpenTUI release zip for $target" ;;
esac

# The commit each release tag names and the sha256 of
# `opentui-native-<tag>-<platform>.zip`. After an opentui-sys bump,
# `task client:native-table` prints the rows to paste here.
case "$tag/$platform" in
    v0.9.15/darwin-arm64)
        commit=fcafd6fbdfe864d3b414becef2da134a6e8c8c97
        sha256=e1536f981b9645ea385bbd5b415e72156f6f4e67c69a4dddffd0ea63e1ad1f29
        ;;
    v0.9.15/darwin-x64)
        commit=fcafd6fbdfe864d3b414becef2da134a6e8c8c97
        sha256=02cf927dbba933d7a5830b11bb9f6d5d32d4f4780d81e4067e4a9d9ab6218f4f
        ;;
    v0.9.15/linux-arm64)
        commit=fcafd6fbdfe864d3b414becef2da134a6e8c8c97
        sha256=457612bf41fad42fbe47826e0642a9e4beb2b6ad05d55c4b7e8a6dcc8dc369b2
        ;;
    v0.9.15/linux-arm64-musl)
        commit=fcafd6fbdfe864d3b414becef2da134a6e8c8c97
        sha256=ff6202d76665e6f752bcdeefda6ae6aae34f2f9bb78d326a439e730a64cec2c9
        ;;
    v0.9.15/linux-x64)
        commit=fcafd6fbdfe864d3b414becef2da134a6e8c8c97
        sha256=76a4dfc0ff2bd877e1e821a91843da6c4c5ee4d3b40adc3b626f7750d321c3b0
        ;;
    v0.9.15/linux-x64-musl)
        commit=fcafd6fbdfe864d3b414becef2da134a6e8c8c97
        sha256=978793896da3fa5ef0d080f999dab0365093212ca80c68c9b2af5630f28faea1
        ;;
    v0.9.18/darwin-arm64)
        commit=514532afbe14fa133a3ad3ec381d7d5053b72e52
        sha256=e74bc1f841cfeca95b7ca42530afeee2160b811a597988c579c082b1adfed24d
        ;;
    v0.9.18/darwin-x64)
        commit=514532afbe14fa133a3ad3ec381d7d5053b72e52
        sha256=f29c5a3dc4ee7ad86e421c12dc93e3225283980f73c75ee0286ac0d8a1bb0b98
        ;;
    v0.9.18/linux-arm64)
        commit=514532afbe14fa133a3ad3ec381d7d5053b72e52
        sha256=6622467ba8ac8310ffb8e545f83603b09fe435827477b483efc5ec5f2623c82c
        ;;
    v0.9.18/linux-arm64-musl)
        commit=514532afbe14fa133a3ad3ec381d7d5053b72e52
        sha256=d7bb29b80c3aa8c5e7bf202c6ecb7e3bc06be78710a518f09c5f46ae533d8d1e
        ;;
    v0.9.18/linux-x64)
        commit=514532afbe14fa133a3ad3ec381d7d5053b72e52
        sha256=ccebd8979fd7c8eb1c24f106eb95265f2dfbab39e60dbcd4276f136d82c81e83
        ;;
    v0.9.18/linux-x64-musl)
        commit=514532afbe14fa133a3ad3ec381d7d5053b72e52
        sha256=748c30ea9e8ba2b70685f39a87c68239d22ff3018d515fbaef32bf5f0382de66
        ;;
    *)
        fail "no sha256 row for $tag on $platform; add it to scripts/opentui-native.sh"
        ;;
esac

dest=${OPENTUI_DEST:-$root/.opentui/$tag/host}
zip=opentui-native-$tag-$platform.zip

# Point the stable `current` symlink at this tag's directory so the tracked
# cargo config never names a release version. Replaced atomically.
select_current() {
    current="$root/.opentui/current"
    if [ -L "$current" ] && [ "$(readlink "$current")" = "$tag" ]; then
        return 0
    fi
    if [ -e "$current" ] && [ ! -L "$current" ]; then
        fail "$current exists and is not a symlink"
    fi
    link="$root/.opentui/current.$$.tmp"
    rm -f "$link"
    ln -s "$tag" "$link"
    mv -f "$link" "$current"
}

digest() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    else
        shasum -a 256 "$1" | awk '{ print $1 }'
    fi
}

# A directory is current when its STAMP names this tag, target and zip digest and
# the archive it links is still there.
if [ "$force" = false ] && [ -f "$dest/STAMP.json" ] && [ -f "$dest/$archive" ]; then
    if grep -q "\"tag\": \"$tag\"" "$dest/STAMP.json" &&
        grep -q "\"target\": \"$target\"" "$dest/STAMP.json" &&
        grep -q "\"sha256\": \"$sha256\"" "$dest/STAMP.json"; then
        printf 'opentui-native: %s (%s) is current in %s\n' "$zip" "$target" "${dest#"$root"/}"
        select_current
        exit 0
    fi
fi

cache=${XDG_CACHE_HOME:-$HOME/.cache}/opencode/opentui-native
cached=$cache/$zip
if [ ! -f "$cached" ] || [ "$(digest "$cached")" != "$sha256" ]; then
    url="https://github.com/anomalyco/opentui/releases/download/$tag/$zip"
    command -v curl >/dev/null 2>&1 || fail "curl is required to download $url"
    mkdir -p "$cache"
    partial=$cached.$$.tmp
    printf 'opentui-native: downloading %s\n' "$url" >&2
    curl -fsSL --retry 3 --output "$partial" "$url"
    got=$(digest "$partial")
    if [ "$got" != "$sha256" ]; then
        rm -f "$partial"
        fail "$zip has sha256 $got, not $sha256"
    fi
    mv "$partial" "$cached"
fi

command -v unzip >/dev/null 2>&1 || fail "unzip is required to unpack $cached"
staged=$dest.$$.tmp
rm -rf "$staged"
mkdir -p "$staged/unpacked" "$staged/licenses"
unzip -o -q "$cached" -d "$staged/unpacked"
[ -f "$staged/unpacked/opentui.h" ] || fail "$zip has no opentui.h"
[ -f "$staged/unpacked/$archive" ] || fail "$zip has no $archive"

# The zip's own licence and source-notice files travel with the archive.
for file in "$staged/unpacked"/*; do
    name=$(basename "$file")
    case "$name" in
        LICENSE* | COPYING* | NOTICE* | AUTHORS* | PATENTS* | *-SOURCE.md)
            mv "$file" "$staged/licenses/"
            ;;
    esac
done
mv "$staged/unpacked/opentui.h" "$staged/opentui.h"
mv "$staged/unpacked/$archive" "$staged/$archive"
rm -rf "$staged/unpacked"

cat >"$staged/STAMP.json" <<STAMP
{
  "tag": "$tag",
  "commit": "$commit",
  "target": "$target",
  "zip": "$zip",
  "sha256": "$sha256"
}
STAMP

# Replaced whole, so a build never links half a directory.
rm -rf "$dest"
mkdir -p "$(dirname -- "$dest")"
mv "$staged" "$dest"
select_current
printf 'opentui-native: installed %s (%s) into %s\n' "$zip" "$target" "${dest#"$root"/}"

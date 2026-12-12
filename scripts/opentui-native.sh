#!/bin/sh
# Install the OpenTUI native archive the `opencode` client links against.
#
# `opentui-sys` links a static archive but never downloads one: it reads
# `OPENTUI_LIB_DIR` (`.opentui/<tag>/host` in this repository) and fails when
# the directory is missing. This script fills that directory from OpenTUI's
# release zip, checked against the sha256 table below and cached under
# `$XDG_CACHE_HOME/opencode/opentui-native`, so a rebuild or a second checkout
# needs no network.
#
# Usage: scripts/opentui-native.sh [--force]
#
# The tag is the `opentui-sys` version Cargo.lock resolves; `--force` reinstalls
# a directory that is already current.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

force=false
for argument in "$@"; do
    case "$argument" in
        --force) force=true ;;
        -h | --help)
            printf 'usage: %s [--force]\n' "$0"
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
# `opentui-native-<tag>-<platform>.zip`. A re-pin adds rows from
# `gh release view <tag> -R anomalyco/opentui --json assets`.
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
    *)
        fail "no sha256 row for $tag on $platform; add it to scripts/opentui-native.sh"
        ;;
esac

dest=${OPENTUI_DEST:-$root/.opentui/$tag/host}
zip=opentui-native-$tag-$platform.zip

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
printf 'opentui-native: installed %s (%s) into %s\n' "$zip" "$target" "${dest#"$root"/}"

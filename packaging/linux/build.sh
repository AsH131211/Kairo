#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
if [[ "$(uname -sm)" != "Linux x86_64" ]]; then
    echo "Kairo's Linux packages currently target x86_64." >&2
    exit 1
fi

if [[ $# == 0 ]]; then
    set -- deb rpm appimage
fi
for format in "$@"; do
    case "$format" in
        deb|rpm|appimage) ;;
        *) echo "Usage: $0 [deb] [rpm] [appimage]" >&2; exit 2 ;;
    esac
done

# Keep the Ubuntu release build separate from everyday Cargo builds.
output="$PWD/target/linux-packages"
mkdir -p "$output"
version="$(cargo metadata --locked --no-deps --format-version 1 |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "kairo"))')"

cargo build --release --locked -p kairo --target-dir "$output/app"
cp packaging/linux/kairo-128.png "$output/app/release/kairo.png"
export APPIMAGE_EXTRACT_AND_RUN=1
cargo run --release --locked --manifest-path packaging/linux/Cargo.toml \
    --target-dir "$output/bundler" -- "$version" "$output/app/release" "$@" || {
    status=$?
    plugin="$output/app/.tauri/linuxdeploy-plugin-gtk.sh"
    if [[ " $* " == *" appimage "* ]] && grep -q '^DEPLOY_GTK_VERSION=3 ' "$plugin" &&
        [[ -d "$output/app/release/bundle/appimage/Kairo.AppDir/apprun-hooks" ]]; then
        bash packaging/linux/appimage-gtk4.sh "$version"
    else
        exit "$status"
    fi
}

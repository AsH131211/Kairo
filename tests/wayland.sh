#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
mkdir -p target
fixture="$(mktemp -d "$PWD/target/kairo-smoke.XXXXXX")"
runtime="$(mktemp -d)"
trap 'rm -rf -- "$fixture" "$runtime"' EXIT

export KAIRO_TEST_ROOT="$fixture"
export XDG_RUNTIME_DIR="$runtime"
export XDG_CONFIG_HOME="$fixture/config" XDG_DATA_HOME="$fixture/data" XDG_CACHE_HOME="$fixture/cache" XDG_STATE_HOME="$fixture/state"
export GDK_BACKEND=wayland GSK_RENDERER=cairo GTK_A11Y=none GDK_DEBUG=no-portals GIO_USE_VFS=local
unset WAYLAND_DISPLAY DISPLAY
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME"

weston --backend=headless --renderer=pixman --fake-seat --width=1280 --height=800 --no-config \
    --log="$runtime/weston.log" -- /usr/bin/bash -c '
        cargo build --locked --offline -p kairo &&
        dbus-run-session -- cargo test --locked --offline -p kairo browsing_on_wayland -- --ignored --nocapture || exit
        dbus-run-session -- cargo test --locked --offline -p kairo split_view_on_wayland -- --ignored --nocapture || exit
        if [[ ${KAIRO_BENCH:-0} == 1 ]]; then
            dbus-run-session -- cargo test --locked --offline -p kairo large_directory_on_wayland -- --ignored --nocapture || exit
        fi
        if [[ ${KAIRO_TEST_GVFS:-0} == 1 ]]; then
            env -u GIO_USE_VFS GVFS_DISABLE_FUSE=1 dbus-run-session -- \
                cargo test --locked --offline -p kairo devices_on_wayland -- --ignored --nocapture || exit
            trash_fixture="$KAIRO_TEST_ROOT/trash-check"
            mkdir -p "$trash_fixture/data"
            env -u GIO_USE_VFS GVFS_DISABLE_FUSE=1 KAIRO_TEST_ROOT="$trash_fixture" \
                XDG_DATA_HOME="$trash_fixture/data" dbus-run-session -- \
                cargo test --locked --offline -p kairo empty_trash_on_wayland -- --ignored --nocapture || exit
        fi
        touch "$KAIRO_TEST_ROOT/passed"
    ' 2>"$runtime/session.log"
if [[ ! -f "$fixture/passed" ]]; then
    cat "$runtime/session.log" "$runtime/weston.log"
    exit 1
fi

#!/usr/bin/env bash
# Finish the staged AppDir when tauri-bundler's bundled plugin forces GTK 3.
set -euo pipefail
cd "$(dirname "$0")/../../target/linux-packages/app"
export PATH="$PWD/.tauri:$PATH" APPIMAGE_EXTRACT_AND_RUN=1 NO_STRIP=1
sed -i 's/^DEPLOY_GTK_VERSION=3 .*/DEPLOY_GTK_VERSION=4/' .tauri/linuxdeploy-plugin-gtk.sh
cd release/bundle/appimage
export OUTPUT="$PWD/Kairo_${1}_amd64.AppImage"
ln -sf Kairo.png Kairo.AppDir/kairo.png
linuxdeploy-07333c6-x86_64.AppImage --appimage-extract-and-run --appdir "$PWD/Kairo.AppDir" --plugin gtk --output appimage

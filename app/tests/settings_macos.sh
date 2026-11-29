#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
cargo build -p runberth-app --lib --locked --quiet
icons=
for header in target/debug/build/runberth-app-*/out/tray_icons.h; do
    if [ -f "$header" ] && grep -q tray_glyph_cut_attention "$header"; then icons=$(dirname "$header"); break; fi
done
[ -n "$icons" ] || { echo "Generated tray icons not found" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
clang -fobjc-arc -I"$icons" -Iapp/native app/tests/settings_macos.m \
    -framework AppKit -framework QuartzCore -framework ServiceManagement \
    -framework UserNotifications -o "$work/settings-smoke"
"$work/settings-smoke"

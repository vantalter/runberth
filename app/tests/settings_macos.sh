#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
# Ask cargo where the app's build script wrote the tray icons, rather than
# guess the folder: it moves with CARGO_TARGET_DIR and cargo's own layout.
icons=$(cargo build -p runberth-app --lib --locked --quiet --message-format=json |
    python3 -c '
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") == "build-script-executed" and "runberth-app" in message["package_id"]:
        print(message["out_dir"])
')
[ -n "$icons" ] && [ -f "$icons/tray_icons.h" ] || {
    echo "Generated tray icons not found (build script output: ${icons:-none})" >&2
    exit 1
}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
clang -fobjc-arc -I"$icons" -Iapp/native app/tests/settings_macos.m \
    -framework AppKit -framework QuartzCore -framework ServiceManagement \
    -framework UserNotifications -o "$work/settings-smoke"
"$work/settings-smoke"

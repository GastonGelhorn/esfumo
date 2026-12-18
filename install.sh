#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
if [[ "$(uname -sm)" != "Darwin arm64" ]]; then
    echo "Esfumo requires Apple Silicon macOS." >&2
    exit 1
fi
cargo build --release --locked
bin="$HOME/.local/bin"
label=io.github.gastongelhorn.esfumo.recovery
agents="$HOME/Library/LaunchAgents"
plist="$agents/$label.plist"
mkdir -p "$bin" "$agents"
temp=$(mktemp "$bin/.esfumo-XXXXXX")
trap 'rm -f "$temp"' EXIT
install -m 755 target/release/esfumo "$temp"
"$temp" --version
mv -f "$temp" "$bin/esfumo"
if [[ "${1:-}" != "--no-recovery" ]]; then
    /usr/bin/plutil -create xml1 "$plist.tmp"
    /usr/bin/plutil -insert Label -string "$label" "$plist.tmp"
    /usr/bin/plutil -insert ProgramArguments -array "$plist.tmp"
    /usr/bin/plutil -insert ProgramArguments.0 -string "$bin/esfumo" "$plist.tmp"
    /usr/bin/plutil -insert ProgramArguments.1 -string internal-recover "$plist.tmp"
    /usr/bin/plutil -insert EnvironmentVariables -dictionary "$plist.tmp"
    /usr/bin/plutil -insert EnvironmentVariables.MallocSpaceEfficient -string 1 "$plist.tmp"
    /usr/bin/plutil -insert RunAtLoad -bool true "$plist.tmp"
    /usr/bin/plutil -insert StartInterval -integer 300 "$plist.tmp"
    /usr/bin/plutil -insert ProcessType -string Background "$plist.tmp"
    /usr/bin/plutil -lint "$plist.tmp"
    mv "$plist.tmp" "$plist"
    domain="gui/$(id -u)"
    if launchctl print "$domain/$label" >/dev/null 2>&1; then
        launchctl bootout "$domain/$label"
    fi
    launchctl bootstrap "$domain" "$plist"
fi
"$bin/esfumo" doctor

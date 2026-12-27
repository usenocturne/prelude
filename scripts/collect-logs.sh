#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "usage: $0 [boot offset, default -1 for the previous boot]" >&2
    echo "       $0 --long [minutes, default 5]   every past boot that ran at least that long" >&2
    exit 2
}

if [[ "${1:-}" == "--long" ]]; then
    minutes="${2:-5}"
    [[ "$minutes" =~ ^[0-9]+$ ]] || usage
    selection="long:$minutes"
else
    selection="${1:--1}"
    [[ "$selection" =~ ^-?[0-9]+$ ]] || usage
fi

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if command -v adb >/dev/null 2>&1; then
    adb="adb"
elif [[ -x "$script_dir/adb" ]]; then
    adb="$script_dir/adb"
else
    echo "adb was not found. Install Android platform-tools and make sure adb is on your PATH." >&2
    exit 1
fi

echo "Waiting for the Car Thing (30 s)..."
for _ in $(seq 30); do
    if [[ "$("$adb" get-state 2>/dev/null)" == "device" ]]; then
        break
    fi
    sleep 1
done
if [[ "$("$adb" get-state 2>&1)" != "device" ]]; then
    echo "No Car Thing found over adb. Make sure it booted into recovery mode and is the only adb device connected." >&2
    "$adb" devices -l >&2 || true
    exit 1
fi

timestamp="$(date +%Y-%m-%d_%H-%M-%S)"
output="$PWD/prelude-logs-$timestamp.txt"
remote_script="/tmp/prelude-collect-logs.sh"
remote_output="/tmp/prelude-logs.txt"
local_script="$(mktemp)"
trap 'rm -f "$local_script"' EXIT

cat > "$local_script" <<'REMOTE'
selection="$1"
collected_at="$2"

section() {
    printf '\n===== %s =====\n' "$1"
}

run() {
    section "$*"
    "$@" 2>&1
}

uptime_seconds() {
    journalctl -b "$1" -r -n 1 -o short-monotonic --no-pager 2>/dev/null |
        sed -n 's/^\[ *\([0-9]*\)\..*/\1/p'
}

long_boots() {
    journalctl --list-boots --no-pager | sed 1d | while read -r index id _; do
        [ "$index" = 0 ] && continue
        seconds="$(uptime_seconds "$id")"
        [ "${seconds:-0}" -ge "$1" ] && printf '%s %s %s\n' "$index" "$id" "$seconds"
    done
}

boot_journals() {
    case "$selection" in
    long:*)
        minutes="${selection#long:}"
        boots="$(long_boots $((minutes * 60)))"
        if [ -z "$boots" ]; then
            section "no past boots ran at least $minutes min"
            return
        fi
        printf '%s\n' "$boots" | while read -r index id seconds; do
            section "journalctl -b $index ($id, up $((seconds / 60)) min $((seconds % 60)) s)"
            journalctl -b "$id" -o short-precise --no-pager 2>&1
        done
        ;;
    *)
        run journalctl -b "$selection" -o short-precise --no-pager
        ;;
    esac
}

{
    printf 'Prelude logs\ncollected at (host time): %s\nboot selection: %s\n' "$collected_at" "$selection"
    run date -u
    run cat /etc/os-release
    run uname -a
    run cat /proc/cmdline
    run uptime
    run journalctl --list-boots --no-pager
    run preludectl doctor --json

    section "settings"
    for file in /var/lib/prelude/settings.toml /var/lib/prelude/audio-route; do
        printf -- '--- %s ---\n' "$file"
        cat "$file" 2>&1
    done

    section "/etc/prelude/config-dev.toml (wireless settings omitted)"
    awk '
        /^[[:space:]]*\[/ { wireless = ($0 ~ /^[[:space:]]*\[+[[:space:]]*["\047]?wireless["\047]?[[:space:]]*[].]/) }
        /^[[:space:]]*["\047]?wireless["\047]?[[:space:]]*[.=]/ { next }
        !wireless
    ' /etc/prelude/config-dev.toml 2>&1

    section "crash dumps (pstore)"
    for dir in /var/lib/systemd/pstore /sys/fs/pstore; do
        [ -d "$dir" ] || continue
        find "$dir" -type f | sort | while read -r file; do
            printf -- '--- %s ---\n' "$file"
            cat "$file" 2>&1
        done
    done

    boot_journals
    run systemctl --failed --no-pager
    run df -h
    run free
    run ls -laR /var/lib/prelude
    run ls -laR /var/lib/bluetooth
} 2>&1 | sed 's/\([Pp]assphrase[^=:]*[=:]\).*/\1 <redacted>/' > /tmp/prelude-logs.txt
exit 0
REMOTE

echo "Collecting logs..."
"$adb" push "$local_script" "$remote_script" >/dev/null
"$adb" shell sh "$remote_script" "$selection" "'$(date '+%Y-%m-%d %H:%M:%S %z')'"
"$adb" pull "$remote_output" "$output" >/dev/null
"$adb" shell rm -f "$remote_script" "$remote_output"

echo "Saved $output"

#!/bin/bash
# Sets up yoga-keyboard-dock-detection for KDE Plasma:
# - a systemd user service that starts it with Plasma (niri keeps using spawn-at-startup),
# - the KWin script with its shortcuts and touchscreen gestures,
# - the system tray widget,
# - KWin input settings for its virtual devices: the passthrough touchscreen is mapped to the
#   lower display (like `touch "..." { map-to-output }` in niri), and the virtual touchpad gets
#   the settings of niri's `touchpad {}` section.
#
# Expects the binary at ~/.config/niri/scripts/keyboard-dock-detection, like the niri config.
# Safe to run again after changes.
set -euo pipefail

here=$(dirname "$(realpath "$0")")
output=${1:-eDP-2}
units=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user

# Keep in sync with src/touchscreen.rs and src/trackpad.rs (vendor 0x17ef).
passthrough='[Libinput][6127][2][Yoga Book 9 touchscreen passthrough]'
touchpad='[Libinput][6127][1][Yoga Book 9 virtual touchpad]'

# Only the text output has the UUID: "Output: <id> <name> <uuid>", with colour codes.
uuid=$(kscreen-doctor -o | sed 's/\x1b\[[0-9;]*m//g' | awk -v o="$output" '$1 == "Output:" && $3 == o { print $4 }')

set_input() {
    local group=$1
    shift
    local args=()
    # kwriteconfig6 takes nested groups one at a time.
    IFS='|' read -ra parts <<<"$(sed -E 's/^\[//; s/\]$//; s/\]\[/|/g' <<<"$group")"
    for part in "${parts[@]}"; do args+=(--group "$part"); done
    while (($#)); do
        kwriteconfig6 --file kcminputrc "${args[@]}" --key "$1" "$2"
        shift 2
    done
}

if [[ -n $uuid ]]; then
    set_input "$passthrough" OutputUuid "$uuid" OutputName "$output"
else
    echo "warning: output $output not found; passthrough touches won't be mapped to it" >&2
fi
# No DisableWhileTyping: libinput only offers it on internal touchpads, and this one is external.
set_input "$touchpad" \
    TapToClick true \
    NaturalScroll true \
    PointerAcceleration 0.200 \
    PointerAccelerationProfile 2 \
    ScrollFactor 0.3

# A running KWin doesn't reread kcminputrc, so also set devices that exist now through its D-Bus
# API (which saves them too); otherwise the settings above only apply from the next login.
set_live() {
    local name=$1
    shift
    local dev
    for dev in $(qdbus6 org.kde.KWin /org/kde/KWin/InputDevice org.kde.KWin.InputDeviceManager.devicesSysNames 2>/dev/null); do
        local path=/org/kde/KWin/InputDevice/$dev
        busctl --user get-property org.kde.KWin "$path" org.kde.KWin.InputDevice name 2>/dev/null |
            grep -qF "\"$name\"" || continue
        while (($#)); do
            busctl --user set-property org.kde.KWin "$path" org.kde.KWin.InputDevice "$1" "$2" "$3"
            shift 3
        done
    done
}
set_live 'Yoga Book 9 touchscreen passthrough' outputName s "$output"
set_live 'Yoga Book 9 virtual touchpad' \
    tapToClick b true \
    naturalScroll b true \
    pointerAcceleration d 0.2 \
    scrollFactor d 0.3

mkdir -p "$units"
install -m644 "$here/yoga-keyboard-dock-detection.service" "$here/yoga-keyboard-dock-msg@.service" "$units/"
systemctl --user daemon-reload
systemctl --user enable yoga-keyboard-dock-detection.service

kpackagetool6 --type KWin/Script --upgrade "$here/kwin-script" &>/dev/null ||
    kpackagetool6 --type KWin/Script --install "$here/kwin-script"
kwriteconfig6 --file kwinrc --group Plugins --key yoga-keyboard-dockEnabled true

kpackagetool6 --type Plasma/Applet --upgrade "$here/applet" &>/dev/null ||
    kpackagetool6 --type Plasma/Applet --install "$here/applet"

if [[ ${XDG_CURRENT_DESKTOP:-} == *KDE* ]]; then
    qdbus6 org.kde.KWin /KWin reconfigure
    # Reloads the script if it was already running.
    qdbus6 org.kde.KWin /Scripting org.kde.kwin.Scripting.unloadScript yoga-keyboard-dock >/dev/null
    qdbus6 org.kde.KWin /Scripting org.kde.kwin.Scripting.start >/dev/null
    systemctl --user restart yoga-keyboard-dock-detection.service
fi
echo "done; logs: journalctl --user -t keyboard-dock"

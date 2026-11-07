// Shortcuts for the on-screen trackpad and keyboard, the Plasma
// counterpart of the niri binds that run `yoga-keyboard-dock-detection msg ...`.
//
// KWin scripts can't run programs, so each command starts an instance of
// yoga-keyboard-dock-msg@.service, which sends it over the control socket. Shortcuts can be
// rebound in System Settings > Keyboard > Shortcuts > KWin.
//
// No touchscreen swipes: KWin only recognizes them with exactly three fingers (a fourth finger
// cancels the gesture), and it uses all four three-finger directions itself.

import QtQuick
import org.kde.kwin

Item {
    DBusCall {
        id: systemd
        service: "org.freedesktop.systemd1"
        path: "/org/freedesktop/systemd1"
        dbusInterface: "org.freedesktop.systemd1.Manager"
        method: "StartUnit"

        // Escapes like systemd-escape, so %I in the unit gives the command back.
        function msg(command) {
            const instance = command.replace(/-/g, "\\x2d").replace(/ /g, "\\x20");
            // Qualified: inside a function, `arguments` is JavaScript's own.
            systemd.arguments = ["yoga-keyboard-dock-msg@" + instance + ".service", "replace"];
            call();
        }
    }

    ShortcutHandler {
        name: "Yoga: Toggle on-screen trackpad"
        text: "Toggle on-screen trackpad (Yoga Book)"
        sequence: "Meta+Alt+T"
        onActivated: systemd.msg("trackpad toggle")
    }

    ShortcutHandler {
        name: "Yoga: Toggle on-screen keyboard"
        text: "Toggle on-screen keyboard (Yoga Book)"
        sequence: "Meta+Alt+O"
        onActivated: systemd.msg("keyboard toggle normal")
    }

    ShortcutHandler {
        name: "Yoga: Toggle small on-screen keyboard"
        text: "Toggle small on-screen keyboard (Yoga Book)"
        sequence: ""
        onActivated: systemd.msg("keyboard toggle small")
    }

    ShortcutHandler {
        name: "Yoga: Toggle full-width on-screen keyboard"
        text: "Toggle full-width on-screen keyboard on the lower display (Yoga Book)"
        sequence: ""
        onActivated: systemd.msg("keyboard toggle full-bottom")
    }
}

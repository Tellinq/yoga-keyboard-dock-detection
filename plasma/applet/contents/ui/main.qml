import QtQuick
import QtQuick.Layouts

import org.kde.kirigami as Kirigami
import org.kde.plasma.components as PlasmaComponents3
import org.kde.plasma.core as PlasmaCore
import org.kde.plasma.extras as PlasmaExtras
import org.kde.plasma.plasma5support as Plasma5Support
import org.kde.plasma.plasmoid

PlasmoidItem {
    id: root

    readonly property string bin: '"$HOME/.config/niri/scripts/keyboard-dock-detection"'
    readonly property string unit: "yoga-keyboard-dock-detection.service"

    // Handlers restore a control's binding after a click, so a rejected change springs back.
    property var info: ({})
    property bool loaded: false
    readonly property bool running: info.dock !== undefined
    readonly property bool docked: running && info.dock !== "detached" && info.dock !== "unknown"

    function msg(words) {
        runner.run(bin + " msg " + words);
    }

    function dockLabel(dock) {
        return ({ detached: i18n("Detached"), top: i18n("Docked, top half"), bottom: i18n("Docked, bottom half") })[dock]
            || i18n("Unknown");
    }

    Plasmoid.icon: docked ? "input-keyboard" : "input-keyboard-virtual"
    Plasmoid.status: PlasmaCore.Types.ActiveStatus
    toolTipMainText: running ? i18n("Keyboard: %1", dockLabel(info.dock)) : i18n("Keyboard dock app isn't running")
    toolTipSubText: running && info.posture !== "unknown" ? info.posture.split(":").join(" · ") : ""

    Plasma5Support.DataSource {
        id: status
        engine: "executable"
        connectedSources: [root.bin + " msg status"]
        interval: root.expanded ? 1000 : 3000
        onNewData: (source, data) => {
            const parsed = {};
            const reply = data.stdout.trim();
            if (data["exit code"] === 0 && reply.startsWith("ok ")) {
                for (const pair of reply.slice(3).split(" ")) {
                    const at = pair.indexOf("=");
                    if (at > 0) {
                        parsed[pair.slice(0, at)] = pair.slice(at + 1);
                    }
                }
            }
            root.info = parsed;
            root.loaded = true;
        }
        function refresh() {
            for (const source of connectedSources) {
                updateSource(source);
            }
        }
    }

    Plasma5Support.DataSource {
        id: runner
        engine: "executable"
        property string reply: ""
        property bool failed: false
        onNewData: (source, data) => {
            disconnectSource(source);
            const out = (data.stdout + data.stderr).trim();
            failed = data["exit code"] !== 0;
            reply = out.replace(/^ok ?/, "").replace(/^error: ?/, "");
            status.refresh();
        }
        function run(command) {
            connectSource(command);
        }
    }

    fullRepresentation: PlasmaExtras.Representation {
        Layout.minimumWidth: Kirigami.Units.gridUnit * 18
        Layout.minimumHeight: heading.implicitHeight + content.implicitHeight + Kirigami.Units.largeSpacing * 2
        Layout.preferredHeight: Layout.minimumHeight
        Layout.maximumWidth: Kirigami.Units.gridUnit * 28
        collapseMarginsHint: true

        header: PlasmaExtras.PlasmoidHeading {
            id: heading
            RowLayout {
                anchors.fill: parent
                Kirigami.Icon {
                    source: Plasmoid.icon
                    Layout.preferredWidth: Kirigami.Units.iconSizes.medium
                    Layout.preferredHeight: Kirigami.Units.iconSizes.medium
                }
                Kirigami.Heading {
                    level: 2
                    text: root.toolTipMainText
                    Layout.fillWidth: true
                    elide: Text.ElideRight
                }
            }
        }

        PlasmaExtras.PlaceholderMessage {
            anchors.centerIn: parent
            width: parent.width - Kirigami.Units.gridUnit * 2
            visible: root.loaded && !root.running
            iconName: "input-keyboard-virtual"
            text: i18n("The keyboard dock app isn't running")
            helpfulAction: Kirigami.Action {
                icon.name: "media-playback-start"
                text: i18n("Start")
                onTriggered: runner.run("systemctl --user start " + root.unit)
            }
        }

        ColumnLayout {
            id: content
            visible: root.running
            anchors.fill: parent
            anchors.margins: Kirigami.Units.largeSpacing
            spacing: Kirigami.Units.smallSpacing

            Kirigami.FormLayout {
                Layout.fillWidth: true

                PlasmaComponents3.Label {
                    Kirigami.FormData.label: i18n("Posture:")
                    text: !root.info.posture || root.info.posture === "unknown"
                        ? i18n("Unknown") : root.info.posture.split(":").join(" · ")
                }

                Kirigami.Separator {
                    Kirigami.FormData.isSection: true
                    Kirigami.FormData.label: i18n("On-screen")
                }

                PlasmaComponents3.Switch {
                    Kirigami.FormData.label: i18n("Trackpad:")
                    checked: root.info.trackpad === "shown"
                    onToggled: {
                        root.msg("trackpad " + (checked ? "show" : "hide"));
                        checked = Qt.binding(() => root.info.trackpad === "shown");
                    }
                }

                PlasmaComponents3.ComboBox {
                    id: keyboard
                    Kirigami.FormData.label: i18n("Keyboard:")
                    textRole: "text"
                    valueRole: "value"
                    model: [
                        { value: "hidden", text: i18n("Hidden") },
                        { value: "small", text: i18n("Small, floating") },
                        { value: "normal", text: i18n("Floating") },
                        { value: "full-top", text: i18n("Full width, top half") },
                        { value: "full-bottom", text: i18n("Full width, bottom half") },
                    ]
                    currentIndex: Math.max(0, indexOfValue(root.info.keyboard || "hidden"))
                    onActivated: {
                        root.msg(currentValue === "hidden" ? "keyboard hide" : "keyboard show " + currentValue);
                        currentIndex = Qt.binding(() => Math.max(0, indexOfValue(root.info.keyboard || "hidden")));
                    }
                }
            }

            PlasmaComponents3.Label {
                visible: runner.reply.length > 0
                text: runner.reply
                color: runner.failed ? Kirigami.Theme.negativeTextColor : Kirigami.Theme.textColor
                opacity: runner.failed ? 1 : 0.7
                elide: Text.ElideRight
                Layout.fillWidth: true
            }

            Item {
                Layout.fillHeight: true
            }
        }
    }
}

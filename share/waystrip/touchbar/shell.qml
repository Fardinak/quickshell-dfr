// The default Touch Bar shell for waystrip (2008x60, black for the OLED).
//
// Copy this whole directory to ~/.config/quickshell/touchbar/ to make it your
// own; this file needs Key.qml, Strip.qml and icons/ next to it.

import QtQuick
import QtQuick.Layouts
import Quickshell
import Quickshell.Wayland
import Quickshell.Services.UPower

ShellRoot {
    PanelWindow {
        anchors { left: true; right: true; top: true; bottom: true }
        exclusionMode: ExclusionMode.Ignore
        WlrLayershell.namespace: "waystrip-touchbar"
        color: "black"

        Item {
            anchors.fill: parent
            anchors.margins: 4
            anchors.leftMargin: 8
            anchors.rightMargin: 8

            Key {
                id: esc
                name: "ESC"
                label: "esc"
                width: 136
                height: parent.height
            }

            // Normal row: status in the middle, system controls on the right.
            RowLayout {
                visible: !Strip.fn
                anchors { left: esc.right; right: parent.right; top: parent.top; bottom: parent.bottom; leftMargin: 32 }
                spacing: 18

                Status { Layout.fillWidth: true; Layout.fillHeight: true }

                Group {
                    keys: [{ name: "BRIGHTNESSDOWN", icon: "brightness-down" },
                           { name: "BRIGHTNESSUP", icon: "brightness-up" }]
                }
                Group {
                    keys: [{ name: "KBDILLUMDOWN", icon: "keyboard-down" },
                           { name: "KBDILLUMUP", icon: "keyboard-up" }]
                }
                Group {
                    keys: [{ name: "PREVIOUSSONG", icon: "previous" },
                           { name: "PLAYPAUSE", icon: "play-pause" },
                           { name: "NEXTSONG", icon: "next" }]
                }
                Group {
                    keys: [{ name: "MUTE", icon: "mute" },
                           { name: "VOLUMEDOWN", icon: "volume-down" },
                           { name: "VOLUMEUP", icon: "volume-up" }]
                }
            }

            // Fn row: F1-F12 share the space after Esc evenly.
            RowLayout {
                visible: Strip.fn
                anchors { left: esc.right; right: parent.right; top: parent.top; bottom: parent.bottom; leftMargin: 8 }
                spacing: 8

                Repeater {
                    model: 12
                    Key {
                        required property int index
                        name: "F" + (index + 1)
                        label: "F" + (index + 1)
                        Layout.fillWidth: true
                        Layout.fillHeight: true
                        Layout.preferredWidth: 100
                    }
                }
            }
        }
    }

    component Group: Row {
        id: group
        property var keys: []
        Layout.fillHeight: true
        spacing: 3
        Repeater {
            model: group.keys
            Key {
                required property var modelData
                required property int index
                name: modelData.name
                icon: modelData.icon
                height: parent.height
                first: index === 0
                last: index === group.keys.length - 1
            }
        }
    }

    component Status: Item {
        readonly property var battery: UPower.displayDevice

        Row {
            anchors.verticalCenter: parent.verticalCenter
            spacing: 22

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: Qt.formatDateTime(clock.date, "ddd d MMM  HH:mm")
                color: "white"
                font.pixelSize: 22
                font.weight: Font.Medium
            }

            Row {
                visible: battery.ready && battery.isLaptopBattery
                anchors.verticalCenter: parent.verticalCenter
                spacing: 8

                Text {
                    anchors.verticalCenter: parent.verticalCenter
                    text: Math.round(battery.percentage * 100) + "%"
                    color: "#d1d1d6"
                    font.pixelSize: 20
                }

                // Drawn, not a font glyph, so it never goes missing.
                Item {
                    anchors.verticalCenter: parent.verticalCenter
                    width: 40; height: 20
                    Rectangle {
                        id: shell
                        width: 36; height: 20; radius: 5
                        color: "transparent"
                        border.color: "#8e8e93"; border.width: 2
                        Rectangle {
                            x: 4; y: 4; height: 12; radius: 2
                            width: Math.max(2, (shell.width - 8) * battery.percentage)
                            color: battery.percentage <= 0.2 && battery.state !== UPowerDeviceState.Charging ? "#ff453a" : "white"
                        }
                    }
                    Rectangle {
                        anchors.left: shell.right; anchors.leftMargin: 1
                        anchors.verticalCenter: shell.verticalCenter
                        width: 3; height: 8; radius: 1.5
                        color: "#8e8e93"
                    }
                }
            }
        }

        SystemClock { id: clock; precision: SystemClock.Minutes }
    }
}

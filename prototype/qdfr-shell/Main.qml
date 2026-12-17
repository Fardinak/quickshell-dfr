import QtQuick

Item {
    id: root

    required property QtObject shellState
    property int tapCount: 0
    property bool alternate: false

    Rectangle {
        anchors.fill: parent
        color: "#080a0f"
    }

    Rectangle {
        id: sweep
        width: 260
        height: parent.height
        x: -width
        opacity: 0.16
        gradient: Gradient {
            orientation: Gradient.Horizontal
            GradientStop { position: 0.0; color: "transparent" }
            GradientStop { position: 0.5; color: "#55aaff" }
            GradientStop { position: 1.0; color: "transparent" }
        }

        NumberAnimation on x {
            from: -sweep.width
            to: root.width
            duration: 1800
            loops: Animation.Infinite
        }
    }

    Rectangle {
        id: tapButton
        x: 12
        y: 7
        width: 250
        height: root.height - 14
        radius: height / 2
        color: tap.active ? "#70b7ff" : (root.alternate ? "#244f75" : "#18334d")
        border.color: "#70b7ff"
        border.width: 1

        Text {
            anchors.centerIn: parent
            color: "white"
            font.pixelSize: 16
            text: "TapHandler · " + root.tapCount
        }

        TapHandler {
            id: tap
            gesturePolicy: TapHandler.ReleaseWithinBounds
            onTapped: {
                root.tapCount += 1
                root.alternate = !root.alternate
                root.shellState.lastGesture = "tap"
            }
        }
    }

    Rectangle {
        id: dragTrack
        x: 280
        y: 7
        width: root.width - 640
        height: root.height - 14
        radius: height / 2
        color: "#121721"
        border.color: "#293343"

        Rectangle {
            id: capsule
            x: 8
            y: 4
            width: 190
            height: parent.height - 8
            radius: height / 2
            color: drag.active ? "#7de2b8" : "#28664f"

            Text {
                anchors.centerIn: parent
                color: "white"
                font.pixelSize: 15
                text: drag.active ? "Dragging" : "DragHandler"
            }

            DragHandler {
                id: drag
                target: capsule
                yAxis.enabled: false
                xAxis.minimum: 8
                xAxis.maximum: dragTrack.width - capsule.width - 8
                onActiveChanged: {
                    if (active)
                        root.shellState.lastGesture = "drag"
                }
            }
        }
    }

    Column {
        anchors.right: parent.right
        anchors.rightMargin: 16
        anchors.verticalCenter: parent.verticalCenter
        spacing: 1

        Text {
            anchors.right: parent.right
            color: "#dce8f7"
            font.pixelSize: 13
            text: root.shellState.status
        }
        Text {
            anchors.right: parent.right
            color: "#8193a8"
            font.pixelSize: 11
            text: "contacts " + root.shellState.activeContacts
                  + " · frames " + root.shellState.frames
                  + " · " + root.shellState.lastGesture
        }
    }
}

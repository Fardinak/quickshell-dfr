import QtQuick

// One Touch Bar key. It presses `name` while touched and releases it when the
// finger lifts or slides off, like a real key, so held volume and brightness
// keys repeat.
Item {
    id: key

    property string name
    property var modifiers: []
    property string label
    property string icon
    // Rounded corners only on the outer ends of a group.
    property bool first: true
    property bool last: true
    readonly property bool down: touch.pressed

    implicitWidth: 104
    implicitHeight: 52

    Rectangle {
        id: face
        anchors.fill: parent
        radius: 10
        color: key.down ? "#6e6e73" : "#2c2c2e"
        Behavior on color { ColorAnimation { duration: key.down ? 0 : 160 } }

        // Square off the inner corners of grouped keys.
        Rectangle {
            visible: !key.first
            color: face.color
            width: face.radius; height: face.height
            anchors.left: parent.left
        }
        Rectangle {
            visible: !key.last
            color: face.color
            width: face.radius; height: face.height
            anchors.right: parent.right
        }
    }

    Image {
        visible: key.icon !== ""
        anchors.centerIn: parent
        width: 36; height: 36
        sourceSize: Qt.size(width, height)
        source: key.icon ? Qt.resolvedUrl("icons/" + key.icon + ".svg") : ""
        smooth: true
    }

    Text {
        visible: key.label !== ""
        anchors.centerIn: parent
        text: key.label
        color: "white"
        font.pixelSize: 21
        font.weight: Font.Medium
    }

    TapHandler {
        id: touch
        gesturePolicy: TapHandler.WithinBounds
        onPressedChanged: {
            if (pressed)
                Strip.press(key.name, key.modifiers)
            else
                Strip.release(key.name, key.modifiers)
        }
    }
}

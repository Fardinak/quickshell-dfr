// An xdg_toplevel instead of a layer surface: it must be shown fullscreen, and
// touches anywhere on the bar must reach it.
import QtQuick
import Quickshell

FloatingWindow {
    color: "#204080"
    implicitWidth: 300
    implicitHeight: 200
    Rectangle {
        anchors.right: parent.right
        width: 400
        height: parent.height
        color: touch.pressed ? "#c02020" : "transparent"
        MultiPointTouchArea {
            id: touch
            property bool pressed: false
            anchors.fill: parent
            onPressed: pressed = true
            onReleased: pressed = false
            onCanceled: pressed = false
        }
    }
    Text { anchors.centerIn: parent; text: parent.width + "x" + parent.height; color: "white"; font.pixelSize: 30 }
}

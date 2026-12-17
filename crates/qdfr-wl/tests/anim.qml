// A continuously animating bar for the CPU test; logs frames per second.
import QtQuick
import Quickshell

PanelWindow {
    id: w
    anchors { left: true; right: true; top: true; bottom: true }
    color: "black"
    property real t: 0
    property int frames: 0
    NumberAnimation on t { from: 0; to: 1; duration: 1500; loops: Animation.Infinite }
    onTChanged: frames++
    Timer {
        interval: 2000; repeat: true; running: true
        onTriggered: { console.log("fps", w.frames / 2); w.frames = 0 }
    }
    Rectangle {
        width: 120; height: 52; radius: 10; y: 4
        x: w.t * (w.width - width)
        color: "#e05a9c"
    }
}

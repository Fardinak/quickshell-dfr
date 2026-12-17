pragma Singleton

// Talks to waystrip over $WAYSTRIP_SOCKET. Copy this file next to your own
// touchbar.qml to use it:
//
//   Strip.fn                       true while Fn is held
//   Strip.display                  true while the Touch Bar shows our surface
//   Strip.key("F1")                tap a key (Linux KEY_* name without KEY_)
//   Strip.key("C", ["LEFTCTRL"])   with modifiers
//   Strip.press("VOLUMEUP")        hold until Strip.release("VOLUMEUP")
//   Strip.backlight("dim")         "off", "dim" or "on"
//
// Keys held by this connection are released if the shell goes away.

import QtQuick
import Quickshell
import Quickshell.Io

Singleton {
    id: root

    property bool fn: false
    property bool display: false
    readonly property bool connected: socket.connected

    function key(name, modifiers) { send("tap", name, modifiers) }
    function press(name, modifiers) { send("press", name, modifiers) }
    function release(name, modifiers) { send("release", name, modifiers) }
    function backlight(level) { write({ type: "backlight", level: level }) }

    function send(action, name, modifiers) {
        write({ type: "key", key: name, modifiers: modifiers ?? [], action: action })
    }

    function write(message) {
        if (!socket.connected)
            return
        socket.write(JSON.stringify(message) + "\n")
        socket.flush()
    }

    Socket {
        id: socket
        path: Quickshell.env("WAYSTRIP_SOCKET") ?? ""
        connected: path !== ""
        parser: SplitParser {
            onRead: line => {
                let message
                try {
                    message = JSON.parse(line)
                } catch (e) {
                    return
                }
                if (message.type === "state") {
                    root.fn = message.fn
                    root.display = message.display
                } else if (message.type === "error") {
                    console.warn("waystrip:", message.message)
                }
            }
        }
        onConnectedChanged: {
            if (!connected) {
                root.fn = false
                retry.start()
            }
        }
    }

    // waystrip outlives the shell, so this only matters while it restarts.
    Timer {
        id: retry
        interval: 1000
        onTriggered: socket.connected = true
    }
}

# quickshell-dfr

Draws the Touch Bar of T2 MacBook Pros with [Quickshell](https://quickshell.org).
You write the bar in QML, like any other Quickshell panel; it runs in a small
Wayland compositor that drives the Touch Bar's display directly.

When nothing is driving the bar (no one logged in, a text console, a crash, the
services stopped) the Touch Bar goes back to the keys the T2 firmware draws:
Esc, F-keys and media keys.

```
touchbar.qml -> Quickshell -> qdfr-wl (your session) -> Touch Bar display
                                 ^ device access, Fn   v keys, backlight
                                      qdfrd (root service)
```

- `qdfrd` is a root system service. It switches the Touch Bar between the
  firmware keys and display mode, gives `qdfr-wl` access to the display and
  touch device while your graphical session is active, and takes it back when
  it isn't. It also sends key presses and sets the backlight.
- `qdfr-wl` is a user service: a Wayland compositor with one output, the Touch
  Bar. It starts Quickshell with your bar.

Details: [docs/architecture.md](docs/architecture.md),
[docs/adr/0002-direct-drm-from-a-user-session-compositor.md](docs/adr/0002-direct-drm-from-a-user-session-compositor.md).

## Requirements

- A MacBook Pro with a T2 chip and a Touch Bar. Apple Silicon Macs are not
  supported.
- Linux with the T2 drivers: `appletbdrm` (display) and `hid-appletb-kbd`
  (firmware keys), as in the [t2linux](https://t2linux.org) kernels.
- Quickshell.
- A graphical session managed by logind on `seat0`. For `qdfr-wl.service` to
  start at login, the session has to import its environment into the user
  manager and start `graphical-session.target` (uwsm does both; on Hyprland
  without uwsm, `exec-once = dbus-update-activation-environment --systemd --all`
  imports the environment, and the target has to be started separately).

## Install

On Arch Linux, build the package in `packaging/arch` (see its README), then:

```sh
sudo systemctl enable --now qdfrd.service
systemctl --user enable --now qdfr-wl.service
```

Without these services the Touch Bar keeps showing the firmware keys.
`qdfr-wl.service` is started by `graphical-session.target` and stopped with it.

## Writing your own bar

Put a Quickshell config at `~/.config/qdfr/touchbar.qml` and copy the helper
next to it:

```sh
mkdir -p ~/.config/qdfr
cp /usr/share/qdfr/touchbar/Qdfr.qml ~/.config/qdfr/
```

The Touch Bar is the only screen, 2008×60 pixels. A minimal bar:

```qml
import QtQuick
import Quickshell
import Quickshell.Wayland

ShellRoot {
    PanelWindow {
        anchors { left: true; right: true; top: true; bottom: true }
        exclusionMode: ExclusionMode.Ignore
        color: "black"

        Row {
            anchors.centerIn: parent
            spacing: 8

            Repeater {
                model: Qdfr.fn ? ["F1", "F2", "F3", "F4"] : ["MUTE", "VOLUMEDOWN", "VOLUMEUP"]

                Rectangle {
                    id: button
                    required property string modelData
                    width: 120; height: 50; radius: 8
                    color: area.pressed ? "#555" : "#333"

                    Text { anchors.centerIn: parent; text: button.modelData; color: "white" }
                    MouseArea { id: area; anchors.fill: parent; onClicked: Qdfr.key(button.modelData) }
                }
            }

            Rectangle {
                width: 120; height: 50; radius: 8; color: "#333"
                Text { anchors.centerIn: parent; text: "Copy"; color: "white" }
                MouseArea { anchors.fill: parent; onClicked: Qdfr.key("C", ["LEFTCTRL"]) }
            }
        }
    }
}
```

`Qdfr` is a singleton (Quickshell picks it up from the same directory):

| Member | Meaning |
|---|---|
| `fn` | `true` while Fn is held |
| `display` | `true` while the Touch Bar shows the shell |
| `connected` | `true` while connected to `qdfr-wl` |
| `key(name, modifiers)` | Tap a key. `name` is a Linux `KEY_*` name without the prefix (`F1`, `ESC`, `VOLUMEUP`, `C`); `modifiers` is an optional list such as `["LEFTCTRL"]` |
| `press(name, modifiers)`, `release(name, modifiers)` | Hold a key and let it go. Held keys are released if the shell exits |
| `backlight(level)` | `"on"`, `"dim"` or `"off"` |

To start from the default bar instead, copy the whole directory:
`cp -r /usr/share/qdfr/touchbar ~/.config/quickshell/touchbar`.

Keys go to the focused window of your desktop, as if typed on the keyboard.
Under the hood `Qdfr` talks to `qdfr-wl` over the socket in `$QDFR_SOCKET`; the
protocol is in [docs/architecture.md](docs/architecture.md#qml-control-socket)
if you want to use it directly.

After editing, restart the bar with `systemctl --user restart qdfr-wl.service`.
Its log (`journalctl --user -u qdfr-wl.service`) includes Quickshell's output.

### Which shell runs

The first match wins:

1. `command` in `~/.config/qdfr/config.toml`
2. `~/.config/qdfr/touchbar.qml`
3. `~/.config/quickshell/touchbar/shell.qml`
4. `/usr/share/qdfr/touchbar/shell.qml` (the default bar)

`~/.config` stands for `$XDG_CONFIG_HOME`.

### config.toml

```toml
# Replaces the lookup above. A list is run directly; a string is run with sh -c.
command = ["quickshell", "-p", "/home/me/bars/touchbar.qml"]

# Extra environment for the shell. Overrides qdfr-wl's defaults.
[env]
QS_ICON_THEME = "Papirus-Dark"
```

Unknown keys are an error. The shell also gets `WAYLAND_DISPLAY` (the Touch Bar
compositor), `QDFR_SOCKET`, `QT_QPA_PLATFORM=wayland` and
`QT_QUICK_BACKEND=software`.

### Software rendering

The compositor accepts only shared-memory (`wl_shm`) buffers, so the shell is
started with `QT_QUICK_BACKEND=software`. Qt Quick works normally with it, but
`ShaderEffect` and effects built on it (`MultiEffect`,
`Qt5Compat.GraphicalEffects`) don't render. To use them, override the backend
in `config.toml` and keep rendering on the CPU, since there are no GPU buffers
to hand over (untested on hardware):

```toml
[env]
QT_QUICK_BACKEND = "opengl"
LIBGL_ALWAYS_SOFTWARE = "1"   # Mesa llvmpipe, presented through wl_shm
```

### Other toolkits

The shell is an ordinary Wayland client. Any program that shows a layer-shell
or xdg-shell surface with `wl_shm` buffers (GTK with gtk4-layer-shell, AGS, a
custom client) can replace Quickshell through `command`. It can send keys and
set the backlight through the socket in `$QDFR_SOCKET`. To replace `qdfr-wl`
itself, see "Writing your own client" in
[docs/architecture.md](docs/architecture.md).

## Troubleshooting

The Touch Bar shows the firmware keys whenever the bar isn't running properly,
so a blank or stuck bar usually means a mode switch failed.

```sh
/usr/lib/qdfr/qdfr-touchbar-mode status          # USB configuration and display state
sudo /usr/lib/qdfr/qdfr-touchbar-mode keyboard   # force the firmware keys back
journalctl -b -u qdfrd.service                   # root service
journalctl -b --user -u qdfr-wl.service          # compositor and Quickshell
```

If the bar shows the firmware keys while you are logged in, check that both
services are running, that `graphical-session.target` is active
(`systemctl --user status graphical-session.target`), and that your session is
the active one on `seat0` (`loginctl`).

## Legacy daemon

This repository started as a fork of
[tiny-dfr](https://github.com/AsahiLinux/tiny-dfr). The fork's daemon, which
drew the bar itself and offered a shared-framebuffer socket
([docs/framebuffer-protocol.md](docs/framebuffer-protocol.md)), and its tools
(`qdfr-bench`, `qdfr-play`, `qdfr-touch-test`, `qdfr-bl-probe`) are still in
`src/`, but are no longer packaged. `prototype/qdfr-shell` is a Qt Quick client
for that socket.

## License

Licensed under the MIT license, as included in the [LICENSE](LICENSE) file.

* Copyright The Asahi Linux Contributors

Please see the Git history for authorship information.

The legacy tiny-dfr daemon (`src/`, `share/tiny-dfr/`) embeds Google's [material-design-icons](https://github.com/google/material-design-icons)
which are licensed under [Apache License Version 2.0](LICENSE.material).
Some icons are derivatives of material-icons, with edits made by kekrby.

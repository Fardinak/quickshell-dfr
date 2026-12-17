# Architecture

```
touchbar.qml -> Quickshell (stock) -> qdfr-wl (user session) -> appletbdrm
                                        ^ device fds, Fn   v keys, backlight
                                             qdfrd (root service)
```

**Invariant: whenever our software isn't healthily driving the bar, the Touch
Bar is in USB configuration 1 and the T2 firmware draws Esc/F-keys/media keys
(`hid-appletb-kbd`).** Display mode (configuration 2, `appletbdrm`) is the
exception and has to be justified by a live, responsive client.

| Component | Runs as | Owns |
|---|---|---|
| `qdfrd` | root, system service | USB mode, opening and revoking the DRM card and touch device, `/dev/uinput`, Fn detection, backlight |
| `qdfr-wl` | user, user service | Wayland compositor for one output, DRM modeset and drawing, touch to `wl_touch`, launching the shell, control socket for QML |
| Quickshell | child of `qdfr-wl` | Everything you see |
| `qdfr-touchbar-mode` | root | The only code that writes `bConfigurationValue`; used by `qdfrd` and by its `ExecStopPost` |

The shell is just a Wayland client, so any layer-shell toolkit can replace
Quickshell (`command` in `qdfr-wl`'s config).

## Session protocol (`qdfr-proto`)

`SOCK_SEQPACKET` at `/run/qdfr/session.sock`, one JSON message per packet.

1. Client connects. `qdfrd` accepts only a peer whose uid (`SO_PEERCRED`) owns
   the active session on `seat0`; anyone else is disconnected. Both sides send
   `hello`; a version mismatch disconnects. One client at a time; a new valid
   one replaces the old one.
2. When the shell maps its first surface, the client sends `acquire`. Only then
   does `qdfrd` switch to display mode, open the devices and send `devices`
   with two fds. The firmware keys stay up until there is something to show.
3. `qdfrd` pings once a second while the display is active. No `pong` for 4 s
   means the client is hung.
4. The grant is usable only while `seat0`'s active session is a graphical one
   (`wayland`, `x11` or `mir`) of the same user. Otherwise `qdfrd` takes the
   devices back, sends `revoked` and goes to keyboard mode, and sends fresh
   `devices` when the session is active again.

Taking devices back: `DRM_IOCTL_DROP_MASTER` on `qdfrd`'s copy of the DRM fd
(same open file description as the client's), `EVIOCREVOKE` on the touch fd,
then close both.

### What ends display mode

| Event | Reaction |
|---|---|
| `release` | keyboard mode now |
| Client disconnects (exit, crash) | revoke; wait 3 s for a reconnect + `acquire`, then keyboard mode. At most 2 graces per 60 s |
| Client hung | revoke, disconnect, keyboard mode now |
| Session inactive | revoke, keyboard mode now |
| Card or touch device gone, `ENODEV` | normal event: revoke, then re-switch if still wanted, with backoff |
| Display mode won't start | keyboard mode, `revoked`, retry with backoff |
| `qdfrd` exits or crashes | `ExecStopPost` runs `qdfr-touchbar-mode keyboard` |
| `qdfrd` hangs | systemd watchdog kills it, then as above |

On disconnect and on every revoke `qdfrd` releases keys the client still holds.
DRM cards are found by driver under the Touch Bar's USB device, never by
number: each switch to display mode creates a new card.

## QML control socket

`qdfr-wl` listens on a stream socket in `$XDG_RUNTIME_DIR/qdfr/`, exported to
the shell as `QDFR_SOCKET`. Newline-delimited JSON, usable from
`Quickshell.Io.Socket`. Several clients may connect.

To qdfr-wl:

```json
{"type":"key","key":"F1"}
{"type":"key","key":"C","modifiers":["LEFTCTRL"]}
{"type":"key","key":"LEFTSHIFT","action":"press"}
{"type":"backlight","level":"dim"}
```

`key` is a Linux `KEY_*` name without the prefix. `action` is `tap` (default),
`press` or `release`. A connection's held keys are released when it closes.

From qdfr-wl, on connect and on every change:

```json
{"type":"state","fn":false,"display":true}
{"type":"error","message":"unknown key \"F99\""}
```

## Which shell runs

First match: `command` in `$XDG_CONFIG_HOME/qdfr/config.toml`;
`$XDG_CONFIG_HOME/qdfr/touchbar.qml`;
`$XDG_CONFIG_HOME/quickshell/touchbar/shell.qml`;
`/usr/share/qdfr/touchbar/shell.qml`.

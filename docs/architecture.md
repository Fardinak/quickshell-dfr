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
   the active session on `seat0`, or has a session there while none is active;
   anyone else is disconnected. A connected client stays connected (without
   devices) while another session is active. Both sides send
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
| `release` | keyboard mode now, display mode no sooner than 3 s later |
| Client disconnects (exit, crash) | revoke; wait 3 s for a reconnect + `acquire`, then keyboard mode. At most 2 graces per 60 s |
| Client hung | revoke, disconnect, keyboard mode now |
| Client can't use the devices and wasn't revoked | it sends `release`: keyboard mode, then `acquire` after 10 s, doubling |
| Session inactive | revoke, keyboard mode now |
| Card or touch device gone, `ENODEV` | normal event: revoke, then re-switch if still wanted, with backoff |
| Display mode won't start | keyboard mode, `revoked`, retry with backoff |
| `qdfrd` exits or crashes | `ExecStopPost` runs `qdfr-touchbar-mode keyboard` |
| `qdfrd` hangs | systemd watchdog kills it, then as above |

On disconnect and on every revoke `qdfrd` releases keys the client still holds.
DRM cards are found by driver under the Touch Bar's USB device, never by
number: each switch to display mode creates a new card.

### Writing your own client

`qdfr-wl` has no special status: any program run by the active session's user
can implement this protocol and drive the bar itself. The reference
implementation is `crates/qdfr-proto`.

Connect to `/run/qdfr/session.sock` with `socket(AF_UNIX, SOCK_SEQPACKET)`.
Each packet holds exactly one UTF-8 JSON object of at most 4096 bytes, with no
trailing newline. Malformed or oversized packets close the connection.

Client to `qdfrd`:

| Message | Meaning |
|---|---|
| `{"type":"hello","version":1}` | First message on every connection |
| `{"type":"acquire"}` | Request the display. Stays in force until `release` or disconnect, including across `revoked` |
| `{"type":"release"}` | Give the display up; the firmware keys return now |
| `{"type":"pong","seq":7}` | Answer to `ping` with the same `seq` |
| `{"type":"key","code":59,"pressed":true}` | Press or release one Linux `KEY_*` code (here F1). Ignored unless you hold the display, and always for `KEY_SYSRQ` |
| `{"type":"backlight","level":"dim"}` | `off`, `dim` or `on`. Only while you hold the display; reset to `on` with every handover |

`qdfrd` to client:

| Message | Meaning |
|---|---|
| `{"type":"hello","version":1}` | Protocol version of the service |
| `{"type":"devices"}` | Display granted. Carries two fds in one `SCM_RIGHTS` control message: the DRM card, then the touch evdev node |
| `{"type":"revoked","reason":"session_inactive"}` | The fds no longer work; close them. `reason` is `session_inactive`, `device_lost` or `mode_switch_failed` |
| `{"type":"ping","seq":7}` | Answer from the loop that draws, so that a hang is noticed |
| `{"type":"fn","pressed":true}` | Fn state, after `devices` and on every change |

What the fds are:

- **DRM card:** already DRM master, so modeset directly (don't open the node
  yourself). One connector with a single portrait mode, 60x2008 on the machines
  seen so far; read the mode, don't assume it. `XRGB8888` dumb buffers work.
  The panel is mounted rotated, so landscape content has to be rotated.
  Changes to a buffer already on screen need `DRM_IOCTL_MODE_DIRTYFB`.
- **Touch:** a multitouch evdev node (protocol B), in landscape orientation.
  Scale by the axis ranges from `EVIOCGABS`.

Both are opened `O_NONBLOCK`, and their file flags are shared with `qdfrd`'s
copies, so don't change them. Clients can't pass fds to `qdfrd`.

After a revoke, DRM calls fail with `EACCES` or `ENODEV` and touch reads with
`ENODEV`. Both can happen before `revoked` is read, so treat them as normal and
wait for the next `devices`. A revoked touch fd stays readable forever
(`POLLHUP`), so stop polling it. Each `devices` needs a full modeset: it is
usually a new card, and always a new open file.

`qdfrd` can't see whether anything is drawn. If the devices fail and no
`revoked` follows within about a second, send `release` so the firmware keys
come back, and `acquire` again later with a backoff.

The version changes when a message changes incompatibly. A mismatch closes the
connection, so clients should report it rather than retry in a loop.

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

Both requests fail with an `error` while `display` is false. `key` is a Linux `KEY_*` name without the prefix. `action` is `tap` (default),
`press` or `release`. A connection's held keys are released when it closes.

From qdfr-wl, on connect and on every change:

```json
{"type":"state","fn":false,"display":true}
{"type":"error","message":"unknown key \"F99\""}
```

## What a shell needs

- Any Wayland client works: layer-shell surfaces are placed as asked, ordinary
  windows are shown fullscreen. Buffers are `wl_shm` only, so GPU toolkits
  render in software.
- Hangs are detected through `xdg_wm_base` pings. Qt and GTK bind it by
  themselves; a client that doesn't can freeze the bar without being noticed
  (`qdfr-wl` logs a warning).
- `WAYLAND_DISPLAY` points at the Touch Bar, so apps launched from the shell
  would open there. Start desktop apps through the desktop's IPC, or with
  `WAYLAND_DISPLAY=$QDFR_DESKTOP_WAYLAND_DISPLAY`.
- The desktop's logind session must be graphical (`loginctl show-session -p
  Type`). A compositor started by hand from a TTY login may be registered as
  `tty`, and then the bar stays on the firmware keys.

## Which shell runs

First match: `command` in `$XDG_CONFIG_HOME/qdfr/config.toml`;
`$XDG_CONFIG_HOME/qdfr/touchbar.qml`;
`$XDG_CONFIG_HOME/quickshell/touchbar/shell.qml`;
`/usr/share/qdfr/touchbar/shell.qml`.

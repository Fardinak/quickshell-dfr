---
status: accepted
supersedes: 0001
---

# Render directly to DRM from a user-session compositor

## Context

The Touch Bar on T2 Macs is a separate USB device with two configurations. In
configuration 1 the T2 firmware draws Esc, F-keys and media keys itself
(`hid-appletb-kbd`). In configuration 2 it is a small DRM display
(`appletbdrm`) with a multitouch digitizer, and something on the host must draw
every pixel.

ADR 0001 kept a root daemon (the tiny-dfr fork) in the pixel path. Clients drew
into three shared XRGB8888 buffers and the daemon copied each frame to its own
DRM framebuffer, drew its fallback scene when no client was connected, and
forwarded touch events over the same socket. This worked, but:

- Every toolkit needed a custom renderer for the framebuffer protocol. The Qt
  Quick prototype (`prototype/qdfr-shell`) had to use private Qt API, and
  Quickshell could not be used as is.
- Touch had to be translated twice: raw events to the protocol, then the
  protocol to toolkit gestures.
- The daemon ran as root and still had a UI (the fallback scene), so a bug in
  drawing code ran with full privileges.
- When the daemon was stopped or crashed, the bar was blank until the service
  switched back to configuration 1, and the fallback scene duplicated what the
  firmware already draws.

## Decision

Split the work by privilege, as described in `docs/architecture.md`:

- `waystripd`, a small root system service, owns the USB configuration, opens
  the Touch Bar's DRM card and touch device, and passes their fds to one client
  in the active graphical session of `seat0`. It can revoke them at any time
  (`DRM_IOCTL_DROP_MASTER`, `EVIOCREVOKE`). It also owns `/dev/uinput`, Fn
  detection and the backlight. It draws nothing.
- `waystrip`, a Wayland compositor running as the user, does the modeset and
  draws directly to the DRM card it was given. It exposes one output and
  `wl_touch`, and launches the shell as a client.
- The shell is stock Quickshell (any layer-shell client works).
- The only fallback is the firmware: whenever no healthy client drives the
  bar, `waystripd` puts it back in configuration 1. There is no fallback scene.

## Alternatives considered

**Keep the daemon in the pixel path over the shared framebuffer (ADR 0001).**
Rejected for the reasons in Context: a custom renderer per toolkit, extra copies,
and UI code running as root. Its one advantage, a root process that can always
draw something, is better served by the firmware keys.

**Run the compositor inside the root daemon.** One process, no fd passing. But
the compositor, the shell's Wayland traffic and all client-supplied buffers
would be handled by root, and the shell would have to run as root or connect
across users. A crash in compositor code would also take down the code that
restores the firmware keys.

**Make the Touch Bar an output of the user's main compositor.** No second
compositor, and windows could be moved to the bar. But it needs support in each
compositor; the bar would join the desktop layout, where windows, cursors and
workspaces can land on it; and when the main compositor exits or crashes the bar
goes with it. The main compositor would also need the bar's card and touch
device on `seat0`, which conflicts with keeping them away from the desktop.

**Reuse sway (or another existing compositor) as the Touch Bar compositor.**
Avoids writing a compositor. But sway opens its devices through logind or seatd,
not from fds handed to it by `waystripd`, so revocation and the "acquire only
when there is something to show" rule would have to be bolted on from outside.
It also brings in configuration, keyboard and seat handling that a 2008×60
touch-only output doesn't need, and still needs patches for rotation and touch
mapping.

## Consequences

- Quickshell runs as a separate instance, a child of `waystrip`, not inside the
  user's desktop Quickshell. Shared state between the two needs IPC.
- Generic toplevel tracking (`wlr-foreign-toplevel`, `ext-foreign-toplevel-list`)
  in the Touch Bar shell sees only the Touch Bar compositor's clients, not the
  desktop's windows. Compositor-specific IPC over a socket, such as Hyprland's,
  still works, provided `HYPRLAND_INSTANCE_SIGNATURE` reaches the shell (it is
  in the user manager's environment when the session imports it, as most
  Hyprland setups do).
- Apple Silicon Macs have no firmware fallback: the bar is always a DRM display
  there. This design is therefore not supported on Apple Silicon. Whether to
  support it (with a different fallback) or drop it is undecided.
- Any process running as the same user can connect to `waystrip`'s control
  socket and send key events through `waystripd`'s uinput device while the bar
  is active. This is no more than such a process can already do to that user's
  session, but it is a new path to `/dev/uinput`.
- The legacy daemon and its framebuffer protocol stay in `src/` for reference
  but are no longer packaged.

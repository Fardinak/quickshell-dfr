# Plan

## Decided

- Architecture: `docs/architecture.md`. Rationale and rejected alternatives:
  `docs/adr/0002-direct-drm-from-a-user-session-compositor.md`.
- `waystripd` (root) owns USB mode, device fds, revocation, uinput, Fn and the
  backlight. It never draws.
- `waystrip` (user) is a one-output Wayland compositor that draws directly to
  the Touch Bar's DRM card and runs the shell.
- The shell is stock Quickshell running a user-supplied `touchbar.qml`; any
  layer-shell client can replace it.
- The firmware keys (USB configuration 1) are the only fallback. Display mode
  needs a live, responsive client.
- T2 Macs only. Apple Silicon is not supported for now.
- The legacy tiny-dfr daemon stays in `src/` for reference but is not packaged.

## Built

- `waystrip-proto`: session protocol between `waystripd` and `waystrip`, with
  tests.
- `waystripd`: session socket, peer and session checks, mode switching through
  `waystrip-touchbar-mode`, fd hand-out and revocation, ping/hang detection,
  uinput keys, Fn, backlight, systemd watchdog.
- `waystrip`: DRM output with rotation and damage, touch, layer shell and
  xdg-shell (`wl_shm` only), shell launch and config lookup, QML control
  socket.
- `share/waystrip/touchbar/`: default shell and the `Strip.qml` helper.
- Packaging: Arch `PKGBUILD` (0.5.0) with units, udev rule and install script.

Unit and integration tests pass without hardware (`cargo test -p waystrip-proto
-p waystripd -p waystrip`); the tests that run a real Quickshell are
`#[ignore]`d by default.

## Verified on hardware

MacBookPro16,2, Linux 7.3.8, 2026-12-17, by reading the USB configuration,
driver binding and service state (nobody looked at the panel):

- [x] Modeset and handover: devices reach `waystrip` through `waystripd`, card
      active at 60x2008.
- [x] SIGKILL `waystrip`: restarts within the grace period; on the third crash
      in a minute the firmware keys return (0.3 s) before it comes back.
- [x] SIGSTOP `waystrip`: firmware keys after 4.2 s.
- [x] SIGKILL `waystripd`: firmware keys after 0.4 s. SIGSTOP: 6 s (watchdog, up
      to 10 s). Display returns about 4 s later in both cases.
- [x] SIGSTOP Quickshell: killed and replaced without leaving display mode.
- [x] 10 stop/start cycles of `waystrip`, and stopping `waystripd`: every switch
      succeeded at the first attempt, `hid-appletb-kbd` bound each time.

## To verify on hardware

- [ ] Panel orientation, scale and appearance (colours, text, no tearing).
- [ ] Real touch: taps, drags, multitouch, coordinates match what is drawn.
- [ ] Keys sent from QML reach the focused desktop window; held keys are
      released when the shell exits.
- [ ] Fn shows the function keys / changes `Strip.fn` as expected.
- [ ] TTY switching away and back: the mode changes both ways (seen in the
      journal); still to confirm that the keys work on the TTY.
- [ ] Saving a bar reloads it in place on the panel.
- [ ] Suspend and resume.
- [ ] Reboot: firmware keys until login, bar after login, firmware keys at the
      login screen and after shutdown starts.
- [ ] Logout and login, and switching users.
- [ ] Upgrade from quickshell-dfr: no leftover rule forces configuration 2 at boot.

## Could follow

- Idle dimming from QML (`Strip.backlight("dim")` after a timeout).
- dmabuf/GPU clients, so Qt can use a hardware scene graph backend.
- Forwarding the desktop's toplevels (`ext-foreign-toplevel-list`) into the
  Touch Bar compositor.
- Absolute luminance control using `docs/touchbar-backlight.md` (reports 3
  and 4), instead of only on/dim/off.
- Decide on Apple Silicon: a different fallback, or no support.
- Retire the legacy daemon: remove `src/`, the root `tiny-dfr` package and its
  tools once nothing needs them.

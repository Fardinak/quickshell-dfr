# Arch Linux package

This is a local-source package recipe for the current checkout. `prepare()`
copies the workspace from the working tree; cargo builds offline, so the
dependencies in `Cargo.lock` must already be in the cargo cache
(`cargo fetch --locked` once, from the repository root).

```sh
makepkg -Cfs
sudo pacman -U ./waystrip-0.5.0-1-x86_64.pkg.tar.zst
sudo systemctl enable --now waystripd.service
systemctl --user enable --now waystrip.service
```

The install script reloads systemd and udev but enables and restarts nothing.
After an update, restart both services.

## Upgrading from quickshell-dfr

Waystrip used to be called quickshell-dfr. The package replaces it, but the
services, paths and the QML helper have new names, and pacman can't move what
you enabled or wrote yourself. Stop the old services first; the Touch Bar shows
the firmware keys until the new ones run:

```sh
systemctl --user disable --now qdfr-wl.service
sudo systemctl disable --now qdfrd.service
sudo pacman -U ./waystrip-0.5.0-1-x86_64.pkg.tar.zst   # agree to remove quickshell-dfr
sudo systemctl enable --now waystripd.service
systemctl --user daemon-reload
systemctl --user enable --now waystrip.service
```

| quickshell-dfr | waystrip |
|---|---|
| `qdfrd.service`, `qdfr-wl.service` | `waystripd.service`, `waystrip.service` |
| `~/.config/qdfr/` | `~/.config/waystrip/` |
| `Qdfr.qml`, `Qdfr.key(…)` | `Strip.qml`, `Strip.key(…)` |
| `$QDFR_SOCKET` and other `QDFR_*` | `$WAYSTRIP_SOCKET`, `WAYSTRIP_*` |

A bar written for quickshell-dfr still draws, but its keys and Fn do nothing
until its `Qdfr.qml` reads `WAYSTRIP_SOCKET`. Changing that one name is enough.

### From 0.3.x

0.3.x packaged the tiny-dfr daemon. Waystrip doesn't ship it, its service, its
udev rules (one of which put the Touch Bar into display mode at boot), its
`systemd-backlight` overrides, or its config and benchmark tools. Installing
stops `tiny-dfr.service` and switches the Touch Bar back to the firmware keys.

Files you created yourself are not removed. The install script lists the ones
that matter, for example a copied `/etc/systemd/system/tiny-dfr.service` and
its enablement symlink, and prints the commands to remove them:

```sh
sudo systemctl disable --now tiny-dfr.service
sudo rm -f /etc/systemd/system/tiny-dfr.service
sudo systemctl daemon-reload
```

`/etc/tiny-dfr` is not touched and is no longer read.

The package conflicts with `tiny-dfr`, so pacman offers to remove an installed
`tiny-dfr` package. It no longer `provides` it: there is no `tiny-dfr` binary or
`/etc/tiny-dfr` support any more.

# Arch Linux package

This is a local-source package recipe for the current checkout. `prepare()`
copies the workspace from the working tree; cargo builds offline, so the
dependencies in `Cargo.lock` must already be in the cargo cache
(`cargo fetch --locked` once, from the repository root).

```sh
makepkg -Cfs
sudo pacman -U ./quickshell-dfr-0.4.0-2-x86_64.pkg.tar.zst
sudo systemctl enable --now qdfrd.service
systemctl --user enable --now qdfr-wl.service
```

The install script reloads systemd and udev but enables and restarts nothing.
After an update, restart both services.

## Upgrading from 0.3.x

0.3.x packaged the tiny-dfr daemon. 0.4.0 doesn't ship it, its service, its
udev rules (one of which put the Touch Bar into display mode at boot), its
`systemd-backlight` overrides, or its config and benchmark tools; pacman
removes them. The upgrade stops `tiny-dfr.service` and, unless `qdfrd` is
already running, switches the Touch Bar back to the firmware keys.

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

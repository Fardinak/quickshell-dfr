# Arch Linux package

This is a local-source package recipe for the current checkout. Build and
install it from this directory:

```sh
makepkg -Cfs
sudo pacman -U ./quickshell-dfr-0.3.7.r3-1-x86_64.pkg.tar.zst
sudo systemctl enable tiny-dfr.service
sudo systemctl restart tiny-dfr.service
```

The package conflicts with and provides `tiny-dfr`. Pacman therefore replaces
an existing `tiny-dfr` package after confirmation. Existing files in
`/etc/tiny-dfr` are not modified.

`qdfr-play` requires the optional `ffmpeg` package for video files. Its raw
stdin mode does not require FFmpeg.

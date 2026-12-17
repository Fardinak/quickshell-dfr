# tiny-dfr
The most basic dynamic function row daemon possible

## Userspace framebuffer

The daemon exposes three shared XRGB8888 framebuffers over
`/run/qdfr/framebuffer.sock`. The socket is writable by members of the `video`
group. A client acquires one buffer, renders into it, submits its index and a
damage rectangle, and waits for the daemon to release it before reusing it. If
the client disconnects, the built-in declarative scene is restored.

`FunctionRowDefault` selects which side of the Fn toggle is shown normally.
With the default value of `false`, the framebuffer is shown normally and
holding Fn shows the built-in function row. When set to `true`, the function
row is shown normally and holding Fn reveals the framebuffer. With no active
client, the media layer takes the framebuffer's place at the same priority.

`qdfr-bench` renders a full-frame animation at 60 FPS by default and reports
effective frame rate, logical framebuffer throughput, and release latency:

```sh
cargo run --release --bin qdfr-bench -- --seconds 10 --fps 60
```

For development, both the daemon and client can use a different socket by
setting `QDFR_FRAMEBUFFER_SOCKET` or by passing `qdfr-bench --socket PATH`.
The wire format and buffer ownership rules are documented in
[docs/framebuffer-protocol.md](docs/framebuffer-protocol.md).
Initial hardware benchmark results and interpretation notes are recorded in
[docs/framebuffer-benchmark-findings.md](docs/framebuffer-benchmark-findings.md).

### Touch input test

Clients may explicitly subscribe to logical Touch Bar down, motion, up, cancel,
and synchronization-frame events on the framebuffer socket. Existing clients
remain release-only unless they subscribe. `qdfr-touch-test` draws every active
contact in a slot-specific color and logs the event lifecycle:

```sh
cargo run --release --bin qdfr-touch-test
qdfr-touch-test --socket /run/qdfr/framebuffer.sock
```

The input queue is bounded and pending motion is coalesced, so a client that
stops reading cannot block the daemon. See the protocol document for event
layout, optional pressure/contact fields, and visibility semantics.

### Qt Quick shell prototype

`prototype/qdfr-shell` is a deliberately throwaway architecture prototype. It
renders an animated Qt Quick scene directly into the daemon's mapped buffers
and translates subscribed touch batches into native Qt Quick gestures:

```sh
./prototype/qdfr-shell/run.sh
```

It requires CMake and Qt 6.8 or later with the Core, Gui, GuiPrivate, Qml, and
Quick development packages. See
[prototype/qdfr-shell/README.md](prototype/qdfr-shell/README.md) for its scope,
success criteria, custom-QML option, and known private-API constraint.

### Video playback

`qdfr-play` streams video through the same three-buffer interface. It runs the
`ffmpeg` executable at playback speed, scales the video to the dimensions
reported by the daemon, and asks FFmpeg for XRGB-compatible `bgr0` frames:

```sh
qdfr-play video.mp4
qdfr-play --fit crop --loop video.mp4
qdfr-play --socket /run/qdfr/framebuffer.sock video.webm
```

The default `contain` fit preserves the whole image and pads unused space with
black. `crop` fills the Touch Bar and removes overflow from the center.

Tightly packed `bgr0` frames matching the dimensions reported by the daemon can
also be supplied on stdin. Raw input has no timestamps, so its rate is required:

```sh
some-frame-producer | qdfr-play --raw --fps 60 -
```

## Dependencies

Build dependencies are cairo, libinput, freetype, fontconfig, librsvg 2.59 or
later, and uinput enabled in the kernel configuration. `qdfr-play` additionally
requires the `ffmpeg` executable at runtime for ordinary video files; raw stdin
mode does not.

## License

tiny-dfr is licensed under the MIT license, as included in the [LICENSE](LICENSE) file.

* Copyright The Asahi Linux Contributors

Please see the Git history for authorship information.

tiny-dfr embeds Google's [material-design-icons](https://github.com/google/material-design-icons)
which are licensed under [Apache License Version 2.0](LICENSE.material)
Some icons are derivatives of material-icons, with edits made by kekrby.

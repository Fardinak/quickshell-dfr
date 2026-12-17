# qdfr-shell prototype

> Status: legacy. It needs the tiny-dfr daemon (`dev.sh`), and its finding was
> superseded by [ADR 0002](../../docs/adr/0002-direct-drm-from-a-user-session-compositor.md).

This is deliberately throwaway architecture-validation code. It answers one
question: can an unprivileged standalone Qt Quick host render useful QML
directly into qdfr's shared buffers and receive native Qt touch interaction?

It is not a production shell, a Quickshell plugin, or a stable public API.

The renderer itself uses public `QQuickRenderControl` APIs. Synthetic touch
delivery currently enters through Qt's versioned QPA
`QWindowSystemInterface`; that is the layer which maintains Qt's persistent
touch-point and gesture-grab state. This Qt 6 private-header dependency is
intentional evidence gathered by the prototype, not an interface to copy
silently into production.

## Run

Start the development daemon, then run:

```sh
./prototype/qdfr-shell/run.sh
```

Use another socket or QML scene with:

```sh
./prototype/qdfr-shell/run.sh --socket /path/to/framebuffer.sock
./prototype/qdfr-shell/run.sh --qml /absolute/path/to/Scene.qml
```

The scene root must be an `Item` and declare
`required property QtObject shellState`.

## Success criteria

- the animated sweep remains smooth;
- tapping the left control triggers its `TapHandler`;
- dragging the center capsule triggers its `DragHandler`;
- multiple contacts are delivered without stuck points;
- logs identify direct mapped-buffer rendering and report frame releases;
- terminating the process immediately restores qdfr's built-in fallback.

If direct rendering into an externally backed `QImage` is unsupported by a Qt
backend, the prototype must make that failure visible rather than silently
claiming zero-copy rendering. A copied fallback can then be measured separately.

## Finding

The standalone direction is viable: Qt Quick can render straight into the
three protocol-owned buffers, and Qt's normal `TapHandler` and `DragHandler`
consume translated daemon touch batches. Keep `qdfr-shell` independent for the
next iteration and let Quickshell supply desktop context over a small side
channel if needed. An upstream `DfrSurface` type would add a large integration
surface without removing the current QPA touch-delivery dependency.

Before treating this as production architecture, replace or deliberately own
that private Qt boundary, test multiple simultaneous contacts on hardware, and
verify daemon fallback by terminating the prototype while its frame is active.

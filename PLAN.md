# qdfr action plan

## Product decision

`qdfr` is a dedicated Touch Bar renderer, not a compositor output. It owns the
Touch Bar DRM primary node and its private input seat; it draws directly to the
panel and turns approved actions into virtual input. A desktop shell is an
optional client that edits the renderer's state. The first version has no
Hyprland dependency and no context-aware behavior.

```
                    preview / commit / events
Quickshell editor <------------------------------> qdfr control socket
                                                        |
                                                        v
                                              qdfr renderer daemon
                                              /        |          \\
                                    private touch   direct DRM    approved uinput
                                        seat        Touch Bar       actions
```

The control socket is the external seam. It keeps the renderer deep: callers
need only ask for a snapshot, submit a preview, commit, or revert. They never
need to know about DRM card discovery, panel rotation, Cairo buffers, libinput
slots, or `uinput`.

## Current baseline

- Fork point: `tiny-dfr 0.3.7` plus recent config-reload fixes.
- The daemon already owns a direct atomic DRM/KMS card, private `seat-touchbar`
  input, a uinput virtual keyboard, Cairo rendering, and an epoll loop.
- Configuration is a pair of TOML key rows loaded from `/etc/tiny-dfr` and
  reloaded via inotify.
- `cargo test --offline` currently passes, but reports **0 tests**.

## Milestone 0 — establish an independently runnable baseline

1. Rename the user-facing product consistently to `qdfr`/`quickshell-dfr`:
   Cargo package and binary, service name, udev aliases/rules, data paths,
   configuration paths, and documentation. Keep a one-release compatibility
   alias only where it is needed to make migration safe.
2. Add a `CONTEXT.md` that records the non-compositor architecture, the direct
   DRM ownership invariant, the private-seat invariant, and the lifecycle on
   suspend or T2 re-enumeration.
3. Create a hardware smoke-test checklist: find the Touch Bar by stable udev
   attributes and its 60x2008 mode, modeset it, render a known frame, receive a
   touch, emit one known virtual key, and recover after the card number changes.
4. Keep the existing function/media rows working unchanged while this work is
   underway. Do not introduce a shell dependency in the daemon.

**Exit criteria:** a renamed service starts on this machine, renders the stock
row, handles its touch input, and has an explicit recovery procedure.

## Milestone 1 — create testable renderer modules

Split the current `main.rs` orchestration before adding features. Preserve its
behavior, but introduce these internal modules:

| Module | Interface | Implementation hidden behind it |
| --- | --- | --- |
| `layout` | `Layout::hit_test`, `Layout::place`, `Layout::validate` | positions, span arithmetic, collision checks, and orientation-independent coordinates |
| `scene` | `Scene::render(model, damage)` | Cairo text/icons, style, pixel shift, and dirty-region calculation |
| `touch` | high-level `Down`, `Move`, `Up`, `Cancel` events | libinput seat assignment, raw coordinate transforms, slot tracking, debounce |
| `actions` | `Action::execute(approved_action)` | uinput setup, key ordering, synchronization, and permission errors |
| `presenter` | `present`, `reconnect`, `shutdown` | DRM discovery, atomic KMS state, dumb buffers, damage flushes, and card re-enumeration |

`layout` and model validation must be pure Rust. Add unit tests for placement,
hit testing, spans, malformed layouts, and action allowlisting; add a fake
presenter for renderer/control-loop tests. The real DRM adapter remains covered
by the smoke test rather than pretending it can be unit-tested.

**Exit criteria:** the stock layout has regression tests and moving the current
implementation behind these modules does not change the hardware behavior.

## Milestone 2 — define the persistent layout model

Replace `PrimaryLayerKeys` and `MediaLayerKeys` as the primary editing model
with a versioned declarative document. A document has named layouts, ordered
items, spans, alignment/overflow policy, widget-specific options, and only
typed actions. Preserve TOML import for migration, but write the new format
atomically.

Start with a deliberately small widget catalog:

- commandless visual widgets: text, icon, clock, battery, spacer;
- approved-action buttons: one key or a declared key chord;
- groups/layers: reveal another named layout;
- a safe `unknown widget` placeholder for forward compatibility.

Do **not** accept arbitrary shell commands, QML, or foreign Wayland surfaces in
the document. The renderer validates a candidate document before it replaces
the active state; an invalid candidate leaves the current bar untouched.

**Exit criteria:** a layout can be loaded, validated, rendered, saved with
atomic replace, and rolled back; old TOML configuration has a documented import
path.

## Milestone 3 — add the control-plane seam

Add a versioned Unix-domain stream socket owned by the daemon. Begin with
newline-delimited JSON so both a small CLI and QML can inspect messages. The
interface has five operations:

1. `snapshot` — current committed document and renderer status;
2. `preview` — validate and temporarily render a complete candidate document;
3. `commit` — atomically persist the already-valid preview;
4. `revert` — restore the committed document;
5. `subscribe` — receive state, error, and touch/edit events.

The daemon owns preview lifetime and disconnect cleanup. A client never sends
incremental pixel changes, input events, or untrusted actions. Build `qdfrctl`
first and use it for deterministic integration tests: snapshot, preview,
commit, reconnect, and malformed-message handling.

Before implementation, choose one privilege model and document it:

- preferred: a dedicated service account owns DRM/input access; the control
  socket is group-readable/writable only by the logged-in user's dedicated
  `qdfr` group;
- rejected: raw main-seat input access by the daemon or a world-writable socket.

**Exit criteria:** `qdfrctl` can edit a live bar without restarting it, failed
previews have no visible/persistent side effect, and an unauthorized local user
cannot control the daemon.

## Milestone 4 — build the Quickshell editor as a client

Keep all QML in a separate `shell/` module or companion repository. It connects
only through the control socket; it does not link against Rust internals or open
DRM/input devices.

Implement the Apple-like experience as a desktop editor:

- palette of supported widget types;
- life-size virtual Touch Bar preview with insert markers and span handles;
- drag/reorder inside that preview, undo/redo, and explicit Save/Cancel;
- each preview mutation sends the full candidate layout to qdfr, so the physical
  panel mirrors it immediately;
- status/error presentation for unavailable widgets or rejected layouts.

This supports direct manipulation and free placement within a safe snapped
layout. It intentionally does not promise literal Wayland drag-and-drop onto
the physical bar: the bar is a direct DRM surface, not a compositor-managed
surface. Add optional on-bar edit/reorder only after the desktop editor works.

**Exit criteria:** palette drag/reorder previews on real hardware, survives a
daemon restart, and commits only when Save is selected.

## Milestone 5 — harden lifecycle and extensibility

1. Handle udev DRM add/remove events: rediscover by attributes/mode rather than
   `cardN`, release stale state, reconnect, and restore the last committed
   layout.
2. Make suspend/resume and service restart visible in the socket status, with a
   fallback frame rather than a silent blank panel.
3. Add fuzz/property tests for document parsing and layout validation; test
   socket authorization and preview rollback.
4. Define a future `ContextDriver` interface whose first adapter is a static
   driver. Context-aware adapters, including a future Hyprland adapter, are
   optional modules that emit typed context updates; they never gain DRM or
   private-seat access.

**Exit criteria:** unplug/re-enumerate, restart, and malformed-client tests all
leave the main desktop usable and return the bar to its committed layout.

## Explicit non-goals for this plan

- Making the Touch Bar a Hyprland output or a Quickshell `PanelWindow`.
- Hyprland IPC, focused-window logic, workspaces, or compositor-specific
  plugins.
- Arbitrary shell commands or raw `uinput` requests from layout files or QML.
- Embedding external Wayland/Qt application windows in the Touch Bar.

Those can be considered only after the renderer, control-plane seam, and editor
are stable.

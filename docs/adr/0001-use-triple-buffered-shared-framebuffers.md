---
status: superseded
superseded-by: 0002
---

> Superseded by [ADR 0002](0002-direct-drm-from-a-user-session-compositor.md).
> The daemon described here is the legacy tiny-dfr fork in `src/`, which is no
> longer packaged.

# Use triple-buffered shared framebuffers for userspace rendering

tiny-dfr's declarative scenes remain the fallback UI, but they are not the
primary userspace extension mechanism. Describing every component, animation,
and interaction needed by clients in a JSON scene protocol would duplicate a UI
toolkit inside the daemon and constrain renderers such as Quickshell.

Clients instead render logical, landscape XRGB8888 frames into one of three
buffers in a daemon-created `memfd`. The daemon passes the descriptor over an
`AF_UNIX` socket with `SCM_RIGHTS`. Fixed-size binary messages transfer a buffer
to the daemon with its sequence number and damage rectangle; a release message
returns ownership to the client after the pixels have been copied to the DRM
backing store. The daemon is the only process that accesses DRM.

This supersedes the exploratory JSON scene-control design as the primary
rendering path. The shared-memory boundary keeps rendering policy in userspace,
provides explicit backpressure through buffer ownership, and can support an
offscreen Quickshell renderer without coupling the daemon to Qt.

## Consequences

- The daemon rotates logical frames into the Touch Bar connector's portrait DRM
  layout and uses client damage to limit copying and dirty regions.
- Only one framebuffer client owns the display at a time. The first valid frame
  activates it; disconnecting or replacing it restores the fallback scene.
- Input and richer interaction messages remain a separate future protocol
  concern; the framebuffer transport does not prescribe a UI toolkit.

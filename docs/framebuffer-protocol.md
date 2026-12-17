# qdfr shared framebuffer and input protocol v1

> Status: this describes the legacy tiny-dfr daemon in `src/`, which is no
> longer packaged. See [architecture.md](architecture.md) for the current design.

The daemon listens on `/run/qdfr/framebuffer.sock` by default. The path can be
overridden with `QDFR_FRAMEBUFFER_SOCKET`. The systemd unit creates the parent
directory, and the daemon makes the socket writable by the `video` group.

Display selection is controlled by the daemon's `FunctionRowDefault` setting.
When false, an active client's framebuffer is the default and Fn reveals the
function row. When true, the function row is the default and Fn reveals the
client framebuffer. Without an active client, the media layer takes the
framebuffer's place at the same priority.

All integers are little-endian. Reserved bytes are sent as zero and ignored by
the receiver. The current protocol permits one client; a newer connection
replaces the existing one.

## Handshake

Immediately after accepting a connection, the daemon sends one byte (`0xfd`)
with exactly one `SCM_RIGHTS` file descriptor. The descriptor is a `memfd`
containing three equal-sized framebuffers. It is followed by this 32-byte hello:

| Offset | Size | Value |
| ---: | ---: | --- |
| 0 | 8 | ASCII `QDFRFB01` |
| 8 | 2 | protocol version (`1`) |
| 10 | 1 | buffer count (`3`) |
| 11 | 1 | pixel format (`1`, XRGB8888 little-endian) |
| 12 | 4 | logical width |
| 16 | 4 | logical height |
| 20 | 4 | stride in bytes |
| 24 | 8 | length of one buffer in bytes |

Buffer `i` begins at `i * buffer_length`. Rows are `stride` bytes apart. Each
pixel occupies four bytes in B, G, R, unused order on little-endian machines.
Clients render the natural landscape orientation; rotation into the DRM layout
belongs to the daemon.

## Submitting and releasing frames

A client owns all three buffers after the handshake. It sends a 32-byte
frame-ready message to transfer one buffer to the daemon:

| Offset | Size | Value |
| ---: | ---: | --- |
| 0 | 1 | message kind (`1`) |
| 1 | 1 | buffer index (`0..2`) |
| 2 | 2 | reserved |
| 4 | 8 | strictly increasing sequence number |
| 12 | 4 | damage x |
| 16 | 4 | damage y |
| 20 | 4 | damage width |
| 24 | 4 | damage height |
| 28 | 4 | reserved |

Damage is a non-empty rectangle inside the logical framebuffer. After copying
and presenting the damage, the daemon sends a 16-byte release:

| Offset | Size | Value |
| ---: | ---: | --- |
| 0 | 1 | message kind (`2`) |
| 1 | 1 | buffer index |
| 2 | 1 | status (`0` presented, `1` rejected) |
| 3 | 1 | reserved |
| 4 | 8 | submitted sequence number |
| 12 | 4 | reserved |

The client must not write to or resubmit a transferred buffer until its release
arrives. It may continue rendering into either of the other two buffers. This
ownership rule supplies backpressure without atomics in shared memory.

The first successfully presented frame activates the userspace client. On
disconnect or protocol failure, the daemon redraws its declarative fallback.

## Subscribing to input

Input is opt-in. A client sends this 32-byte message after the handshake to
enable or disable delivery. Clients that never send it continue receiving only
frame releases and remain compatible with the original protocol.

| Offset | Size | Value |
| ---: | ---: | --- |
| 0 | 1 | message kind (`3`) |
| 1 | 1 | subscription (`1` enabled, `0` disabled) |
| 2 | 30 | reserved |

The daemon delivers Touch Bar events only while the subscribed client's remote
framebuffer is active and visible. Hiding it with the Fn toggle produces a
cancel followed by a synchronization frame, allowing the client to discard
every active contact.

## Touch events

Every touch event is 40 bytes. Coordinates use the same logical landscape
space as the framebuffer. The timestamp is libinput's monotonic event time in
microseconds. Floating-point fields are IEEE-754 little-endian `f32`; an
unavailable measurement is encoded as NaN. The current libinput touch backend
provides position but not pressure or contact ellipse measurements, so those
three fields are currently NaN.

| Offset | Size | Value |
| ---: | ---: | --- |
| 0 | 1 | kind (`4` down, `5` motion, `6` up, `7` cancel, `8` frame) |
| 1 | 3 | reserved |
| 4 | 4 | seat slot, or `0xffffffff` for cancel/frame |
| 8 | 8 | timestamp in microseconds |
| 16 | 4 | logical x, or NaN when not applicable |
| 20 | 4 | logical y, or NaN when not applicable |
| 24 | 4 | normalized pressure, or NaN |
| 28 | 4 | contact major axis in logical pixels, or NaN |
| 32 | 4 | contact minor axis in logical pixels, or NaN |
| 36 | 4 | reserved |

Down and motion carry a slot and coordinates. Up carries a slot. Cancel applies
to all active slots. Frame terminates one logical batch of touch updates.

Frame releases and touch events share the daemon-to-client stream and may be
interleaved. `FrameClient::receive_event` demultiplexes both. The compatibility
method `receive_release` waits for a release while retaining any intervening
touch events for a later `receive_event` call.

The daemon uses nonblocking writes. Its userspace queue holds at most 64 touch
events and three releases; pending motion for a slot is replaced by its newest
position. Motion and redundant frame events are discarded under pressure. If
an essential lifecycle event cannot be queued, the stalled client is
disconnected and the built-in fallback is restored.

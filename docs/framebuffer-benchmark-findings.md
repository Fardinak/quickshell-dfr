# Shared framebuffer benchmark findings

> Status: measured on the legacy tiny-dfr daemon. Doesn't apply to `qdfr-wl`.

Recorded on 2026-09-13 with a 2008x60 logical framebuffer, an 8064-byte stride,
three buffers, and full-frame damage on every submission.

## Results

| Target | Duration | Submitted/presented | Rejected | Effective rate | Logical throughput | Missed deadlines |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 60 FPS | 10 s | 600/600 | 0 | 60.00 FPS | 27.69 MiB/s | 0 |
| 120 FPS | not recorded | not recorded | not recorded | target sustained | approximately 55.4 MiB/s | 0 |
| 240 FPS | 30 s | 6794/6794 | 0 | 226.40 FPS | 104.47 MiB/s | 6777 |

The 60 FPS result and the reported comfortable 120 FPS run demonstrate useful
headroom for the intended 60 FPS userspace renderer. The detailed 120 FPS output
was not retained, so only its sustained target and zero missed deadlines are
recorded. At a 240 FPS target, the combined benchmark, memory-copy,
rotation, and DRM submission path saturated around 226 FPS rather than rejecting
or losing submitted frames. This is a synthetic full-frame throughput result,
not a measurement of the panel's physical refresh rate.

The missed-deadline count at 240 FPS does not represent dropped frames. The
benchmark increments it whenever a frame begins at least one target interval
late. Once the producer fell behind its 4.17 ms schedule, nearly every subsequent
frame was therefore counted. All 6794 submitted frames were acknowledged as
presented.

## Release-latency caveat

The measured release latencies were:

- 60 FPS: 48.981 ms average, 49.181 ms p95, 49.250 ms maximum.
- 240 FPS: 12.242 ms average, 13.330 ms p95, 15.414 ms maximum.

These values primarily measure the benchmark's three-buffer queue age. The
current client fills all three buffers and reads the oldest release only when it
needs a buffer back. Three 60 Hz intervals are approximately 50 ms, while three
240 Hz intervals are approximately 12.5 ms, closely matching the observations.
The daemon may have written each release considerably earlier while it waited
unread in the socket.

Consequently, the current latency output must not be interpreted as daemon,
driver, scanout, or input-to-display latency. Even a promptly read release would
only establish that the daemon completed its copy and DRM dirty request; it
would not identify when the physical display scanned out the pixels.

## Future work

Improving this synthetic latency metric is not required before the initial
Quickshell integration. It becomes useful when comparing transport or rotation
optimizations, detecting scheduling regressions, or tuning queue depth for
interactive responsiveness. At that point, make the client poll the socket and
drain releases non-blockingly after each submission, recording their arrival as
soon as they are readable.

After a real QML renderer and touch delivery exist, prioritize measuring their
end-to-end responsiveness and CPU use at 60 and 120 FPS. True visible latency
requires external measurement, such as a high-speed camera or photodiode.

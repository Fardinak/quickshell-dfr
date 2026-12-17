# Touch Bar backlight on T2 Macs

Findings from reverse-engineering the Touch Bar backlight on a MacBookPro16,2
(Intel, T2), December 2026. The Linux probe is now `touchbar-bl-probe` in
[hid-appletb-bl](https://github.com/Fardinak/hid-appletb-bl), which also has a
newer version of this document. The macOS helper
(`touchbar-brightness.m`) and notes are not in this repository.

## Summary

The Touch Bar's light level is set as an **absolute luminance in millinits**,
between a calibrated minimum and maximum that the firmware reports (11899 to
357099 on this machine, about 11.9 to 357 nits). By default the firmware is in
**automatic mode**: it chooses the luminance from the ambient light sensor,
typically 25–32 nits indoors.

The Linux driver `hid-appletb-bl` controls only the **on / dim / off state**. "On"
means 100% of whatever luminance the firmware has chosen, and "dim" means 10% of
it. Linux therefore cannot raise brightness above the light sensor's choice, and
`brightnessctl` only sees `max_brightness = 2`.

To set brightness, switch the firmware to manual mode (report 4) and write the
luminance (report 3). The T2 keeps this state across reboots and across
operating systems.

## Hardware layout

USB device `05ac:8102` "Touch Bar Backlight", attached through the T2's virtual
USB host (`t2bce_vhci`). The Touch Bar display is a separate device, `05ac:8302`
(`appletbdrm` and `hid-multitouch`).

| Interface | Top-level usage | Linux driver | What it is |
|---|---|---|---|
| 0 | `0xff12:0x01` | `hid-appletb-bl` | **Touch Bar backlight** (everything below) |
| 1 | `0xff00:0x0f` | `hid-apple` | **Keyboard backlight** (`:white:kbd_backlight`, max 14660) |

Interface 1 has a similar millinit-style field (100–14660, unit cd/m², exponent −3),
which makes it look like a second Touch Bar control. It is not. Unbinding and
rebinding it turns the keyboard backlight off, because `hid-apple` resets it on
probe.

While `hid-appletb-bl` is bound, interface 0 has **no hidraw node**: the driver
starts the HID device without hidraw. Only the kernel can reach reports 3 and 4
unless the driver is unbound.

## Interface 0 feature reports

Byte offsets include the report ID at byte 0. Integers are little-endian. The
"Status" column shows how well each meaning is established:
- **confirmed**: tested by writing it and seeing the result on screen
- **readback**: the value behaves consistently on reads, but writing it showed nothing
- **guess**: interpreted from the descriptor alone

### Report 1: display state (11 bytes)

| Usage | Bytes | Range | Meaning | Status |
|---|---|---|---|---|
| `0x20` | 1 | 1..4 | Write **1** to apply (the kernel always writes 1). Reads back 5 when on and 4 when off. Writing 2 or 4 turned the state off according to readback. | confirmed (write 1) / readback |
| `0x21` | 2 | 1..4 | State: **1** on, **3** dim, **4** off. **2** is another preset (0.15). | confirmed |
| `0x22` | 3–6 | 0..100000, physical 0..100 | Always reads 0 and writes are ignored. Unknown. | — |
| `0x23` | 7–10 | 0..1000, physical 0..1 | The state's scale factor: 1.000 on, 0.150 for state 2, 0.100 dim. Read-only; the firmware recomputes it. | readback |

### Report 3: luminance (14 bytes)

| Usage | Bytes | Range | Meaning | Status |
|---|---|---|---|---|
| `0x10` | 1 | 1..2 | Command: write **2** to set the luminance. Reads back **3**, which is outside the declared range. | confirmed |
| `0x11` | 2–5 | 0..2000000, physical 0..2000 | **Luminance in millinits.** In automatic mode it follows the ambient light sensor. | confirmed |
| `0x12` | 6–9 | 0..1000, physical 0..1 | Readings seen: 34, 41, 51; 990 after a manual set to maximum. Possibly a normalized level. | guess |
| `0x13` | 10–13 | 0..100000, physical 0..100 | Always 0. | — |

### Report 4: brightness configuration (116 bytes)

| Usage | Bytes | Range | Meaning | Status |
|---|---|---|---|---|
| `0x40` | 1–2 | 1..1 | Always 1. | — |
| `0x41` | 3 | 1..2 | **Auto-brightness mode**: **1** manual, **2** automatic (light sensor). | confirmed |
| `0x42` | 4–7 | 0..2000000 | **Calibrated minimum** luminance (11899 here). | confirmed (macOS) |
| `0x43` | 8–11 | 0..2000000 | **Calibrated maximum** luminance (357099 here). | confirmed (macOS) |
| `0x44` | 12–13 | 0..10 | 0. Perhaps the number of points in a curve. | guess |
| `0x45` | 14–15 | 1..11 | 0, which is outside the declared range. | — |
| `0x46` | 16–19 | 0..100000 | 0. | — |
| `0x47` | 20–67 | 12 × 0..100000000 | All zero. The shape suggests an ambient light → luminance curve. | guess |
| `0x48` | 68–115 | 12 × 0..2000000 | All zero. Probably the luminance half of that curve. | guess |

When writing report 4, read it first and change only byte 3. Both the macOS
helper and the probe preserve the remaining bytes.

### Report 2 (15 bytes), report 5 (13 bytes), input report 6 (10 bytes)

- **Report 2.** `0x31` reads 2, `0x32` reads 0, `0x50` reads 1. `0x51` is a 64-bit counter that increases slowly (3870602 → 3870762 over several hours). Its meaning is unknown.
- **Report 5.** `0x60`, `0x61` and `0x62` all read 0. `0x62` is declared as 1..60001 milliseconds, perhaps a fade or timeout duration.
- **Input report 6.** It carries `0x31` and the 64-bit `0x51`. When one arrives, `hid-appletb-bl` logs `hid_field_extract() called with n (64) > 32!`. That warning is harmless.

### The full descriptor

```
0612ff0901a10185030910150125023501450275089501b102091115002780841e00350046d00775209501b1020912150026e8033500450175209501b1020913150027a08601003500456475209501b10285010920150125043501450475089501b1020921150125043501450475089501b1020922150027a08601003500456475209501b1020923150026e8033500450175209501b10285020931150125023501450275089501b1020932150027a08601003500456475209501b1020950150125013501450175089501b1020951150027ffffffff350047ffffffff75409501b10285040940150125013501450175109501b1020941150125023501450275089501b102094215002780841e00350046d00775209501b102094375209501b10209441500250a3501450a75109501b10209451501250b3501450b75109501b1020946150027a08601003500456475209501b102094715002700e1f505350047a08601007520950cb102094815002780841e00350046d0077520950cb10285050960150027ffffff7f3500450175209501b1020961150027ffffff7f3500450175209501b1020962660110550d15012761ea000035004760ea000075209501b102850655006500093115012502350145027508950181020951150027ffffffff350047ffffffff754095018102c0
```

`touchbar-bl-probe info` decodes it. The unit exponent is a 4-bit signed nibble, so
`0xd` means −3.

## Setting the brightness

Write the reports in this order. Each write first reads the report and changes
only the bytes named.

1. **Report 4**: byte 3 = `1` (manual).
2. **Report 3**: byte 1 = `2`, bytes 2–5 = luminance, clamped to the range in report 4.
3. **Report 1**: byte 1 = `1`, byte 2 = `1` (on).

With the probe (confirmed on Linux; the bar visibly stepped dim → medium → full):

```
set 4 41=1
set 3 10=2 11=50000
set 3 10=2 11=150000
set 3 10=2 11=357099
```

To go back to automatic, write report 4 byte 3 = `2`. The firmware then picks
the luminance itself again.

### What the kernel driver does

From disassembling `hid-appletb-bl.ko`, `appletb_bl_set_brightness()` does the following:

- It sets `0x20 = 1` and `0x21 = {4 off, 3 dim, 1 on}`, then sends report 1 with `SET_REPORT`.
- The other report 1 fields are never read from the device. The kernel sends them from its own zero-initialized copy.
- Before the first write it calls `hid_hw_power(PM_HINT_FULLON)`, and it calls `PM_HINT_NORMAL` when the state is set to off.
- It never touches report 3 or report 4.

The sysfs interface is `/sys/class/backlight/appletb_backlight`:
- `max_brightness = 2`
- 0 = off, 1 = dim, 2 = on
- module parameter `brightness`, the default applied when the driver loads

### State persists in the T2

The manual mode and luminance survive a reboot, and survive switching between
macOS and Linux. After the macOS helper ran `max` (manual, 357099), the next
Linux boot came up with a much brighter bar at the kernel's level 2. With that
setting, the flashing seen at low luminance did not occur. A cold power-off has
not been tested.

## Why Linux looked dim and flashed

The firmware was in automatic mode at about 25–32 nits, so the kernel's "on" was
about 30 nits and its "dim" about 3 nits. Linux never leaves automatic mode
because the driver doesn't know about reports 3 and 4. The flashing appears at
low luminance, which in automatic mode follows the ambient light.

## macOS side

- `IOHIDDeviceSetReport` on the device matching vendor `0x05ac`, product `0x8102`,
  primary usage page `0xff12`, usage 1 works without root and without exclusive
  access.
- The Linux T1 implementation in `sunplex07/appletbdrm` uses the same layout with
  different report IDs. Its report 4 is our report 3, and its report 5 is our report 4.
- `DFRDisplaySetBrightness` sends an `SBTN` packet over the display protocol. On
  this machine the matching getter returned `0xe00002c7` (unsupported), so it
  was not pursued.

## Probing caveats

- `touchbar-bl-probe` detaches the kernel from the USB interface through usbfs.
  `hid-generic` won't bind a device that a more specific driver claims, so
  getting a hidraw node that way isn't reliable.
- Stop `waystripd.service` before probing interface 0. It sets the backlight
  through `hid-appletb-bl`, the driver that the probe detaches.
- A read-modify-write of report 1 copies `0x20 = 5` back into the write. That value
  is out of range and is the wrong command, which is why early probe writes had
  no visible effect. The probe now warns about out-of-range values before it writes.
- Writes to report 1 never move the light above the firmware's current luminance.
  Every early experiment on report 1 looked like "nothing happens" for that reason.
- If the probe is killed mid-session, run `touchbar-bl-probe restore` to reconnect the
  interface.

## Open questions

- Report 1 `0x22`, report 3 `0x12`/`0x13`, and reports 2 and 5.
- Whether filling the `0x47`/`0x48` curve changes how automatic mode behaves.
- Whether manual mode survives sleep/resume and a full power-off.
- The exact luminance at which flashing starts, and whether it depends on dim (`0x21 = 3`).
- Whether 357099 is the panel's true maximum or a calibrated limit.

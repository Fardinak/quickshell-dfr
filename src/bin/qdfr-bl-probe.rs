//! Experimental probe for the T2 Touch Bar backlight HID interface.
//!
//! `hid-appletb-bl` only drives two vendor usages of the backlight interface
//! (`0xff120020` and `0xff120021`) and exposes three states. The interface's
//! report descriptor advertises many more feature fields, several with
//! 0..100000 ranges. This tool detaches the kernel from that USB interface,
//! claims it through usbfs, and lets you read and write every feature report
//! by usage, so the meaning of those fields can be established by experiment.
//!
//! Run it as root with the qdfr/tiny-dfr service stopped. On exit (`quit`,
//! end of input, or a panic) it hands the interface back to the kernel, which
//! re-probes `hid-appletb-bl`. If the process is killed instead, run
//! `qdfr-bl-probe restore`.

use anyhow::{anyhow, bail, Context, Result};
use drm::{
    buffer::{Buffer, DrmFourcc},
    control::{
        atomic, connector, dumbbuffer::DumbBuffer, framebuffer, property, AtomicCommitFlags,
        ClipRect, Device as ControlDevice, ResourceHandle,
    },
    ClientCapability, Device as DrmDevice,
};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, IsTerminal, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

const APPLE_VID: &str = "05ac";
const TOUCH_BAR_PID: &str = "8102";
/// Vendor usage page of the backlight interface's application collection.
const BACKLIGHT_USAGE_PAGE: u32 = 0xff12;

fn usage() -> &'static str {
    "Usage: qdfr-bl-probe <command>\n\
     \n\
     Commands:\n  \
       info [--interface N] Print the decoded feature-report layout (no root needed).\n  \
       shell [--interface N] [--no-paint]\n  \
                            Detach the kernel driver and open an interactive session.\n  \
                            Commands are read from stdin, so they can be piped in.\n  \
       restore              Give every driverless Touch Bar USB interface back to the kernel.\n\
     \n\
     --interface picks the USB interface of the backlight device (default 0, the one\n\
     hid-appletb-bl drives; 1 is the keyboard backlight, driven by hid-apple).\n\
     \n\
     shell paints a grey ramp on the Touch Bar so brightness changes are visible;\n\
     --no-paint leaves the display alone. Stop the qdfr/tiny-dfr service first:\n  \
       sudo systemctl stop tiny-dfr"
}

const SHELL_HELP: &str = "\
dump [ID...]                 Read feature reports (all by default) and decode them.
set ID USAGE=VALUE ...       Read report ID, change fields, write it, read it back.
                             USAGE is hex within the page (22 or 0x22); arrays take
                             an index: 47[3]=100. VALUE is decimal or 0x hex.
sweep ID USAGE FROM TO STEPS MS
                             Write STEPS+1 evenly spaced values, MS milliseconds apart.
raw get ID                   Print the raw bytes of feature report ID.
raw set HEX...               Write raw bytes (first byte is the report ID).
paint white|black|ramp       Change the test pattern (if painting is enabled).
sleep MS                     Wait (useful in piped scripts).
help                         This text.
quit                         Hand the interface back to the kernel and exit.";

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some(command @ ("info" | "shell")) => {
            let mut paint = true;
            let mut interface = 0;
            let mut options = args[1..].iter();
            while let Some(option) = options.next() {
                match option.as_str() {
                    "--no-paint" if command == "shell" => paint = false,
                    "--interface" => {
                        interface = options
                            .next()
                            .context("--interface requires a number")?
                            .parse()
                            .context("--interface requires a number")?;
                    }
                    other => bail!("unknown {command} option {other}\n\n{}", usage()),
                }
            }
            if command == "info" {
                let target = Target::find(interface)?;
                target.print_summary();
                print_layout(&target.layout);
                Ok(())
            } else {
                run_shell(interface, paint)
            }
        }
        Some("restore") => restore_all(),
        Some("--help" | "-h") | None => {
            println!("{}", usage());
            Ok(())
        }
        Some(other) => bail!("unknown command {other}\n\n{}", usage()),
    }
}

// ---------------------------------------------------------------------------
// Report descriptor parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Input,
    Output,
    Feature,
}

#[derive(Clone, Debug)]
struct Field {
    kind: Kind,
    report_id: u8,
    /// Full 32-bit usage (page << 16 | id).
    usage: u32,
    bit_offset: usize,
    bit_size: usize,
    count: usize,
    logical_min: i64,
    logical_max: i64,
    physical_min: i64,
    physical_max: i64,
    unit: u32,
    unit_exponent: i32,
}

impl Field {
    fn signed(&self) -> bool {
        self.logical_min < 0
    }

    fn read(&self, report: &[u8], index: usize) -> i64 {
        let start = self.bit_offset + index * self.bit_size;
        let mut raw: u64 = 0;
        for bit in 0..self.bit_size.min(64) {
            let pos = start + bit;
            if report.get(pos / 8).is_some_and(|b| b >> (pos % 8) & 1 == 1) {
                raw |= 1 << bit;
            }
        }
        if self.signed() && self.bit_size < 64 && raw >> (self.bit_size - 1) & 1 == 1 {
            (raw | !0u64 << self.bit_size) as i64
        } else {
            raw as i64
        }
    }

    fn write(&self, report: &mut [u8], index: usize, value: i64) {
        let start = self.bit_offset + index * self.bit_size;
        for bit in 0..self.bit_size.min(64) {
            let pos = start + bit;
            let mask = 1u8 << (pos % 8);
            if (value as u64) >> bit & 1 == 1 {
                report[pos / 8] |= mask;
            } else {
                report[pos / 8] &= !mask;
            }
        }
    }

    /// Logical value converted to the descriptor's physical range, when one is given.
    fn physical(&self, value: i64) -> Option<f64> {
        let logical_span = self.logical_max - self.logical_min;
        let physical_span = self.physical_max - self.physical_min;
        if logical_span <= 0 || physical_span == 0 {
            return None;
        }
        Some(
            self.physical_min as f64
                + (value - self.logical_min) as f64 * physical_span as f64 / logical_span as f64,
        )
    }
}

#[derive(Default)]
struct Layout {
    fields: Vec<Field>,
    uses_report_ids: bool,
    /// (kind, report id) -> total payload bits, excluding the report id byte.
    report_bits: BTreeMap<(u8, u8), usize>,
    top_usage_page: Option<u32>,
}

fn kind_key(kind: Kind) -> u8 {
    match kind {
        Kind::Input => 0,
        Kind::Output => 1,
        Kind::Feature => 2,
    }
}

impl Layout {
    fn feature_ids(&self) -> Vec<u8> {
        self.report_bits
            .keys()
            .filter(|(kind, _)| *kind == kind_key(Kind::Feature))
            .map(|(_, id)| *id)
            .collect()
    }

    /// Length of a report on the wire, including the leading report id byte.
    fn report_len(&self, kind: Kind, id: u8) -> Option<usize> {
        let bits = *self.report_bits.get(&(kind_key(kind), id))?;
        Some(bits.div_ceil(8) + usize::from(self.uses_report_ids))
    }

    fn fields(&self, kind: Kind, id: u8) -> impl Iterator<Item = &Field> {
        self.fields
            .iter()
            .filter(move |f| f.kind == kind && f.report_id == id)
    }
}

#[derive(Clone, Default)]
struct Globals {
    usage_page: u32,
    logical_min: i64,
    logical_max: i64,
    physical_min: i64,
    physical_max: i64,
    unit_exponent: i32,
    unit: u32,
    report_size: usize,
    report_id: u8,
    report_count: usize,
    // HID: a logical maximum is unsigned when the minimum is non-negative.
    logical_max_raw: u32,
    logical_max_len: usize,
    physical_max_raw: u32,
    physical_max_len: usize,
}

fn sign_extend(raw: u32, len: usize) -> i64 {
    match len {
        1 => raw as u8 as i8 as i64,
        2 => raw as u16 as i16 as i64,
        4 => raw as i32 as i64,
        _ => 0,
    }
}

fn resolve_max(min: i64, raw: u32, len: usize) -> i64 {
    if min >= 0 {
        raw as i64
    } else {
        sign_extend(raw, len)
    }
}

fn parse_descriptor(desc: &[u8]) -> Result<Layout> {
    let mut layout = Layout::default();
    let mut globals = Globals::default();
    let mut stack: Vec<Globals> = Vec::new();
    let mut usages: Vec<u32> = Vec::new();
    let mut usage_range: (Option<u32>, Option<u32>) = (None, None);
    let mut depth = 0usize;
    let mut i = 0usize;

    while i < desc.len() {
        let prefix = desc[i];
        if prefix == 0xfe {
            // Long item: skip it.
            let len = *desc.get(i + 1).context("truncated long item")? as usize;
            i += 3 + len;
            continue;
        }
        let len = [0, 1, 2, 4][(prefix & 3) as usize];
        let data = desc
            .get(i + 1..i + 1 + len)
            .context("truncated report descriptor")?;
        let raw = data
            .iter()
            .rev()
            .fold(0u32, |acc, &b| acc << 8 | u32::from(b));
        let item_type = (prefix >> 2) & 3;
        let tag = prefix >> 4;
        i += 1 + len;

        let full_usage = |raw: u32, page: u32| {
            if len == 4 {
                raw
            } else {
                page << 16 | raw
            }
        };

        match item_type {
            // Main items
            0 => {
                let kind = match tag {
                    8 => Some(Kind::Input),
                    9 => Some(Kind::Output),
                    11 => Some(Kind::Feature),
                    10 => {
                        if depth == 0 && layout.top_usage_page.is_none() {
                            layout.top_usage_page = usages.first().map(|u| u >> 16);
                        }
                        depth += 1;
                        None
                    }
                    12 => {
                        depth = depth.saturating_sub(1);
                        None
                    }
                    _ => None,
                };
                if let Some(kind) = kind {
                    if let (Some(min), Some(max)) = usage_range {
                        usages.extend(min..=max);
                    }
                    let key = (kind_key(kind), globals.report_id);
                    let offset = layout.report_bits.entry(key).or_insert(0);
                    let is_constant = raw & 1 == 1;
                    let is_variable = raw & 2 == 2;
                    let bit_offset = *offset + usize::from(layout.uses_report_ids) * 8;
                    *offset += globals.report_size * globals.report_count;
                    if !is_constant {
                        if is_variable && usages.len() > 1 {
                            // One field per usage; the last usage repeats.
                            for n in 0..globals.report_count {
                                let usage = *usages.get(n).unwrap_or(usages.last().unwrap());
                                layout.fields.push(field(
                                    kind,
                                    &globals,
                                    usage,
                                    bit_offset + n * globals.report_size,
                                    1,
                                ));
                            }
                        } else {
                            let usage = usages.first().copied().unwrap_or(0);
                            layout.fields.push(field(
                                kind,
                                &globals,
                                usage,
                                bit_offset,
                                globals.report_count,
                            ));
                        }
                    }
                }
                usages.clear();
                usage_range = (None, None);
            }
            // Global items
            1 => match tag {
                0 => globals.usage_page = raw,
                1 => globals.logical_min = sign_extend(raw, len),
                2 => {
                    globals.logical_max_raw = raw;
                    globals.logical_max_len = len;
                }
                3 => globals.physical_min = sign_extend(raw, len),
                4 => {
                    globals.physical_max_raw = raw;
                    globals.physical_max_len = len;
                }
                // Encoded as a 4-bit signed nibble (0xd = -3).
                5 => globals.unit_exponent = ((raw as i32 & 0xf) ^ 8) - 8,
                6 => globals.unit = raw,
                7 => globals.report_size = raw as usize,
                8 => {
                    globals.report_id = raw as u8;
                    layout.uses_report_ids = true;
                }
                9 => globals.report_count = raw as usize,
                10 => stack.push(globals.clone()),
                11 => globals = stack.pop().context("unbalanced HID pop")?,
                _ => {}
            },
            // Local items
            2 => match tag {
                0 => usages.push(full_usage(raw, globals.usage_page)),
                1 => usage_range.0 = Some(full_usage(raw, globals.usage_page)),
                2 => usage_range.1 = Some(full_usage(raw, globals.usage_page)),
                _ => {}
            },
            _ => {}
        }
        globals.logical_max =
            resolve_max(globals.logical_min, globals.logical_max_raw, globals.logical_max_len);
        globals.physical_max = resolve_max(
            globals.physical_min,
            globals.physical_max_raw,
            globals.physical_max_len,
        );
    }
    Ok(layout)
}

fn field(kind: Kind, g: &Globals, usage: u32, bit_offset: usize, count: usize) -> Field {
    Field {
        kind,
        report_id: g.report_id,
        usage,
        bit_offset,
        bit_size: g.report_size,
        count,
        logical_min: g.logical_min,
        logical_max: g.logical_max,
        physical_min: g.physical_min,
        physical_max: g.physical_max,
        unit: g.unit,
        unit_exponent: g.unit_exponent,
    }
}

fn describe_field(f: &Field) -> String {
    let mut text = format!(
        "{:#06x}{} {:>2}bit logical {}..{}",
        f.usage & 0xffff,
        if f.count > 1 {
            format!("[{}]", f.count)
        } else {
            String::new()
        },
        f.bit_size,
        f.logical_min,
        f.logical_max,
    );
    if f.physical_min != 0 || f.physical_max != 0 {
        text += &format!(" physical {}..{}", f.physical_min, f.physical_max);
    }
    if f.unit != 0 {
        text += &format!(" unit {:#x} exp {}", f.unit, f.unit_exponent);
    }
    text
}

fn print_layout(layout: &Layout) {
    for (&(kind, id), bits) in &layout.report_bits {
        let kind = [Kind::Input, Kind::Output, Kind::Feature][kind as usize];
        println!(
            "{:?} report {id} ({} bytes with id)",
            kind,
            bits.div_ceil(8) + usize::from(layout.uses_report_ids)
        );
        for f in layout.fields(kind, id) {
            println!("    {}", describe_field(f));
        }
    }
}

// ---------------------------------------------------------------------------
// Device discovery
// ---------------------------------------------------------------------------

struct Target {
    hid_dir: PathBuf,
    interface_number: u32,
    usb_node: PathBuf,
    layout: Layout,
}

fn read_trimmed(path: impl AsRef<Path>) -> Result<String> {
    let path = path.as_ref();
    Ok(fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .trim()
        .to_owned())
}

fn usb_node(usb_device_dir: &Path) -> Result<PathBuf> {
    let bus: u32 = read_trimmed(usb_device_dir.join("busnum"))?.parse()?;
    let dev: u32 = read_trimmed(usb_device_dir.join("devnum"))?.parse()?;
    Ok(PathBuf::from(format!("/dev/bus/usb/{bus:03}/{dev:03}")))
}

impl Target {
    /// The HID device of the Touch Bar whose top-level collection is on the
    /// backlight vendor page.
    fn find(interface: u32) -> Result<Target> {
        let needle = format!(":{}:{}.", APPLE_VID, TOUCH_BAR_PID).to_uppercase();
        for entry in fs::read_dir("/sys/bus/hid/devices")? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().to_uppercase().contains(&needle) {
                continue;
            }
            let hid_dir = fs::canonicalize(entry.path())?;
            let interface_dir = hid_dir.parent().context("HID device has no parent")?.to_owned();
            let interface_number =
                u32::from_str_radix(&read_trimmed(interface_dir.join("bInterfaceNumber"))?, 16)?;
            if interface_number != interface {
                continue;
            }
            let desc = fs::read(hid_dir.join("report_descriptor"))?;
            let layout = parse_descriptor(&desc)?;
            if interface == 0 && layout.top_usage_page != Some(BACKLIGHT_USAGE_PAGE) {
                bail!("interface 0 is not on the expected backlight usage page");
            }
            let usb_dir = interface_dir.parent().context("interface has no parent")?;
            return Ok(Target {
                usb_node: usb_node(usb_dir)?,
                hid_dir,
                interface_number,
                layout,
            });
        }
        bail!(
            "no HID device on Touch Bar backlight interface {interface}. If an earlier probe \
             was killed, run `qdfr-bl-probe restore`."
        )
    }

    fn print_summary(&self) {
        let driver = fs::read_link(self.hid_dir.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "none".into());
        println!("HID device:  {} (driver {driver})", self.hid_dir.display());
        println!(
            "USB:         {} interface {}",
            self.usb_node.display(),
            self.interface_number
        );
    }
}

// ---------------------------------------------------------------------------
// usbfs
// ---------------------------------------------------------------------------

#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout_ms: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct UsbIoctl {
    ifno: libc::c_int,
    ioctl_code: libc::c_int,
    data: *mut libc::c_void,
}

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    dir << 30 | (size as u64) << 16 | (b'U' as u64) << 8 | nr
}
const USBDEVFS_CONTROL: u64 = ioc(3, 0, size_of::<CtrlTransfer>());
const USBDEVFS_CLAIMINTERFACE: u64 = ioc(2, 15, size_of::<libc::c_uint>());
const USBDEVFS_RELEASEINTERFACE: u64 = ioc(2, 16, size_of::<libc::c_uint>());
const USBDEVFS_IOCTL: u64 = ioc(3, 18, size_of::<UsbIoctl>());
const USBDEVFS_DISCONNECT: u64 = ioc(0, 22, 0);
const USBDEVFS_CONNECT: u64 = ioc(0, 23, 0);

const HID_GET_REPORT: u8 = 0x01;
const HID_SET_REPORT: u8 = 0x09;
const HID_FEATURE: u16 = 3;
const TIMEOUT_MS: u32 = 1000;

fn check(ret: libc::c_int, what: &str) -> Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error()).context(what.to_owned())
    } else {
        Ok(ret)
    }
}

fn interface_ioctl(dev: &File, ifno: u32, code: u64) -> Result<()> {
    let mut request = UsbIoctl {
        ifno: ifno as libc::c_int,
        ioctl_code: code as libc::c_int,
        data: std::ptr::null_mut(),
    };
    let ret = unsafe { libc::ioctl(dev.as_raw_fd(), USBDEVFS_IOCTL as _, &mut request) };
    check(ret, "usbfs interface ioctl").map(|_| ())
}

/// The backlight interface, detached from the kernel and claimed by us.
/// Dropping it hands the interface back to the kernel.
struct Session {
    dev: File,
    ifno: u16,
    layout: Layout,
}

impl Session {
    fn open(target: Target) -> Result<Session> {
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target.usb_node)
            .with_context(|| format!("opening {} (are you root?)", target.usb_node.display()))?;
        let ifno = target.interface_number;
        match interface_ioctl(&dev, ifno, USBDEVFS_DISCONNECT) {
            Ok(()) => {}
            // ENODATA: no driver was bound in the first place.
            Err(e) if io_errno(&e) == Some(libc::ENODATA) => {}
            Err(e) => return Err(e.context("detaching the kernel driver")),
        }
        let mut n = ifno as libc::c_uint;
        let claimed = check(
            unsafe { libc::ioctl(dev.as_raw_fd(), USBDEVFS_CLAIMINTERFACE as _, &mut n) },
            "claiming the interface",
        );
        let session = Session {
            dev,
            ifno: ifno as u16,
            layout: target.layout,
        };
        // On failure, Drop still reconnects the kernel driver.
        claimed?;
        Ok(session)
    }

    fn control(&self, request_type: u8, request: u8, id: u8, data: &mut [u8]) -> Result<usize> {
        let mut transfer = CtrlTransfer {
            request_type,
            request,
            value: HID_FEATURE << 8 | u16::from(id),
            index: self.ifno,
            length: data.len() as u16,
            timeout_ms: TIMEOUT_MS,
            data: data.as_mut_ptr().cast(),
        };
        let ret = unsafe { libc::ioctl(self.dev.as_raw_fd(), USBDEVFS_CONTROL as _, &mut transfer) };
        Ok(check(ret, "control transfer")? as usize)
    }

    fn get_feature(&self, id: u8) -> Result<Vec<u8>> {
        let len = self
            .layout
            .report_len(Kind::Feature, id)
            .ok_or_else(|| anyhow!("no feature report {id} in the descriptor"))?;
        let mut buf = vec![0u8; len];
        let got = self
            .control(0xa1, HID_GET_REPORT, id, &mut buf)
            .with_context(|| format!("GET_REPORT feature {id}"))?;
        buf.truncate(got);
        if got != len {
            eprintln!("note: feature report {id} returned {got} bytes, expected {len}");
            buf.resize(len, 0);
        }
        Ok(buf)
    }

    fn set_feature(&self, data: &[u8]) -> Result<()> {
        let id = *data.first().context("empty report")?;
        let mut buf = data.to_vec();
        self.control(0x21, HID_SET_REPORT, id, &mut buf)
            .with_context(|| format!("SET_REPORT feature {id}"))?;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut n = libc::c_uint::from(self.ifno);
        unsafe { libc::ioctl(self.dev.as_raw_fd(), USBDEVFS_RELEASEINTERFACE as _, &mut n) };
        match interface_ioctl(&self.dev, self.ifno.into(), USBDEVFS_CONNECT) {
            Ok(()) => eprintln!("interface {} handed back to the kernel", self.ifno),
            Err(e) => eprintln!(
                "failed to hand the interface back ({e:#}); run `qdfr-bl-probe restore`"
            ),
        }
    }
}

fn io_errno(e: &anyhow::Error) -> Option<i32> {
    e.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error)
}

/// Reconnect the kernel to every Touch Bar USB interface that has no driver.
fn restore_all() -> Result<()> {
    let mut restored = 0;
    for entry in fs::read_dir("/sys/bus/usb/devices")? {
        let dir = entry?.path();
        let vid = read_trimmed(dir.join("idVendor")).unwrap_or_default();
        let pid = read_trimmed(dir.join("idProduct")).unwrap_or_default();
        if vid != APPLE_VID || pid != TOUCH_BAR_PID {
            continue;
        }
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open(usb_node(&dir)?)
            .context("opening the USB device (are you root?)")?;
        let prefix = format!("{}:", dir.file_name().unwrap().to_string_lossy());
        for iface in fs::read_dir(&dir)? {
            let iface = iface?.path();
            let name = iface.file_name().unwrap().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) || iface.join("driver").exists() {
                continue;
            }
            let ifno = u32::from_str_radix(&read_trimmed(iface.join("bInterfaceNumber"))?, 16)?;
            interface_ioctl(&dev, ifno, USBDEVFS_CONNECT)
                .with_context(|| format!("reconnecting {name}"))?;
            println!("reconnected {name}");
            restored += 1;
        }
    }
    if restored == 0 {
        println!("every Touch Bar interface already has a driver");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Test pattern
// ---------------------------------------------------------------------------

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl ControlDevice for Card {}
impl DrmDevice for Card {}

struct Painter {
    card: Card,
    db: DumbBuffer,
    fb: framebuffer::Handle,
}

impl Drop for Painter {
    fn drop(&mut self) {
        let _ = self.card.destroy_framebuffer(self.fb);
        let _ = self.card.destroy_dumb_buffer(self.db);
    }
}

fn prop<T: ResourceHandle>(card: &Card, handle: T, name: &str) -> Result<property::Handle> {
    for id in card.get_properties(handle)?.as_props_and_values().0 {
        if card.get_property(*id)?.name().to_str()? == name {
            return Ok(*id);
        }
    }
    bail!("DRM property {name} not found")
}

impl Painter {
    fn open() -> Result<Painter> {
        let mut errors = Vec::new();
        for entry in fs::read_dir("/dev/dri")? {
            let path = entry?.path();
            if !path.file_name().unwrap().to_string_lossy().starts_with("card") {
                continue;
            }
            match Painter::try_open(&path) {
                Ok(p) => return Ok(p),
                Err(e) => errors.push(format!("{}: {e:#}", path.display())),
            }
        }
        bail!("no Touch Bar DRM card: {}", errors.join("; "))
    }

    fn try_open(path: &Path) -> Result<Painter> {
        let card = Card(OpenOptions::new().read(true).write(true).open(path)?);
        card.set_client_capability(ClientCapability::UniversalPlanes, true)?;
        card.set_client_capability(ClientCapability::Atomic, true)?;
        card.acquire_master_lock()
            .context("cannot become DRM master; is the qdfr/tiny-dfr service still running?")?;
        let res = card.resource_handles()?;
        let con = res
            .connectors()
            .iter()
            .flat_map(|c| card.get_connector(*c, true))
            .find(|c| c.state() == connector::State::Connected)
            .context("no connected connector")?;
        let mode = *con.modes().first().context("no modes")?;
        let (w, h) = mode.size();
        if h / w < 30 {
            bail!("{w}x{h} does not look like a Touch Bar");
        }
        let crtc = *res.crtcs().first().context("no CRTC")?;
        let plane = *card.plane_handles()?.first().context("no plane")?;
        let db = card.create_dumb_buffer((64, h.into()), DrmFourcc::Xrgb8888, 32)?;
        let fb = card.add_framebuffer(&db, 24, 32)?;

        let mut req = atomic::AtomicModeReq::new();
        req.add_property(con.handle(), prop(&card, con.handle(), "CRTC_ID")?, property::Value::CRTC(Some(crtc)));
        let blob = card.create_property_blob(&mode)?;
        req.add_property(crtc, prop(&card, crtc, "MODE_ID")?, blob);
        req.add_property(crtc, prop(&card, crtc, "ACTIVE")?, property::Value::Boolean(true));
        req.add_property(plane, prop(&card, plane, "FB_ID")?, property::Value::Framebuffer(Some(fb)));
        req.add_property(plane, prop(&card, plane, "CRTC_ID")?, property::Value::CRTC(Some(crtc)));
        for (name, value) in [
            ("SRC_X", 0),
            ("SRC_Y", 0),
            ("SRC_W", u64::from(w) << 16),
            ("SRC_H", u64::from(h) << 16),
            ("CRTC_W", u64::from(w)),
            ("CRTC_H", u64::from(h)),
        ] {
            req.add_property(plane, prop(&card, plane, name)?, property::Value::UnsignedRange(value));
        }
        for name in ["CRTC_X", "CRTC_Y"] {
            req.add_property(plane, prop(&card, plane, name)?, property::Value::SignedRange(0));
        }
        card.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)?;
        Ok(Painter { card, db, fb })
    }

    /// Fill the panel. The buffer's long axis is its height; `ramp` draws
    /// 16 grey bands from black to white along it.
    fn paint(&mut self, pattern: &str) -> Result<()> {
        let (w, h) = self.card.get_framebuffer(self.fb)?.size();
        let pitch = self.db.pitch() as usize;
        let mut map = self.card.map_dumb_buffer(&mut self.db)?;
        for y in 0..h as usize {
            let grey = match pattern {
                "white" => 255,
                "black" => 0,
                "ramp" => (y * 16 / h as usize * 17) as u8,
                other => bail!("unknown pattern {other}"),
            };
            for x in 0..w as usize {
                let px = y * pitch + x * 4;
                map.as_mut()[px..px + 4].copy_from_slice(&[grey, grey, grey, 0]);
            }
        }
        drop(map);
        let _ = self.card.dirty_framebuffer(self.fb, &[ClipRect::new(0, 0, w as u16, h as u16)]);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Interactive shell
// ---------------------------------------------------------------------------

fn daemon_running() -> bool {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("comm")).ok())
        .any(|comm| matches!(comm.trim(), "tiny-dfr" | "qdfr"))
}

fn run_shell(interface: u32, paint: bool) -> Result<()> {
    // Interface 0 carries the daemon's backlight device; other interfaces can
    // be probed while the daemon runs, as long as we leave its display alone.
    if daemon_running() && (interface == 0 || paint) {
        bail!(
            "the Touch Bar daemon is running. It panics when its backlight device disappears \
             and it holds the display. Stop it first:\n  sudo systemctl stop tiny-dfr\n\
             (For --interface 1 you can instead keep it running and pass --no-paint.)"
        );
    }
    let target = Target::find(interface)?;
    target.print_summary();

    // Paint before detaching, so a DRM failure leaves the driver untouched.
    let mut painter = if paint {
        let mut p = Painter::open()?;
        p.paint("ramp")?;
        Some(p)
    } else {
        None
    };

    // Ctrl-C would skip Drop and leave the interface driverless.
    unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };

    let session = Session::open(target)?;
    eprintln!("kernel driver detached. Type `help` for commands; `quit` or Ctrl-D to exit.");
    if let Err(e) = cmd_dump(&session, &[]) {
        eprintln!("error: {e:#}");
    }

    let interactive = io::stdin().is_terminal();
    let mut line = String::new();
    loop {
        if interactive {
            print!("bl> ");
            io::stdout().flush()?;
        }
        line.clear();
        if io::stdin().lock().read_line(&mut line)? == 0 {
            break;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if !interactive && !words.is_empty() {
            println!("bl> {}", words.join(" "));
        }
        let result = match words.as_slice() {
            [] => Ok(()),
            ["quit" | "exit"] => break,
            ["help"] => {
                println!("{SHELL_HELP}");
                Ok(())
            }
            ["dump", ids @ ..] => cmd_dump(&session, ids),
            ["set", id, assignments @ ..] => cmd_set(&session, id, assignments),
            ["sweep", id, usage, from, to, steps, ms] => {
                cmd_sweep(&session, id, usage, from, to, steps, ms)
            }
            ["raw", "get", id] => parse_num(id).and_then(|id| {
                println!("{}", hex(&session.get_feature(id as u8)?));
                Ok(())
            }),
            ["raw", "set", bytes @ ..] => bytes
                .iter()
                .map(|b| u8::from_str_radix(b.trim_start_matches("0x"), 16).map_err(Into::into))
                .collect::<Result<Vec<u8>>>()
                .and_then(|data| session.set_feature(&data)),
            ["paint", pattern] => match painter.as_mut() {
                Some(p) => p.paint(pattern),
                None => Err(anyhow!("painting is disabled (--no-paint)")),
            },
            ["sleep", ms] => parse_num(ms).map(|ms| thread::sleep(Duration::from_millis(ms as u64))),
            _ => Err(anyhow!("unrecognised command; type `help`")),
        };
        if let Err(e) = result {
            eprintln!("error: {e:#}");
        }
    }
    drop(session);
    drop(painter);
    eprintln!("start the daemon again with: sudo systemctl start tiny-dfr");
    Ok(())
}

fn parse_num(text: &str) -> Result<i64> {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => i64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.with_context(|| format!("not a number: {text}"))
}

fn parse_usage(text: &str) -> Result<u32> {
    u32::from_str_radix(text.trim_start_matches("0x"), 16)
        .with_context(|| format!("not a hex usage: {text}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn print_report(layout: &Layout, id: u8, report: &[u8]) {
    println!("feature {id}: {}", hex(report));
    for f in layout.fields(Kind::Feature, id) {
        let values: Vec<String> = (0..f.count)
            .map(|n| {
                let v = f.read(report, n);
                match f.physical(v) {
                    Some(p) if f.count == 1 => format!("{v} (≈{p:.3} physical)"),
                    _ => v.to_string(),
                }
            })
            .collect();
        println!("    {:#06x} = {}", f.usage & 0xffff, values.join(", "));
    }
}

fn cmd_dump(session: &Session, ids: &[&str]) -> Result<()> {
    let ids: Vec<u8> = if ids.is_empty() {
        session.layout.feature_ids()
    } else {
        ids.iter().map(|s| parse_num(s).map(|n| n as u8)).collect::<Result<_>>()?
    };
    for id in ids {
        match session.get_feature(id) {
            Ok(report) => print_report(&session.layout, id, &report),
            Err(e) => eprintln!("feature {id}: {e:#}"),
        }
    }
    Ok(())
}

fn find_field(session: &Session, id: u8, usage: u32) -> Result<&Field> {
    session
        .layout
        .fields(Kind::Feature, id)
        .find(|f| f.usage & 0xffff == usage)
        .ok_or_else(|| anyhow!("feature report {id} has no usage {usage:#x}"))
}

fn cmd_set(session: &Session, id: &str, assignments: &[&str]) -> Result<()> {
    let id = parse_num(id)? as u8;
    if assignments.is_empty() {
        bail!("nothing to set");
    }
    let mut report = session.get_feature(id)?;
    for assignment in assignments {
        let (target, value) = assignment
            .split_once('=')
            .with_context(|| format!("expected USAGE=VALUE, got {assignment}"))?;
        let (usage, index) = match target.split_once('[') {
            Some((u, rest)) => (u, parse_num(rest.trim_end_matches(']'))? as usize),
            None => (target, 0),
        };
        let field = find_field(session, id, parse_usage(usage)?)?;
        if index >= field.count {
            bail!("index {index} out of range for {usage} ({} entries)", field.count);
        }
        let value = parse_num(value)?;
        if value < field.logical_min || value > field.logical_max {
            eprintln!(
                "warning: {value} is outside the logical range {}..{}",
                field.logical_min, field.logical_max
            );
        }
        field.write(&mut report, index, value);
    }
    // Values carried over from GET_REPORT can be outside the declared range,
    // and the firmware may reject the whole report because of them.
    for f in session.layout.fields(Kind::Feature, id) {
        for n in 0..f.count {
            let v = f.read(&report, n);
            if v < f.logical_min || v > f.logical_max {
                eprintln!(
                    "warning: {:#06x} = {v} is outside its logical range {}..{}",
                    f.usage & 0xffff,
                    f.logical_min,
                    f.logical_max
                );
            }
        }
    }
    println!("writing  {}", hex(&report));
    session.set_feature(&report)?;
    print_report(&session.layout, id, &session.get_feature(id)?);
    Ok(())
}

fn cmd_sweep(
    session: &Session,
    id: &str,
    usage: &str,
    from: &str,
    to: &str,
    steps: &str,
    ms: &str,
) -> Result<()> {
    let id = parse_num(id)? as u8;
    let field = find_field(session, id, parse_usage(usage)?)?.clone();
    let (from, to, steps, ms) = (parse_num(from)?, parse_num(to)?, parse_num(steps)?.max(1), parse_num(ms)?);
    let mut report = session.get_feature(id)?;
    for step in 0..=steps {
        let value = from + (to - from) * step / steps;
        field.write(&mut report, 0, value);
        session.set_feature(&report)?;
        println!("{:#06x} = {value}", field.usage & 0xffff);
        thread::sleep(Duration::from_millis(ms as u64));
    }
    print_report(&session.layout, id, &session.get_feature(id)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Report descriptor of the backlight interface on a MacBookPro16,1.
    const DESCRIPTOR: &str = "0612ff0901a10185030910150125023501450275089501b102091115002780841e00350046d00775209501b1020912150026e8033500450175209501b1020913150027a08601003500456475209501b10285010920150125043501450475089501b1020921150125043501450475089501b1020922150027a08601003500456475209501b1020923150026e8033500450175209501b10285020931150125023501450275089501b1020932150027a08601003500456475209501b1020950150125013501450175089501b1020951150027ffffffff350047ffffffff75409501b10285040940150125013501450175109501b1020941150125023501450275089501b102094215002780841e00350046d00775209501b102094375209501b10209441500250a3501450a75109501b10209451501250b3501450b75109501b1020946150027a08601003500456475209501b102094715002700e1f505350047a08601007520950cb102094815002780841e00350046d0077520950cb10285050960150027ffffff7f3500450175209501b1020961150027ffffff7f3500450175209501b1020962660110550d15012761ea000035004760ea000075209501b102850655006500093115012502350145027508950181020951150027ffffffff350047ffffffff754095018102c0";

    fn layout() -> Layout {
        let bytes: Vec<u8> = (0..DESCRIPTOR.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&DESCRIPTOR[i..i + 2], 16).unwrap())
            .collect();
        parse_descriptor(&bytes).unwrap()
    }

    #[test]
    fn finds_backlight_page_and_feature_reports() {
        let layout = layout();
        assert_eq!(layout.top_usage_page, Some(BACKLIGHT_USAGE_PAGE));
        assert_eq!(layout.feature_ids(), vec![1, 2, 3, 4, 5]);
        // id + 0x20 (8) + 0x21 (8) + 0x22 (32) + 0x23 (32)
        assert_eq!(layout.report_len(Kind::Feature, 1), Some(11));
        assert_eq!(layout.report_len(Kind::Input, 6), Some(10));
    }

    #[test]
    fn decodes_the_percentage_field() {
        let layout = layout();
        let f = layout.fields(Kind::Feature, 1).find(|f| f.usage == 0xff12_0022).unwrap();
        assert_eq!((f.bit_offset, f.bit_size), (24, 32));
        assert_eq!((f.logical_min, f.logical_max), (0, 100_000));
        assert_eq!((f.physical_min, f.physical_max), (0, 100));

        let mut report = vec![1u8; 11];
        f.write(&mut report, 0, 54_321);
        assert_eq!(f.read(&report, 0), 54_321);
        assert_eq!(report[0], 1, "report id untouched");
        assert_eq!(f.physical(50_000), Some(50.0));
    }

    #[test]
    fn unsigned_maximum_with_high_bit_set() {
        let layout = layout();
        let f = layout.fields(Kind::Feature, 2).find(|f| f.usage == 0xff12_0051).unwrap();
        assert_eq!(f.logical_max, 0xffff_ffff);
        assert_eq!(f.bit_size, 64);
    }

    #[test]
    fn array_fields_keep_their_count() {
        let layout = layout();
        let f = layout.fields(Kind::Feature, 4).find(|f| f.usage == 0xff12_0047).unwrap();
        assert_eq!(f.count, 12);
        assert_eq!(layout.report_len(Kind::Feature, 4), Some(116));
    }

    /// Interface 1 of the same USB device: the keyboard backlight (hid-apple).
    const NITS_DESCRIPTOR: &str = "0600ff0a0f00a10185010670ff090167e1000001550d16640026443975209501b1420902660110550d150027ffff000075209501b142850309031500250175089501b1420904660110550d150027ffff000075209501b142c0";

    #[test]
    fn interface_one_is_the_keyboard_backlight() {
        let bytes: Vec<u8> = (0..NITS_DESCRIPTOR.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&NITS_DESCRIPTOR[i..i + 2], 16).unwrap())
            .collect();
        let layout = parse_descriptor(&bytes).unwrap();
        assert_eq!(layout.feature_ids(), vec![1, 3]);
        let f = layout.fields(Kind::Feature, 1).find(|f| f.usage == 0xff70_0001).unwrap();
        // cd/m^2 (luminous intensity 1, length -2), exponent -3.
        assert_eq!((f.unit, f.unit_exponent), (0x0100_00e1, -3));
        assert_eq!((f.logical_min, f.logical_max), (100, 14660));
        assert_eq!(layout.report_len(Kind::Feature, 1), Some(9));
    }

    #[test]
    fn unit_exponent_is_a_signed_nibble() {
        let layout = layout();
        let f = layout.fields(Kind::Feature, 5).find(|f| f.usage == 0xff12_0062).unwrap();
        assert_eq!((f.unit, f.unit_exponent), (0x1001, -3));
    }
}

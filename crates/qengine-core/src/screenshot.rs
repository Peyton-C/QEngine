//! Screenshots of a session's display, written as PNG.
//!
//! Two sources. QMP screendump reads QEMU's own copy of the display, which a
//! plain VNC or SDL display keeps. Under egl-vnc the guest renders through
//! virgl on the host GPU and the frame QEMU hands its VNC server is read back
//! from GL for it, so the RFB framebuffer is the one that shows what a viewer
//! sees. Both come from private session endpoints: QMP's unix socket and the
//! loopback VNC port.
//!
//! The PNG is written with stored deflate blocks, larger than a compressed one
//! but needing no compression library.

use crate::error::{Error, Result, Status};
use crate::qmp::Qmp;
use crate::session::{self, Record};
use serde::Serialize;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// An RGB image, 8 bits a channel.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct Shot {
    pub path: PathBuf,
    pub method: &'static str,
    pub width: usize,
    pub height: usize,
    /// Simple measures for a caller's own classification: a text console is
    /// mostly black in a few colours, an application screen is not.
    pub stats: Stats,
    pub elapsed_ms: u128,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub nonblack_fraction: f64,
    /// Distinct colours among up to 4096 sampled pixels.
    pub sampled_colors: usize,
    pub mean_luma: f64,
}

pub fn stats(img: &Image) -> Stats {
    let n = img.width * img.height;
    if n == 0 {
        return Stats {
            nonblack_fraction: 0.0,
            sampled_colors: 0,
            mean_luma: 0.0,
        };
    }
    let mut nonblack = 0usize;
    let mut luma = 0f64;
    for px in img.rgb.chunks_exact(3) {
        if px.iter().any(|&c| c > 16) {
            nonblack += 1;
        }
        luma += 0.2126 * px[0] as f64 + 0.7152 * px[1] as f64 + 0.0722 * px[2] as f64;
    }
    let step = (n / 4096).max(1);
    let mut colors: Vec<[u8; 3]> = (0..n)
        .step_by(step)
        .map(|i| [img.rgb[i * 3], img.rgb[i * 3 + 1], img.rgb[i * 3 + 2]])
        .collect();
    colors.sort_unstable();
    colors.dedup();
    Stats {
        nonblack_fraction: nonblack as f64 / n as f64,
        sampled_colors: colors.len(),
        mean_luma: luma / n as f64,
    }
}

fn crc32(data: &[&[u8]]) -> u32 {
    let mut table = [0u32; 256];
    for (i, t) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *t = c;
    }
    let mut c = !0u32;
    for d in data {
        for &b in *d {
            c = table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
        }
    }
    !c
}

/// The image as a PNG: RGB, no filtering, zlib with stored blocks.
pub fn png(img: &Image) -> Vec<u8> {
    let mut raw = Vec::with_capacity((img.width * 3 + 1) * img.height);
    for row in img.rgb.chunks_exact(img.width * 3) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut z = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(c) = chunks.next() {
        z.push(u8::from(chunks.peek().is_none()));
        z.extend_from_slice(&(c.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        z.extend_from_slice(c);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(img.width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(img.height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

/// A binary PPM (P6, maxval 255), as QEMU's screendump writes by default.
pub fn parse_ppm(data: &[u8]) -> Result<Image> {
    let bad = |why: &str| Error::internal("screendump_unreadable", format!("QEMU's screendump: {why}"));
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 4 {
        while i < data.len() && data[i].is_ascii_whitespace() {
            i += 1;
        }
        if data.get(i) == Some(&b'#') {
            while i < data.len() && data[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < data.len() && !data[i].is_ascii_whitespace() {
            i += 1;
        }
        if start == i {
            return Err(bad("short header"));
        }
        fields.push(String::from_utf8_lossy(&data[start..i]).into_owned());
    }
    i += 1;
    if fields[0] != "P6" || fields[3] != "255" {
        return Err(bad("not an 8-bit P6 image"));
    }
    let (w, h): (usize, usize) = (
        fields[1].parse().map_err(|_| bad("bad width"))?,
        fields[2].parse().map_err(|_| bad("bad height"))?,
    );
    check_size(w, h, "QEMU's screendump")?;
    let rgb = data
        .get(i..i + w * h * 3)
        .ok_or_else(|| bad("truncated pixels"))?
        .to_vec();
    Ok(Image {
        width: w,
        height: h,
        rgb,
    })
}

fn rfb_err(msg: impl Into<String>) -> Error {
    Error::transport("vnc_unavailable", msg)
}

/// The largest frame accepted from either source, 8192 by 4096: an RFB or PPM
/// header asks for its size before sending a pixel.
const MAX_PIXELS: usize = 8192 * 4096;

fn check_size(w: usize, h: usize, what: &str) -> Result<()> {
    if w == 0 || h == 0 || w.checked_mul(h).is_none_or(|n| n > MAX_PIXELS) {
        return Err(Error::unsupported(
            "screen_size_unsupported",
            format!("{what} is {w}x{h}, outside 1x1 to {MAX_PIXELS} pixels"),
        ));
    }
    Ok(())
}

fn u16_at(b: &[u8], i: usize) -> usize {
    u16::from_be_bytes([b[i], b[i + 1]]) as usize
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// A connected client of an RFB server with no authentication, as QEMU's VNC
/// server on a session's loopback port is, and Legacy Engine's behind
/// vnctouchbridge. Raw encoding only, 32-bit pixels.
pub struct Rfb {
    s: TcpStream,
    width: usize,
    height: usize,
    rgb: Vec<u8>,
    covered: Vec<bool>,
    /// Pixels not sent yet since the last whole frame was asked for.
    remaining: usize,
    /// An increment has been asked for and not answered.
    asked: bool,
    /// Looked at while waiting for the server.
    cancel: Option<&'static AtomicBool>,
    /// It has had no whole frame yet, nor the cursor that comes with one.
    fresh: bool,
}

impl Rfb {
    pub fn connect(addr: &str, deadline: Instant) -> Result<Rfb> {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(100));
        let sock: std::net::SocketAddr = addr.parse().map_err(|_| rfb_err(format!("bad VNC address {addr}")))?;
        let s = TcpStream::connect_timeout(&sock, left).map_err(|e| rfb_err(format!("VNC at {addr}: {e}")))?;
        s.set_nodelay(true).ok();
        s.set_write_timeout(Some(Duration::from_secs(5))).ok();
        let mut c = Rfb {
            s,
            width: 0,
            height: 0,
            rgb: Vec::new(),
            covered: Vec::new(),
            remaining: 0,
            asked: false,
            cancel: None,
            fresh: true,
        };
        c.handshake(deadline)?;
        Ok(c)
    }

    /// Give up as soon as this is set. Not before the first whole frame: see
    /// SetEncodings in `handshake` for what Legacy Engine does otherwise.
    pub fn cancel_on(&mut self, flag: Option<&'static AtomicBool>) {
        self.cancel = flag;
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn write(&mut self, b: &[u8]) -> Result<()> {
        self.s.write_all(b).map_err(|e| rfb_err(format!("writing VNC: {e}")))
    }

    /// Exactly n bytes, by the deadline however the peer paces them.
    fn read(&mut self, n: usize, deadline: Instant) -> Result<Vec<u8>> {
        let mut b = vec![0u8; n];
        let mut got = 0;
        while got < n {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::timeout(
                    "screenshot_timeout",
                    "VNC did not send a whole frame in time",
                ));
            }
            if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(Error::new(
                    Status::Cancelled,
                    "cancelled",
                    "interrupted while reading VNC",
                ));
            }
            let step = if self.cancel.is_some() {
                left.min(Duration::from_millis(50))
            } else {
                left
            };
            self.s.set_read_timeout(Some(step)).ok();
            match self.s.read(&mut b[got..]) {
                Ok(0) => return Err(rfb_err("VNC closed the connection")),
                Ok(k) => got += k,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(rfb_err(format!("reading VNC: {e}"))),
            }
        }
        Ok(b)
    }

    fn handshake(&mut self, deadline: Instant) -> Result<()> {
        let version = self.read(12, deadline)?;
        // From here on the server has taken this client.
        let deadline = self.grace(deadline);
        if !version.starts_with(b"RFB ") {
            return Err(rfb_err("not an RFB server"));
        }
        let minor: u32 = String::from_utf8_lossy(&version[8..11]).parse().unwrap_or(3);
        if minor >= 7 {
            self.write(b"RFB 003.008\n")?;
            let n = self.read(1, deadline)?[0] as usize;
            if n == 0 {
                let len = u32_at(&self.read(4, deadline)?, 0) as usize;
                let why = self.read(len.min(4096), deadline)?;
                return Err(rfb_err(format!("VNC refused: {}", String::from_utf8_lossy(&why))));
            }
            let types = self.read(n, deadline)?;
            if !types.contains(&1) {
                return Err(Error::unsupported(
                    "vnc_auth_required",
                    format!("the VNC server wants authentication ({types:?})"),
                ));
            }
            self.write(&[1])?;
            if u32_at(&self.read(4, deadline)?, 0) != 0 {
                return Err(rfb_err("VNC security handshake failed"));
            }
        } else {
            self.write(b"RFB 003.003\n")?;
            if u32_at(&self.read(4, deadline)?, 0) != 1 {
                return Err(Error::unsupported(
                    "vnc_auth_required",
                    "the VNC server wants authentication",
                ));
            }
        }
        self.write(&[1])?;
        let init = self.read(24, deadline)?;
        let (width, height) = (u16_at(&init, 0), u16_at(&init, 2));
        let name_len = u32_at(&init, 20) as usize;
        if name_len > 1 << 16 {
            return Err(rfb_err("VNC sent a desktop name over 64 KB"));
        }
        self.read(name_len, deadline)?;
        self.resize(width, height)?;
        // 32 bits a pixel, little-endian, red at 16, green at 8, blue at 0. Always
        // sent: Legacy Engine's Qt VNC server (Qt 5.9 and 5.12) segfaults on the
        // first frame after a cold boot for a client that keeps the format it
        // announces, as vncdo does when it can decode that format.
        self.write(&[0u8, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])?;
        // Raw, DesktopSize (-223) and Cursor (-239). The cursor is asked for and
        // thrown away because Legacy Engine's Qt VNC server segfaults when a
        // client that did not take it disconnects: Prime 4 1.4.1 exited 139 on the
        // first screenshot without it, and its unit does not restart Engine.
        self.write(&[2, 0, 0, 3, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0x21, 0xff, 0xff, 0xff, 0x11])
    }

    /// Legacy Engine's server is not left before the first whole frame, also
    /// when time runs out meanwhile: see SetEncodings above.
    fn grace(&self, deadline: Instant) -> Instant {
        if self.fresh {
            deadline.max(Instant::now() + Duration::from_secs(10))
        } else {
            deadline
        }
    }

    fn resize(&mut self, width: usize, height: usize) -> Result<()> {
        check_size(width, height, "the VNC framebuffer")?;
        self.width = width;
        self.height = height;
        self.rgb = vec![0u8; width * height * 3];
        self.stale();
        Ok(())
    }

    /// Nothing sent so far counts towards the next whole frame.
    fn stale(&mut self) {
        self.remaining = self.width * self.height;
        self.covered = vec![false; self.remaining];
    }

    fn request(&mut self, incremental: bool) -> Result<()> {
        let mut m = vec![3u8, u8::from(incremental), 0, 0, 0, 0];
        m.extend_from_slice(&(self.width as u16).to_be_bytes());
        m.extend_from_slice(&(self.height as u16).to_be_bytes());
        self.write(&m)
    }

    fn image(&self) -> Image {
        Image {
            width: self.width,
            height: self.height,
            rgb: self.rgb.clone(),
        }
    }

    /// A whole frame, sent after this asked for one.
    pub fn full(&mut self, deadline: Instant) -> Result<Image> {
        let deadline = self.grace(deadline);
        self.stale();
        self.request(false)?;
        while self.remaining > 0 {
            if Instant::now() >= deadline {
                return Err(Error::timeout(
                    "screenshot_timeout",
                    "VNC did not send a whole frame in time",
                ));
            }
            if self.message(deadline)? && self.remaining > 0 {
                self.request(false)?;
            }
        }
        // One answer serves every request the server had by then.
        self.asked = false;
        self.fresh = false;
        Ok(self.image())
    }

    /// The frame as it is now, from what changed since the last look. A server
    /// with nothing to say says nothing, so what comes back after `wait` is
    /// what it was, whether the screen is still or the server hangs.
    pub fn increment(&mut self, wait: Duration, deadline: Instant) -> Result<Image> {
        if self.remaining > 0 {
            return self.full(deadline);
        }
        // An answer to the last look's request may be here already and as old
        // as that; the one after it is of now.
        let old = self.asked;
        for _ in 0..if old { 2 } else { 1 } {
            if !self.asked {
                self.request(true)?;
                self.asked = true;
            }
            let until = Instant::now() + wait;
            while self.asked && self.waiting(until) {
                if self.message(deadline)? {
                    self.asked = false;
                }
            }
            if self.asked {
                break;
            }
        }
        if self.remaining > 0 {
            // The display changed size, and only a whole frame shows it.
            return self.full(deadline);
        }
        Ok(self.image())
    }

    /// Whether the server sends something, or ends, before then.
    fn waiting(&mut self, until: Instant) -> bool {
        let left = until.saturating_duration_since(Instant::now());
        self.s.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok();
        !matches!(self.s.peek(&mut [0u8; 1]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted))
    }

    /// The pointer at a pixel with button 1 up or down. The server has no
    /// answer to it: `full` afterwards shows that it was read.
    pub fn pointer(&mut self, x: u32, y: u32, down: bool) -> Result<()> {
        let mut m = vec![5u8, u8::from(down)];
        m.extend_from_slice(&(x as u16).to_be_bytes());
        m.extend_from_slice(&(y as u16).to_be_bytes());
        self.write(&m)
    }

    /// One message from the server. True for an update of the framebuffer.
    fn message(&mut self, deadline: Instant) -> Result<bool> {
        match self.read(1, deadline)?[0] {
            0 => {
                let h = self.read(3, deadline)?;
                for _ in 0..u16_at(&h, 1) {
                    self.rectangle(deadline)?;
                }
                return Ok(true);
            }
            1 => {
                let h = self.read(5, deadline)?;
                self.read(u16_at(&h, 3) * 6, deadline)?;
            }
            2 => {}
            3 => {
                let h = self.read(7, deadline)?;
                let len = u32_at(&h, 3) as usize;
                if len > 1 << 20 {
                    return Err(rfb_err("VNC sent clipboard text over 1 MB"));
                }
                self.read(len, deadline)?;
            }
            other => return Err(rfb_err(format!("VNC sent message type {other}"))),
        }
        Ok(false)
    }

    fn rectangle(&mut self, deadline: Instant) -> Result<()> {
        let r = self.read(12, deadline)?;
        let (x, y, rw, rh) = (u16_at(&r, 0), u16_at(&r, 2), u16_at(&r, 4), u16_at(&r, 6));
        let enc = u32_at(&r, 8) as i32;
        let (width, height) = (self.width, self.height);
        match enc {
            0 => {
                if x + rw > width || y + rh > height {
                    return Err(rfb_err(format!(
                        "VNC sent a {rw}x{rh} rectangle at {x},{y}, outside the {width}x{height} frame"
                    )));
                }
                let px = self.read(rw * rh * 4, deadline)?;
                for row in 0..rh {
                    for col in 0..rw {
                        let src = (row * rw + col) * 4;
                        let dst = (y + row) * width + x + col;
                        self.rgb[dst * 3] = px[src + 2];
                        self.rgb[dst * 3 + 1] = px[src + 1];
                        self.rgb[dst * 3 + 2] = px[src];
                        if !self.covered[dst] {
                            self.covered[dst] = true;
                            self.remaining -= 1;
                        }
                    }
                }
            }
            -239 => {
                // Pixels at 4 bytes, then a 1-bit mask a row.
                let len = rw * rh * 4 + rw.div_ceil(8) * rh;
                if len > 1 << 22 {
                    return Err(rfb_err("VNC sent a cursor over 4 MB"));
                }
                self.read(len, deadline)?;
            }
            -223 => self.resize(rw, rh)?,
            other => return Err(rfb_err(format!("VNC sent encoding {other}, which was not asked for"))),
        }
        Ok(())
    }
}

/// One full frame, from a client that connects for it alone.
pub fn rfb_frame(addr: &str, deadline: Instant) -> Result<Image> {
    Rfb::connect(addr, deadline)?.full(deadline)
}

/// How many outputs the session's GPU has.
pub fn outputs(r: &Record) -> u64 {
    r.launch["display"]["outputs"]["value"]
        .as_u64()
        .or_else(|| r.launch["display"]["outputs"]["value"].as_str()?.parse().ok())
        .unwrap_or(1)
}

/// QEMU 10.0.12 aborts, taking the guest with it, when screendump names a head
/// the GPU does not have, so it is checked here first.
pub fn check_head(r: &Record, head: Option<u32>) -> Result<()> {
    let outputs = outputs(r);
    match head.filter(|h| u64::from(*h) >= outputs) {
        Some(h) => Err(Error::invalid(
            "invalid_head",
            format!("head {h} does not exist; this session's GPU has {outputs} output(s), from 0"),
        )),
        None => Ok(()),
    }
}

/// The same, and an error where there are several and the caller named none.
pub fn named_head(r: &Record, head: Option<u32>) -> Result<()> {
    let outputs = outputs(r);
    if outputs > 1 && head.is_none() && !r.endpoints["engine_vnc"].is_string() {
        return Err(Error::invalid(
            "display_required",
            format!("this session's GPU has {outputs} outputs; name one with --head, from 0"),
        )
        .with_details(json!({ "outputs": outputs })));
    }
    check_head(r, head)
}

/// QEMU's own copy of the display, by way of a file in `dir`.
pub fn screendump(q: &mut Qmp, dir: &Path, head: Option<u32>) -> Result<Image> {
    let tmp = dir.join(format!("screendump-{}.ppm", std::process::id()));
    let mut args = json!({ "filename": tmp });
    // QEMU takes a head only with the device it belongs to. The launcher names
    // the GPU qengine-gpu whenever it has more than one output (JP22), and a
    // single-output GPU has only head 0.
    if let Some(h) = head.filter(|h| *h > 0) {
        args["device"] = json!("qengine-gpu");
        args["head"] = json!(h);
    }
    let data = q
        .execute("screendump", Some(args))
        .and_then(|_| std::fs::read(&tmp).map_err(|e| Error::io("reading", &tmp, e)));
    let _ = std::fs::remove_file(&tmp);
    parse_ppm(&data?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Auto,
    Qmp,
    Rfb,
    /// Legacy Engine's own Qt VNC server, behind vnctouchbridge.
    EngineVnc,
}

/// Take a screenshot of a running session to `out`.
pub fn take(r: &Record, out: &Path, method: Method, head: Option<u32>, timeout: Duration) -> Result<Shot> {
    let started = Instant::now();
    let deadline = started + timeout;
    crate::guest::running(r)?;
    let display = r.summary["display"].as_str().unwrap_or("");
    let vnc = r.endpoints["vnc"].as_str();
    let engine_vnc = r.endpoints["engine_vnc"].as_str();
    let method = match method {
        // Legacy Engine draws only to its own VNC server; QEMU's shows the console.
        Method::Auto if engine_vnc.is_some() => Method::EngineVnc,
        Method::Auto if display == "egl-vnc" && vnc.is_some() => Method::Rfb,
        Method::Auto => Method::Qmp,
        m => m,
    };
    let (img, name) = match method {
        Method::Rfb => {
            let addr =
                vnc.ok_or_else(|| Error::unsupported("no_vnc", format!("session {} has no QEMU VNC display", r.id)))?;
            if head.is_some_and(|h| h > 0) {
                return Err(Error::unsupported(
                    "head_unsupported",
                    "QEMU VNC serves the first head only",
                ));
            }
            (rfb_frame(addr, deadline)?, "rfb")
        }
        Method::EngineVnc => {
            let addr = engine_vnc.ok_or_else(|| {
                Error::unsupported("no_engine_vnc", format!("session {} runs no Legacy Engine VNC", r.id))
            })?;
            if head.is_some_and(|h| h > 0) {
                return Err(Error::unsupported(
                    "head_unsupported",
                    "Legacy Engine VNC serves one screen",
                ));
            }
            // The same client, whose pixel format, encodings and whole frame
            // are what Legacy Engine's Qt VNC server needs (see handshake).
            (rfb_frame(addr, deadline)?, "engine_vnc")
        }
        _ => {
            session::private_dir(&r.paths.tmp)?;
            check_head(r, head)?;
            let left = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(200));
            let img = Qmp::connect(&r.paths.qmp, left).and_then(|mut q| screendump(&mut q, &r.paths.tmp, head));
            let img = img.map_err(|e| {
                if e.status == Status::GuestFailure {
                    Error::unsupported(
                        "screendump_unavailable",
                        format!("{}; under egl-vnc pass --method rfb", e.message),
                    )
                } else {
                    e
                }
            })?;
            (img, "qmp")
        }
    };
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| Error::io("creating", parent, e))?;
    }
    crate::collect::replace_file(out, |f| f.write_all(&png(&img))).map_err(|e| Error::io("writing", out, e))?;
    Ok(Shot {
        path: std::path::absolute(out).unwrap_or(out.to_path_buf()),
        method: name,
        width: img.width,
        height: img.height,
        stats: stats(&img),
        elapsed_ms: started.elapsed().as_millis(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_to_png() {
        let mut ppm = b"P6\n# by qemu\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[255, 0, 0, 0, 0, 0]);
        let img = parse_ppm(&ppm).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        let p = png(&img);
        assert!(p.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(&p[12..16], b"IHDR");
        // The IHDR CRC, checked against zlib's crc32 of the same bytes.
        assert_eq!(crc32(&[b"IEND"]), 0xae42_6082);
        let st = stats(&img);
        assert_eq!(st.nonblack_fraction, 0.5);
        assert_eq!(st.sampled_colors, 2);
        assert!(parse_ppm(b"P5\n1 1\n255\nx").is_err());
        for bad in [
            &b"P6\n0 1\n255\n"[..],
            b"P6\n99999999999 99999999999\n255\n",
            b"P6\n4 2\n255\nabc",
        ] {
            assert!(parse_ppm(bad).is_err());
        }
    }
}

//! Looking at a session's screen more than once: where its frames come from,
//! the parts of it a caller watches, and the wait for it to stand still.

use crate::error::{Error, Result, Status};
use crate::instance::Repo;
use crate::qmp::Qmp;
use crate::screenshot::{self, Image, Rfb};
use crate::session::{self, Paths, Record, SessionState};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Part of a display, in pixels from its top left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    /// X,Y,W,H.
    pub fn parse(s: &str) -> Result<Region> {
        let n: Vec<u32> = s
            .split(',')
            .map(|p| p.parse().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit())))
            .collect::<Option<_>>()
            .unwrap_or_default();
        match n[..] {
            [x, y, width, height] if width > 0 && height > 0 => Ok(Region { x, y, width, height }),
            _ => Err(Error::invalid(
                "invalid_region",
                format!("'{s}' is not X,Y,WIDTH,HEIGHT in pixels, as 0,0,640,400"),
            )),
        }
    }

    fn inside(&self, width: usize, height: usize) -> bool {
        self.x as u64 + self.width as u64 <= width as u64 && self.y as u64 + self.height as u64 <= height as u64
    }

    /// The least that holds both.
    fn and(self, o: Region) -> Region {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Region {
            x,
            y,
            width: (self.x + self.width).max(o.x + o.width) - x,
            height: (self.y + self.height).max(o.y + o.height) - y,
        }
    }
}

/// The pixels a caller watches on a display of one size: a region, or all of
/// it, without the ignored ones.
pub struct Area {
    width: usize,
    height: usize,
    /// Runs of pixels within a row, by index into the frame.
    runs: Vec<(usize, usize)>,
}

/// Where two frames differ within an area.
pub struct Change {
    pub region: Region,
    pub pixels: usize,
}

impl Area {
    pub fn new(width: usize, height: usize, region: Option<Region>, ignore: &[Region]) -> Result<Area> {
        let bad = |why: String| {
            Error::invalid("invalid_region", why).with_details(json!({ "width": width, "height": height }))
        };
        let all = Region {
            x: 0,
            y: 0,
            width: width as u32,
            height: height as u32,
        };
        let region = region.unwrap_or(all);
        for r in std::iter::once(&region).chain(ignore) {
            if !r.inside(width, height) {
                return Err(bad(format!(
                    "{},{},{},{} is not inside the {width}x{height} display",
                    r.x, r.y, r.width, r.height
                )));
            }
        }
        let mut runs = Vec::new();
        for y in region.y..region.y + region.height {
            // The ignored spans of this row in order, and what is between them.
            let mut skip: Vec<(u32, u32)> = ignore
                .iter()
                .filter(|i| (i.y..i.y + i.height).contains(&y))
                .map(|i| (i.x, i.x + i.width))
                .collect();
            skip.sort_unstable();
            let (mut at, end) = (region.x, region.x + region.width);
            for (from, to) in skip.into_iter().chain([(end, end)]) {
                let from = from.min(end);
                if at < from {
                    let row = y as usize * width;
                    runs.push((row + at as usize, row + from as usize));
                }
                at = at.max(to);
            }
        }
        if runs.is_empty() {
            return Err(bad("the ignored regions leave nothing to watch".into()));
        }
        Ok(Area { width, height, runs })
    }

    fn fits(&self, img: &Image) -> bool {
        (self.width, self.height) == (img.width, img.height)
    }

    /// Call `f` with every watched pixel that differs, both frames being of
    /// this size.
    fn differing(&self, a: &Image, b: &Image, mut f: impl FnMut(u32, u32)) {
        for &(from, to) in &self.runs {
            let (x, y) = (&a.rgb[from * 3..to * 3], &b.rgb[from * 3..to * 3]);
            if x == y {
                continue;
            }
            for (i, (p, q)) in x.chunks_exact(3).zip(y.chunks_exact(3)).enumerate() {
                if p != q {
                    let at = from + i;
                    f((at % self.width) as u32, (at / self.width) as u32);
                }
            }
        }
    }

    /// Where two frames differ. A display of another size differs throughout.
    pub fn change(&self, a: &Image, b: &Image) -> Option<Change> {
        if !self.fits(a) || !self.fits(b) {
            return ((a.width, a.height) != (b.width, b.height)).then(|| Change {
                region: Region {
                    x: 0,
                    y: 0,
                    width: b.width as u32,
                    height: b.height as u32,
                },
                pixels: b.width * b.height,
            });
        }
        let mut found: Option<Change> = None;
        self.differing(a, b, |x, y| {
            let px = Region {
                x,
                y,
                width: 1,
                height: 1,
            };
            found = Some(match found.take() {
                None => Change { region: px, pixels: 1 },
                Some(c) => Change {
                    region: c.region.and(px),
                    pixels: c.pixels + 1,
                },
            });
        });
        found
    }

    /// The watched pixels in a row, for `screenshot::stats`.
    fn pixels(&self, img: &Image) -> Image {
        let mut rgb = Vec::new();
        for &(from, to) in &self.runs {
            rgb.extend_from_slice(&img.rgb[from * 3..to * 3]);
        }
        Image {
            width: rgb.len() / 3,
            height: 1,
            rgb,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Qmp,
    /// QEMU's own VNC, for egl-vnc, whose frames exist nowhere else.
    Rfb(String),
    /// Legacy Engine's.
    EngineVnc(String),
}

/// A session's frames, one after the other.
pub struct Frames {
    source: Source,
    paths: Paths,
    head: Option<u32>,
    client: Option<Rfb>,
    cancel: Option<&'static AtomicBool>,
}

/// How long an RFB server gets to say what changed. One that is slower is
/// heard at the next look.
const ANSWER: Duration = Duration::from_millis(150);

impl Frames {
    /// Where this session's display can be read, `no_frames` where nowhere.
    pub fn of(r: &Record, head: Option<u32>) -> Result<Frames> {
        let other_head = head.is_some_and(|h| h > 0);
        let one_head =
            |what: &str| Error::unsupported("head_unsupported", format!("{what} serves the first head only"));
        let display = &r.launch["display"];
        let mode = display["mode"].as_str().unwrap_or("");
        let source = if let Some(addr) = r.endpoints["engine_vnc"].as_str() {
            if other_head {
                return Err(one_head("Legacy Engine's VNC"));
            }
            Source::EngineVnc(addr.into())
        } else {
            screenshot::check_head(r, head)?;
            if mode == "egl-vnc" {
                if other_head {
                    return Err(one_head("QEMU's VNC"));
                }
                let addr = r.endpoints["vnc"].as_str().ok_or_else(|| {
                    Error::unsupported("no_frames", format!("session {} has no QEMU VNC display", r.id))
                })?;
                Source::Rfb(addr.into())
            } else if display["needs_gl"] == true {
                // sdl-gl hands the guest's own GL texture to the window, and
                // screendump finds no surface to read.
                return Err(Error::unsupported(
                    "no_frames",
                    format!(
                        "QEngine cannot read the screen of session {} under {mode}; start it with --display vnc or egl-vnc",
                        r.id
                    ),
                ));
            } else {
                Source::Qmp
            }
        };
        Ok(Frames {
            source,
            paths: r.paths.clone(),
            head,
            client: None,
            cancel: None,
        })
    }

    pub fn cancel_on(&mut self, flag: Option<&'static AtomicBool>) {
        self.cancel = flag;
        if let Some(c) = &mut self.client {
            c.cancel_on(flag);
        }
    }

    pub fn name(&self) -> &'static str {
        match self.source {
            Source::Qmp => "qmp",
            Source::Rfb(_) => "rfb",
            Source::EngineVnc(_) => "engine_vnc",
        }
    }

    /// The session's monitor, for a frame or the guest's state.
    pub fn monitor(&self, wait: Duration) -> Result<Qmp> {
        Qmp::connect(&self.paths.qmp, wait)
    }

    pub fn is_rfb(&self) -> bool {
        self.source != Source::Qmp
    }

    /// The one RFB client, connected and with a whole frame behind it.
    /// Legacy Engine's server is not to lose a client any sooner, so nothing
    /// but the deadline ends that.
    pub fn client(&mut self, deadline: Instant) -> Result<(&mut Rfb, Option<Image>)> {
        let mut first = None;
        if self.client.is_none() {
            let (Source::Rfb(addr) | Source::EngineVnc(addr)) = &self.source else {
                return Err(Error::internal("no_rfb", "this session's frames do not come over VNC"));
            };
            let mut c = Rfb::connect(addr, deadline)?;
            first = Some(c.full(deadline)?);
            c.cancel_on(self.cancel);
            self.client = Some(c);
        }
        Ok((self.client.as_mut().expect("just connected"), first))
    }

    /// The screen now. `q` is a monitor connection the caller has, and only
    /// QMP frames use it. `whole` asks a VNC server for all of it, which one
    /// that hangs does not answer.
    pub fn next(&mut self, q: Option<&mut Qmp>, whole: bool, deadline: Instant) -> Result<Image> {
        if self.source == Source::Qmp {
            // In the runtime directory, which is in memory where there is one:
            // these are read again and again.
            let dir = self.paths.runtime.clone();
            return match q {
                Some(q) => screenshot::screendump(q, &dir, self.head),
                None => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let mut q = Qmp::connect(&self.paths.qmp, left.max(Duration::from_millis(200)))?;
                    screenshot::screendump(&mut q, &dir, self.head)
                }
            };
        }
        let got = self.client(deadline).and_then(|(c, first)| match first {
            Some(img) => Ok(img),
            None if whole => c.full(deadline),
            None => c.increment(ANSWER, deadline),
        });
        if got.is_err() {
            self.client = None;
        }
        got
    }
}

/// Whether QEMU says the guest runs, over a connection of its own.
pub fn guest_runs(paths: &Paths, wait: Duration) -> Result<bool> {
    let mut q = Qmp::connect(&paths.qmp, wait)?;
    runs(&mut q)
}

pub fn runs(q: &mut Qmp) -> Result<bool> {
    Ok(q.execute("query-status", None)?["running"] == true)
}

pub fn paused(id: &str) -> Error {
    Error::conflict(
        "guest_paused",
        format!("session {id}'s guest is paused, so nothing in it moves"),
    )
}

#[derive(Debug, Clone)]
pub struct StableRequest {
    /// How long the screen has to stand still.
    pub period: Duration,
    /// Between frames.
    pub interval: Duration,
    pub region: Option<Region>,
    pub ignore: Vec<Region>,
    /// The least share of watched pixels that are not black.
    pub min_lit: Option<f64>,
    pub head: Option<u32>,
    pub timeout: Duration,
    /// Give up as soon as this is set, but not on Legacy Engine's server in the
    /// middle of its first frame.
    pub cancel: Option<&'static AtomicBool>,
}

const TILE: u32 = 32;
/// Below this share of lit pixels a screen counts as dark: a console with a
/// line of text, or a display nothing draws on, at 0.002. Engine's own pages are
/// mostly black, 5.4.0's first one on JP24 with 0.024 of it lit.
const DARK: f64 = 0.02;

#[derive(Clone, Copy)]
struct Tile {
    times: u32,
    last: Instant,
    /// What changed in it, all times together.
    region: Region,
}

/// The current still stretch, and everything seen to change before it.
struct Watch<'a> {
    req: &'a StableRequest,
    /// The last frame's.
    size: Option<(usize, usize)>,
    /// None while the region does not fit that.
    area: Option<Area>,
    /// The stretch's first frame, when that was there, and how many it has.
    first: Option<(Image, Instant)>,
    in_stretch: u32,
    still: Duration,
    /// The last frame was sent whole, so its server is alive.
    whole: bool,
    /// Of the first frame's, worked out when it is taken.
    stats: Option<screenshot::Stats>,
    last_frame: Option<Instant>,
    frames: u32,
    changes: u32,
    tiles: Vec<Option<Tile>>,
}

impl Watch<'_> {
    /// Nothing seen before counts towards stillness any more.
    fn restart(&mut self) {
        self.first = None;
        self.in_stretch = 0;
        self.still = Duration::ZERO;
    }

    fn columns(&self) -> usize {
        self.area.as_ref().map_or(0, |a| a.width.div_ceil(TILE as usize))
    }

    /// Take a frame asked for at `asked` and complete now.
    fn add(&mut self, img: Image, asked: Instant) -> Result<()> {
        let done = Instant::now();
        // A pause between two looks is no stillness, whoever's it was: the
        // guest's, this process's or the host's.
        if self
            .last_frame
            .is_some_and(|l| asked.saturating_duration_since(l) > self.req.interval * 2 + Duration::from_millis(500))
        {
            self.restart();
        }
        self.last_frame = Some(done);
        self.frames += 1;
        let size = Some((img.width, img.height));
        if self.size != size {
            if self.size.is_some() {
                self.changes += 1;
            }
            self.size = size;
            self.area = None;
            self.stats = None;
            self.tiles = Vec::new();
        }
        if self.area.is_none() {
            self.restart();
            let area = Area::new(img.width, img.height, self.req.region, &self.req.ignore)?;
            self.tiles = vec![None; img.width.div_ceil(TILE as usize) * img.height.div_ceil(TILE as usize)];
            self.area = Some(area);
        }
        let columns = self.columns();
        let area = self.area.as_ref().expect("set above");
        if let Some((first, at)) = &self.first {
            let mut seen: Vec<Option<Region>> = vec![None; self.tiles.len()];
            let mut any = false;
            area.differing(first, &img, |x, y| {
                any = true;
                let px = Region {
                    x,
                    y,
                    width: 1,
                    height: 1,
                };
                let t = &mut seen[(y / TILE) as usize * columns + (x / TILE) as usize];
                *t = Some(t.map_or(px, |r| r.and(px)));
            });
            if !any {
                self.in_stretch += 1;
                self.still = asked.saturating_duration_since(*at);
                return Ok(());
            }
            self.changes += 1;
            for (t, r) in self.tiles.iter_mut().zip(seen) {
                let Some(r) = r else { continue };
                *t = Some(Tile {
                    times: t.map_or(0, |t| t.times) + 1,
                    last: done,
                    region: t.map_or(r, |t| t.region.and(r)),
                });
            }
        }
        self.stats = Some(screenshot::stats(&area.pixels(&img)));
        self.first = Some((img, done));
        self.in_stretch = 1;
        self.still = Duration::ZERO;
        Ok(())
    }

    fn lit(&self) -> f64 {
        self.stats.as_ref().map_or(0.0, |s| s.nonblack_fraction)
    }

    fn still_enough(&self) -> bool {
        self.still >= self.req.period && self.in_stretch >= 3
    }

    fn lit_enough(&self) -> bool {
        self.req.min_lit.is_none_or(|m| self.lit() >= m)
    }

    /// Neighbouring tiles as one box where they changed about as often as each
    /// other, so that a page that opened once does not swallow the meter that
    /// never stops.
    fn changing(&self) -> Vec<Value> {
        let columns = self.columns();
        let mut left = self.tiles.clone();
        let level = |t: &Tile| t.times.ilog2();
        let mut boxes: Vec<Tile> = Vec::new();
        for start in 0..left.len() {
            let Some(first) = left[start].take() else { continue };
            let mut found = first;
            let mut todo = vec![start];
            while let Some(i) = todo.pop() {
                let (cx, cy) = ((i % columns) as i64, (i / columns) as i64);
                for (dx, dy) in (-1..=1).flat_map(|dy| (-1..=1).map(move |dx| (dx, dy))) {
                    let (nx, ny) = (cx + dx, cy + dy);
                    if nx < 0 || ny < 0 || nx >= columns as i64 {
                        continue;
                    }
                    let n = ny as usize * columns + nx as usize;
                    let Some(t) = left.get(n).copied().flatten().filter(|t| level(t) == level(&first)) else {
                        continue;
                    };
                    left[n] = None;
                    found.times = found.times.max(t.times);
                    found.last = found.last.max(t.last);
                    found.region = found.region.and(t.region);
                    todo.push(n);
                }
            }
            boxes.push(found);
        }
        boxes.sort_by_key(|b| (std::cmp::Reverse(b.times), std::cmp::Reverse(b.last)));
        boxes
            .iter()
            .take(8)
            .map(
                |b| json!({ "region": b.region, "times": b.times, "last_ms_ago": b.last.elapsed().as_millis() as u64 }),
            )
            .collect()
    }

    fn report(&self, stable: bool, source: Option<&str>, started: Instant) -> Value {
        json!({
            "stable": stable,
            "still_ms": self.still.as_millis() as u64,
            "waited_ms": started.elapsed().as_millis() as u64,
            "frames": self.frames,
            "source": source,
            "head": self.req.head.unwrap_or(0),
            "width": self.size.map(|s| s.0),
            "height": self.size.map(|s| s.1),
            "region": self.req.region.or(self.area.as_ref().map(|a| Region {
                x: 0,
                y: 0,
                width: a.width as u32,
                height: a.height as u32,
            })),
            "ignored": self.req.ignore,
            "stats": self.stats,
            "lit_fraction": self.stats.as_ref().map(|s| s.nonblack_fraction),
            "dark": self.stats.as_ref().map(|s| s.nonblack_fraction < DARK),
            "changes": self.changes,
            "changing": self.changing(),
        })
    }
}

/// The interval, a fifth more or less, by a small generator seeded from the
/// clock. With an even one, a blink in step with it would look like stillness.
struct Jitter(u64);

impl Jitter {
    fn new() -> Jitter {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Jitter(now.map_or(1, |d| d.as_nanos() as u64) | 1)
    }

    fn of(&mut self, interval: Duration) -> Duration {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        interval.mul_f64(0.8 + 0.4 * (self.0 % 1000) as f64 / 1000.0)
    }
}

fn limits(req: &StableRequest) -> Result<()> {
    let bad = |m: String| Err(Error::invalid("invalid_arguments", m));
    let ms = |d: Duration| d.as_millis();
    if !(100..=600_000).contains(&ms(req.period)) {
        return bad(format!("--period takes 100ms to 600s (got {} ms)", ms(req.period)));
    }
    if !(50..=10_000).contains(&ms(req.interval)) {
        return bad(format!("--interval takes 50 to 10000 ms (got {})", ms(req.interval)));
    }
    if let Some(m) = req.min_lit.filter(|m| !(0.0..=1.0).contains(m)) {
        return bad(format!("--min-lit takes 0 to 1 (got {m})"));
    }
    if req.period >= req.timeout {
        return bad(format!(
            "--timeout {} s leaves no room for a --period of {} ms",
            req.timeout.as_secs(),
            ms(req.period)
        ));
    }
    Ok(())
}

/// Wait until what is watched has not changed for a while.
pub fn wait_stable(repo: &Repo, id: &str, req: &StableRequest) -> Result<Value> {
    limits(req)?;
    let started = Instant::now();
    let deadline = started + req.timeout;
    let mut w = Watch {
        req,
        size: None,
        area: None,
        first: None,
        in_stretch: 0,
        still: Duration::ZERO,
        whole: false,
        stats: None,
        last_frame: None,
        frames: 0,
        changes: 0,
        tiles: Vec::new(),
    };
    let mut frames: Option<Frames> = None;
    let mut jitter = Jitter::new();
    let mut looked = false;
    let mut is_paused = false;
    let mut last_error: Option<Error> = None;
    loop {
        let r = session::find(repo, id)?;
        let eff = session::effective_state(&r);
        let source = frames.as_ref().map(Frames::name);
        if eff.terminal() {
            return Err(Error::new(
                Status::GuestFailure,
                "session_ended",
                format!("session {id} ended ({eff:?}) while waiting"),
            )
            .with_details(w.report(false, source, started)));
        }
        if req.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Error::new(
                Status::Cancelled,
                "cancelled",
                "interrupted while waiting for the screen",
            )
            .with_details(w.report(false, source, started)));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(timed_out(id, &w, source, started, is_paused, last_error));
        }
        if eff != SessionState::Running || r.operation.is_some() {
            // Starting, or paused for a snapshot, whose maker needs the
            // monitor: it is not asked for anything now.
            w.restart();
        } else {
            if frames.is_none() {
                screenshot::named_head(&r, req.head)?;
                let mut f = Frames::of(&r, req.head)?;
                f.cancel_on(req.cancel);
                frames = Some(f);
            }
            let f = frames.as_mut().expect("set above");
            match look(&mut w, f, &r, deadline, &mut is_paused) {
                Ok(()) => last_error = None,
                // Before the application sets the display's own size it is a
                // console's, 640x480 on MPC Live III 3.11.0 for some seconds
                // after app-running. A region that will fit then is waited for,
                // and no later frame puts any other right.
                Err(e) if e.code == "invalid_region" && !fits_later(&r, req) => return Err(e),
                Err(e) => last_error = Some(e),
            }
            if is_paused {
                // Unless a snapshot has just begun.
                if !looked && session::find(repo, id)?.operation.is_none() {
                    return Err(paused(id));
                }
                w.restart();
            }
            looked = true;
            if w.whole && w.still_enough() && w.lit_enough() && last_error.is_none() && !is_paused {
                return Ok(w.report(true, frames.as_ref().map(Frames::name), started));
            }
        }
        let pause = if last_error.is_some() && frames.as_ref().is_some_and(Frames::is_rfb) {
            // Legacy Engine's server is not to be dialled faster than this.
            req.interval.max(Duration::from_secs(1))
        } else {
            jitter.of(req.interval)
        };
        let until = (Instant::now() + pause).min(deadline);
        while Instant::now() < until && !req.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            std::thread::sleep(
                until
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
        }
    }
}

fn fits_later(r: &Record, req: &StableRequest) -> bool {
    crate::input::launch_size(r).is_ok_and(|(w, h)| Area::new(w as usize, h as usize, req.region, &req.ignore).is_ok())
}

/// One frame, with the guest's state. The monitor is let go before a VNC frame
/// and right after a QMP one.
fn look(w: &mut Watch, f: &mut Frames, r: &Record, deadline: Instant, is_paused: &mut bool) -> Result<()> {
    let left = deadline
        .saturating_duration_since(Instant::now())
        .clamp(Duration::from_millis(100), Duration::from_secs(2));
    let asked = Instant::now();
    let mut q = Qmp::connect(&r.paths.qmp, left)?;
    *is_paused = !runs(&mut q)?;
    if *is_paused {
        return Ok(());
    }
    if !f.is_rfb() {
        w.whole = true;
        let img = f.next(Some(&mut q), true, deadline)?;
        return w.add(img, asked);
    }
    drop(q);
    w.whole = false;
    let img = f.next(None, false, deadline)?;
    w.add(img, asked)?;
    // The deciding frame is a whole one, since a server that had nothing to
    // say may be still or hung.
    if w.in_stretch >= 2 && w.still >= w.req.period && w.lit_enough() {
        let asked = Instant::now();
        let img = f.next(None, true, deadline)?;
        w.add(img, asked)?;
        w.whole = true;
    }
    Ok(())
}

fn timed_out(
    id: &str,
    w: &Watch,
    source: Option<&str>,
    started: Instant,
    is_paused: bool,
    last_error: Option<Error>,
) -> Error {
    if is_paused {
        return paused(id).with_details(w.report(false, source, started));
    }
    if let Some(e) = &last_error
        && w.frames == 0
    {
        return e.clone();
    }
    let mut details = w.report(false, source, started);
    details["last_error"] = json!(last_error);
    if let Some(e) = last_error.filter(|e| e.code == "invalid_region") {
        // It was right for the size the display was to have.
        return Error::timeout(
            "screen_unstable",
            format!(
                "session {id}'s display is not the size it was started with: {}",
                e.message
            ),
        )
        .with_details(details);
    }
    if w.still_enough() && !w.lit_enough() {
        return Error::timeout(
            "screen_dark",
            format!(
                "session {id}'s screen stood still, with {:.1}% of it lit",
                w.lit() * 100.0
            ),
        )
        .with_details(details);
    }
    Error::timeout(
        "screen_unstable",
        format!(
            "session {id}'s screen did not stand still for {} ms",
            w.req.period.as_millis()
        ),
    )
    .with_details(details)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(s: &str) -> Region {
        Region::parse(s).unwrap()
    }

    fn image(width: usize, height: usize) -> Image {
        Image {
            width,
            height,
            rgb: vec![0; width * height * 3],
        }
    }

    fn paint(img: &mut Image, r: &str, c: u8) {
        let r = region(r);
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                let at = (y as usize * img.width + x as usize) * 3;
                img.rgb[at..at + 3].fill(c);
            }
        }
    }

    #[test]
    fn regions_parse() {
        assert_eq!(
            region("1,2,30,40"),
            Region {
                x: 1,
                y: 2,
                width: 30,
                height: 40
            }
        );
        for bad in [
            "",
            "1,2,3",
            "1,2,3,4,5",
            "1,2,0,4",
            "1,2,3,0",
            "-1,0,2,2",
            "+1,0,2,2",
            "a,b,c,d",
            "1, 2,3,4",
            "0,0,4294967296,1",
        ] {
            assert_eq!(Region::parse(bad).err().unwrap().code, "invalid_region", "{bad}");
        }
    }

    #[test]
    fn areas() {
        let count = |region: Option<&str>, ignore: &[&str]| {
            let ignore: Vec<Region> = ignore.iter().map(|i| super::Region::parse(i).unwrap()).collect();
            Area::new(100, 50, region.map(|r| Region::parse(r).unwrap()), &ignore)
                .map(|a| a.runs.iter().map(|(f, t)| t - f).sum::<usize>())
                .map_err(|e| e.code)
        };
        assert_eq!(count(None, &[]), Ok(5000));
        assert_eq!(count(Some("10,10,20,5"), &[]), Ok(100));
        // Overlapping, touching and nested, and none counted twice.
        assert_eq!(
            count(None, &["0,0,10,50", "5,0,10,50", "90,0,10,50", "6,3,2,2"]),
            Ok(5000 - 25 * 50)
        );
        assert_eq!(count(Some("10,10,20,5"), &["0,0,15,50", "40,0,5,5"]), Ok(75));
        for (r, i) in [
            (None, &["0,0,100,50"][..]),
            (Some("10,10,5,5"), &["0,0,50,50"]),
            (Some("81,0,20,10"), &[]),
            (Some("0,41,10,10"), &[]),
            (Some("4294967295,0,10,10"), &[]),
            (None, &["0,0,101,1"]),
        ] {
            assert_eq!(count(r, i), Err("invalid_region".into()), "{r:?} {i:?}");
        }
    }

    #[test]
    fn changes_are_found_where_they_are() {
        let a = image(100, 50);
        let mut b = a.clone();
        paint(&mut b, "20,10,3,2", 9);
        let all = Area::new(100, 50, None, &[]).unwrap();
        assert!(all.change(&a, &a).is_none());
        let c = all.change(&a, &b).unwrap();
        assert_eq!((c.region, c.pixels), (region("20,10,3,2"), 6));
        let ignoring = Area::new(100, 50, None, &[region("20,10,3,2")]).unwrap();
        assert!(ignoring.change(&a, &b).is_none());
        // Another size is a change of everything.
        let c = all.change(&a, &image(80, 50)).unwrap();
        assert_eq!((c.region, c.pixels), (region("0,0,80,50"), 4000));
    }

    fn request() -> StableRequest {
        StableRequest {
            period: Duration::from_millis(200),
            interval: Duration::from_millis(50),
            region: None,
            ignore: Vec::new(),
            min_lit: None,
            head: None,
            timeout: Duration::from_secs(5),
            cancel: None,
        }
    }

    fn watch(req: &StableRequest) -> Watch<'_> {
        Watch {
            req,
            size: None,
            area: None,
            first: None,
            in_stretch: 0,
            still: Duration::ZERO,
            whole: false,
            stats: None,
            last_frame: None,
            frames: 0,
            changes: 0,
            tiles: Vec::new(),
        }
    }

    /// A step too small to matter between two frames adds up against the
    /// stretch's first one.
    #[test]
    fn a_slow_fade_is_no_stillness() {
        let req = request();
        let mut w = watch(&req);
        for level in 0..4 {
            let mut img = image(64, 64);
            paint(&mut img, "0,0,64,64", level);
            w.add(img, Instant::now()).unwrap();
            assert_eq!(w.in_stretch, 1);
        }
        assert_eq!(w.changes, 3);
    }

    #[test]
    fn what_never_stops_is_told_from_what_changed_once() {
        let req = request();
        let mut w = watch(&req);
        let mut img = image(320, 240);
        w.add(img.clone(), Instant::now()).unwrap();
        // A page opens over everything, then a meter alone goes on.
        paint(&mut img, "0,0,320,240", 90);
        w.add(img.clone(), Instant::now()).unwrap();
        for n in 0..9 {
            paint(&mut img, "70,40,40,10", n);
            w.add(img.clone(), Instant::now()).unwrap();
        }
        let c = w.changing();
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0]["times"], 10);
        // The tiles the meter is in, whole, since the page changed them too.
        assert_eq!(c[0]["region"], json!({ "x": 64, "y": 32, "width": 64, "height": 32 }));
        assert_eq!(c[1]["times"], 1);
        // A size change starts over.
        w.add(image(160, 128), Instant::now()).unwrap();
        assert_eq!((w.changes, w.in_stretch), (11, 1));
        assert!(w.changing().is_empty());
    }

    /// A reboot in the middle of a wait: every change of size counts once, also
    /// while the region is off the display.
    #[test]
    fn a_size_the_region_does_not_fit() {
        let req = StableRequest {
            region: Some(region("200,150,20,20")),
            ..request()
        };
        let mut w = watch(&req);
        w.add(image(320, 240), Instant::now()).unwrap();
        for _ in 0..3 {
            assert_eq!(
                w.add(image(160, 128), Instant::now()).unwrap_err().code,
                "invalid_region"
            );
        }
        let r = w.report(false, None, Instant::now());
        assert!(r["lit_fraction"].is_null() && r["dark"].is_null());
        assert_eq!(
            (&r["width"], &r["changes"], &r["changing"]),
            (&json!(160), &json!(1), &json!([]))
        );
        w.add(image(320, 240), Instant::now()).unwrap();
        assert_eq!((w.changes, w.in_stretch), (2, 1));
    }

    #[test]
    fn a_gap_starts_the_stretch_again() {
        let req = request();
        let mut w = watch(&req);
        for _ in 0..3 {
            w.add(image(64, 64), Instant::now()).unwrap();
        }
        assert_eq!(w.in_stretch, 3);
        w.add(image(64, 64), Instant::now() + Duration::from_millis(700))
            .unwrap();
        assert_eq!((w.in_stretch, w.changes), (1, 0));
    }

    #[test]
    fn the_interval_is_never_even() {
        let mut j = Jitter::new();
        let all: std::collections::BTreeSet<_> = (0..200).map(|_| j.of(Duration::from_secs(1))).collect();
        assert!(all.len() > 20);
        assert!(*all.first().unwrap() >= Duration::from_millis(800));
        assert!(*all.last().unwrap() <= Duration::from_millis(1200));
    }
}

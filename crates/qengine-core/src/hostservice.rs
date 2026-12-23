//! The helper behind a host service: one process for each connection the guest
//! opens, relaying it to one address of the host.
//!
//! libslirp starts it for a guestfwd rule, detached from QEMU, with one TCP
//! socket as its fds 0, 1 and 2. Whatever it writes to any of them the guest
//! reads, so nothing here prints and all but fd 0 are pointed at /dev/null
//! first. What arrives there, and when, is the guest's choice, so the helper is
//! one thread with two fixed buffers and gives up on its own: nobody waits for
//! it or tells it to end.

use crate::error::{Error, Result};
use crate::network::{self, HostService};
use crate::process::{self, ProcId};
use crate::session::{self, Paths};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Connections served at once, over all of a session's services. Each is a
/// process of the host's that the guest makes.
const SLOTS: usize = 64;
const BUFFER: usize = 64 * 1024;

/// The helper's name in the session's runtime directory. Its slots are beside
/// it, in a directory of that name and `.slots`.
const NAME: &str = "host-service";

struct Limits {
    connect: Duration,
    /// Without a byte either way once the guest has said it sends no more: QEMU
    /// closing that socket later is not visible on it.
    half_closed: Duration,
    /// With bytes the guest sent waiting for a service that takes none. Only
    /// that way round: a guest that takes none may just be paused.
    stalled: Duration,
    /// What is still taken from the guest after the service has closed.
    discard_idle: Duration,
    discard_total: Duration,
    /// How often to look at QEMU, and the longest wait for anything.
    tick: Duration,
}

const LIMITS: Limits = Limits {
    connect: Duration::from_secs(5),
    half_closed: Duration::from_secs(120),
    stalled: Duration::from_secs(600),
    discard_idle: Duration::from_secs(2),
    discard_total: Duration::from_secs(30),
    tick: Duration::from_millis(500),
};

/// Where a session's HOST_SERVICE_HELPER is, before it is there. Refused when
/// the path could not pass through QEMU's option and libslirp's splitting.
pub fn helper_path(paths: &Paths) -> Result<PathBuf> {
    let helper = paths.runtime.join(NAME);
    if helper.to_str().is_some_and(network::helper_path_ok) {
        return Ok(helper);
    }
    Err(Error::unsupported(
        "host_service_unavailable",
        format!(
            "host services need a runtime directory of letters, digits, '/', '.', '_' and '-', and {} is not; set XDG_RUNTIME_DIR to another",
            paths.runtime.display()
        ),
    ))
}

/// Put the helper in place and return HOST_SERVICE_HELPER. It is a copy of
/// `program`, so that building qengine again during the session changes nothing,
/// kept in the session's tmp, whose path may be anything, and reached by a link
/// in the runtime directory. Both directories have to be there.
pub fn install(program: &Path, paths: &Paths) -> Result<PathBuf> {
    let helper = helper_path(paths)?;
    let copy = paths.tmp.join(NAME);
    for old in [&copy, &helper] {
        match fs::remove_file(old) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::io("replacing", old, e)),
            _ => {}
        }
    }
    fs::copy(program, &copy)
        .and_then(|_| fs::set_permissions(&copy, fs::Permissions::from_mode(0o700)))
        .map_err(|e| Error::io("copying qengine to", &copy, e))?;
    // A link is read from its own directory, and the state directory may have
    // been given as a relative path.
    let copy = copy.canonicalize().map_err(|e| Error::io("finding", &copy, e))?;
    // A filesystem mounted noexec would only show as connections that close.
    let name = std::ffi::CString::new(copy.as_os_str().as_bytes()).unwrap_or_default();
    // SAFETY: access reads a NUL-terminated path.
    if unsafe { libc::access(name.as_ptr(), libc::X_OK) } != 0 {
        return Err(Error::unsupported(
            "host_service_unavailable",
            format!("{} cannot be run: {}", copy.display(), io::Error::last_os_error()),
        ));
    }
    session::private_dir(&slots_of(&helper))?;
    std::os::unix::fs::symlink(&copy, &helper).map_err(|e| Error::io("linking", &helper, e))?;
    Ok(helper)
}

fn slots_of(helper: &Path) -> PathBuf {
    helper.with_file_name(format!("{NAME}.slots"))
}

/// Whether the service takes a connection now. It is one, closed at once.
pub fn probe(s: &HostService) -> bool {
    let Ok(ip) = s.host_address.parse::<Ipv4Addr>() else {
        return false;
    };
    let to = SocketAddr::from((ip, s.host_port));
    TcpStream::connect_timeout(&to, Duration::from_secs(1)).is_ok_and(|c| !to_itself(&c))
}

/// A connection to a port nobody listens on can be given that very port as its
/// own, and TCP then joins it to itself: everything sent comes back.
fn to_itself(c: &TcpStream) -> bool {
    match (c.local_addr(), c.peer_addr()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The helper, `HELPER __host-service ADDR PORT` with argv[0] first. The caller
/// must come here before anything of its own can print.
pub fn main(argv: &[OsString]) -> i32 {
    if !quiet() {
        return 1;
    }
    // SAFETY: only this process's own disposition, before any other thread.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let [program, _, address, port] = argv else { return 1 };
    let (Some(address), Some(port)) = (
        address.to_str().and_then(|a| a.parse::<Ipv4Addr>().ok()),
        port.to_str().and_then(|p| p.parse::<u16>().ok()).filter(|p| *p > 0),
    ) else {
        return 1;
    };
    if !is_stream_socket(0) {
        return 1;
    }
    // SAFETY: fd 0 is a socket, checked above, and nothing else here owns it.
    let guest = unsafe { TcpStream::from_raw_fd(0) };
    // run_qemu.sh sets it. Started by hand without, there is nobody to watch.
    let qemu = match std::env::var("QENGINE_QEMU_PID").ok().map(|p| p.parse().ok()) {
        None => None,
        Some(pid) => match pid.and_then(process::identify) {
            Some(q) => Some(q),
            None => return 1,
        },
    };
    // Held to the end of the process.
    let Ok(_slot) = take_slot(&slots_of(Path::new(program))) else {
        return 1;
    };
    serve(&guest, SocketAddrV4::new(address, port), qemu, &LIMITS)
}

/// Point fds 1 and 2 at /dev/null. The guest's socket stays fd 0 alone, so not
/// even a panic can reach it.
fn quiet() -> bool {
    // SAFETY: a constant path and this process's own descriptors.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        null >= 0 && libc::dup2(null, 2) == 2 && libc::dup2(null, 1) == 1
    }
}

fn is_stream_socket(fd: RawFd) -> bool {
    let mut kind: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes to `kind`.
    let rc = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&raw mut kind).cast(), &mut len) };
    rc == 0 && kind == libc::SOCK_STREAM
}

/// One of the slots in `dir`, given back when the file closes, however this
/// process ends. None without the directory: a helper by itself has no limit.
fn take_slot(dir: &Path) -> std::result::Result<Option<File>, ()> {
    if matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == ErrorKind::NotFound) {
        return Ok(None);
    }
    for n in 0..SLOTS {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(n.to_string()));
        if let Ok(f) = file
            && session::flock(&f, libc::LOCK_EX | libc::LOCK_NB).is_ok()
        {
            return Ok(Some(f));
        }
    }
    Err(())
}

/// Looks now and then whether QEMU still runs. By its start time too, since its
/// PID may be another's by the time the helper looks.
struct Watch<'a> {
    qemu: Option<ProcId>,
    next: Instant,
    limits: &'a Limits,
}

impl Watch<'_> {
    fn alive(&mut self) -> bool {
        let now = Instant::now();
        if now < self.next {
            return true;
        }
        self.next = now + self.limits.tick;
        self.qemu.as_ref().is_none_or(process::alive)
    }
}

fn poll(fds: &mut [libc::pollfd; 2], limits: &Limits) -> bool {
    for f in fds.iter_mut() {
        f.revents = 0;
    }
    // SAFETY: poll writes only the revents of the two it is given.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, limits.tick.as_millis() as libc::c_int) };
    if n < 0 {
        // Nothing is ready after EINTR, whatever revents says.
        for f in fds.iter_mut() {
            f.revents = 0;
        }
        return io::Error::last_os_error().kind() == ErrorKind::Interrupted;
    }
    true
}

fn wait_for(s: &TcpStream, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: s.as_raw_fd(),
        events,
        revents: 0,
    }
}

fn serve(guest: &TcpStream, to: SocketAddrV4, qemu: Option<ProcId>, limits: &Limits) -> i32 {
    let mut watch = Watch {
        qemu,
        next: Instant::now(),
        limits,
    };
    if guest.set_nonblocking(true).is_err() {
        return 1;
    }
    let Some(service) = connect(to, guest, &mut watch, limits) else {
        return 1;
    };
    // Each read is passed on at once, and Nagle's algorithm would hold small
    // ones back a second time. A unix socket has no such option.
    let _ = guest.set_nodelay(true);
    let _ = service.set_nodelay(true);
    relay(guest, &service, &mut watch, limits)
}

/// Connect without blocking, since connect_timeout would not look at QEMU.
fn connect(to: SocketAddrV4, guest: &TcpStream, watch: &mut Watch, limits: &Limits) -> Option<TcpStream> {
    // SAFETY: the new descriptor is owned by the TcpStream at once, and connect
    // reads a sockaddr_in filled here.
    let (service, rc) = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return None;
        }
        let service = TcpStream::from_raw_fd(fd);
        service.set_nonblocking(true).ok()?;
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as libc::sa_family_t;
        a.sin_port = to.port().to_be();
        a.sin_addr.s_addr = u32::from_ne_bytes(to.ip().octets());
        let len = std::mem::size_of::<libc::sockaddr_in>();
        #[cfg(target_os = "macos")]
        {
            a.sin_len = len as u8;
        }
        (
            service,
            libc::connect(fd, (&raw const a).cast(), len as libc::socklen_t),
        )
    };
    if rc != 0 {
        let e = io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EINPROGRESS | libc::EINTR)) {
            return None;
        }
    }
    let until = Instant::now() + limits.connect;
    while watch.alive() && Instant::now() < until {
        let mut fds = [wait_for(guest, 0), wait_for(&service, libc::POLLOUT)];
        if !poll(&mut fds, limits) || fds[0].revents != 0 {
            return None;
        }
        if fds[1].revents != 0 {
            let up = matches!(service.take_error(), Ok(None)) && service.peer_addr().is_ok() && !to_itself(&service);
            return up.then_some(service);
        }
    }
    None
}

/// Bytes read from one side and not yet written to the other. It is filled only
/// when empty, so a side that does not read stops the other's reading.
struct Buffer {
    data: Box<[u8]>,
    from: usize,
    to: usize,
}

impl Buffer {
    fn new() -> Buffer {
        Buffer {
            data: vec![0; BUFFER].into(),
            from: 0,
            to: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.from == self.to
    }

    fn clear(&mut self) {
        (self.from, self.to) = (0, 0);
    }

    /// One read. Some(0) is the end, None that nothing is there yet.
    fn fill(&mut self, mut s: &TcpStream) -> io::Result<Option<usize>> {
        match s.read(&mut self.data) {
            Ok(n) => {
                (self.from, self.to) = (0, n);
                Ok(Some(n))
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// One write of what is there: whether any of it went.
    fn flush(&mut self, mut s: &TcpStream) -> io::Result<bool> {
        if self.is_empty() {
            return Ok(false);
        }
        match s.write(&self.data[self.from..self.to]) {
            Ok(n) => {
                self.from += n;
                Ok(n > 0)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Relay until both sides are done, one is gone or a limit is reached.
///
/// Whatever the service answered is delivered, also when it closed on a guest
/// that still sends: an HTTP server refusing an upload does that. The service
/// taking no more, by an error on a write to it, is therefore no end, only its
/// own closing is. A reset counts as closing, since the guest is told the same
/// by libslirp either way.
fn relay(guest: &TcpStream, service: &TcpStream, watch: &mut Watch, limits: &Limits) -> i32 {
    let (mut up, mut down) = (Buffer::new(), Buffer::new());
    let mut guest_eof = false;
    let mut service_eof = false;
    // Whether the service still takes what the guest sends.
    let mut taking = true;
    // When the guest was told that the answer is over.
    let mut told: Option<Instant> = None;
    let mut moved = Instant::now();
    // When the service last had nothing to take, or took some of it.
    let mut took = Instant::now();
    loop {
        if !watch.alive() {
            return 1;
        }
        // Nothing is read from the guest then, so its going would not be seen
        // either, and a slot would be gone for as long as QEMU runs.
        if up.is_empty() {
            took = Instant::now();
        } else if took.elapsed() >= limits.stalled {
            return 1;
        }
        // The guest's rest is read and dropped for a while, because closing a
        // socket with unread data resets it, and a reset loses the answer.
        if let Some(told) = told {
            if guest_eof || told.elapsed() >= limits.discard_total || moved.max(told).elapsed() >= limits.discard_idle {
                return 0;
            }
        } else if guest_eof && moved.elapsed() >= limits.half_closed {
            return 1;
        }

        let read_guest = !guest_eof && up.is_empty();
        let read_service = !service_eof && down.is_empty();
        let events =
            |read: bool, write: bool| (if read { libc::POLLIN } else { 0 }) | (if write { libc::POLLOUT } else { 0 });
        let mut fds = [
            wait_for(guest, events(read_guest, !down.is_empty())),
            wait_for(service, events(read_service, !up.is_empty())),
        ];
        // poll reports a hangup unasked, over and over. The service's means
        // nothing until its data can be read, so then it is not looked at.
        if fds[1].events == 0 {
            fds[1].fd = -1;
        }
        // macOS says POLLHUP for a half close as well, so of a guest that has
        // sent its end it says nothing, and `watch` is what sees it go.
        if cfg!(target_os = "macos") && guest_eof && fds[0].events == 0 {
            fds[0].fd = -1;
        }
        if !poll(&mut fds, limits) {
            return 1;
        }
        // With nothing to read or write, all there is to hear is that the guest
        // is gone. Otherwise the read or write below says so, and POLLHUP does
        // not: macOS sets it for a half close too.
        if fds[0].events == 0 && fds[0].revents != 0 {
            return 1;
        }

        if read_guest && fds[0].revents != 0 {
            match up.fill(guest) {
                Ok(Some(0)) => guest_eof = true,
                Ok(Some(_)) => moved = Instant::now(),
                Ok(None) => {}
                Err(_) => return 1,
            }
        }
        if read_service && fds[1].revents != 0 {
            match down.fill(service) {
                Ok(Some(0)) | Err(_) => {
                    (service_eof, taking) = (true, false);
                    // One that only ended its own half learns that nothing more
                    // comes, rather than wait out the time below.
                    let _ = service.shutdown(Shutdown::Both);
                }
                Ok(Some(_)) => moved = Instant::now(),
                Ok(None) => {}
            }
        }
        if taking {
            match up.flush(service) {
                Ok(true) => (moved, took) = (Instant::now(), Instant::now()),
                Ok(false) => {}
                Err(_) => taking = false,
            }
        }
        if !taking {
            up.clear();
        } else if guest_eof && up.is_empty() {
            let _ = service.shutdown(Shutdown::Write);
            taking = false;
        }
        match down.flush(guest) {
            Ok(true) => moved = Instant::now(),
            Ok(false) => {}
            Err(_) => return 1,
        }
        if service_eof && down.is_empty() && told.is_none() {
            if guest.shutdown(Shutdown::Write).is_err() {
                return 1;
            }
            told = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    const QUICK: Limits = Limits {
        connect: Duration::from_secs(5),
        half_closed: Duration::from_millis(300),
        stalled: Duration::from_millis(1500),
        discard_idle: Duration::from_millis(200),
        discard_total: Duration::from_millis(800),
        tick: Duration::from_millis(20),
    };

    /// A guest's end, the service's end and the relay between them.
    fn joined(limits: &'static Limits) -> (TcpStream, TcpStream, JoinHandle<i32>) {
        let (guest, helper) = pair();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(to) = l.local_addr().unwrap() else {
            unreachable!()
        };
        let relay = thread::spawn(move || serve(&helper, to, None, limits));
        (guest, l.accept().unwrap().0, relay)
    }

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    /// Fill a connection until its writer is stuck for a while.
    fn stuff(mut s: &TcpStream) -> usize {
        s.set_write_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut n = 0;
        while let Ok(m) = s.write(&[7; 65536]) {
            n += m;
        }
        n
    }

    #[test]
    fn a_half_closed_connection_ends_when_nothing_moves() {
        let (guest, mut service, relay) = joined(&QUICK);
        guest.shutdown(Shutdown::Write).unwrap();
        let mut b = [0; 8];
        assert_eq!(service.read(&mut b).unwrap(), 0);
        // Each byte counts as movement.
        for _ in 0..4 {
            thread::sleep(Duration::from_millis(150));
            service.write_all(b"x").unwrap();
        }
        assert!(!relay.is_finished());
        let since = Instant::now();
        assert_eq!(relay.join().unwrap(), 1);
        assert!(since.elapsed() >= Duration::from_millis(200));
    }

    /// The service stops reading. Bytes that still come down are no reason to
    /// keep a connection whose guest side cannot be heard any more, and a guest
    /// that reads nothing is one.
    #[test]
    fn a_service_that_takes_nothing_is_left() {
        let (guest, mut service, relay) = joined(&QUICK);
        let since = Instant::now();
        assert!(stuff(&guest) > 0);
        while !relay.is_finished() {
            let _ = service.write_all(b"x");
            thread::sleep(Duration::from_millis(50));
            assert!(since.elapsed() < Duration::from_secs(10));
        }
        assert!(since.elapsed() >= Duration::from_millis(1400));
        assert_eq!(relay.join().unwrap(), 1);

        let (_guest, service, relay) = joined(&QUICK);
        assert!(stuff(&service) > 0);
        thread::sleep(Duration::from_millis(2500));
        assert!(!relay.is_finished());
        drop(service);
        drop(_guest);
        relay.join().unwrap();
    }

    #[test]
    fn an_idle_connection_stays() {
        let (mut guest, mut service, relay) = joined(&QUICK);
        thread::sleep(Duration::from_millis(1000));
        assert!(!relay.is_finished());
        guest.write_all(b"ping").unwrap();
        let mut b = [0; 4];
        service.read_exact(&mut b).unwrap();
        drop(service);
        assert_eq!(guest.read(&mut b).unwrap(), 0);
        drop(guest);
        assert_eq!(relay.join().unwrap(), 0);
    }

    /// The guest sends without end to a service that has closed: it is listened
    /// to for so long and no longer, at a trickle or in a flood.
    #[test]
    fn discarding_ends() {
        for pause in [100, 0] {
            let (mut guest, mut service, relay) = joined(&QUICK);
            service.write_all(b"no").unwrap();
            drop(service);
            let since = Instant::now();
            while !relay.is_finished() {
                let _ = guest.write(&[1; 1000]);
                thread::sleep(Duration::from_millis(pause));
                assert!(since.elapsed() < Duration::from_secs(10));
            }
            assert!(since.elapsed() >= Duration::from_millis(700), "{pause}");
            assert_eq!(relay.join().unwrap(), 0);
        }
        let (_guest, service, relay) = joined(&QUICK);
        drop(service);
        assert_eq!(relay.join().unwrap(), 0);
    }

    /// The service reads part, answers and closes with the rest unread, which
    /// resets the connection. The answer still arrives whole.
    #[test]
    fn an_answer_survives_the_services_reset() {
        let answer = vec![5u8; 300_000];
        let (mut guest, mut service, relay) = joined(&QUICK);
        assert!(stuff(&guest) > BUFFER);
        let mut b = [0; 1000];
        service.read_exact(&mut b).unwrap();
        let sent = answer.clone();
        let other = thread::spawn(move || {
            service.write_all(&sent).unwrap();
            // Wait until it is out of the way, as a reset drops what is not.
            thread::sleep(Duration::from_millis(200));
        });
        let mut got = Vec::new();
        guest.read_to_end(&mut got).unwrap();
        assert!(got == answer, "{} bytes", got.len());
        other.join().unwrap();
        assert_eq!(relay.join().unwrap(), 0);
    }

    /// Blocked on both sides the relay sleeps between its looks at QEMU, also
    /// with the service gone and its hangup standing.
    #[test]
    fn a_blocked_relay_does_not_spin() {
        let (guest, service, relay) = joined(&LIMITS);
        assert!(stuff(&service) > BUFFER);
        guest.shutdown(Shutdown::Write).unwrap();
        drop(service);
        let cpu = cpu_of(&relay);
        thread::sleep(Duration::from_millis(700));
        assert!(cpu_of(&relay) - cpu < Duration::from_millis(200));
        assert!(!relay.is_finished());
        drop(guest);
        assert_eq!(relay.join().unwrap(), 1);
    }

    /// CPU time a thread has used.
    fn cpu_of(t: &JoinHandle<i32>) -> Duration {
        use std::os::unix::thread::JoinHandleExt;
        #[cfg(target_os = "linux")]
        // SAFETY: the thread is not joined yet, and both calls fill what they
        // are given.
        unsafe {
            let mut clock = 0;
            assert_eq!(libc::pthread_getcpuclockid(t.as_pthread_t(), &mut clock), 0);
            let mut ts: libc::timespec = std::mem::zeroed();
            assert_eq!(libc::clock_gettime(clock, &mut ts), 0);
            Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = t.as_pthread_t();
            Duration::ZERO
        }
    }

    #[test]
    fn slots_run_out_and_come_back() {
        let dir = std::env::temp_dir().join(format!("qengine-slots-{}", session::new_id().unwrap()));
        assert!(take_slot(&dir).unwrap().is_none(), "no directory, no limit");
        fs::create_dir(&dir).unwrap();
        let mut held: Vec<_> = (0..SLOTS).map(|_| take_slot(&dir).unwrap().unwrap()).collect();
        assert!(take_slot(&dir).is_err());
        held.swap_remove(20);
        // Another test forking just now holds a copy of it until it execs.
        let until = Instant::now() + Duration::from_secs(5);
        while take_slot(&dir).is_err() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(10));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn probing() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = |port| {
            let s = network::parse_host_service(&format!("tcp:80:127.0.0.1:{port}"), false).unwrap();
            probe(&s)
        };
        let port = l.local_addr().unwrap().port();
        assert!(at(port));
        drop(l);
        // As above, a fork of another test's may hold it a moment longer.
        let until = Instant::now() + Duration::from_secs(5);
        while at(port) {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn installing() {
        let id = session::new_id().unwrap();
        let root = std::env::temp_dir().join(format!("qengine-install-{id}"));
        // The copy's own path may hold anything.
        let paths = Paths::new(&root.join("state, dir"), &root.join("run"), &id);
        let program = Path::new("/bin/sh");
        assert_eq!(install(program, &paths).unwrap_err().code, "io_error");
        for d in [&paths.dir, &paths.tmp, &paths.runtime] {
            session::private_dir(d).unwrap();
        }
        let helper = install(program, &paths).unwrap();
        assert_eq!(helper, paths.runtime.join("host-service"));
        assert_eq!(helper, helper_path(&paths).unwrap());
        assert_eq!(install(program, &paths).unwrap(), helper, "again");
        assert_eq!(
            fs::read_link(&helper).unwrap(),
            paths.tmp.canonicalize().unwrap().join("host-service")
        );
        assert_eq!(fs::read(&helper).unwrap(), fs::read(program).unwrap());
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&helper), mode(&slots_of(&helper))), (0o700, 0o700));
        let odd = Paths::new(&root, &root.join("run dir"), &id);
        let e = install(program, &odd).unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.status),
            ("host_service_unavailable", crate::Status::Unsupported)
        );
        fs::remove_dir_all(&root).unwrap();
    }
}

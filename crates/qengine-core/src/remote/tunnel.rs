//! A loopback port here for an endpoint of a session on another host.
//!
//! Every connection is a request of its own, for which the host looks the
//! session up again, so nothing that later gets the same port there is reached
//! through an old tunnel. One more connection waits for the session to end. No
//! ssh forwarding is used, and nothing but 127.0.0.1 listened on.

use super::Host;
use super::client::{Conn, clean};
use super::wire::Kind;
use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Request<'a> {
    pub session: &'a str,
    /// vnc, ssh, engine-vnc or forward.
    pub to: &'a str,
    pub guest_port: Option<u16>,
    /// 0 for any free one.
    pub port: u16,
}

impl Request<'_> {
    fn json(&self, op: &str) -> Value {
        json!({ "op": op, "session": self.session, "to": self.to, "guest_port": self.guest_port })
    }
}

/// How a tunnel ended.
pub enum Ending {
    /// Told to by a signal.
    Stopped,
    /// The session is over, in this state.
    Session(String),
    Failed(Error),
}

pub struct Tunnel {
    host: Host,
    listener: TcpListener,
    pub local: SocketAddr,
    /// What it leads to, on the host.
    pub remote: String,
    relay: Value,
    over: Receiver<Ending>,
    /// The ssh processes there are.
    running: Arc<Mutex<Vec<i32>>>,
}

pub fn open(host: &Host, req: &Request) -> Result<Tunnel> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, req.port))
        .map_err(|e| Error::conflict("port_in_use", format!("listening on 127.0.0.1:{}: {e}", req.port)))?;
    let failed = |e: io::Error| Error::internal("io_error", format!("the tunnel's port: {e}"));
    let local = listener.local_addr().map_err(failed)?;
    listener.set_nonblocking(true).map_err(failed)?;

    let mut watch = Conn::open(host)?;
    watch.request(&req.json("watch"))?;
    let remote = match watch.heard() {
        Ok((Kind::Ready, p)) => {
            let v: Value = serde_json::from_slice(&p).unwrap_or_default();
            clean(v["endpoint"].as_str().unwrap_or_default())
        }
        Ok((Kind::Result, p)) => {
            let e = watch.finish(p).ok().and_then(|e| e.error);
            return Err(e.unwrap_or_else(|| watch.lost("may_have_run", Some(req.session))));
        }
        _ => return Err(watch.lost("may_have_run", Some(req.session))),
    };
    let (say, over) = channel();
    let running = Arc::new(Mutex::new(vec![watch.pid()]));
    let id = req.session.to_string();
    let list = running.clone();
    std::thread::spawn(move || {
        let mut watch = watch;
        // Declared after the connection, so gone from the list before that ends.
        let _listed = Listed {
            pid: watch.pid(),
            list: &list,
        };
        let ending = match watch.heard() {
            Ok((Kind::Result, p)) => match watch.finish(p) {
                Ok(e) => match e.error {
                    Some(e) => Ending::Failed(e),
                    None => Ending::Session(
                        e.result
                            .and_then(|r| r["state"].as_str().map(clean))
                            .unwrap_or_else(|| "over".into()),
                    ),
                },
                Err(_) => Ending::Failed(watch.lost("may_have_run", Some(&id))),
            },
            _ => Ending::Failed(watch.lost("may_have_run", Some(&id))),
        };
        let _ = say.send(ending);
    });
    Ok(Tunnel {
        host: host.clone(),
        listener,
        local,
        remote,
        relay: req.json("relay"),
        over,
        running,
    })
}

impl Tunnel {
    /// Serve until the session or the connection to its host ends, or `stop`.
    /// Whatever ssh is left then is ended.
    pub fn serve(self, stop: &AtomicBool) -> Ending {
        let ending = loop {
            if stop.load(Ordering::Relaxed) {
                break Ending::Stopped;
            }
            if let Ok(e) = self.over.try_recv() {
                break e;
            }
            match self.listener.accept() {
                Ok((sock, _)) => {
                    let (host, relay, running) = (self.host.clone(), self.relay.clone(), self.running.clone());
                    std::thread::spawn(move || {
                        if let Err(e) = connection(&host, &relay, sock, &running) {
                            // Whoever read this may have left, and the tunnel goes on.
                            let _ = writeln!(io::stderr(), "tunnel    {}", clean(&e.message));
                        }
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        };
        drop(self.listener);
        // Under the lock, which whoever is about to reap one takes first.
        for pid in self.running.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            // SAFETY: a signal to a child whose number is taken off this list
            // before it is waited for.
            unsafe { libc::kill(*pid, libc::SIGTERM) };
        }
        ending
    }
}

/// Takes a child off the list before it is reaped.
struct Listed<'a> {
    pid: i32,
    list: &'a Mutex<Vec<i32>>,
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.list
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|p| *p != self.pid);
    }
}

fn connection(host: &Host, relay: &Value, sock: TcpStream, running: &Mutex<Vec<i32>>) -> Result<()> {
    let _ = sock.set_nonblocking(false);
    let _ = sock.set_nodelay(true);
    let mut conn = Conn::open(host)?;
    running.lock().unwrap_or_else(|p| p.into_inner()).push(conn.pid());
    // Declared after the connection, so gone from the list before that ends.
    let _listed = Listed {
        pid: conn.pid(),
        list: running,
    };
    conn.request(relay)?;
    match conn.heard() {
        Ok((Kind::Ready, _)) => {}
        Ok((Kind::Result, p)) => {
            let e = conn.finish(p).ok().and_then(|e| e.error);
            return Err(e.unwrap_or_else(|| conn.lost("may_have_run", None)));
        }
        _ => return Err(conn.lost("may_have_run", None)),
    }
    let copy = |e: io::Error| Error::internal("io_error", format!("the tunnel's connection: {e}"));
    let mut from = sock.try_clone().map_err(copy)?;
    let mut to = sock.try_clone().map_err(copy)?;
    let tx = conn.tx.clone();
    let up = std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 << 10];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if tx.send(Kind::Stdin, &buf[..n]).is_err() {
                return;
            }
        }
        let _ = tx.send(Kind::StdinEnd, b"");
    });
    // The host ends the request once both directions are done.
    while let Ok((kind, p)) = conn.heard() {
        let fine = match kind {
            Kind::Stdout => to.write_all(&p).is_ok(),
            Kind::StdoutEnd => to.shutdown(Shutdown::Write).is_ok(),
            _ => false,
        };
        if !fine {
            break;
        }
    }
    let _ = sock.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

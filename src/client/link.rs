// src/client/link.rs
// What the threads of one connection share about it, and how a connection that only looks alive
// is given up on. That cannot be left to the UI thread, which may itself be blocked writing to
// it: another thread aborts the connection, and the blocked reads and writes then fail.
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use xpra::net::connection::Connection;

// how long the server has to answer our hello, ssh's own connection included
const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
// Pings that go by with nothing at all from the server, not just no echo: a slow connection busy
// with a large picture is not a dead one. Counted rather than timed, so that the time a laptop
// spends asleep does not add up.
const SILENT_PINGS: u32 = 3;
pub const DEAD_PINGS: u32 = 12;

#[derive(Default)]
pub struct Link {
    reads: AtomicU64,
    answered: AtomicBool,
    closed: AtomicBool,
    verdict: Mutex<Option<String>>,
}

impl Link {
    pub fn reads(&self) -> u64 {
        self.reads.load(Relaxed)
    }

    // the server has sent a packet: there is one, and it speaks our protocol
    pub fn set_answered(&self) {
        self.answered.store(true, Relaxed);
    }

    // we are done with this connection: its threads end instead of reporting that it failed
    pub fn close(&self) {
        self.closed.store(true, Relaxed);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Relaxed)
    }

    pub fn give_up(&self, stream: &Connection, reason: String) {
        *self.verdict.lock().unwrap() = Some(reason);
        stream.abort();
    }

    // why we gave up on the connection, if we did
    pub fn verdict(&self) -> Option<String> {
        self.verdict.lock().unwrap().clone()
    }
}

// The reader thread's stream, counting what arrives.
pub struct Counted {
    pub stream: Connection,
    pub link: Arc<Link>,
}

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(buf)?;
        self.link.reads.fetch_add(1, Relaxed);
        Ok(n)
    }
}

pub fn start_hello_timer(link: Arc<Link>, stream: Connection) {
    thread::Builder::new().name("hello-timer".to_string()).spawn(move || {
        thread::sleep(HELLO_TIMEOUT);
        if !link.answered.load(Relaxed) && !link.is_closed() {
            link.give_up(&stream, format!("no answer from the server in {} seconds", HELLO_TIMEOUT.as_secs()));
        }
    }).unwrap();
}

#[derive(Debug, PartialEq)]
pub enum Pulse {
    Steady,
    // the server has stopped answering...
    Silent,
    // ... is back...
    Back,
    // ... or is gone.
    Dead,
}

// Checked with every ping we send.
#[derive(Default)]
pub struct Silence {
    reads: u64,
    pings: u32,
}

impl Silence {
    pub fn check(&mut self, reads: u64) -> Pulse {
        if reads != self.reads {
            let was_silent = self.pings >= SILENT_PINGS;
            *self = Silence { reads, pings: 0 };
            return if was_silent { Pulse::Back } else { Pulse::Steady };
        }
        self.pings += 1;
        match self.pings {
            SILENT_PINGS => Pulse::Silent,
            DEAD_PINGS.. => Pulse::Dead,
            _ => Pulse::Steady,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    #[test]
    fn a_server_that_goes_quiet_is_silent_and_then_dead() {
        let mut silence = Silence::default();
        assert_eq!(silence.check(7), Pulse::Steady);
        let pulses: Vec<Pulse> = (1..=DEAD_PINGS).map(|_| silence.check(7)).collect();
        for (i, pulse) in pulses.iter().enumerate() {
            let expected = match i as u32 + 1 {
                SILENT_PINGS => Pulse::Silent,
                DEAD_PINGS => Pulse::Dead,
                _ => Pulse::Steady,
            };
            assert_eq!(*pulse, expected, "after {} pings", i + 1);
        }
    }

    #[test]
    fn a_server_that_answers_again_starts_over() {
        let mut silence = Silence::default();
        for _ in 0..SILENT_PINGS {
            silence.check(0);
        }
        assert_eq!(silence.check(1), Pulse::Back);
        assert_eq!(silence.check(2), Pulse::Steady);
        // a gap too short to have been reported needs no all-clear either
        assert_eq!(silence.check(2), Pulse::Steady);
        assert_eq!(silence.check(3), Pulse::Steady);
    }

    // the whole point of `Connection::abort`: neither end of the socket has closed, and both a
    // read and a write that fills the buffers would wait for ever
    #[test]
    fn giving_up_ends_a_blocked_read_and_a_blocked_write() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = Connection::Tcp(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (_server, _) = listener.accept().unwrap();
        let link = Arc::new(Link::default());

        let mut reader = Counted { stream: stream.try_clone().unwrap(), link: link.clone() };
        let read = thread::spawn(move || reader.read_exact(&mut [0u8; 8]).is_err());
        let mut writer = stream.try_clone().unwrap();
        let write = thread::spawn(move || {
            while writer.write_all(&[0u8; 65536]).is_ok() {}
        });
        thread::sleep(Duration::from_millis(500));
        assert!(!read.is_finished() && !write.is_finished());

        let start = Instant::now();
        link.give_up(&stream, "gone".to_string());
        assert!(read.join().unwrap());
        write.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(link.verdict().as_deref(), Some("gone"));
    }
}

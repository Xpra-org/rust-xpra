// src/net/ssh/native.rs
// The `--features ssh-native` `ssh://` transport: this client speaks SSH itself, through russh,
// instead of driving a system `ssh` binary - for the hosts where there is no usable one. See
// `mod.rs` for what that costs, `host.rs` for host-key checking and `auth.rs` for authentication.
//
// The shape of the problem is that russh is async and nothing else here is: `Connection` is a
// blocking `Read`/`Write` used from two threads at once (the UI thread writes, the reader thread
// reads). So the session lives on a thread of its own with a single-threaded tokio runtime, and
// `SshStream` is a pair of channels into it:
//
//     UI thread    --(Request)-->  [ ssh thread: writer task -> channel.data  ]
//     reader thread <---(bytes)--  [ ssh thread: reader loop <- channel.wait  ]
//
// A write waits until russh has taken the bytes, which is what holds the UI thread back when the
// server does not read, as a socket would. It does not mean that they are on the wire: that is up
// to `finish`, which `XpraClient::close` calls for the goodbye packet to get there. Waiting also
// means two threads writing at the same time cannot interleave, since each `write` hands over one
// whole buffer.
//
// The rest of `SshStream` is what `exec.rs` gets from having a process to look at: the status the
// session ended with, in ssh's own terms (`LOST`), and `kill`, to end it from any thread.
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use std::{env, thread};

use log::{debug, info, warn};

use russh::client::{self, Handle, Msg};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use super::auth;
use super::host::Client;
use super::proxy::{self, Proxy};
use super::{remote_command, Settings, SshPrompt};

// The `known_hosts` file to check the server against, for the sessions that should not touch the
// user's own (a test, a service account with a read-only home).
pub const KNOWN_HOSTS_ENV: &str = "XPRA_SSH_KNOWN_HOSTS";

// The status of a session that ended without one from the remote command: the connection was lost,
// or we closed it. The same as OpenSSH's, so that it means the same to the client.
const LOST: u32 = 255;

enum Request {
    // with the channel its outcome comes back on
    Write(Vec<u8>, SyncSender<io::Result<()>>),
    // nothing else will be written: the remote command gets the end of its input
    Finish,
}

// `connect` has asked all there was to ask by the time it returns.
pub fn can_ask() -> bool {
    false
}

pub fn connect(address: &str, username: Option<&str>, display: &str, settings: &Settings,
               prompt: &SshPrompt) -> Result<SshStream, String> {
    let (host, port) = split_address(address)?;
    let user = match username {
        Some(user) => user.to_string(),
        None => local_user().ok_or_else(|| "no username: put one in the target (ssh://USER@HOST/) \
                                           or set USER in the environment".to_string())?,
    };
    let params = Params {
        address: address.to_string(),
        host,
        port,
        user,
        command: remote_command(display, settings.remote_xpra.as_deref()),
        proxy: settings.command.as_deref().map(proxy::proxy_command).transpose()?.map(str::to_string),
        known_hosts: known_hosts_path()?,
        prompt: prompt.clone(),
    };
    debug!("ssh: connecting to {} as {}", params.address, params.user);

    let (out_tx, out_rx) = unbounded_channel::<Request>();
    let (in_tx, in_rx) = channel::<Vec<u8>>();
    let (kill, mut killed) = watch::channel(());
    let (ready_tx, ready_rx) = sync_channel::<Result<(), String>>(1);
    let end = Arc::new(End::default());
    let ended = end.clone();
    thread::Builder::new().name("ssh".to_string()).spawn(move || {
        // `enable_all` is what gives russh its timers as well as the socket.
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("no runtime for the ssh session: {e}")));
                return;
            }
        };
        let code = runtime.block_on(async {
            tokio::select! {
                code = session(params, ready_tx, out_rx, in_tx) => code,
                // also when there is no `SshStream` left to do it: nobody waited for this session
                _ = killed.changed() => LOST,
            }
        });
        // russh's own task goes with the runtime, and the socket with that task. Not a `drop`, which
        // would wait for a read from the ProxyCommand to end: on MS Windows those take a thread.
        runtime.shutdown_background();
        ended.set(exit_status(code));
    }).map_err(|e| format!("cannot start the ssh thread: {e}"))?;

    // block until the session is up, so that a failure is still a failure to *connect*: no window
    // has been opened yet, and `main::connect` maps this to `ExitCode::SshFailure`.
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(SshStream { out: out_tx, inbox: Arc::new(Mutex::new(Inbox::new(in_rx))), end, kill }),
        Ok(Err(message)) => Err(message),
        Err(_) => Err("the ssh thread stopped before the session was up".to_string()),
    }
}

struct Params {
    address: String,
    host: String,
    port: u16,
    user: String,
    command: String,
    // the ProxyCommand to connect through
    proxy: Option<String>,
    known_hosts: PathBuf,
    prompt: SshPrompt,
}

// Returns the status the session ended with.
async fn session(params: Params, ready: SyncSender<Result<(), String>>,
                 out_rx: UnboundedReceiver<Request>, in_tx: Sender<Vec<u8>>) -> u32 {
    match open(params, &in_tx).await {
        // russh closes the connection as soon as nothing can send on it any more, which would be when
        // `finish` has let go of the writer: `_up` keeps it, and the ProxyCommand that it goes through,
        // until the remote command has ended.
        Ok((_up, reader, writer)) => {
            let _ = ready.send(Ok(()));
            pump(reader, writer, out_rx, in_tx).await
        }
        Err(message) => {
            let _ = ready.send(Err(message));
            LOST
        }
    }
}

async fn open(params: Params, in_tx: &Sender<Vec<u8>>)
              -> Result<((Handle<Client>, Option<Proxy>), ChannelReadHalf, ChannelWriteHalf<Msg>), String> {
    let mut config = client::Config::default();
    // an xpra session nobody is touching is legitimately silent for hours
    config.inactivity_timeout = None;
    config.keepalive_interval = Some(Duration::from_secs(30));
    config.keepalive_max = 3;
    // our packets are small, and somebody is waiting for the answer
    config.nodelay = true;
    let client = Client {
        host: params.host.clone(),
        port: params.port,
        known_hosts: params.known_hosts,
        prompt: params.prompt.clone(),
    };
    let config = Arc::new(config);
    let (mut handle, proxy) = match &params.proxy {
        None => {
            let handle = client::connect(config, params.address.as_str(), client).await.map_err(|e| e.to_string())?;
            (handle, None)
        }
        Some(command) => {
            let (proxy, stream) = proxy::start(command, &params.host, params.port, &params.user)?;
            let handle = client::connect_stream(config, stream, client).await
                .map_err(|e| format!("{e}, through the ProxyCommand {command:?}"))?;
            (handle, Some(proxy))
        }
    };
    auth::authenticate(&mut handle, &params.user, &params.prompt).await?;

    let channel: Channel<Msg> = handle.channel_open_session().await
        .map_err(|e| format!("cannot open an ssh session channel: {e}"))?;
    channel.exec(true, params.command.clone()).await
        .map_err(|e| format!("cannot run the xpra proxy command: {e}"))?;
    let (mut reader, writer) = channel.split();

    // `exec` was sent with want_reply, and that reply comes before any output from the program, so
    // waiting for it here turns a remote host that cannot run the command into a connect-time
    // error rather than a session that dies a moment later for no stated reason.
    loop {
        match reader.wait().await {
            Some(msg) => match step(msg, Some(in_tx)) {
                Step::Started => return Ok(((handle, proxy), reader, writer)),
                Step::Refused => return Err("the remote host refused to run the xpra proxy \
                                             command".to_string()),
                Step::Eof | Step::Done => return Err("the ssh channel closed before the remote xpra \
                                                      started".to_string()),
                Step::Exited(_) | Step::Continue => {}
            },
            None => return Err("the ssh channel closed during startup".to_string()),
        }
    }
}

async fn pump(mut reader: ChannelReadHalf, writer: ChannelWriteHalf<Msg>,
              mut out_rx: UnboundedReceiver<Request>, in_tx: Sender<Vec<u8>>) -> u32 {
    // the write side is its own task so that waiting for data to arrive never blocks a send, nor a
    // server that has stopped reading the data that arrives.
    tokio::spawn(async move {
        while let Some(request) = out_rx.recv().await {
            match request {
                Request::Write(bytes, ack) => {
                    let result = writer.data_bytes(bytes).await
                        .map_err(|e| io::Error::other(format!("ssh write failed: {e}")));
                    // a failed ack only means the writer gave up waiting
                    let _ = ack.send(result);
                }
                Request::Finish => {
                    let _ = writer.eof().await;
                    break;
                }
            }
        }
    });
    // dropping `in_tx` is what ends the client's reader thread, which then reports the connection
    // lost through the usual path. The status usually comes after the last of the data.
    let mut in_tx = Some(in_tx);
    let mut status = LOST;
    while let Some(msg) = reader.wait().await {
        match step(msg, in_tx.as_ref()) {
            Step::Eof => in_tx = None,
            Step::Exited(code) => status = code,
            Step::Done => break,
            Step::Started | Step::Refused | Step::Continue => {}
        }
    }
    status
}

// What one channel message means for the stream.
enum Step {
    Continue,
    Started, // the reply to our `exec` request
    Refused, // ... or its refusal
    Eof,     // no more data
    Exited(u32),
    Done,
}

fn step(msg: ChannelMsg, in_tx: Option<&Sender<Vec<u8>>>) -> Step {
    match msg {
        ChannelMsg::Data { data } => {
            // an empty chunk would read back as EOF, so it must not be forwarded
            if data.is_empty() {
                return Step::Continue;
            }
            match in_tx {
                Some(in_tx) if in_tx.send(data.to_vec()).is_err() => Step::Done,
                _ => Step::Continue,
            }
        }
        // the remote command's stderr. The subprocess transport inherits ssh's stderr and gets this
        // for free; here it has to be logged, and it is where "no xpra command found" arrives.
        ChannelMsg::ExtendedData { data, .. } => {
            let text = String::from_utf8_lossy(&data);
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                warn!("ssh: {line}");
            }
            Step::Continue
        }
        ChannelMsg::Success => Step::Started,
        ChannelMsg::Failure => Step::Refused,
        ChannelMsg::ExitStatus { exit_status } => {
            info!("the remote xpra proxy exited with status {exit_status}");
            Step::Exited(exit_status)
        }
        ChannelMsg::Eof => Step::Eof,
        ChannelMsg::Close => Step::Done,
        other => {
            debug!("ssh: ignoring {other:?}");
            Step::Continue
        }
    }
}

// The incoming half: whole chunks as the ssh thread hands them over, served through `Read` in
// whatever sizes the caller asks for.
struct Inbox {
    rx: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    pos: usize,
}

impl Inbox {
    fn new(rx: Receiver<Vec<u8>>) -> Self {
        Inbox { rx, chunk: Vec::new(), pos: 0 }
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.chunk.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.pos = 0;
                }
                // the ssh thread is gone: end of stream, which is how a closed session reads
                Err(_) => return Ok(0),
            }
        }
        let n = (self.chunk.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// The end of the session, for whoever has to wait for it.
#[derive(Default)]
struct End {
    status: Mutex<Option<ExitStatus>>,
    changed: Condvar,
}

impl End {
    fn set(&self, status: ExitStatus) {
        *self.status.lock().unwrap() = Some(status);
        self.changed.notify_all();
    }

    fn wait(&self, limit: Duration) -> Option<ExitStatus> {
        let status = self.status.lock().unwrap();
        *self.changed.wait_timeout_while(status, limit, |status| status.is_none()).unwrap().0
    }
}

// The remote command's, as the process that `exec.rs` runs would have ended with.
fn exit_status(code: u32) -> ExitStatus {
    #[cfg(windows)]
    return std::os::windows::process::ExitStatusExt::from_raw(code);
    #[cfg(unix)]
    return std::os::unix::process::ExitStatusExt::from_raw(((code & 0xff) << 8) as i32);
}

#[derive(Clone)]
pub struct SshStream {
    out: UnboundedSender<Request>,
    // shared rather than split so that `try_clone` hands out the same stream, as the other
    // transports' `try_clone` does. In practice only the reader thread ever reads.
    inbox: Arc<Mutex<Inbox>>,
    end: Arc<End>,
    // the session ends when anything is sent, or when the last clone of this is gone
    kill: watch::Sender<()>,
}

impl SshStream {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    // What the session ended with, to be asked when the stream has failed: the stream ends a
    // moment before the status is there, hence the wait. `None` if it is still running.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.end.wait(Duration::from_secs(1))
    }

    // Whether that status says that the remote command failed, rather than the connection.
    pub fn is_remote_failure(&self, status: ExitStatus) -> bool {
        !status.success() && status.code() != Some(LOST as i32)
    }

    // End the session now, from any thread: a read or a write blocked on it returns.
    pub fn kill(&self) {
        let _ = self.kill.send(());
    }

    // The end of the session: with its input closed the remote xpra reads what was written last and
    // then ends by itself, unless it is stuck.
    pub fn finish(&self) {
        let _ = self.out.send(Request::Finish);
        if self.end.wait(Duration::from_secs(2)).is_none() {
            self.kill();
        }
    }
}

impl Read for SshStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inbox.lock().unwrap().read(buf)
    }
}

impl Write for SshStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (ack_tx, ack_rx) = sync_channel(1);
        self.out.send(Request::Write(buf.to_vec(), ack_tx))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the ssh session has ended"))?;
        match ack_rx.recv() {
            Ok(Ok(())) => Ok(buf.len()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::new(io::ErrorKind::BrokenPipe,
                                         "the ssh session ended mid-write")),
        }
    }

    // russh sends what it has been given without being told to
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// `address` is `host:port` (the port is never absent - `parse_target` defaults it to 22), and the
// host keeps its brackets there for `ToSocketAddrs` but loses them for `known_hosts`, which records
// a bare IPv6 address.
fn split_address(address: &str) -> Result<(String, u16), String> {
    let (host, port) = address.rsplit_once(':')
        .ok_or_else(|| format!("missing port in {address:?}"))?;
    let port = port.parse::<u16>().map_err(|_| format!("bad port in {address:?}"))?;
    Ok((host.trim_start_matches('[').trim_end_matches(']').to_string(), port))
}

fn local_user() -> Option<String> {
    ["USER", "USERNAME", "LOGNAME"].iter()
        .filter_map(|name| env::var(name).ok())
        .find(|user| !user.is_empty())
}

fn known_hosts_path() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os(KNOWN_HOSTS_ENV).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    auth::home().map(|home| home.join(".ssh").join("known_hosts"))
        .ok_or_else(|| format!("no home directory to find known_hosts in: set {KNOWN_HOSTS_ENV}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_splits_into_a_host_and_a_port() {
        assert_eq!(split_address("host:22"), Ok(("host".to_string(), 22)));
        assert_eq!(split_address("10.0.0.1:2222"), Ok(("10.0.0.1".to_string(), 2222)));
        // known_hosts records IPv6 addresses without the brackets the URI form needs
        assert_eq!(split_address("[::1]:22"), Ok(("::1".to_string(), 22)));
        assert!(split_address("host").is_err());
        assert!(split_address("host:port").is_err());
        assert!(split_address("host:99999").is_err());
    }

    // one chunk, read out in pieces smaller than it
    #[test]
    fn a_chunk_is_served_in_as_many_reads_as_it_takes() {
        let (tx, rx) = channel();
        let mut inbox = Inbox::new(rx);
        tx.send(b"abcde".to_vec()).unwrap();
        let mut buf = [0u8; 2];
        assert_eq!(inbox.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf, b"ab");
        assert_eq!(inbox.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf, b"cd");
        assert_eq!(inbox.read(&mut buf).unwrap(), 1);
        assert_eq!(buf[0], b'e');
    }

    // and the other way round: a buffer bigger than the chunk is not filled from the next one,
    // because that would mean blocking for data the caller does not need.
    #[test]
    fn a_read_stops_at_the_end_of_a_chunk() {
        let (tx, rx) = channel();
        let mut inbox = Inbox::new(rx);
        tx.send(b"ab".to_vec()).unwrap();
        tx.send(b"cd".to_vec()).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(inbox.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"ab");
        assert_eq!(inbox.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"cd");
    }

    #[test]
    fn a_closed_session_reads_as_end_of_stream() {
        let (tx, rx) = channel();
        let mut inbox = Inbox::new(rx);
        tx.send(b"ab".to_vec()).unwrap();
        drop(tx);
        let mut buf = [0u8; 8];
        assert_eq!(inbox.read(&mut buf).unwrap(), 2);
        // ... and stays there, however often it is asked
        assert_eq!(inbox.read(&mut buf).unwrap(), 0);
        assert_eq!(inbox.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn an_empty_buffer_reads_nothing_and_keeps_the_data() {
        let (tx, rx) = channel();
        let mut inbox = Inbox::new(rx);
        tx.send(b"ab".to_vec()).unwrap();
        assert_eq!(inbox.read(&mut []).unwrap(), 0);
        let mut buf = [0u8; 8];
        assert_eq!(inbox.read(&mut buf).unwrap(), 2);
    }

    // an empty chunk must never reach the inbox: it would read back as end of stream
    #[test]
    fn an_empty_data_message_is_dropped_rather_than_forwarded() {
        let (tx, rx) = channel();
        assert!(matches!(step(ChannelMsg::Data { data: Vec::new().into() }, Some(&tx)), Step::Continue));
        assert!(matches!(step(ChannelMsg::Data { data: b"xy".to_vec().into() }, Some(&tx)), Step::Continue));
        assert_eq!(rx.recv().unwrap(), b"xy");
    }

    #[test]
    fn the_channel_messages_that_end_the_stream() {
        let (tx, _rx) = channel();
        // the status can come after the end of the data, which must not end the session therefore
        assert!(matches!(step(ChannelMsg::Eof, Some(&tx)), Step::Eof));
        assert!(matches!(step(ChannelMsg::ExitStatus { exit_status: 1 }, None), Step::Exited(1)));
        assert!(matches!(step(ChannelMsg::Close, None), Step::Done));
        assert!(matches!(step(ChannelMsg::Success, Some(&tx)), Step::Started));
        assert!(matches!(step(ChannelMsg::Failure, Some(&tx)), Step::Refused));
    }

    // a reader that has gone away ends the session rather than filling memory
    #[test]
    fn a_dropped_reader_ends_the_stream() {
        let (tx, rx) = channel();
        drop(rx);
        assert!(matches!(step(ChannelMsg::Data { data: b"xy".to_vec().into() }, Some(&tx)), Step::Done));
    }

    // a stream with nothing behind it, and the ends of it that the ssh thread has
    fn stream() -> (SshStream, UnboundedReceiver<Request>, Sender<Vec<u8>>, watch::Receiver<()>) {
        let (out, out_rx) = unbounded_channel();
        let (in_tx, in_rx) = channel();
        let (kill, killed) = watch::channel(());
        let inbox = Arc::new(Mutex::new(Inbox::new(in_rx)));
        (SshStream { out, inbox, end: Default::default(), kill }, out_rx, in_tx, killed)
    }

    #[test]
    fn a_write_to_a_dead_session_is_a_broken_pipe() {
        let (mut stream, out_rx, _in_tx, _killed) = stream();
        drop(out_rx);
        let e = stream.write(b"hello").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_write_waits_for_the_ssh_side() {
        let (mut stream, mut out_rx, _in_tx, _killed) = stream();
        let writer = thread::spawn(move || {
            let Some(Request::Write(bytes, ack)) = out_rx.blocking_recv() else { panic!("no write") };
            assert_eq!(bytes, b"hello");
            ack.send(Ok(())).unwrap();
            // nothing acknowledges the second write, so it must not report success
            assert!(matches!(out_rx.blocking_recv(), Some(Request::Write(..))));
        });
        assert_eq!(stream.write(b"hello").unwrap(), 5);
        assert_eq!(stream.write(b"again").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        writer.join().unwrap();
    }

    #[test]
    fn the_status_tells_a_lost_connection_from_a_failed_command() {
        let (stream, _out_rx, _in_tx, _killed) = stream();
        for (code, remote_failure) in [(0, false), (1, true), (127, true), (LOST, false)] {
            stream.end.set(exit_status(code));
            let status = stream.exit_status().unwrap();
            assert_eq!(status.code(), Some(code as i32));
            assert_eq!(status.success(), code == 0);
            assert_eq!(stream.is_remote_failure(status), remote_failure, "{code}");
        }
    }

    // `--timeout` leaves a connection attempt behind, and nobody to end the session if it succeeds
    #[test]
    fn the_session_ends_with_the_last_stream() {
        let (stream, _out_rx, _in_tx, killed) = stream();
        let clone = stream.try_clone().unwrap();
        drop(stream);
        assert!(killed.has_changed().is_ok());
        drop(clone);
        assert!(killed.has_changed().is_err());
    }

    #[test]
    fn a_stuck_session_is_finished_and_then_killed() {
        let (stream, mut out_rx, _in_tx, killed) = stream();
        stream.finish();
        assert!(matches!(out_rx.try_recv(), Ok(Request::Finish)));
        assert!(killed.has_changed().unwrap());
    }
}

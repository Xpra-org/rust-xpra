extern crate alloc;

use std::env;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process;
use std::sync::Arc;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};
use log::{debug, error, info, warn, LevelFilter};
use softbuffer::Context;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy, OwnedDisplayHandle};
use winit::window::WindowId;
use xpra::CLIENT_VERSION;
use xpra::exit_codes::ExitCode;
use xpra::net::connection::Connection;
use xpra::net::packet::Packet;
use xpra::net::ssh::SshPrompt;
use xpra::net::uri::{host_only, parse_target, Scheme, Target};
use xpra::net::{ssh, tls, websocket};

mod client;
use client::ask;
use client::client::{client_packet, XpraClient};
use client::connect_dialog::{ConnectAction, ConnectDetails, ConnectDialog};
use client::link::Limits;
use client::mmap::MmapArea;
use client::remote_logging::{self, LogSink};
use client::signals;
#[cfg(windows)]
use client::tray::{self, Tray};


// `-v` / `-vv` raise the log level. This is read straight from `argv` because the logger has to
// exist before anything else can report a failure, which is earlier than `parse_args` runs; that
// function accepts both spellings too, so a typo is still an error rather than a hostname.
fn verbosity<I: IntoIterator<Item = S>, S: AsRef<str>>(args: I, default: LevelFilter) -> LevelFilter {
    args.into_iter().fold(default, |level, arg| match arg.as_ref() {
        "-v" => level.max(LevelFilter::Debug),
        "-vv" => LevelFilter::Trace,
        _ => level,
    })
}

fn main() {
    let level = verbosity(env::args().skip(1), if cfg!(debug_assertions) {
        LevelFilter::Debug
    }
    else {
        LevelFilter::Info
    });
    // installs the global logger; the sink stays empty until the server confirms it accepts our
    // logs, at which point info-and-above records are also forwarded (see client::remote_logging).
    let log_sink = remote_logging::init(level);

    process::exit(run(log_sink).value());
}


// The body of `--help`, minus the usage line, which needs the program name. Kept in step with the
// man page (packaging/rust-xpra.1), which is the long form of the same thing.
const HELP: &str = "\
Xpra client: connects to an xpra server and shows the windows of the applications
running there on the local desktop.

With no TARGET at all, a dialog asks for the connection details.

Targets:
  HOST:PORT                           plain tcp, the same as tcp://HOST:PORT/
  tcp://HOST:PORT/                    plain tcp
  ssl://HOST:PORT/                    tcp with TLS
  ws://HOST[:PORT]/                   websocket over http (port 80 by default)
  wss://HOST[:PORT]/                  websocket over https (port 443 by default)
  ssh://[USER@]HOST[:PORT]/[DISPLAY]  tunnel through ssh (port 22 by default, see
                                      --remote-xpra and --ssh)
  socket:///ABSOLUTE/PATH             Unix-domain socket (Unix only)
  /ABSOLUTE/PATH                      shorthand for socket:///ABSOLUTE/PATH (Unix only)

ssl:// and wss:// verify the server's certificate chain and hostname against the
system trust store, or against the certificate given with --verify-tls.

Options:
  -h, --help                          show this help and exit
      --version                       show the version and exit
  -v, -vv                             log debug, or trace, instead of just info
      --verify-tls=PATH               verify an ssl:// or wss:// server against the
                                      certificates in this file, not the system's
      --verify-tls=false              verify neither its certificate nor its hostname
      --remote-xpra=PATH              the xpra to run on the remote host of an ssh://
                                      target, when it is not on the login shell's PATH
      --ssh=COMMAND                   the ssh to run for an ssh:// target, with its own
                                      options, e.g. a ProxyCommand. Each option is a word
                                      of its own; one with spaces goes in quotes (below)
      --timeout=SECONDS               give up on a server that has not answered in this
                                      time, connecting included, and on a session that
                                      has gone quiet for as long (60 by default, with no
                                      limit of our own on connecting)
      --reconnect=yes                 when the connection is lost, connect again with the
                                      same arguments, for about 10 minutes. Not when the
                                      server ends the session (no by default)
      --disconnect=TARGET             have the client running with this TARGET disconnect,
                                      and wait for it to end (MS Windows only)

Example, on MS Windows, of an ssh with several options and spaces in the paths:
  --ssh=\"'C:\\Program Files\\X\\ssh.exe' -oBatchMode=yes '-oProxyCommand=\\\"C:\\Program Files\\X\\relay.exe\\\" %h %p'\"

Environment:
  XPRA_PASSWORD     the session password, used to answer the server's authentication
                    challenge without prompting
  PINENTRY_PROGRAM  the pinentry binary to prompt with, when there is no XPRA_PASSWORD
  XPRA_MMAP         'no' to switch off shared memory picture transfers, or the path of
                    the backing file to use for them (Linux only, on by default)
  XPRA_MMAP_DIR     the directory to create the shared memory file in (the temporary
                    directory by default)
  XPRA_MMAP_SIZE    the size of the shared memory area, with an optional K/M/G suffix
                    (128M by default, 64M minimum)
  XPRA_DESKTOP_SCALING
                    'off' to show one server pixel per screen pixel on a HiDPI display,
                    or a factor to scale windows by (follows the display by default)
  NO_COLOR          never colour the log output

Environment, ssh:// only, and only in a build with the native ssh transport
(--features ssh-native, which needs no 'ssh' binary and takes no --ssh):
  XPRA_SSH_PASSWORD the ssh password or key passphrase, used without prompting
  XPRA_SSH_KEY      the private key to authenticate with, instead of the ones
                    under ~/.ssh
  XPRA_SSH_KNOWN_HOSTS
                    the known_hosts file to check the server against, instead
                    of ~/.ssh/known_hosts
  XPRA_SSH_ACCEPT_NEW_HOST
                    'yes' to accept an unknown host key and record it, 'no' to
                    refuse it, both without asking. A key that changed is always
                    refused

See rust-xpra(1), or https://github.com/Xpra-org/rust-xpra, for the full documentation.
";

// The name to show in the usage message: the distribution packages install the binary as
// `rust-xpra` (see packaging/README.md) while cargo builds an `xpra`, so take it from argv[0].
fn program_name(args: &[String]) -> &str {
    args.first()
        .and_then(|arg0| Path::new(arg0).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("xpra")
}

// Everything the command line can say, once `--help` and `--version` have had their turn.
#[derive(Default)]
struct Options {
    // the target as the user typed it; `None` means the connection dialog collects one instead.
    target: Option<String>,
    // `--verify-tls=PATH` or `=false`: what the certificate and hostname of an `ssl://`/`wss://`
    // server are verified against. The system trust store by default - see net::tls.
    verify_tls: tls::Verify,
    // `--remote-xpra=PATH`: the xpra to run on the far end of an `ssh://` target, for a server
    // that is not on the remote login shell's PATH; `--ssh=COMMAND`: the ssh to run, with its
    // own options - see net::ssh.
    ssh: ssh::Settings,
    // `--timeout=SECONDS`: see `connect_within` and client::link::Limits.
    timeout: Option<Duration>,
    // `--reconnect=yes`: make another connection when one is lost.
    reconnect: bool,
    // `--disconnect=TARGET`: don't connect to anything, end the client that is connected there.
    disconnect: Option<Target>,
}

// Options and the target may come in either order, and there is at most one target. Unlike the
// rest of the command line this is strict about spelling: an unrecognized `-...` argument is an
// error rather than something to connect to, so a mistyped option can never be read as a hostname.
fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    for arg in args.iter().skip(1) {
        match arg.as_str() {
            // dealt with before this runs, but they are still valid arguments:
            "-h" | "--help" | "--version" | "-v" | "-vv" => {}
            _ if arg.starts_with("--verify-tls=") => {
                options.verify_tls = tls::Verify::parse(&arg["--verify-tls=".len()..])
                    .map_err(|e| format!("--verify-tls: {e}"))?;
            }
            _ if arg.starts_with("--remote-xpra=") => {
                let path = arg["--remote-xpra=".len()..].to_string();
                if path.is_empty() {
                    return Err("--remote-xpra needs the path of the remote xpra".to_string());
                }
                options.ssh.remote_xpra = Some(path);
            }
            _ if arg.starts_with("--ssh=") => {
                let command = ssh::split_command(&arg["--ssh=".len()..]).map_err(|e| format!("--ssh: {e}"))?;
                options.ssh.command = Some(command);
            }
            _ if arg.starts_with("--timeout=") => {
                let seconds = &arg["--timeout=".len()..];
                match seconds.parse::<u32>() {
                    Ok(seconds) if seconds > 0 => options.timeout = Some(Duration::from_secs(seconds.into())),
                    _ => return Err(format!("--timeout takes a number of seconds, not {seconds:?}")),
                }
            }
            "--reconnect=yes" => options.reconnect = true,
            "--reconnect=no" => options.reconnect = false,
            _ if arg.starts_with("--disconnect=") => {
                let target = parse_target(&arg["--disconnect=".len()..]).map_err(|e| format!("--disconnect: {e}"))?;
                options.disconnect = Some(target);
            }
            _ if arg.starts_with('-') => return Err(format!("unrecognized option {:?}", arg)),
            _ => match &options.target {
                Some(first) => return Err(format!("more than one target: {:?} and {:?}", first, arg)),
                None => options.target = Some(arg.clone()),
            },
        }
    }
    Ok(options)
}

fn run(log_sink: LogSink) -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let program = program_name(&args);
    // asking for help wins over anything else on the command line, however invalid the rest is.
    // Printed rather than logged: it is the output the user asked for, not a log record.
    if args.iter().skip(1).any(|arg| arg == "-h" || arg == "--help") {
        println!("usage: {program} [OPTIONS] [TARGET]");
        print!("\n{HELP}");
        return ExitCode::Ok;
    }
    // this client's own version, also sent in the hello packet.
    if args.iter().skip(1).any(|arg| arg == "--version") {
        println!("{program} {CLIENT_VERSION}");
        return ExitCode::Ok;
    }
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(message) => {
            error!("{}", message);
            error!("usage: {program} [OPTIONS] [TARGET]");
            error!("try '{program} --help' for more information");
            return ExitCode::ArgumentMismatch;
        }
    };
    if let Some(target) = &options.disconnect {
        return disconnect(target);
    }
    let verify_tls = options.verify_tls.clone();
    let ssh_settings = options.ssh.clone();
    // with a target on the command line we connect before doing anything else, so that a bad
    // address is reported (and exited on) without ever opening a window. With no argument, the
    // connection dialog collects one instead - see AppState below.
    let mut since = Instant::now();
    let session = match &options.target {
        Some(target_str) => {
            let target = match parse_target(target_str) {
                Ok(target) => target,
                Err(message) => {
                    error!("{}", message);
                    error!("try '{program} --help' for more information");
                    return ExitCode::ArgumentMismatch;
                }
            };
            let prompt = ask::prompts(None);
            match connect_within(options.timeout, target, verify_tls.clone(), ssh_settings.clone(), &prompt) {
                Ok(connection) => {
                    since += prompt.waited();
                    Some((connection, target_str.clone()))
                }
                Err((exit_code, message)) => {
                    error!("{}", message);
                    return exit_code;
                }
            }
        }
        None => None,
    };

    let event_loop = match EventLoop::<Packet>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            error!("failed to create the event loop: {}", e);
            return ExitCode::InternalError;
        }
    };
    event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);

    // this channel is used for sending 'draw' packets from the UI thread to the decode thread:
    let (decode_tx, decode_rx) = channel::<Packet>();
    let proxy = event_loop.create_proxy();
    // the mmap area, if we can have one: offered to the server in the hello, and read from by the
    // decode thread in place of a decoder for the `mmap` encoding.
    let mmap = MmapArea::create().map(Arc::new);
    XpraClient::start_draw_decode_loop(proxy.clone(), decode_rx, mmap.clone());

    // Ctrl-C (and SIGTERM/SIGHUP on Unix) ends the session the way the tray's "Disconnect" item
    // does, rather than killing the process under a live connection - see client/signals.rs.
    signals::install(proxy.clone());

    let mut app = App::new(proxy, decode_tx, log_sink, mmap, verify_tls, ssh_settings);
    app.reconnect = options.reconnect;
    app.timeout = options.timeout;
    app.since = since;
    if let Some((connection, target)) = session {
        // args[1] as typed, rather than the parsed target: it is what the user will recognise in
        // the system tray's tooltip and menu header (see client/tray.rs).
        app.state = AppState::Session(app.new_client(connection, target, None, None));
    }
    if let Err(e) = event_loop.run_app(&mut app) {
        error!("event loop error: {}", e);
        return ExitCode::InternalError;
    }
    let exit_code = app.exit_code();
    if let AppState::Session(client) = app.state {
        client.close();
    }
    exit_code
}

#[cfg(windows)]
fn disconnect(target: &Target) -> ExitCode {
    match tray::disconnect(target) {
        Ok(0) => error!("no client is running with that target"),
        Ok(_) => return ExitCode::Ok,
        Err(message) => error!("{message}"),
    }
    ExitCode::Failure
}

#[cfg(not(windows))]
fn disconnect(_target: &Target) -> ExitCode {
    error!("--disconnect is only for MS Windows: send the client a SIGTERM instead");
    ExitCode::ArgumentMismatch
}


// The `ApplicationHandler` for the whole process. winit allows a single event loop per process, so
// the connection dialog cannot run its own before the client's: both are states of this one
// handler, which starts in `Prompt` when there was no target on the command line and switches to
// `Session` once a connection is up. Everything it does beyond that is delegation to XpraClient -
// which implements `ApplicationHandler` itself, and must keep having every callback it implements
// forwarded here.
struct App {
    state: AppState,
    // the softbuffer context, created for the dialog and handed over to the client with the rest of
    // its window state; `None` once the session owns it (or until `resumed` runs).
    context: Option<Context<OwnedDisplayHandle>>,
    proxy: EventLoopProxy<Packet>,
    decode_sender: Sender<Packet>,
    log_sink: LogSink,
    // the shared memory area for mmap picture transfers (client/mmap.rs), created once for the
    // process and shared with the decode thread. It depends on nothing but its own size, so it is
    // ready before we know whether the target came from the command line or from the dialog.
    mmap: Option<Arc<MmapArea>>,
    // `--verify-tls`, applied to whatever the dialog ends up connecting to (the option is given
    // before the protocol is picked, so `connect` is what rejects it on a non-TLS target).
    verify_tls: tls::Verify,
    // `--remote-xpra` and `--ssh`, the same way: the dialog can pick `ssh`, and `connect` rejects
    // them on a target that is not one.
    ssh_settings: ssh::Settings,
    // the connection attempt started from the dialog: what the user asked for, what the user is
    // being asked, and the channel the worker thread hands the outcome back on (see start_connect /
    // finish_connect).
    pending: Option<(ConnectDetails, SshPrompt)>,
    connect_rx: Option<Receiver<Result<Connection, (ExitCode, String)>>>,
    // `--timeout`, and when the last connection attempt began
    timeout: Option<Duration>,
    since: Instant,
    // `--reconnect`, and what outlives the client whose connection was lost while there is none:
    // which attempt this is, the name of the session and the tray icon.
    reconnect: bool,
    retry: Option<(u32, String)>,
    #[cfg(windows)]
    tray: Option<Tray>,
    // set when the dialog is cancelled or cannot be shown; the session's own exit code wins.
    exit_code: Option<ExitCode>,
}

enum AppState {
    // no target on the command line: the dialog collects one. `None` until `resumed` creates the
    // window, which needs the `ActiveEventLoop` we only get there.
    Prompt(Option<ConnectDialog>),
    Session(XpraClient),
}

// A client-side packet type (like "draw-decoded" or "send-ping"): the connect worker thread posts
// it to tell the UI thread that its result is waiting on the channel.
const CONNECT_RESULT: &str = "connect-result";

// `--reconnect`: 1, 2, 4, 8, 16 and then 30 seconds apart, which makes some 10 minutes. Attempts
// are counted, rather than the time, so that a laptop that was asleep still gets them all.
const MAX_ATTEMPTS: u32 = 24;

fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1 << (attempt - 1).min(5)).min(Duration::from_secs(30))
}

impl App {
    fn new(proxy: EventLoopProxy<Packet>, decode_sender: Sender<Packet>, log_sink: LogSink,
           mmap: Option<Arc<MmapArea>>, verify_tls: tls::Verify, ssh_settings: ssh::Settings) -> Self {
        App {
            state: AppState::Prompt(None),
            context: None,
            proxy,
            decode_sender,
            log_sink,
            mmap,
            verify_tls,
            ssh_settings,
            pending: None,
            connect_rx: None,
            timeout: None,
            since: Instant::now(),
            reconnect: false,
            retry: None,
            #[cfg(windows)]
            tray: None,
            exit_code: None,
        }
    }

    fn new_client(
        &self,
        connection: Connection,
        target: String,
        username: Option<String>,
        password: Option<String>,
    ) -> XpraClient {
        let mut client = XpraClient::new(
            connection,
            self.proxy.clone(),
            self.decode_sender.clone(),
            self.log_sink.clone(),
            target,
            // its file is gone once a server has had it, so it cannot be offered to another one
            self.mmap.clone().filter(|_| self.retry.is_none()),
        );
        client.username = username;
        client.password = password;
        client.reconnect = self.reconnect;
        if let Some(limit) = self.timeout {
            client.limits = Limits::within(limit);
            client.since = self.since;
        }
        client
    }

    fn dialog(&mut self) -> Option<&mut ConnectDialog> {
        match &mut self.state {
            AppState::Prompt(dialog) => dialog.as_mut(),
            AppState::Session(_) => None,
        }
    }

    fn quit(&mut self, event_loop: &ActiveEventLoop, exit_code: ExitCode) {
        if self.exit_code.is_none() {
            self.exit_code = Some(exit_code);
        }
        event_loop.exit();
    }

    // whatever ended the session: a server `disconnect`, a lost connection, a clean exit - or, if
    // we never got that far, whatever ended the dialog.
    fn exit_code(&self) -> ExitCode {
        match &self.state {
            AppState::Session(client) => client.exit_code,
            AppState::Prompt(_) => None,
        }
        .or(self.exit_code)
        .unwrap_or(ExitCode::Ok)
    }

    fn show_dialog(&mut self, event_loop: &ActiveEventLoop) {
        let context = match Context::new(event_loop.owned_display_handle()) {
            Ok(context) => context,
            Err(e) => {
                error!("failed to create the softbuffer context: {:?}", e);
                self.quit(event_loop, ExitCode::InternalError);
                return;
            }
        };
        match ConnectDialog::new(event_loop, &context) {
            Ok(dialog) => {
                self.context = Some(context);
                self.state = AppState::Prompt(Some(dialog));
            }
            Err(e) => {
                error!("{e}");
                self.quit(event_loop, ExitCode::InternalError);
            }
        }
    }

    fn handle_dialog_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        let Some(dialog) = self.dialog() else {
            return;
        };
        if dialog.window.id() != window_id {
            return;
        }
        let action = match event {
            // the dialog re-reads its size and the display's scale factor on every draw, so a
            // resize or a move to a differently-scaled monitor only needs one:
            WindowEvent::RedrawRequested
            | WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. } => {
                dialog.draw();
                return;
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                dialog.set_modifiers(modifiers.state());
                return;
            }
            WindowEvent::CursorMoved { position, .. } => {
                dialog.set_pointer(position);
                return;
            }
            WindowEvent::MouseInput { state, button, .. } => dialog.handle_mouse(state, button),
            // winit synthesizes a press for every key already held when a window takes focus, and
            // starting the client from a shell routinely leaves one down: typing those would put a
            // stray character in the focused field.
            WindowEvent::KeyboardInput { is_synthetic: true, .. } => return,
            WindowEvent::KeyboardInput { event: key_event, .. } => dialog.handle_key(&key_event),
            WindowEvent::CloseRequested => ConnectAction::Cancel,
            _ => return,
        };
        match action {
            ConnectAction::None => {}
            ConnectAction::Cancel => {
                info!("connection cancelled");
                self.quit(event_loop, ExitCode::Ok);
            }
            ConnectAction::Connect(details) => self.start_connect(details, Duration::ZERO),
        }
    }

    // Connect on a worker thread: `connect` blocks (a dropped SYN takes tens of seconds to time
    // out, and ssh may be waiting on a host-key confirmation), and the UI thread must keep drawing
    // the dialog. The outcome comes back the way the pinentry and decode threads report theirs -
    // over a channel, with a synthesized client-side packet to wake the UI thread up.
    fn start_connect(&mut self, details: ConnectDetails, delay: Duration) {
        let target = match parse_target(&details.uri) {
            Ok(target) => target,
            Err(message) => {
                if let Some(dialog) = self.dialog() {
                    dialog.set_error(message);
                }
                return;
            }
        };
        info!("connecting to {}", details.uri);
        if let Some(dialog) = self.dialog() {
            dialog.set_connecting(&details.uri);
        }
        let (tx, rx) = channel();
        self.connect_rx = Some(rx);
        // the password in the dialog is also the answer to what ssh asks for
        let prompt = ask::prompts(details.password.clone());
        self.pending = Some((details, prompt.clone()));
        let proxy = self.proxy.clone();
        let verify_tls = self.verify_tls.clone();
        let ssh_settings = self.ssh_settings.clone();
        let timeout = self.timeout;
        self.since = Instant::now() + delay;
        thread::Builder::new().name("connect".to_string()).spawn(move || {
            thread::sleep(delay);
            let _ = tx.send(connect_within(timeout, target, verify_tls, ssh_settings, &prompt));
            let _ = proxy.send_event(client_packet(CONNECT_RESULT, ""));
        }).unwrap();
    }

    fn finish_connect(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(rx), Some((details, prompt))) = (self.connect_rx.take(), self.pending.take()) else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(connection)) => {
                self.since += prompt.waited();
                self.start_session(event_loop, connection, details);
            }
            Ok(Err((_exit_code, message))) if self.retry.is_some() => {
                warn!("{message}");
                let (attempt, session_name) = self.retry.take().unwrap_or_default();
                self.connect_again(event_loop, attempt + 1, session_name, details);
            }
            Ok(Err((_exit_code, message))) => {
                // unlike the command-line path this is not fatal: report it in the dialog and let
                // the user correct the details and try again.
                error!("{message}");
                if let Some(dialog) = self.dialog() {
                    dialog.set_error(message);
                }
            }
            Err(e) => error!("no connection result: {e}"),
        }
    }

    fn start_session(&mut self, event_loop: &ActiveEventLoop, connection: Connection, details: ConnectDetails) {
        let mut client = self.new_client(connection, details.uri, details.username, details.password);
        // hand over the dialog's softbuffer context rather than making a second one; dropping the
        // dialog below closes its window.
        client.softbuffer_ctx = self.context.take();
        if let Some((attempt, session_name)) = self.retry.take() {
            client.attempt = attempt;
            client.session_name = session_name;
            #[cfg(windows)]
            { client.tray = self.tray.take(); }
        }
        self.state = AppState::Session(client);
        // winit only calls `resumed` once, at startup - by which time we were still showing the
        // dialog - so the client's own startup (read loop, hello, system tray) happens here.
        if let AppState::Session(client) = &mut self.state {
            client.resumed(event_loop);
        }
    }

    // `--reconnect`: the client has lost its connection. Its windows close, and the server sends
    // them again to the next one; what is kept is the tray icon, the only sign of it meanwhile.
    fn replace_client(&mut self, event_loop: &ActiveEventLoop) {
        let AppState::Session(mut client) = std::mem::replace(&mut self.state, AppState::Prompt(None)) else {
            return;
        };
        client.hang_up();
        self.context = client.softbuffer_ctx.take();
        #[cfg(windows)]
        { self.tray = client.tray.take(); }
        let details = ConnectDetails {
            uri: client.target.clone(),
            username: client.username.take(),
            password: client.password.take(),
        };
        // the attempts start over with every session that was up
        let attempt = if client.startup_complete { 1 } else { client.attempt + 1 };
        self.connect_again(event_loop, attempt, client.session_name.clone(), details);
    }

    fn connect_again(&mut self, event_loop: &ActiveEventLoop, attempt: u32, session_name: String,
                     details: ConnectDetails) {
        if attempt > MAX_ATTEMPTS {
            error!("giving up on reconnecting");
            self.quit(event_loop, ExitCode::ConnectionLost);
            return;
        }
        let delay = retry_delay(attempt);
        info!("reconnecting in {} seconds, attempt {attempt} of {MAX_ATTEMPTS}", delay.as_secs());
        #[cfg(windows)]
        if let Some(tray) = &mut self.tray {
            tray.set_label(&tray::label(&session_name, &details.uri, "reconnecting"));
        }
        self.retry = Some((attempt, session_name));
        self.start_connect(details, delay);
    }
}


impl ApplicationHandler<Packet> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        match &mut self.state {
            AppState::Session(client) => client.resumed(event_loop),
            AppState::Prompt(Some(_)) => {}
            AppState::Prompt(None) => self.show_dialog(event_loop),
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, packet: Packet) {
        if let AppState::Session(client) = &mut self.state {
            client.user_event(event_loop, packet);
            if client.lost {
                self.replace_client(event_loop);
            }
            return;
        }
        // nothing generates packets before there is a session, bar the connect worker and the
        // interrupt handler - which has no session to say goodbye to, so it just ends the dialog.
        // Between two connections there is the tray icon as well:
        if packet.len() > 0 && packet.get_str(0) == CONNECT_RESULT {
            self.finish_connect(event_loop);
        } else if packet.len() > 0 && packet.get_str(0) == signals::INTERRUPT {
            info!("caught {}", packet.get_str(1));
            self.quit(event_loop, ExitCode::Ok);
        } else if packet.len() > 0 && packet.get_str(0) == "tray-exit" {
            info!("asked to disconnect");
            self.quit(event_loop, ExitCode::Ok);
        } else {
            debug!("ignoring {:?} received before the session started", packet);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if let AppState::Session(client) = &mut self.state {
            client.window_event(event_loop, window_id, event);
            return;
        }
        self.handle_dialog_event(event_loop, window_id, event);
    }
}


// Resolving the name and connecting are reported apart: the first points at DNS (or a typo), the
// second at a firewall, a proxy or a server that is not running.
fn tcp_connect(address: &str) -> Result<TcpStream, String> {
    let addresses: Vec<SocketAddr> = address.to_socket_addrs()
        .map_err(|e| format!("failed to resolve {address:?}: {e}"))?
        .collect();
    debug!("{address:?} resolves to {addresses:?}");
    let stream = TcpStream::connect(&addresses[..])
        .map_err(|e| format!("failed to connect to {address:?} {addresses:?}: {e}"))?;
    debug!("connected to {address:?}");
    Ok(stream)
}

// `connect`, but for no longer than `--timeout`. It gets a thread of its own, that is left behind
// when the time is up: nothing can interrupt a name lookup, and this way there is one limit for
// that, the tcp connection and the tls and websocket handshakes together. If it does get through
// later, nobody is there to receive the connection, which closes it. The time the user takes to
// answer what ssh asks does not count.
fn connect_within(limit: Option<Duration>, target: Target, verify_tls: tls::Verify, ssh_settings: ssh::Settings,
                  prompt: &SshPrompt) -> Result<Connection, (ExitCode, String)> {
    let Some(limit) = limit else {
        return connect(&target, &verify_tls, &ssh_settings, prompt);
    };
    let address = target.address.clone();
    let start = Instant::now();
    let (tx, rx) = channel();
    let ssh_prompt = prompt.clone();
    thread::spawn(move || {
        let _ = tx.send(connect(&target, &verify_tls, &ssh_settings, &ssh_prompt));
    });
    while let Some(left) = (limit + prompt.waited()).checked_sub(start.elapsed()) {
        // not less than a moment, or a question that is asked at the last one has this spinning
        match rx.recv_timeout(left.max(Duration::from_millis(50))) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Err((ExitCode::ConnectionFailed, format!("failed to connect to {address:?} in {} seconds", limit.as_secs())))
}

// Failures here mean we never had a session at all, so they map to the "failed to connect"
// family of exit codes rather than `ConnectionLost`.
fn connect(target: &Target, verify_tls: &tls::Verify, ssh_settings: &ssh::Settings, prompt: &SshPrompt)
           -> Result<Connection, (ExitCode, String)> {
    // there is nothing to skip verifying on a connection that has no certificate: say so rather
    // than let the option pass unnoticed. The dialog reports this the same way it reports a bad
    // host, since the protocol is only picked once the flag has already been given.
    if !matches!(verify_tls, tls::Verify::System) && !matches!(target.scheme, Scheme::Tls | Scheme::WebSocketTls) {
        return Err((ExitCode::ArgumentMismatch,
                    "--verify-tls only applies to ssl:// and wss:// connections".to_string()));
    }
    // likewise: only the ssh transport runs ssh, or anything on the remote host.
    if ssh_settings.is_set() && target.scheme != Scheme::Ssh {
        let option = if ssh_settings.command.is_some() { "--ssh" } else { "--remote-xpra" };
        return Err((ExitCode::ArgumentMismatch, format!("{option} only applies to ssh:// connections")));
    }
    let tcp_connect = || tcp_connect(&target.address).map_err(|e| (ExitCode::ConnectionFailed, e));
    let tls_connect = |stream| {
        let host = host_only(&target.address);
        tls::connect(stream, host, verify_tls).inspect(|_| debug!("tls handshake with {host:?} done")).map_err(|e| {
            // a private CA or a self-signed certificate is the likely cause on an xpra server, so
            // point at the option that trusts one.
            let hint = match verify_tls {
                tls::Verify::System => " (--verify-tls=PATH trusts the certificate in a file)",
                _ => "",
            };
            (ExitCode::SslFailure, format!("tls handshake with {host:?} failed: {e}{hint}"))
        })
    };
    // the websocket handshake is generic over the underlying stream (tcp or tls), so it can't
    // be wrapped in a closure the way the other two are:
    let ws_error = |e| (ExitCode::ConnectionFailed, format!("websocket handshake failed: {}", e));
    match target.scheme {
        Scheme::Tcp => Ok(Connection::Tcp(tcp_connect()?)),
        Scheme::Tls => Ok(Connection::Tls(tls_connect(tcp_connect()?)?)),
        Scheme::WebSocket => {
            let ws = websocket::connect(tcp_connect()?, target.http_host(), &target.path).map_err(ws_error)?;
            Ok(Connection::WebSocket(ws))
        }
        Scheme::WebSocketTls => {
            let tls_stream = tls_connect(tcp_connect()?)?;
            let ws = websocket::connect(tls_stream, target.http_host(), &target.path).map_err(ws_error)?;
            Ok(Connection::WebSocketTls(ws))
        }
        Scheme::Ssh => {
            let ssh_stream = ssh::connect(&target.address, target.username.as_deref(), &target.path,
                                          ssh_settings, prompt)
                .map_err(|e| (ExitCode::SshFailure, format!("ssh connection failed: {}", e)))?;
            Ok(Connection::Ssh(ssh_stream))
        }
        Scheme::Socket => {
            #[cfg(unix)]
            {
                let stream = UnixStream::connect(&target.address).map_err(|e| {
                    (ExitCode::ConnectionFailed,
                     format!("failed to connect to Unix-domain socket {:?}: {}", target.address, e))
                })?;
                Ok(Connection::Socket(stream))
            }
            #[cfg(not(unix))]
            {
                Err((ExitCode::ConnectionFailed,
                     "Unix-domain socket connections are not supported on this platform".to_string()))
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::{Read, Write};

    #[cfg(unix)]
    use std::os::unix::net::UnixListener;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicU64, Ordering};

    fn parse(args: &[&str]) -> Result<Options, String> {
        let argv: Vec<String> = std::iter::once("xpra")
            .chain(args.iter().copied())
            .map(String::from)
            .collect();
        parse_args(&argv)
    }

    #[test]
    fn options_and_target_come_in_either_order() {
        for args in [
            ["--verify-tls=false", "ssl://example.com:10000/"],
            ["ssl://example.com:10000/", "--verify-tls=false"],
        ] {
            let options = parse(&args).unwrap();
            assert_eq!(options.target.as_deref(), Some("ssl://example.com:10000/"));
            assert!(matches!(options.verify_tls, tls::Verify::Off));
        }
    }

    #[test]
    fn no_arguments_means_the_dialog_and_verified_certificates() {
        let options = parse(&[]).unwrap();
        assert_eq!(options.target, None);
        assert!(matches!(options.verify_tls, tls::Verify::System));
    }

    #[test]
    fn a_target_alone_verifies_certificates() {
        let options = parse(&["wss://example.com:10000/"]).unwrap();
        assert!(matches!(options.verify_tls, tls::Verify::System));
    }

    // a mistyped option must never be taken for a hostname to connect to:
    #[test]
    fn misspelled_options_are_rejected() {
        assert!(parse(&["-verify-tls=false"]).is_err());
        assert!(parse(&["--verify_tls=false"]).is_err());
        assert!(parse(&["--verify-tls"]).is_err());
        assert!(parse(&["--verify-tls=no/such/file.pem"]).is_err());
        assert!(parse(&["--insecure"]).is_err());
        assert!(parse(&["tcp://example.com:10000/", "-verify-tls=false"]).is_err());
    }

    #[test]
    fn only_one_target_is_accepted() {
        assert!(parse(&["tcp://a:10000/", "tcp://b:10000/"]).is_err());
    }

    #[test]
    fn the_remote_xpra_path_is_taken_from_the_command_line() {
        let options = parse(&["--remote-xpra=/red/ssd/appl/xpra/bin/xpra", "ssh://server/100"]).unwrap();
        assert_eq!(options.ssh.remote_xpra.as_deref(), Some("/red/ssd/appl/xpra/bin/xpra"));
        assert_eq!(options.target.as_deref(), Some("ssh://server/100"));
    }

    #[test]
    fn without_the_option_the_remote_name_is_resolved_on_path() {
        assert_eq!(parse(&["ssh://server/100"]).unwrap().ssh, ssh::Settings::default());
    }

    // a path is the whole point of the option, so an empty one is a mistake, not a default:
    #[test]
    fn an_empty_or_misspelled_remote_xpra_is_rejected() {
        assert!(parse(&["--remote-xpra="]).is_err());
        assert!(parse(&["--remote-xpra"]).is_err());
        assert!(parse(&["--remote_xpra=/opt/xpra/bin/xpra"]).is_err());
    }

    #[test]
    fn verify_tls_is_rejected_for_socket_targets() {
        let target = parse_target("socket:///tmp/xpra-test.sock").unwrap();
        let error = match connect(&target, &tls::Verify::Off, &ssh::Settings::default(), &SshPrompt::none()) {
            Ok(_) => panic!("socket target unexpectedly accepted --verify-tls"),
            Err(error) => error,
        };
        assert_eq!(error.0, ExitCode::ArgumentMismatch);
        assert!(error.1.contains("only applies to ssl:// and wss://"), "{}", error.1);
    }

    // only the ssh transport runs anything remotely, so a path for it is a mistake elsewhere -
    // reported the same way, and before any connection is attempted:
    #[test]
    fn remote_xpra_is_rejected_for_targets_that_run_nothing_remotely() {
        let target = parse_target("tcp://example.com:10000/").unwrap();
        let settings = ssh::Settings { remote_xpra: Some("/opt/xpra/bin/xpra".into()), ..Default::default() };
        let error = match connect(&target, &tls::Verify::System, &settings, &SshPrompt::none()) {
            Ok(_) => panic!("tcp target unexpectedly accepted --remote-xpra"),
            Err(error) => error,
        };
        assert_eq!(error.0, ExitCode::ArgumentMismatch);
        assert!(error.1.contains("only applies to ssh://"), "{}", error.1);
    }

    // what SEE passes over its web tunnel, as the client receives it
    #[cfg(not(feature = "ssh-native"))]
    #[test]
    fn the_ssh_command_is_taken_from_the_command_line_and_split() {
        let options = parse(&["--ssh=ssh '-oProxyCommand=see.exe connect %h %p --url wss://t/tunnel'",
                              "ssh://san@node/2"]).unwrap();
        assert_eq!(options.ssh.command.as_deref(),
                   Some(&["ssh".to_string(), "-oProxyCommand=see.exe connect %h %p --url wss://t/tunnel".to_string()][..]));
        assert_eq!(options.target.as_deref(), Some("ssh://san@node/2"));
    }

    #[test]
    fn an_empty_unterminated_or_misspelled_ssh_command_is_rejected() {
        assert!(parse(&["--ssh="]).is_err());
        assert!(parse(&["--ssh"]).is_err());
        assert!(parse(&["--ssh=ssh 'unterminated"]).is_err());
        assert!(parse(&["--ssh_command=ssh"]).is_err());
    }

    // it would otherwise be ignored, along with the ProxyCommand that is the way to the server
    #[cfg(feature = "ssh-native")]
    #[test]
    fn the_ssh_command_is_rejected_by_a_build_that_runs_none() {
        let error = parse(&["--ssh=ssh -v", "ssh://node/2"]).err().unwrap();
        assert!(error.starts_with("--ssh: this build"), "{error}");
    }

    #[test]
    fn the_ssh_command_is_rejected_for_targets_that_run_no_ssh() {
        let target = parse_target("tcp://example.com:10000/").unwrap();
        let settings = ssh::Settings { command: Some(vec!["ssh".into()]), ..Default::default() };
        let error = match connect(&target, &tls::Verify::System, &settings, &SshPrompt::none()) {
            Ok(_) => panic!("tcp target unexpectedly accepted --ssh"),
            Err(error) => error,
        };
        assert_eq!(error.0, ExitCode::ArgumentMismatch);
        assert!(error.1.starts_with("--ssh only applies to ssh://"), "{}", error.1);
    }

    #[test]
    fn the_timeout_is_a_number_of_seconds() {
        assert_eq!(parse(&["ssh://node/2"]).unwrap().timeout, None);
        assert_eq!(parse(&["--timeout=10", "ssh://node/2"]).unwrap().timeout, Some(Duration::from_secs(10)));
        for bad in ["--timeout", "--timeout=", "--timeout=0", "--timeout=-1", "--timeout=10s"] {
            assert!(parse(&[bad, "ssh://node/2"]).is_err(), "{bad}");
        }
    }

    // a server that accepts the connection, and then never answers the websocket handshake
    #[test]
    fn connecting_ends_when_the_time_is_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = parse_target(&format!("ws://{}/", listener.local_addr().unwrap())).unwrap();
        let start = Instant::now();
        let Err((exit_code, message)) = connect_within(Some(Duration::from_secs(1)), target,
                                                       tls::Verify::System, ssh::Settings::default(),
                                                       &SshPrompt::none()) else {
            panic!("connected to a server that never answered");
        };
        assert_eq!(exit_code, ExitCode::ConnectionFailed);
        assert!(message.ends_with("in 1 seconds"), "{message}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn reconnecting_is_off_unless_asked_for() {
        assert!(!parse(&["ssh://node/2"]).unwrap().reconnect);
        assert!(!parse(&["--reconnect=no", "ssh://node/2"]).unwrap().reconnect);
        assert!(parse(&["--reconnect=yes", "ssh://node/2"]).unwrap().reconnect);
        assert!(parse(&["--reconnect", "ssh://node/2"]).is_err());
        assert!(parse(&["--reconnect=maybe", "ssh://node/2"]).is_err());
    }

    #[test]
    fn reconnecting_is_tried_for_about_ten_minutes() {
        let delays: Vec<u64> = (1..=MAX_ATTEMPTS).map(|attempt| retry_delay(attempt).as_secs()).collect();
        assert_eq!(delays[..7], [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(delays.iter().sum::<u64>(), 601);
    }

    #[test]
    fn disconnect_takes_a_target() {
        let options = parse(&["--disconnect=ssh://user@node/2"]).unwrap();
        assert_eq!(options.disconnect, Some(parse_target("ssh://user@node/2").unwrap()));
        assert!(parse(&["--disconnect="]).is_err());
        assert!(parse(&["--disconnect"]).is_err());
    }

    // --help and --version act before parse_args runs, but must still parse as valid arguments:
    #[test]
    fn help_and_version_are_valid_arguments() {
        assert!(parse(&["-h"]).is_ok());
        assert!(parse(&["--help"]).is_ok());
        assert!(parse(&["--version"]).is_ok());
        assert_eq!(parse(&["--version", "tcp://a:10000/"]).unwrap().target.as_deref(),
                   Some("tcp://a:10000/"));
    }

    #[cfg(unix)]
    #[test]
    fn socket_target_connects_and_supports_bidirectional_io_and_cloning() {
        static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

        let socket_path = std::env::temp_dir().join(format!(
            "rust-xpra-test-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        let listener = UnixListener::bind(&socket_path).unwrap();
        let target = parse_target(socket_path.to_str().unwrap()).unwrap();
        let mut connection = connect(&target, &tls::Verify::System, &ssh::Settings::default(), &SshPrompt::none()).unwrap();
        let (mut server, _) = listener.accept().unwrap();

        connection.write_all(b"client to server").unwrap();
        let mut from_client = [0; 16];
        server.read_exact(&mut from_client).unwrap();
        assert_eq!(&from_client, b"client to server");

        let mut reader = connection.try_clone().unwrap();
        server.write_all(b"server to clone").unwrap();
        let mut from_server = [0; 15];
        reader.read_exact(&mut from_server).unwrap();
        assert_eq!(&from_server, b"server to clone");

        drop(reader);
        drop(connection);
        drop(server);
        drop(listener);
        std::fs::remove_file(socket_path).unwrap();
    }

    #[cfg(not(unix))]
    #[test]
    fn socket_target_reports_platform_support_error() {
        let target = parse_target("socket:///tmp/xpra-test.sock").unwrap();
        let (code, message) = match connect(&target, &tls::Verify::System, &ssh::Settings::default(), &SshPrompt::none()) {
            Ok(_) => panic!("socket target unexpectedly connected on a non-Unix platform"),
            Err(error) => error,
        };
        assert_eq!(code, ExitCode::ConnectionFailed);
        assert!(message.contains("not supported on this platform"), "{message}");
    }
}


#[cfg(test)]
mod verbosity_tests {
    use super::verbosity;
    use log::LevelFilter;

    #[test]
    fn no_flag_keeps_the_default() {
        assert_eq!(verbosity(["host:100"], LevelFilter::Info), LevelFilter::Info);
        assert_eq!(verbosity([] as [&str; 0], LevelFilter::Info), LevelFilter::Info);
    }

    #[test]
    fn v_asks_for_debug_and_vv_for_trace() {
        assert_eq!(verbosity(["-v"], LevelFilter::Info), LevelFilter::Debug);
        assert_eq!(verbosity(["-vv"], LevelFilter::Info), LevelFilter::Trace);
        assert_eq!(verbosity(["-v", "-vv"], LevelFilter::Info), LevelFilter::Trace);
        assert_eq!(verbosity(["-vv", "-v"], LevelFilter::Info), LevelFilter::Trace);
    }

    #[test]
    fn a_debug_build_is_never_quietened() {
        assert_eq!(verbosity(["-v"], LevelFilter::Debug), LevelFilter::Debug);
    }
}

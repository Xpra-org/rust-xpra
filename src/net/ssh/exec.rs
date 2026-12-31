// src/net/ssh/exec.rs
// The default `ssh://` transport: shells out to the system `ssh` binary and
// treats its stdin/stdout pipes as the byte stream, instead of opening a TCP
// socket directly - the same approach xpra's own client uses (see
// `xpra/net/ssh/exec_client.py`), and the reason no SSH library is linked into
// the default build. `--features ssh-native` replaces this file with
// `native.rs`, which speaks SSH itself; see `mod.rs` for what that costs.
//
// `Settings::command` is the ssh to run, with its own options, from `--ssh`: a ProxyCommand
// for a host that is only reachable through a relay, another ssh binary, `plink`
// (PuTTY's, which spells the port option `-P` - see `is_plink`).
// The python client calls the same option `--ssh`. The connection's own arguments
// (`-x -T`, port, user, host, the proxy script) are appended to it either way -
// appended, so that OpenSSH, which keeps the first value it sees for an option,
// lets a `-p`/`-l`/`-oPort=`/`-oUser=` in `--ssh` override the target's.
//
// Authentication must not require interactive input on stdin, since stdin
// carries the xpra packet stream, not a terminal - use key-based auth with an
// ssh-agent (or a passphrase-less key). Host-key prompts and password
// prompts still work as normal since OpenSSH reads those from the controlling
// terminal (`/dev/tty`), not stdin, when one is available; ssh's stderr is
// inherited so any such prompts/errors are visible if the client was launched
// from a terminal. Without one, on Windows, ssh is told not to ask (`can_ask`).
// That is also why `connect` ignores its `SshPrompt`: ssh does its own asking.
use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::net::job::Job;
use super::{remote_command, Settings, SshPrompt};

pub fn connect(address: &str, username: Option<&str>, display: &str, settings: &Settings,
               _prompt: &SshPrompt) -> Result<SshStream, String> {
    let (host, port) = address.rsplit_once(':').ok_or_else(|| format!("missing port in {:?}", address))?;

    let default = ["ssh".to_string()];
    let words = settings.command.as_deref().unwrap_or(&default);
    let (program, options) = words.split_first().ok_or_else(|| "the ssh command is empty".to_string())?;
    let plink = is_plink(program);
    let mut cmd = Command::new(program);
    cmd.args(options);
    cmd.arg("-x").arg("-T");
    // on Windows ssh asks on a console even when that has no window, and then waits for good
    // for an answer nobody can give. After `options`, which can therefore override it.
    if cfg!(windows) && !can_ask() && std::env::var_os("SSH_ASKPASS").is_none() {
        cmd.arg(if plink { "-batch" } else { "-oBatchMode=yes" });
    }
    if port != "22" {
        cmd.arg(if plink { "-P" } else { "-p" }).arg(port);
    }
    if let Some(user) = username {
        cmd.arg("-l").arg(user);
    }
    cmd.arg(host);
    cmd.arg(remote_command(display, settings.remote_xpra.as_deref()));
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());

    let mut child: Child = cmd.spawn().map_err(|e| format!("failed to launch {program}: {e}"))?;
    let stdin = child.stdin.take().expect("ssh stdin was piped");
    let stdout = child.stdout.take().expect("ssh stdout was piped");

    #[cfg(windows)]
    let job = Job::new(&child)
        .inspect_err(|e| log::warn!("ssh may outlive this client: {e}"))
        .ok()
        .map(Arc::new);

    Ok(SshStream {
        stdin: Arc::new(Mutex::new(Some(stdin))),
        stdout: Arc::new(Mutex::new(stdout)),
        child: Arc::new(Mutex::new(child)),
        #[cfg(windows)]
        job,
        own_error: if plink { 1 } else { 255 },
    })
}

// Whether ssh has somewhere to ask a question - a password, whether to trust a host key - where
// it can be seen. A console application started without a window (CREATE_NO_WINDOW) does have a
// console, which is where ssh would ask, but `GetConsoleWindow` finds none for it.
pub fn can_ask() -> bool {
    #[cfg(windows)]
    return !unsafe { windows::Win32::System::Console::GetConsoleWindow() }.is_invalid();
    #[cfg(not(windows))]
    return std::fs::File::open("/dev/tty").is_ok();
}

// PuTTY's `plink` takes OpenSSH's `-x -T -l` as they are, but `-p` is not its port
// option. Matched on the file name, with either separator and in any case, so
// `C:\Program Files\PuTTY\PLINK.EXE` counts - as the python client does.
fn is_plink(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program).to_ascii_lowercase();
    name == "plink" || name == "plink.exe"
}

// Splits `--ssh`'s value into words. Whitespace separates them, and `'...'` or `"..."`
// group text, also in the middle of a word (`-oX='a b'` is `-oX=a b`). Unlike the python
// client's `shlex`, a backslash is just a character: on MS Windows `C:\Program Files\...`
// has to arrive intact, and nothing here needs escaping.
pub fn split_command(s: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            None => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if let Some(q) = quote {
        return Err(format!("unterminated {q} quote in {s:?}"));
    }
    if in_word {
        words.push(word);
    }
    if words.is_empty() {
        return Err("no command given".to_string());
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str) -> Vec<String> {
        split_command(s).unwrap()
    }

    #[test]
    fn a_command_splits_on_whitespace() {
        assert_eq!(split("ssh -v"), ["ssh", "-v"]);
        assert_eq!(split("  ssh \t -v  "), ["ssh", "-v"]);
    }

    // what SEE passes over its web tunnel: the ProxyCommand is one argument, spaces and all
    #[test]
    fn quotes_keep_a_proxy_command_in_one_word() {
        assert_eq!(split("ssh '-oProxyCommand=see.exe connect %h %p --url wss://t/tunnel'"),
                   ["ssh", "-oProxyCommand=see.exe connect %h %p --url wss://t/tunnel"]);
        assert_eq!(split("ssh \"-oProxyCommand=a b\""), ["ssh", "-oProxyCommand=a b"]);
    }

    #[test]
    fn a_quote_can_start_inside_a_word() {
        assert_eq!(split(r#"ssh -oProxyCommand="C:\x y\see.exe" connect"#),
                   ["ssh", r"-oProxyCommand=C:\x y\see.exe", "connect"]);
        // and the other kind of quote is just a character inside one
        assert_eq!(split("ssh '-oX=\"a b\"'"), ["ssh", "-oX=\"a b\""]);
        assert_eq!(split("''"), [""]);
    }

    #[test]
    fn backslashes_are_not_escapes() {
        assert_eq!(split(r#""C:\Program Files\OpenSSH\ssh.exe" -oBatchMode=yes"#),
                   [r"C:\Program Files\OpenSSH\ssh.exe", "-oBatchMode=yes"]);
        assert_eq!(split(r"C:\ssh\ssh.exe"), [r"C:\ssh\ssh.exe"]);
    }

    #[test]
    fn an_unterminated_quote_or_nothing_at_all_is_an_error() {
        assert!(split_command("ssh 'unterminated").is_err());
        assert!(split_command("ssh \"-oX=a").is_err());
        assert!(split_command("").is_err());
        assert!(split_command("   ").is_err());
    }

    #[test]
    fn plink_is_recognised_by_its_file_name() {
        assert!(is_plink("plink"));
        assert!(is_plink("plink.exe"));
        assert!(is_plink(r"C:\Program Files\PuTTY\PLINK.EXE"));
        assert!(is_plink("/usr/bin/plink"));
        assert!(!is_plink("ssh"));
        assert!(!is_plink("/opt/plink/bin/ssh"));
        assert!(!is_plink("plinker"));
    }

    // a shell stands in for ssh: our own arguments follow the script, and are ignored
    fn stand_in(script: &str) -> SshStream {
        let command = if cfg!(windows) { split(&format!("cmd /c {script} & rem")) } else { split(&format!("sh -c '{script}'")) };
        let command = Some(command);
        connect("node:22", None, "3", &Settings { command, remote_xpra: None }, &SshPrompt::none()).unwrap()
    }

    #[test]
    fn the_status_tells_a_failed_connection_from_a_failed_command() {
        let stream = stand_in("exit 255");
        let status = stream.exit_status().unwrap();
        assert_eq!(status.code(), Some(255));
        assert!(!stream.is_remote_failure(status));

        let stream = stand_in("exit 1");
        assert!(stream.is_remote_failure(stream.exit_status().unwrap()));

        let stream = stand_in("exit 0");
        assert!(!stream.is_remote_failure(stream.exit_status().unwrap()));

        #[cfg(windows)]
        {
            let stream = stand_in("exit -1");
            assert!(!stream.is_remote_failure(stream.exit_status().unwrap()));
        }
    }

    #[test]
    fn killing_ssh_ends_a_blocked_read() {
        let stream = stand_in(if cfg!(windows) { "ping -n 30 127.0.0.1 > nul" } else { "exec sleep 30" });
        assert!(stream.wait(Duration::from_millis(200)).is_none());
        let mut reader = stream.try_clone().unwrap();
        let read = thread::spawn(move || reader.read(&mut [0u8; 8]).unwrap_or(0));
        let start = Instant::now();
        stream.kill();
        assert_eq!(read.join().unwrap(), 0);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn finishing_lets_ssh_read_the_last_write() {
        // `sort` and `cat` end when their stdin does, and not before
        let mut stream = stand_in(if cfg!(windows) { "sort" } else { "cat" });
        stream.write_all(b"goodbye\n").unwrap();
        stream.finish();
        assert!(stream.write_all(b"x").is_err());
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        assert!(out.contains("goodbye"), "{out:?}");
        assert!(stream.exit_status().unwrap().success());
    }
}

// `stdin`/`stdout` are two independent pipes (unlike a TCP or TLS session,
// there's no single object shared between the read and write directions), so
// - unlike `SharedTlsStream` - the two mutexes below are never contended: the
// reader thread only ever locks `stdout`, the UI thread only ever locks
// `stdin`. They exist only so `try_clone()` can hand the reader thread its
// own `SshStream` while the original stays with the UI thread, matching how
// `TcpStream::try_clone`/`SharedTlsStream::try_clone` are used elsewhere.
#[derive(Clone)]
pub struct SshStream {
    // `None` once `finish` has closed it
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    stdout: Arc<Mutex<ChildStdout>>,
    // only ever locked for an instant, so that any thread can ask for its status or kill it
    child: Arc<Mutex<Child>>,
    #[cfg(windows)]
    job: Option<Arc<Job>>,
    // the status the ssh program ends with for errors of its own; any other one is the status of
    // the remote command
    own_error: i32,
}

impl SshStream {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    fn wait(&self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Ok(Some(status)) = self.child.lock().unwrap().try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    // What ssh ended with, to be asked when the stream has failed: its pipes close a moment
    // before the process is gone, hence the wait. `None` if it is still running.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.wait(Duration::from_secs(1))
    }

    // Whether that status says that the remote command failed, rather than the connection.
    pub fn is_remote_failure(&self, status: ExitStatus) -> bool {
        // the ssh of Windows ends with -1 when it loses a connection it had
        status.code().is_some_and(|code| (1..=255).contains(&code) && code != self.own_error)
    }

    // End ssh now, from any thread: a read or a write blocked on it returns.
    pub fn kill(&self) {
        // the job first: it also has what ssh started, which can hold our pipes open
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.kill();
        }
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }

    // The end of the session: with its stdin closed ssh delivers what was written last and then
    // ends by itself, unless it is stuck.
    pub fn finish(&self) {
        self.stdin.lock().unwrap().take();
        if self.wait(Duration::from_secs(2)).is_none() {
            self.kill();
        }
    }
}

impl Read for SshStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stdout.lock().unwrap().read(buf)
    }
}

impl Write for SshStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.stdin.lock().unwrap().as_mut() {
            Some(stdin) => stdin.write(buf),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.stdin.lock().unwrap().as_mut() {
            Some(stdin) => stdin.flush(),
            None => Ok(()),
        }
    }
}

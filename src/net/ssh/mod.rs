// src/net/ssh/mod.rs
// `ssh://` transport, in one of two mutually exclusive implementations:
//
// - `exec.rs` (the default) shells out to the system `ssh` binary and treats
//   its stdin/stdout pipes as the byte stream, the same approach xpra's own
//   client uses (see `xpra/net/ssh/exec_client.py`). No SSH library, and
//   `ssh_config`, `ProxyJump`, smartcards and Kerberos all keep working
//   because OpenSSH is doing the work.
// - `native.rs` (`--features ssh-native`) speaks SSH itself, through russh.
//   It exists for the hosts where there is no usable `ssh` binary at all -
//   corporate workstations where the OpenSSH client is not installed or is
//   blocked by policy - and it is *not* a superset: of the ssh_config
//   machinery above, only a ProxyCommand comes with it.
//
// Which one is compiled is a build-time choice, so both expose the same
// functions and the same `SshStream` type, down to the exit status it ends
// with, and nothing outside this module needs to know which is in use
// (`net/connection.rs` and the client in particular).
//
// What both share is the remote command: `xpra _proxy [display]`, xpra's own
// subcommand for bridging stdin/stdout to an existing display's unix-domain
// socket, wrapped in a `command -v` guard (mirroring `get_ssh_command()` in the
// file above) so a missing remote `xpra` produces a clean error instead of a
// raw shell "command not found".
//
// `remote_xpra` is the path to run instead of the bare name, for the servers
// that are not on the remote login shell's PATH: a relocatable install under a
// shared prefix, which is how xpra is deployed on a cluster whose nodes have no
// xpra package and where no one has root. The python client calls the same
// option `--remote-xpra`.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(not(feature = "ssh-native"))]
mod exec;
#[cfg(not(feature = "ssh-native"))]
pub use exec::{can_ask, connect, SshStream};

#[cfg(feature = "ssh-native")]
mod auth;
#[cfg(feature = "ssh-native")]
mod host;
#[cfg(feature = "ssh-native")]
mod native;
#[cfg(feature = "ssh-native")]
mod proxy;
#[cfg(feature = "ssh-native")]
pub use native::{can_ask, connect, SshStream};

// How to run the ssh side of an `ssh://` connection: both options only mean
// something there, so they travel together.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    // `--ssh`, already split into words: the program and its own options. `None` runs `ssh`.
    // With `ssh-native`, which runs none, it is only there for its ProxyCommand (see `proxy.rs`).
    pub command: Option<Vec<String>>,
    // `--remote-xpra`: the xpra to run on the remote host instead of the one on its PATH.
    pub remote_xpra: Option<String>,
}

impl Settings {
    pub fn is_set(&self) -> bool {
        self.command.is_some() || self.remote_xpra.is_some()
    }
}

// `--ssh`'s value, as words, or why this build cannot do what it asks for.
pub fn split_command(s: &str) -> Result<Vec<String>, String> {
    let words = split(s)?;
    #[cfg(feature = "ssh-native")]
    proxy::proxy_command(&words)?;
    Ok(words)
}

// Splits `--ssh`'s value into words. Whitespace separates them, and `'...'` or `"..."`
// group text, also in the middle of a word (`-oX='a b'` is `-oX=a b`). Unlike the python
// client's `shlex`, a backslash is just a character: on MS Windows `C:\Program Files\...`
// has to arrive intact, and nothing here needs escaping.
fn split(s: &str) -> Result<Vec<String>, String> {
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

type Secret = dyn Fn(&str) -> Option<String> + Send + Sync;
type Confirm = dyn Fn(&str) -> bool + Send + Sync;

// The questions an ssh handshake can ask, answered by whoever called `connect`.
// `net/` is the library half of the crate and cannot reach into `client/`,
// where the prompting lives (pinentry, the dialogs), so they arrive as
// callbacks - see `client/ask.rs` for the implementations. Both are called from
// the ssh thread, hence `Send + Sync`, and both mean "give up" when they answer
// `None`/`false`: neither is allowed to prompt in a loop.
#[derive(Clone)]
pub struct SshPrompt {
    // prompt text -> a secret (a password, or a key's passphrase)
    secret: Arc<Secret>,
    // question text -> true to accept (an unknown host key)
    confirm: Arc<Confirm>,
    asked: Arc<Mutex<Asked>>,
}

#[derive(Default)]
struct Asked {
    answered: Duration,
    // the question that is still open
    since: Option<Instant>,
}

impl SshPrompt {
    pub fn new(secret: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
               confirm: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        SshPrompt { secret: Arc::new(secret), confirm: Arc::new(confirm), asked: Default::default() }
    }

    // A prompt that declines everything, for the paths that cannot ask: enough
    // for an agent or a passphrase-less key, and a clean failure otherwise.
    pub fn none() -> Self {
        SshPrompt::new(|_| None, |_| false)
    }

    pub fn secret(&self, prompt: &str) -> Option<String> {
        self.ask(|| (self.secret)(prompt))
    }

    pub fn confirm(&self, question: &str) -> bool {
        self.ask(|| (self.confirm)(question))
    }

    fn ask<T>(&self, question: impl FnOnce() -> T) -> T {
        self.asked.lock().unwrap().since = Some(Instant::now());
        let answer = question();
        let mut asked = self.asked.lock().unwrap();
        let time = asked.since.take().map_or(Duration::ZERO, |since| since.elapsed());
        asked.answered += time;
        answer
    }

    // How long the answers have taken, the one we are waiting for included: `--timeout` is for the
    // server to answer in, not for the user.
    pub fn waited(&self) -> Duration {
        let asked = self.asked.lock().unwrap();
        asked.answered + asked.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

// The script is one `sh -c` argument, so every quote inside it is escaped again on the
// way out: build it separately from the wrapping, which is also the readable half to
// assert on.
pub(crate) fn remote_command(display: &str, remote_xpra: Option<&str>) -> String {
    format!("sh -c {}", shell_quote(&proxy_script(display, remote_xpra)))
}

pub(crate) fn proxy_script(display: &str, remote_xpra: Option<&str>) -> String {
    // `command -v` answers for an absolute path too (it prints it back when it is
    // executable), so the guard is the same one whether we were given a path or
    // fall back to the name on PATH.
    let xpra = shell_quote(remote_xpra.unwrap_or("xpra"));
    let proxy_cmd = if display.is_empty() { format!("{xpra} _proxy") } else { format!("{xpra} _proxy {}", shell_quote(display)) };
    format!("if command -v {xpra} > /dev/null 2>&1; then {proxy_cmd}; else echo \"no xpra command found:\" {xpra} 1>&2; exit 1; fi")
}

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        split(s).unwrap()
    }

    #[test]
    fn a_command_splits_on_whitespace() {
        assert_eq!(words("ssh -v"), ["ssh", "-v"]);
        assert_eq!(words("  ssh \t -v  "), ["ssh", "-v"]);
    }

    // what SEE passes over its web tunnel: the ProxyCommand is one argument, spaces and all
    #[test]
    fn quotes_keep_a_proxy_command_in_one_word() {
        assert_eq!(words("ssh '-oProxyCommand=see.exe connect %h %p --url wss://t/tunnel'"),
                   ["ssh", "-oProxyCommand=see.exe connect %h %p --url wss://t/tunnel"]);
        assert_eq!(words("ssh \"-oProxyCommand=a b\""), ["ssh", "-oProxyCommand=a b"]);
    }

    #[test]
    fn a_quote_can_start_inside_a_word() {
        assert_eq!(words(r#"ssh -oProxyCommand="C:\x y\see.exe" connect"#),
                   ["ssh", r"-oProxyCommand=C:\x y\see.exe", "connect"]);
        // and the other kind of quote is just a character inside one
        assert_eq!(words("ssh '-oX=\"a b\"'"), ["ssh", "-oX=\"a b\""]);
        assert_eq!(words("''"), [""]);
    }

    #[test]
    fn backslashes_are_not_escapes() {
        assert_eq!(words(r#""C:\Program Files\OpenSSH\ssh.exe" -oBatchMode=yes"#),
                   [r"C:\Program Files\OpenSSH\ssh.exe", "-oBatchMode=yes"]);
        assert_eq!(words(r"C:\ssh\ssh.exe"), [r"C:\ssh\ssh.exe"]);
    }

    #[test]
    fn an_unterminated_quote_or_nothing_at_all_is_an_error() {
        assert!(split("ssh 'unterminated").is_err());
        assert!(split("ssh \"-oX=a").is_err());
        assert!(split("").is_err());
        assert!(split("   ").is_err());
    }

    #[test]
    fn the_proxy_runs_the_name_on_path_by_default() {
        let script = proxy_script("10", None);
        assert!(script.contains("command -v 'xpra'"), "{script}");
        assert!(script.contains("'xpra' _proxy '10'"), "{script}");
    }

    #[test]
    fn a_remote_path_replaces_the_name_in_both_the_guard_and_the_proxy() {
        let script = proxy_script("10", Some("/red/ssd/appl/xpra/bin/xpra"));
        assert!(script.contains("command -v '/red/ssd/appl/xpra/bin/xpra'"), "{script}");
        assert!(script.contains("'/red/ssd/appl/xpra/bin/xpra' _proxy '10'"), "{script}");
        // the bare name must be gone, or PATH would decide after all
        assert!(!script.contains("'xpra'"), "{script}");
    }

    #[test]
    fn an_empty_display_lets_the_proxy_pick_the_session() {
        assert!(proxy_script("", None).contains("'xpra' _proxy;"));
    }

    // the script is one `sh -c` argument, and the path one word inside it: a path is only
    // ever spelled by shell_quote, so a quote in one cannot start a second command.
    #[test]
    fn a_path_cannot_break_out_of_its_quotes() {
        let path = "/opt/x'; rm -rf ~; '";
        let script = proxy_script("10", Some(path));
        assert_eq!(script.matches(&shell_quote(path)).count(), 3, "{script}");
        assert_eq!(remote_command("10", Some(path)), format!("sh -c {}", shell_quote(&script)));
    }

    #[test]
    fn settings_are_set_by_either_option() {
        assert!(!Settings::default().is_set());
        assert!(Settings { command: Some(vec!["ssh".into()]), remote_xpra: None }.is_set());
        assert!(Settings { command: None, remote_xpra: Some("/x".into()) }.is_set());
    }

    #[test]
    fn the_time_a_question_takes_is_counted_while_it_is_open_and_after() {
        const ANSWER: Duration = Duration::from_millis(200);
        let prompt = SshPrompt::new(|_| { std::thread::sleep(ANSWER); None }, |_| true);
        assert_eq!(prompt.waited(), Duration::ZERO);
        let asking = prompt.clone();
        let question = std::thread::spawn(move || asking.secret("password"));
        std::thread::sleep(ANSWER / 2);
        assert!(prompt.waited() > Duration::ZERO);
        question.join().unwrap();
        let waited = prompt.waited();
        assert!(waited >= ANSWER, "{waited:?}");
        std::thread::sleep(ANSWER / 2);
        assert_eq!(prompt.waited(), waited);
    }
}

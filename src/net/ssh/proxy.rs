// src/net/ssh/proxy.rs
// The way to a host that cannot be reached directly, for the native ssh transport: OpenSSH's
// ProxyCommand, a program whose stdin and stdout are the connection to the ssh server. It is what a
// jump host (`ssh -W %h:%p jump`) and a relay both come down to, and the one thing in `--ssh` that
// means something to a build that runs no ssh for the session itself.
use std::process::Stdio;

#[cfg(windows)]
use log::warn;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};

#[cfg(windows)]
use crate::net::job::Job;
use super::split;

// The program, for as long as the session needs it: it is killed when this is dropped.
pub struct Proxy {
    _child: Child,
    // and with it whatever it has started, also when it is this client that gets killed
    #[cfg(windows)]
    _job: Option<Job>,
}

// The ProxyCommand in `--ssh`, which is written as for the ssh that the other transport runs:
// `ssh '-oProxyCommand=...'`. Any other option is an error, not ignored: it was given for a reason.
pub fn proxy_command(words: &[String]) -> Result<&str, String> {
    const NAME: &str = "ProxyCommand=";
    let option = match words {
        [_ssh, option] => option.strip_prefix("-o"),
        [_ssh, o, option] if o == "-o" => Some(option.as_str()),
        _ => None,
    };
    option
        .filter(|option| option.get(..NAME.len()).is_some_and(|name| name.eq_ignore_ascii_case(NAME)))
        .map(|option| &option[NAME.len()..])
        .ok_or_else(|| "this build speaks ssh itself (ssh-native), and only takes a ProxyCommand: \
                        \"ssh '-oProxyCommand=COMMAND'\"".to_string())
}

// Starts it. There is no shell in between, unlike with OpenSSH on Unix.
pub fn start(command: &str, host: &str, port: u16, user: &str)
             -> Result<(Proxy, impl AsyncRead + AsyncWrite + Unpin + Send + 'static), String> {
    let words = words(command, host, port, user)?;
    let mut child = Command::new(&words[0])
        .args(&words[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to launch the ProxyCommand {:?}: {e}", words[0]))?;
    let stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    #[cfg(windows)]
    let job = child.raw_handle().and_then(|handle| {
        Job::new(handle).inspect_err(|e| warn!("the ProxyCommand may outlive this client: {e}")).ok()
    });
    let proxy = Proxy {
        _child: child,
        #[cfg(windows)]
        _job: job,
    };
    Ok((proxy, tokio::io::join(stdout, stdin)))
}

// Split first and filled in afterwards, so that nothing in a name can add a word.
fn words(command: &str, host: &str, port: u16, user: &str) -> Result<Vec<String>, String> {
    split(command)?.iter().map(|word| expand(word, host, port, user)).collect()
}

fn expand(word: &str, host: &str, port: u16, user: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('h') => out.push_str(host),
            Some('p') => out.push_str(&port.to_string()),
            Some('r') => out.push_str(user),
            Some('%') => out.push('%'),
            _ => return Err(format!("only %h, %p, %r and %% can be used in a ProxyCommand: {word:?}")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(ssh: &str) -> Result<String, String> {
        proxy_command(&split(ssh).unwrap()).map(str::to_string)
    }

    // both forms are what SEE passes, for a jump host and for its web tunnel
    #[test]
    fn a_proxy_command_is_taken_out_of_the_ssh_command() {
        assert_eq!(command("ssh '-oProxyCommand=ssh -oBatchMode=yes -oPort=22 -W %h:%p san@jump'").unwrap(),
                   "ssh -oBatchMode=yes -oPort=22 -W %h:%p san@jump");
        assert_eq!(command("ssh '-oProxyCommand=seecli.exe connect %h %p --url wss://t/tunnel'").unwrap(),
                   "seecli.exe connect %h %p --url wss://t/tunnel");
        assert_eq!(command("ssh -o 'proxycommand=nc %h %p'").unwrap(), "nc %h %p");
    }

    #[test]
    fn anything_else_for_ssh_is_an_error() {
        for ssh in ["ssh", "ssh -v", "plink", "ssh -oPort=2222", "ssh -v '-oProxyCommand=nc %h %p'",
                    "ssh '-oProxyCommand=nc %h %p' -v", "ssh -oProxyCommandé"] {
            assert!(command(ssh).unwrap_err().contains("ssh-native"), "{ssh}");
        }
    }

    #[test]
    fn the_target_is_filled_in_without_adding_words() {
        let words = |command| words(command, "a b", 2222, "me");
        assert_eq!(words("nc %h %p").unwrap(), ["nc", "a b", "2222"]);
        assert_eq!(words(r#""C:\Program Files\r.exe" %r@%h:%p 100%%"#).unwrap(),
                   [r"C:\Program Files\r.exe", "me@a b:2222", "100%"]);
        assert!(words("nc %x").is_err());
        assert!(words("nc 5%").is_err());
        assert!(words("").is_err());
    }
}

// src/client/ask.rs
// The answers to the questions an ssh handshake can ask - `net::ssh::SshPrompt` - assembled from
// whatever this platform offers *without* an event loop. On the command-line path `connect()` runs
// before the winit event loop exists (see `main::run`), so neither dialog in `client/` can be used
// here: what is left is the connection dialog's own password field (when the target came from
// there), the environment, `pinentry` as a subprocess and, on MS Windows, a message box, which runs
// an event loop of its own.
//
// Nothing here asks again: a `None`/`false` means "give up", and `net/ssh/auth.rs` tries every way
// to log in once, so a wrong password fails the connection.
use std::env;

use log::warn;

use xpra::net::ssh::SshPrompt;

use super::pinentry;

// The ssh password (or a private key's passphrase), for a non-interactive client.
pub const PASSWORD_ENV: &str = "XPRA_SSH_PASSWORD";
// Whether to accept an unknown host key and add it to `known_hosts`, instead of asking. Not a
// blanket "trust everything": a key that *changed* is still a hard failure, as with OpenSSH.
pub const ACCEPT_ENV: &str = "XPRA_SSH_ACCEPT_NEW_HOST";

pub fn prompts(dialog_password: Option<String>) -> SshPrompt {
    SshPrompt::new(move |prompt| secret(prompt, dialog_password.as_deref()), confirm)
}

// A password we were given up front beats prompting for one. The same secret answers both a login
// password and a key passphrase - they are asked for one connection, by one user, and telling them
// apart would mean two dialog fields for a case that does not arise in practice.
fn secret(prompt: &str, dialog_password: Option<&str>) -> Option<String> {
    if let Some(password) = given(dialog_password, env::var(PASSWORD_ENV).ok().as_deref()) {
        return Some(password);
    }
    let prog = pinentry::find_pinentry()?;
    match pinentry::run_pinentry(&prog, prompt) {
        Ok(secret) => secret,
        Err(e) => {
            warn!("pinentry failed ({e}), so there is no way to ask for the ssh password");
            None
        }
    }
}

// An answer we were given up front beats asking here too: it is for the clients that nobody is
// looking at, where a question would never be answered.
fn confirm(question: &str) -> bool {
    if let Some(answer) = accepts(env::var(ACCEPT_ENV).ok().as_deref()) {
        return answer;
    }
    if let Some(prog) = pinentry::find_pinentry() {
        match pinentry::confirm_pinentry(&prog, question) {
            Ok(answer) => return answer,
            Err(e) => warn!("pinentry could not ask ({e})"),
        }
    }
    #[cfg(windows)]
    return message_box(question);
    #[cfg(not(windows))]
    return false;
}

#[cfg(windows)]
fn message_box(question: &str) -> bool {
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_YESNO,
    };
    let style = MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND;
    unsafe { MessageBoxW(None, &HSTRING::from(question), w!("Xpra ssh"), style) == IDYES }
}

// The two decisions that do not need a subprocess, split out so they can be tested without
// touching the process environment.
fn given(dialog_password: Option<&str>, environment: Option<&str>) -> Option<String> {
    [dialog_password, environment]
        .into_iter()
        .flatten()
        .find(|password| !password.is_empty())
        .map(str::to_string)
}

fn accepts(environment: Option<&str>) -> Option<bool> {
    environment.filter(|answer| !answer.is_empty()).map(|answer| matches!(answer, "yes" | "true" | "1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dialogs_password_wins_over_the_environment() {
        assert_eq!(given(Some("dialog"), Some("env")).as_deref(), Some("dialog"));
        assert_eq!(given(None, Some("env")).as_deref(), Some("env"));
        assert_eq!(given(Some("dialog"), None).as_deref(), Some("dialog"));
        assert_eq!(given(None, None), None);
    }

    // an empty field is the dialog's way of saying nothing was typed, and an empty variable is how
    // a shell spells "unset": neither is a password.
    #[test]
    fn an_empty_password_is_no_password() {
        assert_eq!(given(Some(""), Some("env")).as_deref(), Some("env"));
        assert_eq!(given(Some(""), Some("")), None);
    }

    #[test]
    fn only_an_explicit_yes_accepts_an_unknown_host() {
        for yes in ["yes", "true", "1"] {
            assert_eq!(accepts(Some(yes)), Some(true), "{yes}");
        }
        for no in ["no", "0", "YES"] {
            assert_eq!(accepts(Some(no)), Some(false), "{no}");
        }
        // and without an answer we have to ask
        assert_eq!(accepts(None), None);
        assert_eq!(accepts(Some("")), None);
    }
}

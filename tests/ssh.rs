// tests/ssh.rs
// End-to-end test of the native ssh transport (`--features ssh-native`) against a real `sshd`:
// key authentication, the host-key check, the remote command, and both directions of the stream.
//
// Unix only, and `#[ignore]`d, because it needs `sshd` and `ssh-keygen` on the machine running it -
// `cargo test --features ssh-native -- --ignored`. The CI job `ssh-native` installs
// openssh-server and runs exactly that; everything the unit tests can cover without a server is
// covered there instead (see src/net/ssh/).
#![cfg(all(feature = "ssh-native", unix))]

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use xpra::net::ssh::{self, Settings, SshPrompt, SshStream};

// what the stub "xpra" prints before it starts echoing, so the test can tell it apart from any
// noise the ssh session itself might produce.
const SENTINEL: &[u8] = b"XPRA-STUB-READY\n";

#[test]
#[ignore = "needs sshd and ssh-keygen on this machine"]
fn a_session_runs_over_the_native_ssh_transport() {
    let dir = scratch("session");
    let port = free_port();
    let sshd = start_sshd(&dir, port);
    let known_hosts = dir.join("known_hosts");

    // safety: these are read by net::ssh on the thread this test drives, and no other test in this
    // binary runs concurrently with it (it is the only test in the file).
    unsafe {
        std::env::set_var("XPRA_SSH_KEY", dir.join("user_key"));
        std::env::set_var("XPRA_SSH_KNOWN_HOSTS", &known_hosts);
    }

    let asked = Arc::new(AtomicUsize::new(0));
    let counter = asked.clone();
    let prompt = SshPrompt::new(
        // key authentication only: nothing may ask for a password
        |prompt| panic!("unexpected secret prompt: {prompt}"),
        move |question| {
            assert!(question.contains("SHA256:"), "{question}");
            counter.fetch_add(1, Ordering::Relaxed);
            true
        },
    );

    let stub = stub_xpra(&dir);
    let user = std::env::var("USER").expect("USER");
    let try_connect = |display: &str, remote_xpra: &str| {
        let settings = Settings { command: None, remote_xpra: Some(remote_xpra.to_string()) };
        ssh::connect(&format!("127.0.0.1:{port}"), Some(&user), display, &settings, &prompt)
    };
    let connect = |display: &str| {
        try_connect(display, &stub).unwrap_or_else(|e| panic!("ssh connect failed: {e}"))
    };

    // the remote command ran, and its output reaches us
    let mut stream = connect("");
    read_sentinel(&mut stream);
    // ... and what we write reaches it: the stub echoes its stdin back
    stream.write_all(b"round-trip\n").expect("write");
    let mut echo = vec![0u8; b"round-trip\n".len()];
    stream.read_exact(&mut echo).expect("echo");
    assert_eq!(echo, b"round-trip\n");
    assert!(stream.exit_status().is_none());

    // the unknown host key was put to us once, and accepting it recorded exactly one line
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    let recorded = fs::read_to_string(&known_hosts).expect("known_hosts");
    assert_eq!(recorded.lines().filter(|line| !line.trim().is_empty()).count(), 1, "{recorded}");
    assert!(recorded.contains(&format!("[127.0.0.1]:{port}")), "{recorded}");

    // killing the session ends a blocked read, and does not look like a failed command
    let mut reader = stream.try_clone().unwrap();
    let read = std::thread::spawn(move || reader.read(&mut [0u8; 8]).unwrap_or(0));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!read.is_finished());
    stream.kill();
    assert_eq!(read.join().unwrap(), 0);
    let status = stream.exit_status().expect("a status");
    assert!(!status.success() && !stream.is_remote_failure(status), "{status}");
    assert!(stream.write_all(b"x").is_err());

    // everything that was written gets there before `finish` returns, the goodbye at the end of a
    // megabyte included, which is more than fits in the buffers on the way
    let mut stream = connect("save");
    read_sentinel(&mut stream);
    let sent = [vec![b'x'; 1 << 20], b"goodbye".to_vec()].concat();
    stream.write_all(&sent).expect("write");
    stream.finish();
    assert!(stream.exit_status().expect("a status").success());
    assert!(fs::read(dir.join("saved")).expect("saved") == sent);
    assert!(stream.write_all(b"x").is_err());

    // a remote command that fails is told from a connection that does, and so is a missing one
    for (display, remote_xpra, code) in [("fail", stub.as_str(), 3), ("", "/no/such/xpra", 1)] {
        let mut stream = try_connect(display, remote_xpra).expect("connect");
        stream.read_to_end(&mut Vec::new()).expect("the end of the stream");
        let status = stream.exit_status().expect("a status");
        assert_eq!(status.code(), Some(code));
        assert!(stream.is_remote_failure(status));
    }

    // through a jump host, which is this same server: the host key is still checked, and the data
    // still gets there before the ProxyCommand is ended
    let through = |proxy: String| {
        let command = Some(vec!["ssh".to_string(), format!("-oProxyCommand={proxy}")]);
        let settings = Settings { command, remote_xpra: Some(stub.clone()) };
        ssh::connect(&format!("127.0.0.1:{port}"), Some(&user), "save", &settings, &prompt)
    };
    let jump = format!("ssh -F none -i {} -oIdentitiesOnly=yes -oBatchMode=yes -oStrictHostKeyChecking=no \
                        -oUserKnownHostsFile=/dev/null -p {port} -W %h:%p %r@127.0.0.1", dir.join("user_key").display());
    let mut stream = through(jump).unwrap_or_else(|e| panic!("ssh connect through a jump host failed: {e}"));
    read_sentinel(&mut stream);
    let sent = [vec![b'y'; 1 << 20], b"goodbye".to_vec()].concat();
    stream.write_all(&sent).expect("write");
    stream.finish();
    assert!(stream.exit_status().expect("a status").success());
    assert!(fs::read(dir.join("saved")).expect("saved") == sent);
    for proxy in ["false", "/no/such/program %h"] {
        let error = through(proxy.to_string()).err().expect("connected through nothing");
        assert!(error.contains("ProxyCommand") && error.contains(proxy.split(' ').next().unwrap()), "{error}");
    }

    // none of these connections had to ask about the key again
    assert_eq!(asked.load(Ordering::Relaxed), 1);

    // and with another key on record, the server is refused without asking
    let other = fs::read_to_string(dir.join("user_key.pub")).expect("a key");
    fs::write(&known_hosts, format!("[127.0.0.1]:{port} {other}")).expect("known_hosts");
    let error = try_connect("", &stub).err().expect("a changed key was accepted");
    assert!(error.contains("has changed"), "{error}");
    assert_eq!(asked.load(Ordering::Relaxed), 1);

    drop(sshd);
    let _ = fs::remove_dir_all(&dir);
}

// The server, for as long as the test runs, however it ends.
struct Sshd(Child);

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// A directory of our own, not cleaned up when a test fails: the sshd log and the keys in it are
// what one would want to look at.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xpra-ssh-test-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch directory");
    // sshd refuses to use a key the group or world can read, whatever StrictModes says
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("scratch permissions");
    dir
}

fn free_port() -> u16 {
    // the usual small race: the port is free now and sshd claims it a moment later.
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    listener.local_addr().expect("local address").port()
}

fn keygen(path: &Path) {
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .status()
        .expect("ssh-keygen");
    assert!(status.success(), "ssh-keygen failed for {}", path.display());
}

fn start_sshd(dir: &Path, port: u16) -> Sshd {
    let host_key = dir.join("host_key");
    let user_key = dir.join("user_key");
    keygen(&host_key);
    keygen(&user_key);
    fs::copy(user_key.with_extension("pub"), dir.join("authorized_keys")).expect("authorized_keys");

    let config = dir.join("sshd_config");
    fs::write(&config, format!("\
Port {port}
ListenAddress 127.0.0.1
HostKey {home}/host_key
PidFile {home}/sshd.pid
AuthorizedKeysFile {home}/authorized_keys
# the test runs as an ordinary user out of a temporary directory
StrictModes no
UsePAM no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
PrintMotd no
LogLevel VERBOSE
", home = dir.display())).expect("sshd_config");

    let sshd = ["/usr/sbin/sshd", "/usr/bin/sshd", "/sbin/sshd"].iter()
        .find(|path| Path::new(path).exists())
        .unwrap_or_else(|| panic!("no sshd found: this test needs openssh-server"));
    let log = fs::File::create(dir.join("sshd.log")).expect("sshd log");
    let child = Sshd(Command::new(sshd)
        .arg("-D")
        .arg("-f").arg(&config)
        .arg("-e")
        .stderr(log)
        .spawn()
        .expect("sshd"));

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return child;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("sshd did not start listening on {port}; see {}/sshd.log", dir.display());
}

// Stands in for the remote `xpra`: prints a sentinel, then echoes its stdin, which is exactly the
// shape of `xpra _proxy` as far as this transport is concerned. `--remote-xpra` is what lets the
// test point at it, and `command -v` accepts an absolute path as long as it is executable. The
// display is how the test asks for something else.
fn stub_xpra(dir: &Path) -> String {
    let path = dir.join("xpra");
    fs::write(&path, format!("\
#!/bin/sh
printf '{}'
case \"$2\" in
fail) exit 3 ;;
save) exec cat > '{}' ;;
*) exec cat ;;
esac
", String::from_utf8_lossy(SENTINEL).replace('\n', "\\n"), dir.join("saved").display())).expect("stub xpra");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("stub permissions");
    path.display().to_string()
}

fn read_sentinel(stream: &mut SshStream) {
    let mut buf = vec![0u8; SENTINEL.len()];
    stream.read_exact(&mut buf).expect("the output of the remote command");
    assert_eq!(buf, SENTINEL);
}

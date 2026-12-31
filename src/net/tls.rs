// TLS transport (`ssl://` / `wss://`), backed by `native-tls`: OpenSSL on Linux,
// Schannel on Windows, Security.framework on macOS. Unlike WebSocket masking,
// TLS encryption is a real security boundary, so this is a thin wrapper around
// an audited library rather than a hand-rolled implementation.
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use native_tls::{Certificate, TlsConnector, TlsStream};

use super::connection::abort_tcp;

// A single TLS session object is not safe for concurrent use by two threads
// (see xpra's own `SSLSocketConnection`, which hits the same issue with
// OpenSSL); this client's reader thread and UI thread (writer) share one
// `TlsStream`, guarded by a mutex.
//
// The socket is put in true non-blocking mode (not a read *timeout* on an
// otherwise-blocking socket): OpenSSL only guarantees it's safe to retry a
// call after `WouldBlock` when the underlying transport is genuinely
// non-blocking (`SSL_ERROR_WANT_READ`/`WANT_WRITE`). A timeout expiring on a
// nominally-blocking socket is treated as a plain I/O error instead, which
// left the TLS record parser in a corrupted, misaligned state after any read
// that happened to time out mid-record - this was reproducible by moving the
// mouse/typing (triggering writes) while data was arriving.
const RETRY_INTERVAL: Duration = Duration::from_millis(5);

// `--verify-tls`: what the server's certificate chain and its hostname are verified against.
#[derive(Clone, Default)]
pub enum Verify {
    // the platform trust store, which is what `native-tls` does out of the box.
    #[default]
    System,
    // these certificates only, not the platform's: a private CA, or the server's own when it is
    // self-signed. The hostname still has to match.
    Certificates(Vec<Certificate>),
    // neither is verified: encrypted, but open to interception.
    Off,
}

impl Verify {
    // the option's value: `false`, or the path of a file with certificates - PEM, or a single DER
    // one, which is what Windows exports by default. It is read here, so that a wrong path is an
    // error in the command line rather than a failed handshake.
    pub fn parse(value: &str) -> Result<Self, String> {
        if value.is_empty() {
            return Err("needs 'false' or the path of a certificate".to_string());
        }
        if value.eq_ignore_ascii_case("false") {
            return Ok(Verify::Off);
        }
        let data = fs::read(value).map_err(|e| format!("failed to read the certificate {value:?}: {e}"))?;
        // DER is never valid UTF-8, and `stack_from_pem` panics on Windows if its input is not.
        let certificates = match std::str::from_utf8(&data) {
            Ok(_) => Certificate::stack_from_pem(&data),
            Err(_) => Certificate::from_der(&data).map(|certificate| vec![certificate]),
        }.map_err(|e| format!("invalid certificate in {value:?}: {e}"))?;
        if certificates.is_empty() {
            return Err(format!("no certificate in {value:?}"));
        }
        Ok(Verify::Certificates(certificates))
    }
}

pub fn connect(stream: TcpStream, hostname: &str, verify: &Verify) -> Result<SharedTlsStream, String> {
    let mut builder = TlsConnector::builder();
    match verify {
        Verify::System => {}
        Verify::Certificates(certificates) => {
            builder.disable_built_in_roots(true);
            for certificate in certificates {
                builder.add_root_certificate(certificate.clone());
            }
        }
        Verify::Off => {
            builder
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }
    }
    let connector = builder.build().map_err(|e| e.to_string())?;
    // the handshake itself runs on the still-blocking socket, before any
    // second thread exists to contend for it.
    let tls_stream = connector.connect(hostname, stream).map_err(|e| e.to_string())?;
    SharedTlsStream::new(tls_stream).map_err(|e| e.to_string())
}

#[derive(Clone)]
pub struct SharedTlsStream {
    inner: Arc<Mutex<TlsStream<TcpStream>>>,
    // the same socket, for `abort`: `write_all` can be holding the lock
    socket: Arc<TcpStream>,
}

impl SharedTlsStream {
    fn new(stream: TlsStream<TcpStream>) -> io::Result<Self> {
        stream.get_ref().set_nonblocking(true)?;
        let socket = Arc::new(stream.get_ref().try_clone()?);
        Ok(SharedTlsStream { inner: Arc::new(Mutex::new(stream)), socket })
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    pub fn abort(&self) {
        abort_tcp(&self.socket);
    }

    // writes a whole buffer while holding the lock for the entire operation,
    // including across `WouldBlock` retries (as opposed to `Write::write_all`'s
    // default impl, which would call our `write()` once per underlying short
    // write, each independently locking): a second writer (the reader thread's
    // automatic pong reply to a ping) must never be able to interleave its
    // bytes into the middle of this one. A write only ever blocks briefly
    // (waiting for local socket buffer space), unlike a read, so this can't
    // meaningfully starve a concurrent reader.
    pub fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut offset = 0;
        while offset < buf.len() {
            match guard.write(&buf[offset..]) {
                Ok(n) => offset += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(RETRY_INTERVAL),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Read for SharedTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.inner.lock().unwrap();
            match guard.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    drop(guard);
                    thread::sleep(RETRY_INTERVAL);
                    continue;
                }
                other => return other,
            }
        }
    }
}

impl Write for SharedTlsStream {
    // only used via the generic `Write` trait (e.g. by the handshake code,
    // which runs before any second writer thread exists); application traffic
    // goes through the dedicated `write_all` above instead.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.inner.lock().unwrap();
            match guard.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    drop(guard);
                    thread::sleep(RETRY_INTERVAL);
                    continue;
                }
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.lock().unwrap().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // self-signed for xpra.example.com; its key was thrown away.
    const PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBjTCCATOgAwIBAgIUfICl1lA6HaXAlfPHuNrsECbHENcwCgYIKoZIzj0EAwIw
GzEZMBcGA1UEAwwQeHByYS5leGFtcGxlLmNvbTAgFw0yNjEyMjkxNTM2MTBaGA8y
MTI2MTIwNTE1MzYxMFowGzEZMBcGA1UEAwwQeHByYS5leGFtcGxlLmNvbTBZMBMG
ByqGSM49AgEGCCqGSM49AwEHA0IABFLdPQpA1CCfKFW9WD0av/bEJSRMstEApZkb
DaszzKMcL3D30mLKejcTQZBZCQHfArfOzrUpyR3zFvT1X3tYs0KjUzBRMB0GA1Ud
DgQWBBRq6KcJa32hRzsOXHm3s3OkiGZMfDAfBgNVHSMEGDAWgBRq6KcJa32hRzsO
XHm3s3OkiGZMfDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0gAMEUCIDPE
8hqKdE92YEwC6RJf43vGrp/dkkzA91BCrhZFhz3DAiEA5AISeX4cor23DBfU/6ir
ymkmd9CEDCb1XLhQbjzPcdo=
-----END CERTIFICATE-----
";

    // `Verify::parse` on a file holding `content`, which is removed again.
    fn parse_file(name: &str, content: &[u8]) -> Result<Verify, String> {
        let path = std::env::temp_dir().join(format!("xpra-verify-{}-{name}", std::process::id()));
        fs::write(&path, content).unwrap();
        let verify = Verify::parse(path.to_str().unwrap());
        fs::remove_file(&path).unwrap();
        verify
    }

    #[test]
    fn certificates_are_verified_against_the_system_by_default() {
        assert!(matches!(Verify::default(), Verify::System));
    }

    #[test]
    fn only_false_turns_verification_off() {
        assert!(matches!(Verify::parse("false"), Ok(Verify::Off)));
        for value in ["", "no", "0", "true"] {
            assert!(Verify::parse(value).is_err(), "{value:?} was accepted");
        }
    }

    #[test]
    fn every_certificate_in_the_file_is_trusted() {
        let der = Certificate::from_pem(PEM.as_bytes()).unwrap().to_der().unwrap();
        for (name, content, count) in [("one.pem", PEM.into(), 1), ("two.pem", PEM.repeat(2).into(), 2),
                                       ("crlf.pem", PEM.replace('\n', "\r\n").into(), 1), ("one.cer", der, 1)] {
            match parse_file(name, &content) {
                Ok(Verify::Certificates(certificates)) => assert_eq!(certificates.len(), count, "{name}"),
                Ok(_) => panic!("{name}: not a list of certificates"),
                Err(e) => panic!("{name}: {e}"),
            }
        }
    }

    // trusting nothing by mistake must be an error, never a fallback to another kind of check:
    #[test]
    fn a_file_without_a_usable_certificate_is_rejected() {
        let truncated = PEM.replace("MIIBjTCC", "MIIB");
        for (name, content) in [("empty.pem", &b""[..]), ("text.pem", b"not a certificate"),
                                ("bad.pem", truncated.as_bytes()), ("binary.cer", b"\x30\x82\xff\xff")] {
            assert!(parse_file(name, content).is_err(), "{name} was accepted");
        }
        let error = Verify::parse("no/such/file.pem").err().unwrap();
        assert!(error.contains("failed to read"), "{error}");
    }
}

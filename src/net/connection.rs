use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

use super::ssh::SshStream;
use super::tls::SharedTlsStream;
use super::websocket::WebSocketStream;

pub enum Connection {
    Tcp(TcpStream),
    Tls(SharedTlsStream),
    WebSocket(WebSocketStream<TcpStream>),
    WebSocketTls(WebSocketStream<SharedTlsStream>),
    Ssh(SshStream),
    #[cfg(unix)]
    Socket(UnixStream),
}

// Windows has `shutdown` fail the calls made after it, but leaves the ones already blocked as they
// are; those have to be cancelled as well.
pub fn abort_tcp(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
    #[cfg(windows)]
    unsafe {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::{Foundation::HANDLE, System::IO::CancelIoEx};
        let _ = CancelIoEx(HANDLE(stream.as_raw_socket() as _), None);
    }
}

impl Connection {
    pub fn try_clone(&self) -> io::Result<Connection> {
        match self {
            Connection::Tcp(stream) => Ok(Connection::Tcp(stream.try_clone()?)),
            Connection::Tls(stream) => Ok(Connection::Tls(stream.try_clone()?)),
            Connection::WebSocket(stream) => Ok(Connection::WebSocket(stream.try_clone()?)),
            Connection::WebSocketTls(stream) => Ok(Connection::WebSocketTls(stream.try_clone()?)),
            Connection::Ssh(stream) => Ok(Connection::Ssh(stream.try_clone()?)),
            #[cfg(unix)]
            Connection::Socket(stream) => Ok(Connection::Socket(stream.try_clone()?)),
        }
    }

    // Ends the connection from any thread: a read or a write that is blocked on it returns, which
    // on a connection that has died without a word would otherwise not happen.
    pub fn abort(&self) {
        match self {
            Connection::Tcp(stream) => abort_tcp(stream),
            Connection::Tls(stream) => stream.abort(),
            Connection::WebSocket(stream) => stream.abort(),
            Connection::WebSocketTls(stream) => stream.abort(),
            Connection::Ssh(stream) => stream.kill(),
            #[cfg(unix)]
            Connection::Socket(stream) => { let _ = stream.shutdown(Shutdown::Both); }
        }
    }

    // like `Write::write_all`, but for `Tls` holds the lock for the whole write
    // instead of once per underlying short write (see `SharedTlsStream::write_all`).
    // The other variants' `write()` never reports a short write on success, so a
    // single call already covers the whole buffer.
    pub fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Connection::Tls(stream) => stream.write_all(buf),
            _ => Write::write_all(self, buf),
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Connection::Tcp(stream) => stream.read(buf),
            Connection::Tls(stream) => stream.read(buf),
            Connection::WebSocket(stream) => stream.read(buf),
            Connection::WebSocketTls(stream) => stream.read(buf),
            Connection::Ssh(stream) => stream.read(buf),
            #[cfg(unix)]
            Connection::Socket(stream) => stream.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Connection::Tcp(stream) => stream.write(buf),
            Connection::Tls(stream) => stream.write(buf),
            Connection::WebSocket(stream) => stream.write(buf),
            Connection::WebSocketTls(stream) => stream.write(buf),
            Connection::Ssh(stream) => stream.write(buf),
            #[cfg(unix)]
            Connection::Socket(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Connection::Tcp(stream) => stream.flush(),
            Connection::Tls(stream) => stream.flush(),
            Connection::WebSocket(stream) => stream.flush(),
            Connection::WebSocketTls(stream) => stream.flush(),
            Connection::Ssh(stream) => stream.flush(),
            #[cfg(unix)]
            Connection::Socket(stream) => stream.flush(),
        }
    }
}

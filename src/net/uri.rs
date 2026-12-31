// Parses the command line connection target into a `Target` describing which
// transport to use and the address to connect to.
//
// Accepts either the legacy bare `host:port` form (assumed plain tcp), an
// absolute Unix-domain socket path, or a standard URI of the form
// `protocol://host:port/args`. Only `tcp`, `ssl`, `ws`, `wss`, `ssh` and
// `socket` are supported for now; anything else is rejected. `ws`, `wss` and
// `ssh` have a well-known port, which is used when the target names none; the
// others have to say which.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Scheme {
    Tcp,
    Tls,
    WebSocket,
    WebSocketTls,
    Ssh,
    Socket,
}

impl Scheme {
    // the port of a URI that names none: http's and https's for the websocket
    // schemes (RFC 6455 section 3), and ssh's own.
    fn default_port(self) -> Option<u16> {
        match self {
            Scheme::WebSocket => Some(80),
            Scheme::WebSocketTls => Some(443),
            Scheme::Ssh => Some(22),
            Scheme::Tcp | Scheme::Tls | Scheme::Socket => None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Target {
    pub scheme: Scheme,
    // always `host:port`, bar for `Scheme::Socket`, where it is the socket's path.
    pub address: String,
    pub path: String,
    // only ever set for `Scheme::Ssh`, from a `user@host` authority.
    pub username: Option<String>,
}

impl Target {
    // what the HTTP `Host` header names: the port only when it is not the scheme's
    // own, as browsers write it, since a reverse proxy may match the header exactly.
    pub fn http_host(&self) -> &str {
        match self.address.rsplit_once(':') {
            Some((host, port)) if port.parse().ok() == self.scheme.default_port() => host,
            _ => &self.address,
        }
    }

    // the same session, however each of the two was spelled
    pub fn is_same(&self, other: &Target) -> bool {
        self.scheme == other.scheme && self.address == other.address && self.username == other.username
            && self.path.trim_matches('/') == other.path.trim_matches('/')
    }

    // where the session is, for people: `node7:3`, the host and its display, for `ssh`.
    pub fn place(&self) -> String {
        match self.scheme {
            Scheme::Ssh if self.path.is_empty() => host_only(&self.address).to_string(),
            Scheme::Ssh => format!("{}:{}", host_only(&self.address), self.path),
            _ => self.address.clone(),
        }
    }
}

// `authority` with a port: its own, or the scheme's default. Checked here because the
// standard library reports a missing port as "invalid socket address", which reads as
// if the hostname was at fault.
fn with_port(authority: &str, scheme: Scheme) -> Result<String, String> {
    // the colons inside a bracketed IPv6 address do not separate a port:
    let after_host = authority.rfind(']').map_or(0, |bracket| bracket + 1);
    match authority[after_host..].rsplit_once(':') {
        Some((_, port)) => match port.parse::<u16>() {
            Ok(port) if port > 0 => Ok(authority.to_string()),
            _ => Err(format!("invalid port {port:?} in {authority:?}: it must be a number between 1 and 65535")),
        },
        None => match scheme.default_port() {
            Some(port) => Ok(format!("{authority}:{port}")),
            None => Err(format!("missing port in {authority:?}: use HOST:PORT")),
        },
    }
}

pub fn parse_target(target: &str) -> Result<Target, String> {
    // Xpra accepts an absolute path as shorthand for `socket:///absolute/path`.
    // Do this before looking for `://`, since those characters are legal in a
    // Unix pathname.
    if target.starts_with('/') {
        return Ok(Target {
            scheme: Scheme::Socket,
            address: target.to_string(),
            path: String::new(),
            username: None,
        });
    }

    let Some(scheme_end) = target.find("://") else {
        // no scheme: treat the whole thing as a bare host:port tcp address.
        let address = with_port(target, Scheme::Tcp)?;
        return Ok(Target { scheme: Scheme::Tcp, address, path: String::new(), username: None });
    };

    let scheme_str = &target[..scheme_end];
    let rest = &target[scheme_end + 3..];

    // A socket URI has no authority: everything after `socket://` is the
    // pathname. Only filesystem pathname sockets are supported, so require the
    // URI's path to be absolute and keep it in `address` like the other direct
    // transports.
    if scheme_str.eq_ignore_ascii_case("socket") {
        if rest.is_empty() {
            return Err(format!("missing absolute socket path in {:?}", target));
        }
        if !rest.starts_with('/') {
            return Err(format!("socket path must be absolute in {:?}", target));
        }
        return Ok(Target {
            scheme: Scheme::Socket,
            address: rest.to_string(),
            path: String::new(),
            username: None,
        });
    }

    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("missing host:port in {:?}", target));
    }

    let scheme = if scheme_str.eq_ignore_ascii_case("tcp") {
        Scheme::Tcp
    } else if scheme_str.eq_ignore_ascii_case("ssl") {
        Scheme::Tls
    } else if scheme_str.eq_ignore_ascii_case("ws") {
        Scheme::WebSocket
    } else if scheme_str.eq_ignore_ascii_case("wss") {
        Scheme::WebSocketTls
    } else if scheme_str.eq_ignore_ascii_case("ssh") {
        Scheme::Ssh
    } else {
        return Err(format!("unsupported protocol {:?}: only 'tcp', 'ssl', 'ws', 'wss', 'ssh' and 'socket' are supported", scheme_str));
    };

    if scheme != Scheme::Ssh {
        let address = with_port(authority, scheme)?;
        return Ok(Target { scheme, address, path: path.to_string(), username: None });
    }

    // ssh alone allows a `user@` prefix.
    let (username, host_port) = match authority.split_once('@') {
        Some((user, host_port)) => (Some(user.to_string()), host_port),
        None => (None, authority),
    };
    let address = with_port(host_port, scheme)?;
    // strip the leading "/" so the ssh remote display argument matches what
    // xpra's own client passes to its `xpra _proxy` subcommand: a bare
    // display number (e.g. "10"), not a path.
    let path = path.trim_start_matches('/').to_string();
    Ok(Target { scheme, address, path, username })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_is_the_same_however_it_is_spelled() {
        let same = |a: &str, b: &str| parse_target(a).unwrap().is_same(&parse_target(b).unwrap());
        assert!(same("ssh://user@node7/3", "ssh://user@node7:22/3"));
        assert!(same("node7:10000", "tcp://node7:10000/"));
        assert!(!same("ssh://user@node7/3", "ssh://user@node7/4"));
        assert!(!same("ssh://user@node7/3", "ssh://node7/3"));
        assert!(!same("ws://node7:80/", "tcp://node7:80/"));
    }

    #[test]
    fn the_place_of_an_ssh_session_is_its_host_and_display() {
        let place = |target: &str| parse_target(target).unwrap().place();
        assert_eq!(place("ssh://user@node7:2222/3"), "node7:3");
        assert_eq!(place("ssh://node7"), "node7");
        assert_eq!(place("tcp://node7:10000/"), "node7:10000");
    }

    #[test]
    fn socket_uri_uses_its_absolute_path_as_the_address() {
        assert_eq!(
            parse_target("socket:///run/user/1000/xpra/10").unwrap(),
            Target {
                scheme: Scheme::Socket,
                address: "/run/user/1000/xpra/10".to_string(),
                path: String::new(),
                username: None,
            }
        );
    }

    #[test]
    fn bare_absolute_path_is_socket_shorthand() {
        assert_eq!(
            parse_target("/run/user/1000/xpra/10").unwrap(),
            Target {
                scheme: Scheme::Socket,
                address: "/run/user/1000/xpra/10".to_string(),
                path: String::new(),
                username: None,
            }
        );
    }

    #[test]
    fn socket_uri_requires_an_absolute_path() {
        let empty = parse_target("socket://").unwrap_err();
        assert!(empty.contains("missing absolute socket path"), "{empty}");

        for target in ["socket://relative", "socket://relative/path", "socket://./relative"] {
            let error = parse_target(target).unwrap_err();
            assert!(error.contains("socket path must be absolute"), "{error}");
        }
    }

    fn address(target: &str) -> String {
        parse_target(target).unwrap().address
    }

    #[test]
    fn the_websocket_schemes_default_to_the_http_ports() {
        // what a URL copied from a browser, or built by a web application, looks like
        let target = parse_target("wss://xpra.example.com/xpra/ws/0123abcd").unwrap();
        assert_eq!(target.scheme, Scheme::WebSocketTls);
        assert_eq!(target.address, "xpra.example.com:443");
        assert_eq!(target.path, "/xpra/ws/0123abcd");
        assert_eq!(address("WSS://xpra.example.com"), "xpra.example.com:443");
        assert_eq!(address("ws://xpra.example.com/"), "xpra.example.com:80");
        assert_eq!(address("wss://192.0.2.7/"), "192.0.2.7:443");
    }

    #[test]
    fn an_explicit_port_is_kept() {
        assert_eq!(address("wss://xpra.example.com:10000/ws"), "xpra.example.com:10000");
        assert_eq!(address("ws://127.0.0.1:3000/ws"), "127.0.0.1:3000");
        assert_eq!(address("tcp://xpra.example.com:10000/"), "xpra.example.com:10000");
        assert_eq!(address("xpra.example.com:10000"), "xpra.example.com:10000");
        assert_eq!(address("ssh://san@node:2222/10"), "node:2222");
    }

    #[test]
    fn the_colons_of_an_ipv6_address_are_not_a_port() {
        assert_eq!(address("wss://[2001:db8::7]/ws"), "[2001:db8::7]:443");
        assert_eq!(address("wss://[2001:db8::7]:10000/ws"), "[2001:db8::7]:10000");
        assert_eq!(address("ssh://[2001:db8::7]/10"), "[2001:db8::7]:22");
        // never bracketed before, and still accepted: the port is after the last colon
        assert_eq!(address("tcp://::1:10000/"), "::1:10000");
    }

    #[test]
    fn a_missing_port_is_named_where_there_is_no_default() {
        for target in ["xpra.example.com", "tcp://xpra.example.com/", "ssl://xpra.example.com", "tcp://[::1]/"] {
            let error = parse_target(target).unwrap_err();
            assert!(error.contains("missing port"), "{target}: {error}");
        }
    }

    #[test]
    fn an_invalid_port_is_rejected() {
        for target in ["wss://host:/", "wss://host:https/", "wss://host:0/", "wss://host:70000/", "host:-1"] {
            let error = parse_target(target).unwrap_err();
            assert!(error.contains("invalid port"), "{target}: {error}");
        }
    }

    #[test]
    fn the_http_host_leaves_the_default_port_out() {
        let http_host = |target: &str| parse_target(target).unwrap().http_host().to_string();
        assert_eq!(http_host("wss://xpra.example.com/ws"), "xpra.example.com");
        assert_eq!(http_host("wss://xpra.example.com:443/ws"), "xpra.example.com");
        assert_eq!(http_host("wss://xpra.example.com:80/ws"), "xpra.example.com:80");
        assert_eq!(http_host("ws://xpra.example.com:80/ws"), "xpra.example.com");
        assert_eq!(http_host("ws://[::1]:3000/ws"), "[::1]:3000");
        assert_eq!(http_host("wss://[::1]/ws"), "[::1]");
    }

    #[test]
    fn the_tls_host_name_has_no_port_and_no_brackets() {
        assert_eq!(host_only("xpra.example.com:443"), "xpra.example.com");
        assert_eq!(host_only("[2001:db8::7]:443"), "2001:db8::7");
    }
}

// splits a "host:port" address into just the host part, for use as the TLS
// SNI/hostname argument. The brackets of an IPv6 address (e.g. "[::1]:1234") are
// URI syntax: a certificate names the address itself.
pub fn host_only(address: &str) -> &str {
    let host = match address.rsplit_once(':') {
        Some((host, _port)) => host,
        None => address,
    };
    host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
}

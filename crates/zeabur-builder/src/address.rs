//! Connects to the addresses that people write in a `Build`: its repository and its notify targets.
//!
//! A public address needs nothing. A private one needs its host and port in `allowedPrivateHosts`,
//! because the controller reaches Services that a project's own Pods may not. Loopback and
//! link-local addresses, such as a cloud's metadata endpoint, are never used. The addresses a name
//! resolves to are checked, and the connection goes to those same addresses.

use std::fmt;
use std::future::ready;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use http::Uri;
use http::uri::Authority;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::Name;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tower::{Service, ServiceExt as _};

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A host on a private network that an administrator allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrivateHost {
    host: String,
    port: u16,
}

impl FromStr for PrivateHost {
    type Err = String;

    /// Reads `host` or `host:port`. Without a port it is 443.
    fn from_str(text: &str) -> Result<Self, String> {
        let bad = || format!("{text:?} is not a host such as git.internal:22");
        let authority: Authority = text.parse().map_err(|_error| bad())?;
        let port = authority.port_u16();
        let written = port.map_or_else(
            || authority.host().to_owned(),
            |port| format!("{}:{port}", authority.host()),
        );
        if authority.host().is_empty() || written != text {
            return Err(bad());
        }
        Ok(Self {
            host: bare(authority.host()).to_ascii_lowercase(),
            port: port.unwrap_or(443),
        })
    }
}

/// A host without the brackets of an IPv6 address.
fn bare(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

/// Why no connection was made.
#[derive(Debug)]
struct Refused {
    host: String,
    declared: bool,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { host, declared } = self;
        if *declared {
            write!(
                f,
                "{host} has only loopback or link-local addresses. Use another address."
            )
        } else {
            write!(
                f,
                "Zeabur Builder did not connect to the private address of {host}. Ask an administrator to add the host and port to allowedPrivateHosts."
            )
        }
    }
}

impl std::error::Error for Refused {}

/// Whether a connection may go to `ip`; `declared` when `allowedPrivateHosts` lists its host.
const fn allowed(ip: IpAddr, declared: bool) -> bool {
    match counted(ip) {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let shared = a == 100 && b & 0b1100_0000 == 64;
            let unusable = a == 0
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast();
            !unusable && (declared || !(v4.is_private() || shared))
        }
        IpAddr::V6(v6) => {
            let unusable = v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast();
            !unusable && (declared || !v6.is_unique_local())
        }
    }
}

/// The address a connection to `ip` leads to: the IPv4 address in an IPv4-mapped one, and in one
/// with the NAT64 prefix `64:ff9b::/96` (RFC 6052, section 2.1).
const fn counted(ip: IpAddr) -> IpAddr {
    let ip = ip.to_canonical();
    if let IpAddr::V6(v6) = ip
        && let [0, 0x64, 0xFF, 0x9B, 0, 0, 0, 0, 0, 0, 0, 0, a, b, c, d] = v6.octets()
    {
        return IpAddr::V4(Ipv4Addr::new(a, b, c, d));
    }
    ip
}

/// Resolves a name to the addresses that [`allowed`] lets through.
#[derive(Debug, Clone)]
struct Lookup {
    declared: bool,
}

impl Service<Name> for Lookup {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, BoxError>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let declared = self.declared;
        async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let usable: Vec<_> = found.filter(|a| allowed(a.ip(), declared)).collect();
            if usable.is_empty() {
                let host = name.as_str().to_owned();
                return Err(Refused { host, declared }.into());
            }
            Ok(usable.into_iter())
        }
        .boxed()
    }
}

/// Opens connections where [`allowed`] lets it.
#[derive(Debug, Clone)]
pub(crate) struct Connector {
    hosts: Arc<[PrivateHost]>,
    public: HttpConnector<Lookup>,
    private: HttpConnector<Lookup>,
}

impl Connector {
    /// Reaches public addresses, and `hosts` on private ones.
    pub(crate) fn new(hosts: Vec<PrivateHost>) -> Self {
        let connector = |declared| {
            let mut connector = HttpConnector::new_with_resolver(Lookup { declared });
            connector.enforce_http(false);
            connector
        };
        Self {
            hosts: hosts.into(),
            public: connector(false),
            private: connector(true),
        }
    }

    /// A connection to `host`, without TLS.
    pub(crate) async fn stream(&self, host: &str, port: u16) -> Result<TcpStream, BoxError> {
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        let uri = Uri::builder()
            .scheme("http")
            .authority(format!("{host}:{port}"))
            .path_and_query("/")
            .build()?;
        Ok(self.clone().oneshot(uri).await?.into_inner())
    }
}

impl Service<Uri> for Connector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, BoxError>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let host = bare(uri.host().unwrap_or_default()).to_ascii_lowercase();
        let default = if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        };
        let port = uri.port_u16().unwrap_or(default);
        let declared = self.hosts.iter().any(|h| h.host == host && h.port == port);
        // The connector resolves names only; an address in the URL never reaches `Lookup`.
        if host.parse().is_ok_and(|ip| !allowed(ip, declared)) {
            return ready(Err(Refused { host, declared }.into())).boxed();
        }
        let connector = if declared {
            &self.private
        } else {
            &self.public
        };
        connector
            .clone()
            .oneshot(uri)
            .map(|r| r.map_err(Into::into))
            .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_address_needs_its_host_declared_and_a_local_one_is_never_used() {
        for (ip, undeclared, declared) in [
            ("140.82.112.3", true, true),
            ("2606:50c0:8000::153", true, true),
            ("10.43.0.1", false, true),
            ("172.16.0.1", false, true),
            ("192.168.1.10", false, true),
            ("100.64.0.1", false, true),
            ("fd00::1", false, true),
            ("::ffff:10.43.0.1", false, true),
            ("64:ff9b::a2b:1", false, true),
            ("127.0.0.1", false, false),
            ("::1", false, false),
            ("0.0.0.0", false, false),
            ("169.254.169.254", false, false),
            ("::ffff:169.254.169.254", false, false),
            ("fe80::1", false, false),
        ] {
            let address = ip.parse().unwrap();
            assert_eq!(allowed(address, false), undeclared, "{ip}");
            assert_eq!(allowed(address, true), declared, "{ip} declared");
        }
    }

    #[test]
    fn a_private_host_is_a_host_with_or_without_a_port() {
        let read = |text: &str| text.parse::<PrivateHost>().map(|h| (h.host, h.port)).ok();
        assert_eq!(read("Git.internal"), Some(("git.internal".to_owned(), 443)));
        assert_eq!(
            read("git.internal:22"),
            Some(("git.internal".to_owned(), 22))
        );
        assert_eq!(read("[fd00::1]:3000"), Some(("fd00::1".to_owned(), 3000)));
        for bad in [
            "",
            "https://git.internal",
            "git.internal/x",
            "me@git.internal",
            "git:x",
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    /// The message of the refusal under `error`.
    fn refusal(error: &BoxError) -> Option<String> {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&**error);
        while let Some(error) = source {
            if let Some(refused) = error.downcast_ref::<Refused>() {
                return Some(refused.to_string());
            }
            source = error.source();
        }
        None
    }

    #[tokio::test]
    async fn an_address_and_a_name_are_refused_before_a_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connector = Connector::new(vec![format!("localhost:{port}").parse().unwrap()]);
        for host in [
            "127.0.0.1",
            "10.43.0.1",
            "fd00::1",
            "2130706433",
            "localhost",
        ] {
            let error = connector.stream(host, port).await.unwrap_err();
            assert!(refusal(&error).is_some(), "{host}: {error}");
        }
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept());
        assert!(accepted.await.is_err());
    }

    #[test]
    fn a_refusal_says_whom_to_ask() {
        let host = "git.internal".to_owned();
        let text = Refused {
            host,
            declared: false,
        }
        .to_string();
        assert!(
            text.contains("git.internal") && text.contains("allowedPrivateHosts"),
            "{text}"
        );
    }
}

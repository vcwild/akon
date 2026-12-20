//! Real TLS-over-TCP [`Transport`] for the native F5 backend (production path).
//!
//! This is the concrete transport used against a live F5 server. It is kept
//! deliberately thin: connect a TCP socket, perform a rustls TLS handshake, and
//! expose the duplex byte stream through the [`Transport`] seam. All protocol
//! logic lives above the seam and is validated offline by the test actors
//! framework; this module is the small, real-I/O adapter the same logic runs
//! over in production (and in the *real* end-to-end test against a local TLS
//! server).
//!
//! Bounded I/O is the caller's responsibility: the F5 backend wraps the whole
//! handshake and the PPP loop in `tokio::time::timeout`, so a stalled real
//! socket fails deterministically instead of hanging.

use crate::vpn::transport::{Transport, TransportFactory};
use async_trait::async_trait;
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::crypto::{ring, CryptoProvider};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::{client::TlsStream, TlsConnector};

/// A real TLS-over-TCP transport.
pub struct TlsTransport {
    stream: TlsStream<TcpStream>,
}

impl TlsTransport {
    /// Connect to `host:port` and perform a TLS handshake validating against the
    /// webpki root store (production trust).
    pub async fn connect(host: &str, port: u16) -> io::Result<Self> {
        let config = client_config(webpki_roots_store());
        Self::connect_with_config(host, port, Arc::new(config)).await
    }

    /// Connect using a caller-supplied [`ClientConfig`].
    ///
    /// This is the seam the **real** end-to-end test uses to trust a local,
    /// self-signed server certificate without weakening production trust.
    pub async fn connect_with_config(
        host: &str,
        port: u16,
        config: Arc<ClientConfig>,
    ) -> io::Result<Self> {
        let tcp = TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true).ok();
        bound_dead_peer(&tcp)?;
        let connector = TlsConnector::from(config);
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid server name"))?;
        let stream = connector.connect(server_name, tcp).await?;
        Ok(Self { stream })
    }
}

/// How long sent data may stay unacknowledged before the kernel drops the
/// connection. Without it a send on a dead path waits about 15 minutes, until
/// `tcp_retries2` gives up.
const TCP_USER_TIMEOUT_MS: libc::c_int = 45_000;
/// Idle time before the first keepalive probe. The F5 server polls a live tunnel
/// every 30 s, so a healthy tunnel never sends one.
const KEEPALIVE_IDLE_SECS: libc::c_int = 35;
/// Time between keepalive probes.
const KEEPALIVE_INTERVAL_SECS: libc::c_int = 5;

/// Make the kernel end the connection about 45 s after the peer stops answering,
/// whether data is waiting to be acknowledged or the connection is idle.
fn bound_dead_peer(tcp: &TcpStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = tcp.as_raw_fd();
    set_socket_option(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_USER_TIMEOUT,
        TCP_USER_TIMEOUT_MS,
    )?;
    set_socket_option(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)?;
    set_socket_option(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPIDLE,
        KEEPALIVE_IDLE_SECS,
    )?;
    set_socket_option(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPINTVL,
        KEEPALIVE_INTERVAL_SECS,
    )
}

fn set_socket_option(
    fd: std::os::fd::RawFd,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: `fd` is an open socket borrowed from a live `TcpStream`, and the
    // option value is a `c_int` whose size is passed with it.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The crypto provider for every TLS connection akon makes: ring.
///
/// rustls 0.23.48 deprecates the ring provider because it has no post-quantum key
/// exchange. akon keeps ring so the handshake with the VPN server does not change.
#[allow(deprecated)]
pub fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// Build a client config that trusts `roots`, using [`crypto_provider`] and
/// rustls' safe default protocol versions, TLS 1.2 and TLS 1.3.
pub fn client_config(roots: RootCertStore) -> ClientConfig {
    ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("the ring provider supports TLS 1.2 and TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Build a root store from the bundled webpki roots.
fn webpki_roots_store() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

/// A [`TransportFactory`] that opens fresh TLS connections to a fixed host:port.
///
/// Used by the auth/config phase so it can reconnect when the server closes the
/// connection between requests (the common real-F5 behaviour).
pub struct TlsTransportFactory {
    host: String,
    port: u16,
    config: Arc<ClientConfig>,
}

impl TlsTransportFactory {
    /// Create a factory connecting to `host:port` with production webpki trust.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        let config = client_config(webpki_roots_store());
        Self {
            host: host.into(),
            port,
            config: Arc::new(config),
        }
    }

    /// Create a factory with a caller-supplied client config (used by tests to
    /// trust a self-signed/local cert).
    pub fn with_config(host: impl Into<String>, port: u16, config: Arc<ClientConfig>) -> Self {
        Self {
            host: host.into(),
            port,
            config,
        }
    }
}

#[async_trait]
impl TransportFactory for TlsTransportFactory {
    async fn connect(&self) -> io::Result<Box<dyn Transport>> {
        let t = TlsTransport::connect_with_config(&self.host, self.port, Arc::clone(&self.config))
            .await?;
        Ok(Box::new(t))
    }
}

#[async_trait]
impl Transport for TlsTransport {
    async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data).await?;
        self.stream.flush().await
    }

    async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf).await
    }

    async fn close(&mut self) -> io::Result<()> {
        self.stream.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn socket_option(tcp: &TcpStream, level: libc::c_int, name: libc::c_int) -> libc::c_int {
        let mut value: libc::c_int = -1;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: the socket is open, and `value` and `len` describe a `c_int`.
        let rc = unsafe {
            libc::getsockopt(
                tcp.as_raw_fd(),
                level,
                name,
                (&mut value as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt: {}", io::Error::last_os_error());
        value
    }

    #[tokio::test]
    async fn dead_peer_bounds_are_set_on_the_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();

        bound_dead_peer(&tcp).unwrap();

        let tcp_opt = |name| socket_option(&tcp, libc::IPPROTO_TCP, name);
        assert_eq!(tcp_opt(libc::TCP_USER_TIMEOUT), 45_000);
        assert_eq!(tcp_opt(libc::TCP_KEEPIDLE), 35);
        assert_eq!(tcp_opt(libc::TCP_KEEPINTVL), 5);
        assert_eq!(socket_option(&tcp, libc::SOL_SOCKET, libc::SO_KEEPALIVE), 1);
    }
}

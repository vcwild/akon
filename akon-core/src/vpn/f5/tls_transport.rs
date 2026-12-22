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
//! Every connection step has a deadline: the name lookup, the TCP connect and
//! the TLS handshake. The F5 backend bounds each HTTP request and the PPP loop.

use crate::vpn::transport::{SendState, SendWatch, Transport, TransportFactory};
use async_trait::async_trait;
use std::io;
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;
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
    /// Resolve `host`, then connect using a caller-supplied [`ClientConfig`].
    ///
    /// This is the seam the **real** end-to-end test uses to trust a local,
    /// self-signed server certificate without weakening production trust.
    pub async fn connect_with_config(
        host: &str,
        port: u16,
        config: Arc<ClientConfig>,
    ) -> io::Result<Self> {
        let addr = resolve_server(host, port).await?;
        Self::connect_to(host, addr, config).await
    }

    /// Connect to `addr` and verify the certificate against the name `host`.
    pub async fn connect_to(
        host: &str,
        addr: SocketAddr,
        config: Arc<ClientConfig>,
    ) -> io::Result<Self> {
        let tcp = within(CONNECT_DEADLINE, "TCP connect", TcpStream::connect(addr)).await?;
        tcp.set_nodelay(true).ok();
        bound_dead_peer(&tcp)?;
        let connector = TlsConnector::from(config);
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid server name"))?;
        let stream = within(
            TLS_DEADLINE,
            "TLS handshake",
            connector.connect(server_name, tcp),
        )
        .await?;
        Ok(Self { stream })
    }
}

/// How long the name lookup for the server may take.
pub const LOOKUP_DEADLINE: Duration = Duration::from_secs(10);

/// How long the TCP connection to the server may take. Linux resends a lost SYN
/// after 1 s, so one lost SYN still fits.
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(2);

/// How long the TLS handshake may take.
pub const TLS_DEADLINE: Duration = Duration::from_secs(2);

/// Resolve the server name to the one address akon uses for a whole session.
///
/// An IPv4 address wins over IPv6, because the route that keeps tunnel packets
/// off the tunnel is IPv4 only.
pub async fn resolve_server(host: &str, port: u16) -> io::Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = within(LOOKUP_DEADLINE, "name lookup", async {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    })
    .await?;
    pick_server_addr(&addrs).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{host} resolved to no address"),
        )
    })
}

fn pick_server_addr(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    addrs
        .iter()
        .find(|addr| addr.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
}

/// Run one connection step, or fail with `TimedOut` once `deadline` passes.
async fn within<T>(
    deadline: Duration,
    step: &str,
    work: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout(deadline, work)
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{step} took longer than {deadline:?}"),
            ))
        })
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
    #[cfg(feature = "test-actors")]
    crate::testhooks::extra_roots(&mut roots);
    roots
}

/// A [`TransportFactory`] that opens fresh TLS connections to one server.
///
/// Used by the auth/config phase so it can reconnect when the server closes the
/// connection between requests (the common real-F5 behaviour).
pub struct TlsTransportFactory {
    host: String,
    target: Target,
    config: Arc<ClientConfig>,
}

/// Where a [`TlsTransportFactory`] connects.
enum Target {
    /// Resolve the host name on every connection.
    Port(u16),
    /// Connect to an address resolved once, with no name lookup.
    Pinned(SocketAddr),
}

impl TlsTransportFactory {
    /// Create a factory connecting to `host:port` with production webpki trust.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self::with_config(host, port, Arc::new(client_config(webpki_roots_store())))
    }

    /// Create a factory with a caller-supplied client config (used by tests to
    /// trust a self-signed/local cert).
    pub fn with_config(host: impl Into<String>, port: u16, config: Arc<ClientConfig>) -> Self {
        Self {
            host: host.into(),
            target: Target::Port(port),
            config,
        }
    }

    /// Create a factory that always connects to `addr` with production webpki
    /// trust, verifying the certificate against `host`.
    pub fn pinned(host: impl Into<String>, addr: SocketAddr) -> Self {
        Self {
            host: host.into(),
            target: Target::Pinned(addr),
            config: Arc::new(client_config(webpki_roots_store())),
        }
    }
}

#[async_trait]
impl TransportFactory for TlsTransportFactory {
    async fn connect(&self) -> io::Result<Box<dyn Transport>> {
        let config = Arc::clone(&self.config);
        let t = match self.target {
            Target::Port(port) => TlsTransport::connect_with_config(&self.host, port, config).await,
            Target::Pinned(addr) => TlsTransport::connect_to(&self.host, addr, config).await,
        }?;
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

    fn split(
        self: Box<Self>,
    ) -> (
        Box<dyn crate::vpn::transport::TransportReader>,
        Box<dyn crate::vpn::transport::TransportWriter>,
    ) {
        crate::vpn::transport::split_io(self.stream)
    }

    fn send_watch(&self) -> Option<Box<dyn SendWatch>> {
        let (tcp, _) = self.stream.get_ref();
        let fd = tcp.as_fd().try_clone_to_owned().ok()?;
        Some(Box::new(TcpSendWatch(fd)))
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.stream.get_ref().0.local_addr().ok()
    }
}

/// Reads `TCP_INFO` from its own copy of the socket descriptor, so the socket
/// stays open while the watch exists.
struct TcpSendWatch(OwnedFd);

impl TcpSendWatch {
    fn info(&self) -> io::Result<libc::tcp_info> {
        // SAFETY: `tcp_info` is plain data, so all zeroes is a valid value.
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
        // SAFETY: the descriptor is open, and `info` and `len` describe a
        // `tcp_info`. The kernel writes at most `len` bytes.
        let rc = unsafe {
            libc::getsockopt(
                self.0.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                (&mut info as *mut libc::tcp_info).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }
}

impl SendWatch for TcpSendWatch {
    fn read(&self) -> io::Result<SendState> {
        let info = self.info()?;
        Ok(SendState {
            unacked: info.tcpi_unacked,
            since_last_ack: Duration::from_millis(info.tcpi_last_ack_recv.into()),
        })
    }

    fn describe(&self) -> Option<String> {
        let i = self.info().ok()?;
        Some(format!(
            "state={} ca_state={} unacked={} lost={} retrans={} total_retrans={} \
             retransmits={} probes={} backoff={} rto={}ms rtt={}ms rttvar={}ms cwnd={} \
             last_sent={}ms last_recv={}ms last_ack={}ms",
            tcp_state_name(i.tcpi_state),
            congestion_state_name(i.tcpi_ca_state),
            i.tcpi_unacked,
            i.tcpi_lost,
            i.tcpi_retrans,
            i.tcpi_total_retrans,
            i.tcpi_retransmits,
            i.tcpi_probes,
            i.tcpi_backoff,
            i.tcpi_rto / 1000,
            i.tcpi_rtt / 1000,
            i.tcpi_rttvar / 1000,
            i.tcpi_snd_cwnd,
            i.tcpi_last_data_sent,
            i.tcpi_last_data_recv,
            i.tcpi_last_ack_recv,
        ))
    }
}

/// The name of a `tcpi_state` value, as in `include/net/tcp_states.h`.
fn tcp_state_name(state: u8) -> &'static str {
    match state {
        1 => "established",
        2 => "syn-sent",
        3 => "syn-recv",
        4 => "fin-wait1",
        5 => "fin-wait2",
        6 => "time-wait",
        7 => "close",
        8 => "close-wait",
        9 => "last-ack",
        10 => "listen",
        11 => "closing",
        _ => "unknown",
    }
}

/// The name of a `tcpi_ca_state` value, as in `include/uapi/linux/tcp.h`.
fn congestion_state_name(state: u8) -> &'static str {
    match state {
        0 => "open",
        1 => "disorder",
        2 => "cwr",
        3 => "recovery",
        4 => "loss",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_address_prefers_ipv4() {
        let v6: SocketAddr = "[2001:db8::10]:443".parse().unwrap();
        let v4: SocketAddr = "192.0.2.10:443".parse().unwrap();
        assert_eq!(pick_server_addr(&[v6, v4]), Some(v4));
        assert_eq!(pick_server_addr(&[v6]), Some(v6));
        assert_eq!(pick_server_addr(&[]), None);
    }

    #[tokio::test]
    async fn an_ip_literal_resolves_to_itself() {
        let addr = resolve_server("192.0.2.10", 8443).await.unwrap();
        assert_eq!(addr, "192.0.2.10:8443".parse().unwrap());
    }

    #[tokio::test]
    async fn a_server_that_never_answers_tls_fails_at_the_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _held = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(socket);
        });
        let config = Arc::new(client_config(webpki_roots_store()));
        let started = std::time::Instant::now();

        let err = TlsTransport::connect_to("vpn.example.com", addr, config)
            .await
            .err()
            .expect("the handshake times out");

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("TLS handshake"), "{err}");
        assert!(started.elapsed() < TLS_DEADLINE + Duration::from_secs(1));
    }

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

    #[tokio::test]
    async fn the_send_watch_sees_data_acknowledged() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let watch = TcpSendWatch(tcp.as_fd().try_clone_to_owned().unwrap());

        tcp.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        peer.read_exact(&mut buf).await.unwrap();

        let state = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = watch.read().unwrap();
                if state.unacked == 0 {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("loopback acknowledges the data");
        assert!(state.since_last_ack < Duration::from_secs(1), "{state:?}");

        let line = watch.describe().expect("TCP_INFO reads");
        assert!(
            line.starts_with("state=established ca_state=open unacked=0 "),
            "{line}"
        );
        assert!(line.contains(" last_ack="), "{line}");
    }
}

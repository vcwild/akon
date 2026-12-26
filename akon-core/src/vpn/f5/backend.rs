//! `NativeF5Backend` — orchestrates the native F5 layers and implements
//! [`VpnBackend`].
//!
//! Flow (per openconnect `f5.c`, validated by the test actors framework):
//! 1. **Auth**: GET `/` → parse `auth_form` → POST `username`/`password` →
//!    collect `MRHSession` + `F5_ST` cookies.
//! 2. **Config**: GET profile XML → `<params>`; GET options XML → session id,
//!    `ur_Z`, ipv4/ipv6/hdlc, DNS, routes.
//! 3. **Tunnel upgrade**: GET `/myvpn?sess=&hdlc_framing=&ipv4=&ipv6=&Z=&hostname=`
//!    (no Cookie) → expect 200/201, read `X-VPN-client-IP`.
//! 4. **PPP**: run LCP then IPCP to "network up" using the negotiated IP/DNS.
//!
//! All socket I/O goes through the [`Transport`] seam, so the entire flow is
//! exercised offline against the fake F5 server actor.

use crate::vpn::backend::{
    BackendError, ConnectionHandle, Credentials, FailureKind, LifecycleEvent, TunnelFault,
    VpnBackend,
};
use crate::vpn::f5::auth::{F5AuthForm, F5CookieJar};
use crate::vpn::f5::config::{parse_options, parse_profile, F5Options};
use crate::vpn::f5::dns::{DnsApplier, NoopDns};
use crate::vpn::f5::framing::{f5_encap, F5Deframer};
use crate::vpn::f5::http::{send_request, HttpRequest, HttpResponse};
use crate::vpn::f5::liveness::{Liveness, Suspicion};
use crate::vpn::f5::ppp::{lcp_terminate_request, PppNegotiator, PppPhase};
use crate::vpn::f5::F5Error;
use crate::vpn::transport::{
    NoopTun, Transport, TransportFactory, TransportReader, TunConfig, TunDevice,
};
use data_encoding::BASE64;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, Notify};

static HANDLE_SEQ: AtomicU64 = AtomicU64::new(5000);

/// Shared, observable state of a native F5 connection.
#[derive(Default)]
struct Shared {
    alive: bool,
    handle: Option<ConnectionHandle>,
    /// Cookie header + host captured during the handshake, needed for the
    /// HTTP logout during teardown.
    logout_cookie: Option<String>,
    /// Set by [`NativeF5Backend::abandon`]: stop without logging out.
    abandon: bool,
    /// The local address of the connection that carries the tunnel.
    local_ip: Option<IpAddr>,
    /// Negotiated DNS servers (dotted), exposed via [`NativeF5Backend::negotiated_dns`]
    /// so callers can resolve VPN-only names through the tunnel.
    dns: Vec<String>,
    /// Host mutations made by the TUN's `configure`, exposed via
    /// [`NativeF5Backend::teardown_plan`] so the CLI can persist them for an
    /// out-of-process `akon vpn off`.
    teardown_plan: crate::vpn::f5::HostTeardownPlan,
}

/// Native, pure-Rust F5 BIG-IP SSL VPN backend.
///
/// Replaces the openconnect delegation for the F5 protocol. The transport is
/// injected (a TLS socket in production; the in-memory duplex in tests), which
/// is what makes the whole flow validatable by the test actors framework. A
/// [`TunDevice`] seam carries the user data plane (a real `/dev/net/tun` in
/// production; a fake in tests).
pub struct NativeF5Backend {
    transport: Option<Box<dyn Transport>>,
    /// Optional connection factory for the HTTP (auth/config) phase. When set,
    /// the handshake reconnects per request as the server closes connections
    /// (real F5 behaviour). When `None`, the single `transport` is reused for
    /// the whole exchange (in-memory test transport never closes mid-exchange).
    factory: Option<Box<dyn TransportFactory>>,
    tun: Option<Box<dyn TunDevice>>,
    dns: Option<Box<dyn DnsApplier>>,
    host: String,
    /// The server address for the pin route that keeps tunnel packets off the
    /// tunnel. IPv4 only.
    server_ip: Option<Ipv4Addr>,
    shared: Arc<Mutex<Shared>>,
    /// Signalled by [`disconnect`] to stop the data-plane pump and trigger
    /// graceful teardown.
    shutdown: Arc<Notify>,
    /// Resume requests for the running session task.
    resumes: Option<mpsc::Sender<ResumeReply>>,
}

impl NativeF5Backend {
    /// Create a backend over `transport` for `host`, with a no-op TUN device.
    ///
    /// The no-op TUN lets the full control plane (auth → config → tunnel → PPP →
    /// teardown) be tested without root; the data-plane pump runs but moves no
    /// real OS packets. Use [`with_transport_and_tun`](Self::with_transport_and_tun)
    /// to attach a real or fake TUN that actually carries packets.
    pub fn with_transport(transport: Box<dyn Transport>, host: impl Into<String>) -> Self {
        Self::with_transport_and_tun(transport, Box::new(NoopTun::default()), host)
    }

    /// Create a backend over `transport` and `tun` for `host` (no-op DNS).
    pub fn with_transport_and_tun(
        transport: Box<dyn Transport>,
        tun: Box<dyn TunDevice>,
        host: impl Into<String>,
    ) -> Self {
        Self::with_parts(transport, tun, Box::new(NoopDns), host)
    }

    /// Create a backend with explicit transport, TUN, and DNS applier.
    pub fn with_parts(
        transport: Box<dyn Transport>,
        tun: Box<dyn TunDevice>,
        dns: Box<dyn DnsApplier>,
        host: impl Into<String>,
    ) -> Self {
        let host = host.into();
        Self {
            transport: Some(transport),
            factory: None,
            tun: Some(tun),
            dns: Some(dns),
            server_ip: literal_ipv4(&host),
            host,
            shared: Arc::new(Mutex::new(Shared::default())),
            shutdown: Arc::new(Notify::new()),
            resumes: None,
        }
    }

    /// Create a backend whose HTTP (auth/config) phase reconnects via `factory`
    /// (so it survives servers that close the connection between requests), with
    /// the given TUN and DNS appliers.
    pub fn with_factory_and_parts(
        factory: Box<dyn TransportFactory>,
        tun: Box<dyn TunDevice>,
        dns: Box<dyn DnsApplier>,
        host: impl Into<String>,
    ) -> Self {
        let host = host.into();
        Self {
            transport: None,
            factory: Some(factory),
            tun: Some(tun),
            dns: Some(dns),
            server_ip: literal_ipv4(&host),
            host,
            shared: Arc::new(Mutex::new(Shared::default())),
            shutdown: Arc::new(Notify::new()),
            resumes: None,
        }
    }

    /// Resume the session over a new connection to the pinned server and switch
    /// the tunnel to it. The running connection stays in use until the new one
    /// is ready, so this is safe to call while the old one still works.
    pub async fn resume(&self) -> Result<(), ResumeError> {
        let requests = self.resumes.as_ref().ok_or(ResumeError::NoSession)?;
        let (reply, answer) = oneshot::channel();
        requests
            .send(reply)
            .await
            .map_err(|_| ResumeError::NoSession)?;
        answer.await.unwrap_or(Err(ResumeError::NoSession))
    }

    /// Stop the session without logging out, because it is being replaced or
    /// the server has already ended it.
    pub fn abandon(&mut self) {
        self.shared.lock().expect("poisoned").abandon = true;
        let _ = VpnBackend::disconnect(self);
    }

    /// Pin tunnel packets for `addr` to the physical network instead of the
    /// name given at construction.
    fn pinned_to(mut self, addr: SocketAddr) -> Self {
        self.server_ip = match addr.ip() {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        };
        self
    }

    /// Build a production backend from a [`VpnConfig`]: connect a real TLS
    /// transport to the configured server (default port 443) and attach a real
    /// Linux TUN device. Linux-only; requires `CAP_NET_ADMIN` for the TUN.
    ///
    /// This is the constructor the CLI uses for `protocol = f5`.
    #[cfg(target_os = "linux")]
    pub async fn connect_from_config(
        config: &crate::config::VpnConfig,
    ) -> Result<Self, BackendError> {
        use crate::vpn::f5::tun::LinuxTun;

        let (host, addr, factory) = pin_server(&config.server).await?;

        let tun = LinuxTun::open("")
            .map_err(|e| BackendError::StartFailed(format!("open TUN device: {e}")))?;

        Ok(
            Self::with_factory_and_parts(
                Box::new(factory),
                Box::new(tun),
                system_dns().await,
                host,
            )
            .pinned_to(addr),
        )
    }

    /// Build a **control-plane-only** backend from a [`VpnConfig`]: connect a
    /// real TLS transport to the configured server, but attach a **no-op TUN and
    /// no-op DNS** so the full handshake (auth → config → tunnel upgrade → PPP →
    /// `Connected`) is validated against the real appliance **without taking over
    /// the host's networking** (no TUN device created, no routes, no DNS changes).
    ///
    /// This is the minimal, low-footprint path used by the production sign-off
    /// test: it proves end-to-end reachability and protocol correctness against
    /// the live server while leaving the developer's connectivity untouched. It
    /// needs no `CAP_NET_ADMIN` because it creates no TUN device.
    pub async fn connect_control_plane_only(
        config: &crate::config::VpnConfig,
    ) -> Result<Self, BackendError> {
        use crate::vpn::transport::NoopTun;

        let (host, addr, factory) = pin_server(&config.server).await?;

        Ok(Self::with_factory_and_parts(
            Box::new(factory),
            Box::new(NoopTun::default()),
            Box::new(NoopDns),
            host,
        )
        .pinned_to(addr))
    }

    /// The DNS servers negotiated for the tunnel (dotted IPv4), available after
    /// the connection reaches `Connected`. Lets callers resolve VPN-only names
    /// through the tunnel.
    pub fn negotiated_dns(&self) -> Vec<String> {
        self.shared.lock().expect("poisoned").dns.clone()
    }

    /// The host-teardown plan recording every networking mutation made to bring
    /// up the tunnel (tun device, server-pin route, rp_filter originals, DNS
    /// interface). Available once the connection reaches `Connected`. Persist it
    /// (e.g. to the VPN state file) so `akon vpn off` can fully restore the host
    /// even if this process is later killed. See
    /// [`crate::vpn::f5::teardown::replay_recorded_plan`].
    pub fn teardown_plan(&self) -> crate::vpn::f5::HostTeardownPlan {
        self.shared.lock().expect("poisoned").teardown_plan.clone()
    }

    /// The tun device's name, once the host is configured.
    pub fn device(&self) -> Option<String> {
        self.teardown_plan().device
    }

    /// The server address whose pin route the teardown plan removes, so a
    /// network watch may put that route back.
    pub fn server_pin(&self) -> Option<Ipv4Addr> {
        let server = self.server_ip?;
        self.teardown_plan()
            .extra_routes
            .contains(&format!("{server}/32"))
            .then_some(server)
    }

    /// The local address of the connection that carries the tunnel now.
    pub fn local_ip(&self) -> Option<IpAddr> {
        self.shared.lock().expect("poisoned").local_ip
    }
}

/// Resolve the configured server once and check that it answers TLS, so
/// `vpn on` fails fast on a bad name or an unreachable server. Every later
/// connection of the session goes to the same address, with no name lookup.
/// The DNS applier for this host. A `test-actors` build leaves DNS alone when
/// `AKON_TEST_NO_DNS=1`.
#[cfg(target_os = "linux")]
async fn system_dns() -> Box<dyn DnsApplier> {
    #[cfg(feature = "test-actors")]
    if crate::testhooks::no_dns() {
        return Box::new(NoopDns);
    }
    Box::new(crate::vpn::f5::dns::SystemDnsApplier::detect().await)
}

async fn pin_server(
    server: &str,
) -> Result<
    (
        String,
        SocketAddr,
        crate::vpn::f5::tls_transport::TlsTransportFactory,
    ),
    BackendError,
> {
    use crate::vpn::f5::tls_transport::{resolve_server, TlsTransportFactory};

    let (host, port) = split_host_port(server, 443);
    let addr = resolve_server(&host, port)
        .await
        .map_err(|e| BackendError::StartFailed(format!("resolve {host}: {e}")))?;
    let factory = TlsTransportFactory::pinned(host.clone(), addr);
    factory
        .connect()
        .await
        .map_err(|e| BackendError::StartFailed(format!("TLS connect to {host} at {addr}: {e}")))?;
    Ok((host, addr, factory))
}

/// The server as an IPv4 address when `host` is written as one, with no name
/// lookup.
fn literal_ipv4(host: &str) -> Option<Ipv4Addr> {
    split_host_port(host, 443).0.parse().ok()
}

/// Split a `host` or `host:port` string, applying `default_port` when absent.
fn split_host_port(server: &str, default_port: u16) -> (String, u16) {
    // Strip a leading scheme if present.
    let s = server
        .strip_prefix("https://")
        .or_else(|| server.strip_prefix("http://"))
        .unwrap_or(server);
    // Strip any trailing path.
    let s = s.split('/').next().unwrap_or(s);
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.to_string(), port);
        }
    }
    (s.to_string(), default_port)
}

impl VpnBackend for NativeF5Backend {
    fn connect(
        &mut self,
        credentials: Credentials,
    ) -> Result<UnboundedReceiver<LifecycleEvent>, BackendError> {
        let initial_transport = self.transport.take();
        let factory = self.factory.take();
        if initial_transport.is_none() && factory.is_none() {
            return Err(BackendError::StartFailed(
                "no transport or factory available".into(),
            ));
        }
        let mut tun = self
            .tun
            .take()
            .ok_or_else(|| BackendError::StartFailed("tun already consumed".into()))?;
        let mut dns = self
            .dns
            .take()
            .ok_or_else(|| BackendError::StartFailed("dns already consumed".into()))?;
        let host = self.host.clone();
        let server_ip = self.server_ip;
        // The actual OS interface name (kernel-assigned for the real TUN).
        let device = tun.name();
        let shared = Arc::clone(&self.shared);
        let shutdown = Arc::clone(&self.shutdown);
        let (tx, rx) = mpsc::unbounded_channel();
        let (resume_tx, resumes) = mpsc::channel(4);
        self.resumes = Some(resume_tx);

        tokio::spawn(async move {
            let _ = tx.send(LifecycleEvent::Connecting);

            // The HTTP phase uses a connection manager that reconnects when the
            // server closes the connection between requests (real F5 behaviour).
            let mut conn = HttpConn::new(initial_transport, factory);

            // Bound only the handshake so a misbehaving peer can't hang setup.
            let handshake = async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    run_handshake(
                        &mut conn,
                        &host,
                        server_ip,
                        &device,
                        &credentials,
                        &tx,
                        &shared,
                    ),
                )
                .await
            };
            let handshake = tokio::select! {
                done = handshake => done,
                // A stop came first. Nothing on the host has changed yet, but
                // the server may already hold a session.
                _ = shutdown.notified() => {
                    let (cookie, abandon) = {
                        let g = shared.lock().expect("poisoned");
                        (g.logout_cookie.clone(), g.abandon)
                    };
                    if let Some(cookie) = cookie {
                        let factory = conn.factory.take().map(Arc::from);
                        close_session(None, factory, &host, &cookie, !abandon).await;
                    }
                    let _ = tokio::task::spawn_blocking(move || drop(tun)).await;
                    shared.lock().expect("poisoned").alive = false;
                    let _ = tx.send(LifecycleEvent::Disconnected {
                        reason: crate::vpn::backend::DisconnectReason::UserRequested,
                    });
                    return;
                }
            };
            // The password is needed only for the login.
            drop(credentials);

            let mut session = match handshake {
                Ok(Ok(session)) => session,
                Ok(Err(e)) => {
                    let _ = tx.send(failure_event(&e));
                    shared.lock().expect("poisoned").alive = false;
                    return;
                }
                Err(_) => {
                    let _ = tx.send(LifecycleEvent::Failed {
                        kind: FailureKind::Network,
                        detail: "handshake timed out".into(),
                    });
                    shared.lock().expect("poisoned").alive = false;
                    return;
                }
            };

            // The tunnel transport is the connection left open after `/myvpn`.
            // The factory stays for the logout, which needs a fresh connection.
            let HttpConn {
                current: tunnel,
                factory,
            } = conn;
            let transport = match tunnel {
                Some(t) => t,
                None => {
                    let _ = tx.send(LifecycleEvent::Failed {
                        kind: FailureKind::Network,
                        detail: "no tunnel transport after handshake".into(),
                    });
                    shared.lock().expect("poisoned").alive = false;
                    return;
                }
            };

            // --- Data plane: pump packets until a stop, resuming as asked ---
            let ticket = factory.map(|factory| ResumeTicket {
                factory: Arc::from(factory),
                host: host.clone(),
                opts: session.opts.clone(),
                server_ip,
            });
            let logout_factory = ticket.as_ref().map(|t| Arc::clone(&t.factory));
            let mut channels = SessionChannels {
                events: tx,
                shared,
                shutdown,
                resumes,
            };
            let mut link = Some(Link::new(transport));
            let reason = run_data_plane(
                &mut link,
                tun.as_mut(),
                dns.as_mut(),
                &mut session,
                ticket,
                &mut channels,
            )
            .await;

            // --- Teardown: close the tunnel, log out on a stop, undo host changes ---
            let logout =
                reason.is_user_requested() && !channels.shared.lock().expect("poisoned").abandon;
            close_session(link, logout_factory, &host, &session.cookie_header, logout).await;
            // The TUN device undoes the host changes when it is dropped. That
            // runs blocking netlink and `resolvectl` calls, so it runs on a
            // blocking thread.
            let _ = tokio::task::spawn_blocking(move || drop(tun)).await;

            channels.shared.lock().expect("poisoned").alive = false;
            let _ = channels
                .events
                .send(LifecycleEvent::Disconnected { reason });
        });

        Ok(rx)
    }

    fn disconnect(&mut self) -> Result<(), BackendError> {
        // Signal the running session to stop pumping and tear down gracefully.
        // `notify_one` stores a permit if the pump is not currently parked on
        // `notified()` (e.g. mid-loop or still starting up), so the shutdown is
        // never lost — unlike `notify_waiters`, which only wakes current waiters.
        self.shutdown.notify_one();
        // Reflect intent immediately for observers; the session task clears the
        // handle once teardown completes.
        self.shared.lock().expect("poisoned").alive = false;
        Ok(())
    }

    fn is_alive(&self) -> bool {
        self.shared.lock().expect("poisoned").alive
    }

    fn handle(&self) -> Option<ConnectionHandle> {
        self.shared.lock().expect("poisoned").handle
    }
}

/// Map an [`F5Error`] to a terminal lifecycle failure.
fn failure_event(e: &F5Error) -> LifecycleEvent {
    let kind = match e {
        F5Error::AuthFailed(_) => FailureKind::Authentication,
        F5Error::TunnelUpgradeRejected(_)
        | F5Error::LoginUnavailable(_)
        | F5Error::MalformedHttp(_)
        | F5Error::BadEncapMagic(_)
        | F5Error::TruncatedFrame { .. }
        | F5Error::HdlcFcsInvalid
        | F5Error::MalformedPpp(_) => FailureKind::Network,
        F5Error::InvalidConfig(_) => FailureKind::Backend,
    };
    LifecycleEvent::Failed {
        kind,
        detail: e.to_string(),
    }
}

/// How long one HTTP request may take, reconnecting included.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// Manages the HTTP-phase connection, reconnecting when the server closes it
/// between requests (real F5 frontends do this routinely).
///
/// `request` sends one HTTP request, transparently (re)connecting first if no
/// live connection is held. If the response says the server will close
/// (`wants_close`), the current connection is dropped so the next request opens
/// a fresh one. The connection that survives the final `/myvpn` request is the
/// tunnel transport, retrieved via [`HttpConn::into_transport`].
struct HttpConn {
    current: Option<Box<dyn Transport>>,
    factory: Option<Box<dyn TransportFactory>>,
}

impl HttpConn {
    fn new(
        initial: Option<Box<dyn Transport>>,
        factory: Option<Box<dyn TransportFactory>>,
    ) -> Self {
        Self {
            current: initial,
            factory,
        }
    }

    /// Ensure a live connection exists (reconnecting via the factory if needed).
    async fn ensure_connected(&mut self) -> Result<(), F5Error> {
        if self.current.is_some() {
            return Ok(());
        }
        let factory = self.factory.as_ref().ok_or_else(|| {
            F5Error::MalformedHttp("connection closed, no factory to reconnect".into())
        })?;
        let t = factory
            .connect()
            .await
            .map_err(|e| F5Error::MalformedHttp(format!("reconnect failed: {e}")))?;
        self.current = Some(t);
        Ok(())
    }

    /// Send a request, (re)connecting as needed and dropping the connection when
    /// the server signals close.
    async fn request(&mut self, req: &HttpRequest<'_>) -> Result<HttpResponse, F5Error> {
        let exchange = async {
            self.ensure_connected().await?;
            let transport = self.current.as_mut().expect("connected");
            send_request(transport.as_mut(), req).await
        };
        let result = tokio::time::timeout(REQUEST_DEADLINE, exchange)
            .await
            .unwrap_or_else(|_| {
                Err(F5Error::MalformedHttp(format!(
                    "{} {} got no answer within {REQUEST_DEADLINE:?}",
                    req.method, req.path
                )))
            });

        match result {
            Ok(resp) => {
                if resp.wants_close {
                    // Drop the connection; next request reconnects.
                    self.current = None;
                }
                Ok(resp)
            }
            Err(e) => {
                // The connection is unusable; drop it so a retry can reconnect.
                self.current = None;
                Err(e)
            }
        }
    }
}

/// Run the F5 HTML-form authentication loop until both session cookies appear.
///
/// Mirrors openconnect `f5_obtain_cookie`: GET the login page, parse the
/// `<form>` (the first must be `auth_form`), fill username + password (akon's
/// pre-composed PIN+OTP — a single string that satisfies the common single-step
/// F5 login), POST `application/x-www-form-urlencoded` to the form action,
/// follow it, and re-check for `MRHSession` + `F5_ST`. Supports multi-step
/// servers (a second form gets the same submission). Bounded iterations so a
/// misbehaving server cannot loop forever.
async fn authenticate(
    conn: &mut HttpConn,
    host: &str,
    credentials: &Credentials,
) -> Result<String, F5Error> {
    let mut jar = F5CookieJar::new();
    // Current request path (no leading-slash assumptions; we keep it as a full
    // request-target string starting with `/`).
    let mut next_path = "/".to_string();
    let mut pending_post: Option<String> = None;
    // Number of HTML forms we have actually parsed (openconnect's form_order).
    let mut form_order = 0u32;
    // The password form that was filled in last: where it went, and its field
    // names.
    let mut submitted: Option<(String, Vec<String>)> = None;

    // Generous bound: redirect chains + multi-step auth still terminate.
    for _step in 0..16 {
        // Build the request. Echo ALL accumulated cookies on every request
        // (openconnect re-sends the full Cookie header each time).
        let cookie_header = jar.cookie_header_all();
        let resp = if let Some(body) = pending_post.take() {
            let mut req = HttpRequest::post_form(&next_path, host, body);
            if let Some(ch) = &cookie_header {
                req = req.with_header("Cookie", ch);
            }
            conn.request(&req).await?
        } else {
            let mut req = HttpRequest::get(&next_path, host);
            if let Some(ch) = &cookie_header {
                req = req.with_header("Cookie", ch);
            }
            conn.request(&req).await?
        };

        // Harvest cookies from this response.
        for sc in resp.header_all("set-cookie") {
            jar.ingest_set_cookie(sc);
        }

        // Success = both MRHSession and F5_ST present.
        if jar.is_authenticated() {
            return jar
                .cookie_header()
                .ok_or_else(|| F5Error::AuthFailed("inconsistent cookie state".into()));
        }

        // Redirect: openconnect follows ANY non-200 response that carries a
        // Location header, converting the method to GET (HTTP_REDIRECT_TO_GET).
        if resp.status != 200 {
            if let Some(location) = resp.header("location") {
                next_path = resolve_target(&next_path, location);
                pending_post = None; // POST -> GET on redirect
                continue;
            }
        }

        // Otherwise parse the next form and submit it.
        let html = String::from_utf8_lossy(&resp.body);
        let form = match F5AuthForm::parse(&html) {
            Some(f) => f,
            // Only an answer to the password says something about it.
            None if submitted.is_none() || resp.status >= 500 => {
                return Err(F5Error::LoginUnavailable(format!(
                    "no login form found (HTTP {}); the server may be starting, or present a \
                     SAML/JS login not yet supported",
                    resp.status
                )));
            }
            None => {
                return Err(F5Error::AuthFailed(format!(
                    "no login form found (HTTP {}); the server may present a SAML/JS login \
                     not yet supported, or credentials are wrong",
                    resp.status
                )));
            }
        };
        form_order += 1;

        // openconnect: the FIRST parsed form must be `auth_form`.
        if form_order == 1 && !form.id.is_empty() && form.id != "auth_form" {
            return Err(F5Error::AuthFailed(format!(
                "unexpected first form id '{}' (expected 'auth_form') — likely not an F5 VPN",
                form.id
            )));
        }

        let body = form.build_submission(
            &credentials.username,
            secrecy::ExposeSecret::expose_secret(&credentials.password),
        );
        // POST to the form action (resolved against the current path), or the
        // same path if the form has no action.
        next_path = if form.action.is_empty() {
            next_path.clone()
        } else {
            resolve_target(&next_path, &form.action)
        };
        // The server asks for the same again when it rejects the credentials. A
        // second try with them can only lock the account. Pages without a
        // password, such as a notice to confirm, may look alike.
        if form.fields.iter().any(|field| field.is_password()) {
            let names = form.fields.iter().map(|field| field.name.clone()).collect();
            let this = Some((next_path.clone(), names));
            if submitted == this {
                return Err(F5Error::AuthFailed(
                    "the server rejected the PIN or the one-time code".into(),
                ));
            }
            submitted = this;
        }
        pending_post = Some(body);
    }

    Err(F5Error::AuthFailed(
        "authentication did not complete (no MRHSession/F5_ST after multiple steps)".into(),
    ))
}

/// Resolve a redirect/form-action `location` against the `current` request path
/// into a new request target (path + query). Mirrors openconnect's
/// `handle_redirect`:
/// - absolute `https://host/path` → the `/path` portion (same-host assumption;
///   a different host would need a reconnect, handled by the factory),
/// - absolute path `/foo` → used as-is,
/// - relative `foo` → resolved against the directory of the current path.
fn resolve_target(current: &str, location: &str) -> String {
    let loc = location.trim();
    if loc.is_empty() || loc.starts_with('#') {
        return current.to_string();
    }

    // Absolute URL: take the path component (drop scheme + authority).
    if let Some(rest) = loc
        .strip_prefix("https://")
        .or_else(|| loc.strip_prefix("http://"))
    {
        return match rest.find('/') {
            Some(i) => rest[i..].to_string(),
            None => "/".to_string(),
        };
    }

    // Absolute path.
    if loc.starts_with('/') {
        return loc.to_string();
    }

    // Relative path: resolve against the directory of the current path.
    // Strip the current query string first.
    let current_path = current.split('?').next().unwrap_or("/");
    match current_path.rfind('/') {
        Some(i) => format!("{}/{}", &current_path[..i], loc),
        None => format!("/{loc}"),
    }
}

/// The negotiated session state needed for the data plane and teardown.
struct Session {
    /// `Cookie` header value (`MRHSession=..; F5_ST=..`) for the logout request.
    cookie_header: String,
    /// PPP magic number, for Echo-Replies.
    magic: u32,
    /// The tunnel interface name (e.g. `tun0`).
    device: String,
    /// The assigned tunnel IP, parsed (for the `Connected`/`LinkUp` events).
    parsed_ip: std::net::IpAddr,
    /// Negotiated TUN configuration.
    tun_config: TunConfig,
    /// Bytes of a frame that arrived with the end of PPP setup.
    deframer: F5Deframer,
    /// The tunnel options from the login, which a resume sends again.
    opts: F5Options,
}

/// Run the F5 control-plane handshake, emitting lifecycle events and returning
/// the [`Session`] needed to run the data plane and tear down.
async fn run_handshake(
    conn: &mut HttpConn,
    host: &str,
    server_ip: Option<Ipv4Addr>,
    device: &str,
    credentials: &Credentials,
    tx: &UnboundedSender<LifecycleEvent>,
    shared: &Arc<Mutex<Shared>>,
) -> Result<Session, F5Error> {
    // --- 1. Authenticate ---
    let _ = tx.send(LifecycleEvent::Authenticating);
    let cookie_header = authenticate(conn, host, credentials).await?;
    shared.lock().expect("poisoned").logout_cookie = Some(cookie_header.clone());
    let _ = tx.send(LifecycleEvent::SessionEstablished);

    // --- 2. Fetch config ---
    let profile_resp = conn
        .request(
            &HttpRequest::get("/vdesk/vpn/index.php3?outform=xml&client_version=2.0", host)
                .with_header("Cookie", &cookie_header),
        )
        .await?;
    let params = parse_profile(&String::from_utf8_lossy(&profile_resp.body))?;

    let options_path = format!(
        "/vdesk/vpn/connect.php3?{}&outform=xml&client_version=2.0",
        params
    );
    let options_resp = conn
        .request(&HttpRequest::get(&options_path, host).with_header("Cookie", &cookie_header))
        .await?;
    let opts = parse_options(&String::from_utf8_lossy(&options_resp.body))?;

    // --- 3. Tunnel upgrade (no Cookie; auth via sess+Z query params) and PPP ---
    // This connection must stay OPEN for PPP, so we ensure a live connection and
    // send the request directly (not through `request`, which may drop on close).
    conn.ensure_connected().await?;
    let transport = conn.current.as_mut().expect("connected for /myvpn");
    let up = open_tunnel(transport.as_mut(), host, &opts, server_ip).await?;
    let device = device.to_string();
    let tun_config = up.tun_config;

    {
        let mut g = shared.lock().expect("poisoned");
        g.alive = true;
        g.handle = Some(ConnectionHandle(HANDLE_SEQ.fetch_add(1, Ordering::SeqCst)));
        g.dns = tun_config.dns.clone();
    }

    // NOTE: `LinkUp`/`Connected` are intentionally NOT emitted here. The
    // handshake only proves the control plane + PPP negotiation succeeded; the
    // OS interface is not configured and no packets flow yet. Emitting
    // `Connected` now would lie to the user when `configure()` later fails (the
    // production "looks connected but everything hangs" bug). These events are
    // emitted from `run_data_plane` once the TUN is actually configured.
    Ok(Session {
        cookie_header,
        magic: up.magic,
        device,
        parsed_ip: up.ip,
        tun_config,
        deframer: up.deframer,
        opts,
    })
}

/// How many frames may wait for the sender. When the queue is full the pump
/// drops the packet, as a full network card queue would, and TCP inside the
/// tunnel sends it again.
const OUTBOX_FRAMES: usize = 256;

/// One tunnel connection, split so that a send waiting for room in the socket
/// buffer never holds up the pump. A sender task owns the writing half.
struct Link {
    reader: Box<dyn TransportReader>,
    outbox: mpsc::Sender<Vec<u8>>,
    sender: SenderTask,
    /// Reads the socket's TCP state. The pump takes it.
    watch: Option<Box<dyn crate::vpn::transport::SendWatch>>,
    local_ip: Option<IpAddr>,
}

impl Link {
    fn new(transport: Box<dyn Transport>) -> Self {
        let watch = transport.send_watch();
        let local_ip = transport.local_addr().map(|addr| addr.ip());
        let (reader, mut writer) = transport.split();
        let (outbox, mut queue) = mpsc::channel::<Vec<u8>>(OUTBOX_FRAMES);
        let handle = tokio::spawn(async move {
            while let Some(frame) = queue.recv().await {
                if writer.send(&frame).await.is_err() {
                    return;
                }
            }
            let _ = writer.close().await;
        });
        let sender = SenderTask {
            handle,
            done: false,
        };
        Self {
            reader,
            outbox,
            sender,
            watch,
            local_ip,
        }
    }

    /// Queue a frame for the sender. Returns `false` once the connection can no
    /// longer send.
    fn queue(&self, frame: Vec<u8>) -> bool {
        match self.outbox.try_send(frame) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Send `last` after the queued frames, then close the connection. Gives
    /// up after `deadline`, because the connection may sit on a dead path.
    async fn close(self, last: Option<Vec<u8>>, deadline: Duration) {
        let Self {
            reader,
            outbox,
            mut sender,
            ..
        } = self;
        if let Some(frame) = last {
            let _ = outbox.try_send(frame);
        }
        drop(outbox);
        let _ = tokio::time::timeout(deadline, sender.finished()).await;
        drop(reader);
    }
}

/// The task that writes a [`Link`]'s frames. Dropping it stops the task.
struct SenderTask {
    handle: tokio::task::JoinHandle<()>,
    done: bool,
}

impl SenderTask {
    /// Wait until the task ends: its queue closed, or a send failed. Once it
    /// has ended, this waits forever.
    async fn finished(&mut self) {
        if self.done {
            std::future::pending::<()>().await;
        }
        let _ = (&mut self.handle).await;
        self.done = true;
    }
}

impl Drop for SenderTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Configure the host for the tunnel, then pump packets until a stop. Runs
/// until [`disconnect`](NativeF5Backend::disconnect) signals `shutdown` or the
/// TUN device closes.
///
/// - OS → tunnel: read an IP packet from the TUN device, F5-encapsulate it, send
///   it over the transport.
/// - tunnel → OS: read from the transport, F5-decapsulate, and write each IP
///   packet to the TUN device (ignoring any residual PPP control frames).
async fn run_data_plane(
    link: &mut Option<Link>,
    tun: &mut dyn TunDevice,
    dns: &mut dyn DnsApplier,
    session: &mut Session,
    ticket: Option<ResumeTicket>,
    channels: &mut SessionChannels,
) -> crate::vpn::backend::DisconnectReason {
    let tx = &channels.events;
    let shared = &channels.shared;
    // Configure the OS interface with the negotiated parameters. This is the
    // step that actually makes the tunnel usable (address, MTU, routes). If it
    // fails we must NOT pretend to be connected: surface a `Failed` event so
    // the supervisor/CLI reacts, instead of silently leaving a dead tunnel
    // (the production "looks connected but everything hangs" bug).
    if let Err(e) = tun.configure(&session.tun_config).await {
        crate::vpn::f5::http::debug_log!("[tun-cfg] ERROR: interface configuration failed: {e}");
        let _ = tx.send(LifecycleEvent::Failed {
            kind: FailureKind::Network,
            detail: format!("failed to configure tunnel interface: {e}"),
        });
        return crate::vpn::backend::DisconnectReason::ServerClosed;
    }

    // Capture the host-teardown plan now that `configure` has recorded the
    // link/route/rp_filter mutations, so the CLI can persist it for an
    // out-of-process `akon vpn off` (works even if this process is SIGKILL'd).
    let mut plan = tun.teardown_plan();

    // Apply the negotiated DNS servers/search domains to the host resolver
    // (systemd-resolved on Fedora/Ubuntu, with fallbacks). Log failures — a
    // working data plane is useless if names don't resolve via the VPN DNS.
    // Only record a DNS-revert in the teardown plan when the applier ACTUALLY
    // mutates the host resolver (the real SystemDnsApplier) AND the apply
    // succeeded — so a NoopDns / test / container run never schedules a
    // `resolvectl` call against the un-namespaced host resolver.
    if !session.tun_config.dns.is_empty() {
        match dns.apply(&session.device, &session.tun_config).await {
            Ok(()) => {
                if crate::vpn::f5::http::debug_enabled() {
                    crate::vpn::f5::http::debug_log!(
                        "[dns] applied: servers={:?} domains={:?} on {}",
                        session.tun_config.dns,
                        session.tun_config.domains,
                        session.device
                    );
                }
                if dns.mutates_host() {
                    plan.dns_iface = Some(session.device.clone());
                }
            }
            Err(e) => {
                // Always visible: DNS failure means VPN-only names won't resolve.
                crate::vpn::f5::http::debug_log!(
                    "[dns] WARNING: failed to apply VPN DNS: {e} — names may not resolve"
                )
            }
        }
    }

    // Publish the finalized plan (now including DNS revert if applicable).
    {
        let mut g = shared.lock().expect("poisoned");
        g.teardown_plan = plan;
    }

    // The OS interface is now configured and packets can flow: announce
    // `LinkUp` then `Connected`. This is the first point at which the tunnel is
    // genuinely usable.
    let _ = tx.send(LifecycleEvent::LinkUp {
        ip: session.parsed_ip,
        device: session.device.clone(),
    });
    let _ = tx.send(LifecycleEvent::Connected {
        ip: session.parsed_ip,
        device: session.device.clone(),
    });

    // Run the pump until it exits, then always revert DNS. The exit reason tells
    // the caller whether WE requested the disconnect or the tunnel dropped.
    let mut pump = Pump {
        tun,
        channels,
        ticket,
        config: session.tun_config.clone(),
        ip: session.parsed_ip,
        device: session.device.clone(),
        reported: false,
    };
    let reason = pump
        .run(link, session.magic, std::mem::take(&mut session.deframer))
        .await;
    let _ = dns.revert(&session.device).await;
    reason
}

/// Under `AKON_F5_DEBUG`, log a throughput summary every this many packets
/// (per direction) instead of dumping every packet's bytes — a 20-min soak
/// produced ~150k per-packet lines (32 MB) that buried the lifecycle/keepalive
/// facts we actually care about.
const DATA_LOG_EVERY: u64 = 500;

/// How long a whole resume attempt may take. It needs about 8 round trips, so it
/// still works at 500 ms each.
const RESUME_DEADLINE: Duration = Duration::from_secs(5);

/// Why a resume did not switch the tunnel to a new connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResumeError {
    /// The server answered `/myvpn` with something other than the tunnel
    /// upgrade, usually because the session expired.
    #[error("the server refused the resume with HTTP {status}, {} s after the tunnel last carried traffic", idle.as_secs())]
    Refused {
        /// The HTTP status of the answer.
        status: u16,
        /// Time since the tunnel last carried traffic, suspended time included.
        idle: Duration,
    },
    /// The resumed tunnel has a different address, DNS servers or routes, so
    /// the host configuration has to be rebuilt.
    #[error("the resumed tunnel has a different address, DNS servers or routes")]
    Mismatch,
    /// The attempt failed or ran out of time.
    #[error("resume failed: {0}")]
    Failed(String),
    /// No session is running, or it cannot open new connections.
    #[error("no session to resume")]
    NoSession,
}

/// Where a session task sends the answer to one resume request.
type ResumeReply = oneshot::Sender<Result<(), ResumeError>>;

/// Everything a resume needs, kept from the login.
#[derive(Clone)]
struct ResumeTicket {
    factory: Arc<dyn TransportFactory>,
    host: String,
    opts: F5Options,
    server_ip: Option<Ipv4Addr>,
}

/// A tunnel whose `/myvpn` upgrade and PPP setup finished.
struct TunnelUp {
    magic: u32,
    deframer: F5Deframer,
    tun_config: TunConfig,
    ip: IpAddr,
}

/// A new connection that carries a resumed tunnel.
struct Resumed {
    transport: Box<dyn Transport>,
    up: TunnelUp,
}

/// A pending resume attempt.
type Attempt =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Resumed, ResumeError>> + Send>>;

/// Send `/myvpn` on `transport` and run PPP to the network phase.
async fn open_tunnel(
    transport: &mut dyn Transport,
    host: &str,
    opts: &F5Options,
    server_ip: Option<Ipv4Addr>,
) -> Result<TunnelUp, F5Error> {
    let myvpn = build_myvpn_path(opts);
    let upgrade = send_request(transport, &HttpRequest::get(&myvpn, host)).await?;
    if upgrade.status != 200 && upgrade.status != 201 {
        return Err(F5Error::TunnelUpgradeRejected(upgrade.status));
    }
    let assigned_ip = upgrade
        .header("x-vpn-client-ip")
        .map(|s| s.to_string())
        .unwrap_or_default();

    let (negotiator, deframer) = run_ppp(transport, &upgrade.leftover).await?;

    // Prefer the PPP-negotiated address; fall back to the header-assigned one.
    let ip = negotiator
        .negotiated_ipv4()
        .map(|o| Ipv4Addr::from(o).to_string())
        .or(if assigned_ip.is_empty() {
            None
        } else {
            Some(assigned_ip)
        })
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let parsed_ip = ip
        .parse()
        .unwrap_or_else(|_| "0.0.0.0".parse().expect("valid"));

    let tun_config = TunConfig {
        ipv4: Some(ip),
        // Derive the MTU from the negotiated MRU (was a fixed 1400).
        mtu: Some(negotiator.negotiated_mtu()),
        dns: negotiator
            .dns_servers()
            .into_iter()
            .map(|o| Ipv4Addr::from(o).to_string())
            .collect(),
        domains: opts.domains.clone(),
        routes: opts.routes.clone(),
        default_gateway: opts.default_gateway,
        // Full-tunnel mode pins packets for the server to the original gateway,
        // which keeps the encrypted tunnel off the tunnel.
        server_ip: server_ip.map(|ip| ip.to_string()),
    };
    Ok(TunnelUp {
        magic: negotiator.magic(),
        deframer,
        tun_config,
        ip: parsed_ip,
    })
}

/// Open a new connection to the pinned server and resume the session on it.
/// The server ends the old tunnel once this one is up.
async fn resume_session(ticket: ResumeTicket) -> Result<Resumed, ResumeError> {
    let attempt = async {
        let mut transport = ticket
            .factory
            .connect()
            .await
            .map_err(|e| ResumeError::Failed(format!("connect: {e}")))?;
        let up = open_tunnel(
            transport.as_mut(),
            &ticket.host,
            &ticket.opts,
            ticket.server_ip,
        )
        .await
        .map_err(|e| match e {
            F5Error::TunnelUpgradeRejected(status) => ResumeError::Refused {
                status,
                idle: Duration::ZERO,
            },
            e => ResumeError::Failed(e.to_string()),
        })?;
        Ok(Resumed { transport, up })
    };
    tokio::time::timeout(RESUME_DEADLINE, attempt)
        .await
        .unwrap_or_else(|_| {
            Err(ResumeError::Failed(format!(
                "resume took longer than {RESUME_DEADLINE:?}"
            )))
        })
}

/// Whether a resumed tunnel can take over the host configuration in place:
/// same address, DNS servers and routes.
fn same_host_config(running: &TunConfig, resumed: &TunConfig) -> bool {
    running.ipv4 == resumed.ipv4 && running.dns == resumed.dns && running.routes == resumed.routes
}

/// What happened on the tunnel connection.
enum LinkEvent {
    Received(usize),
    Lost(TunnelFault),
}

/// Wait for data or a failure on `link`. Waits forever while no link exists.
async fn next_link_event(link: &mut Option<Link>, buf: &mut [u8]) -> LinkEvent {
    let Some(link) = link else {
        return std::future::pending().await;
    };
    tokio::select! {
        read = link.reader.recv(buf) => match read {
            Ok(0) => LinkEvent::Lost(TunnelFault::Closed),
            Ok(n) => LinkEvent::Received(n),
            Err(_) => LinkEvent::Lost(TunnelFault::ReceiveFailed),
        },
        _ = link.sender.finished() => LinkEvent::Lost(TunnelFault::SendFailed),
    }
}

/// Wait for the pending resume attempt. Waits forever while none is pending.
async fn finish(attempt: &mut Option<Attempt>) -> Result<Resumed, ResumeError> {
    let Some(pending) = attempt else {
        return std::future::pending().await;
    };
    let result = pending.as_mut().await;
    *attempt = None;
    result
}

/// The data-plane pump: moves packets between the TUN device and the tunnel
/// connection until a stop, and resumes the session over a new connection when
/// the supervisor asks.
///
/// When the connection is lost, the TUN device and the host configuration stay
/// in place and packets are dropped until a resume takes over. At most one
/// resume attempt is in flight; requests that arrive meanwhile share its result.
///
/// The [`Liveness`] timers flag a connection that stopped carrying traffic
/// while TCP still holds it open. That connection stays in use until a resume
/// replaces it, since the path may come back first.
struct Pump<'a> {
    tun: &'a mut dyn TunDevice,
    channels: &'a mut SessionChannels,
    ticket: Option<ResumeTicket>,
    /// The host configuration in place.
    config: TunConfig,
    ip: IpAddr,
    device: String,
    /// Whether the supervisor has heard of a fault since the connection took
    /// over. It recovers until a resume succeeds, so one report is enough.
    reported: bool,
}

impl Pump<'_> {
    /// Run until a stop or until the TUN device closes.
    async fn run(
        &mut self,
        link: &mut Option<Link>,
        mut magic: u32,
        mut deframer: F5Deframer,
    ) -> crate::vpn::backend::DisconnectReason {
        use crate::vpn::backend::DisconnectReason;
        use crate::vpn::f5::http::debug_log;

        let mut tun_buf = vec![0u8; 4096];
        let mut net_buf = vec![0u8; 4096];
        let debug = crate::vpn::f5::http::debug_enabled();
        let (mut out_pkts, mut in_pkts) = (0u64, 0u64);
        let mut attempt: Option<Attempt> = None;
        let mut waiting: Vec<ResumeReply> = Vec::new();
        let mut liveness = Liveness::new(link.as_mut().and_then(|current| current.watch.take()));
        self.publish_local_ip(link.as_ref());
        // Packets for the server that the routes send into the tun would loop:
        // the pin route is gone until the network watch puts it back.
        let loop_guard = self
            .config
            .server_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .map(|ip| ip.octets());
        let mut loops_dropped = 0u64;

        loop {
            tokio::select! {
                _ = self.channels.shutdown.notified() => return DisconnectReason::UserRequested,

                r = self.tun.read_packet(&mut tun_buf) => match r {
                    Ok(0) | Err(_) => {
                        debug_log!("[f5-data] session ended: TUN device closed");
                        return DisconnectReason::LinkLost;
                    }
                    Ok(n) if loop_guard.is_some_and(|server| to_server(&tun_buf[..n], server)) => {
                        loops_dropped += 1;
                        if loops_dropped == 1 {
                            debug_log!("[f5-data] dropped a packet for the VPN server that the routes sent into the tunnel");
                        }
                    }
                    Ok(n) => {
                        out_pkts += 1;
                        if debug && out_pkts % DATA_LOG_EVERY == 0 {
                            debug_log!("[f5-data] throughput: out={out_pkts} in={in_pkts} pkts");
                        }
                        let frame = f5_encap(&wrap_ip_in_ppp(&tun_buf[..n]));
                        if let Some(current) = link.as_ref() {
                            if current.queue(frame) {
                                liveness.sent();
                            } else {
                                self.lose(link, &mut liveness, TunnelFault::SendFailed);
                            }
                        }
                    }
                },

                event = next_link_event(link, &mut net_buf) => match event {
                    LinkEvent::Lost(fault) => self.lose(link, &mut liveness, fault),
                    LinkEvent::Received(n) => {
                        liveness.received(n);
                        let Ok(frames) = deframer.push(&net_buf[..n]) else {
                            continue;
                        };
                        for ppp in frames {
                            if let Some(ip_packet) = ppp_payload_if_ip(&ppp) {
                                in_pkts += 1;
                                if debug && in_pkts % DATA_LOG_EVERY == 0 {
                                    debug_log!(
                                        "[f5-data] throughput: out={out_pkts} in={in_pkts} pkts"
                                    );
                                }
                                let _ = self.tun.write_packet(ip_packet).await;
                            } else if let Some(reply) = echo_reply(&ppp, magic) {
                                if debug {
                                    debug_log!("[f5-data] keepalive: replied to server Echo-Request");
                                }
                                liveness.polled();
                                match link.as_ref().map(|current| current.queue(reply)) {
                                    Some(true) => liveness.sent(),
                                    Some(false) => {
                                        self.lose(link, &mut liveness, TunnelFault::SendFailed)
                                    }
                                    None => {}
                                }
                            } else if let Some(ack) = terminate_ack(&ppp) {
                                self.end(link, &mut liveness, ack);
                                break;
                            }
                        }
                    }
                },

                suspicion = liveness.suspect(), if link.is_some() => {
                    let fault = match suspicion {
                        Suspicion::Unacknowledged(waited) => {
                            debug_log!(
                                "[f5-data] path suspect: sent data waited {:.1} s for an acknowledgement",
                                waited.as_secs_f64()
                            );
                            TunnelFault::Unacknowledged
                        }
                        Suspicion::Silent(quiet) => {
                            debug_log!(
                                "[f5-data] path suspect: nothing arrived for {:.0} s",
                                quiet.as_secs_f64()
                            );
                            TunnelFault::Silent
                        }
                    };
                    if let Some(tcp) = liveness.describe() {
                        let local = link.as_ref().and_then(|l| l.local_ip);
                        let local = local.map_or_else(|| "unknown".into(), |ip| ip.to_string());
                        debug_log!("[f5-data] the connection then: local={local} {tcp}");
                    }
                    self.report(fault);
                }

                Some(reply) = self.channels.resumes.recv() => {
                    match (&attempt, &self.ticket) {
                        (Some(_), _) => waiting.push(reply),
                        (None, Some(ticket)) => {
                            attempt = Some(Box::pin(resume_session(ticket.clone())));
                            waiting.push(reply);
                        }
                        (None, None) => {
                            let _ = reply.send(Err(ResumeError::NoSession));
                        }
                    }
                }

                result = finish(&mut attempt) => {
                    let outcome = match result {
                        Ok(resumed) if same_host_config(&self.config, &resumed.up.tun_config) => {
                            // Takeover: drop the old connection with no logout and no
                            // LCP Terminate-Request, since either would end the session.
                            let mut taken = Link::new(resumed.transport);
                            liveness.restart(taken.watch.take());
                            *link = Some(taken);
                            self.publish_local_ip(link.as_ref());
                            magic = resumed.up.magic;
                            deframer = resumed.up.deframer;
                            self.reported = false;
                            debug_log!("[f5-data] resumed the session on a new connection");
                            let _ = self.channels.events.send(LifecycleEvent::Connected {
                                ip: self.ip,
                                device: self.device.clone(),
                            });
                            Ok(())
                        }
                        Ok(_) => Err(ResumeError::Mismatch),
                        Err(ResumeError::Refused { status, .. }) => Err(ResumeError::Refused {
                            status,
                            idle: liveness.idle(),
                        }),
                        Err(e) => Err(e),
                    };
                    for reply in waiting.drain(..) {
                        let _ = reply.send(outcome.clone());
                    }
                }
            }
        }
    }

    /// Forget a connection that can no longer carry the tunnel, and tell the
    /// supervisor.
    fn lose(&mut self, link: &mut Option<Link>, liveness: &mut Liveness, fault: TunnelFault) {
        if link.take().is_some() {
            liveness.detach();
            crate::vpn::f5::http::debug_log!("[f5-data] tunnel connection lost: {fault}");
            self.report(fault);
        }
    }

    /// Obey the server's Terminate-Request: answer it, close the connection and
    /// tell the supervisor. The server carries nothing more on this connection
    /// and leaves it open.
    ///
    /// The server sends one 30 s after a resume took over a tunnel that it still
    /// held, as after a roam. A resume right after it lasts.
    fn end(&mut self, link: &mut Option<Link>, liveness: &mut Liveness, ack: Vec<u8>) {
        if let Some(ended) = link.take() {
            liveness.detach();
            tokio::spawn(ended.close(Some(ack), CLOSE_DEADLINE));
            let fault = TunnelFault::Terminated;
            crate::vpn::f5::http::debug_log!("[f5-data] tunnel connection lost: {fault}");
            self.report(fault);
        }
    }

    /// Record the local address of the connection that carries the tunnel.
    fn publish_local_ip(&self, link: Option<&Link>) {
        if let Some(current) = link {
            self.channels.shared.lock().expect("poisoned").local_ip = current.local_ip;
        }
    }

    /// Tell the supervisor about `fault`, unless it already recovers.
    fn report(&mut self, fault: TunnelFault) {
        if !self.reported {
            self.reported = true;
            let _ = self
                .channels
                .events
                .send(LifecycleEvent::HealthDegraded { fault });
        }
    }
}

/// Whether an IP packet from the tun is IPv4 and addressed to `server`.
fn to_server(packet: &[u8], server: [u8; 4]) -> bool {
    packet.len() >= 20 && packet[0] >> 4 == 4 && packet[16..20] == server
}

/// The Echo-Reply for a server LCP Echo-Request, or `None` for any other frame.
fn echo_reply(ppp: &[u8], magic: u32) -> Option<Vec<u8>> {
    use crate::vpn::f5::ppp::{build_ncp_frame, lcp_echo_reply, parse_ppp_frame, ECHOREQ, PPP_LCP};
    let pkt = parse_ppp_frame(ppp).ok()?;
    (pkt.proto == PPP_LCP && pkt.code == ECHOREQ)
        .then(|| f5_encap(&build_ncp_frame(&lcp_echo_reply(pkt.id, magic, &[]))))
}

/// The Terminate-Ack for a server LCP Terminate-Request, or `None` for any other
/// frame.
fn terminate_ack(ppp: &[u8]) -> Option<Vec<u8>> {
    use crate::vpn::f5::ppp::{
        build_ncp_frame, lcp_terminate_ack, parse_ppp_frame, PPP_LCP, TERMREQ,
    };
    let pkt = parse_ppp_frame(ppp).ok()?;
    (pkt.proto == PPP_LCP && pkt.code == TERMREQ)
        .then(|| f5_encap(&build_ncp_frame(&lcp_terminate_ack(pkt.id))))
}

/// The channels a session task shares with its [`NativeF5Backend`].
struct SessionChannels {
    events: UnboundedSender<LifecycleEvent>,
    shared: Arc<Mutex<Shared>>,
    shutdown: Arc<Notify>,
    resumes: mpsc::Receiver<ResumeReply>,
}

fn wrap_ip_in_ppp(ip_packet: &[u8]) -> Vec<u8> {
    let proto: u16 = if ip_packet.first().map(|b| b >> 4) == Some(6) {
        0x0057
    } else {
        0x0021
    };
    let mut frame = Vec::with_capacity(ip_packet.len() + 4);
    frame.push(0xff);
    frame.push(0x03);
    frame.extend_from_slice(&proto.to_be_bytes());
    frame.extend_from_slice(ip_packet);
    frame
}

/// If a PPP frame carries an IP (0x21) or IPv6 (0x57) payload, return the inner
/// IP packet (after the `FF 03 proto` header). Otherwise `None` (control frame).
fn ppp_payload_if_ip(frame: &[u8]) -> Option<&[u8]> {
    // Tolerate optional FF 03 prefix.
    let rest = if frame.len() >= 2 && frame[0] == 0xff && frame[1] == 0x03 {
        &frame[2..]
    } else {
        frame
    };
    // Protocol is 1 byte if the low bit is set (PFC), else 2 bytes.
    if rest.is_empty() {
        return None;
    }
    let (proto, payload) = if rest[0] & 0x01 == 1 {
        (rest[0] as u16, &rest[1..])
    } else if rest.len() >= 2 {
        (u16::from_be_bytes([rest[0], rest[1]]), &rest[2..])
    } else {
        return None;
    };
    match proto {
        0x0021 | 0x0057 => Some(payload), // IPv4 / IPv6
        _ => None,
    }
}

/// How long the old tunnel connection gets to send the LCP Terminate-Request
/// and close. It may sit on a dead path.
const CLOSE_DEADLINE: Duration = Duration::from_secs(1);

/// How long the logout at a stop may take, over a fresh connection.
const LOGOUT_DEADLINE: Duration = Duration::from_secs(3);

/// Close the tunnel connection. On a stop, also end the session on the server.
///
/// After `/myvpn` the tunnel connection carries PPP, so the server would not
/// read an HTTP logout sent on it. The logout goes over a fresh connection from
/// `factory`. A tunnel that dropped on its own keeps its session, so a later
/// connection can resume it.
async fn close_session(
    link: Option<Link>,
    factory: Option<Arc<dyn TransportFactory>>,
    host: &str,
    cookie_header: &str,
    logout: bool,
) {
    let terminate = logout.then(|| {
        f5_encap(&crate::vpn::f5::ppp::build_ncp_frame(
            &lcp_terminate_request(0xfe),
        ))
    });
    if let Some(link) = link {
        link.close(terminate, CLOSE_DEADLINE).await;
    }

    let Some(factory) = factory.filter(|_| logout) else {
        return;
    };
    let logout = HttpRequest::get("/vdesk/hangup.php3?hangup_error=1", host)
        .with_header("Cookie", cookie_header);
    let result = tokio::time::timeout(LOGOUT_DEADLINE, async move {
        let mut fresh = factory
            .connect()
            .await
            .map_err(|e| F5Error::MalformedHttp(format!("connect failed: {e}")))?;
        let response = send_request(fresh.as_mut(), &logout).await;
        let _ = fresh.close().await;
        response
    })
    .await;
    match result {
        Ok(Ok(response)) => {
            tracing::info!(status = response.status, "logged out of the VPN session")
        }
        Ok(Err(e)) => tracing::warn!("logout failed: {e}"),
        Err(_) => tracing::warn!("logout got no answer within {LOGOUT_DEADLINE:?}"),
    }
}

/// Build the `/myvpn` tunnel-upgrade path. No cookies; auth via `sess` + `Z`.
fn build_myvpn_path(opts: &F5Options) -> String {
    let sid = opts.session_id.clone().unwrap_or_default();
    let urz = opts.ur_z.clone().unwrap_or_default();
    let hostname_b64 = BASE64.encode(b"localhost");
    format!(
        "/myvpn?sess={}&hdlc_framing={}&ipv4={}&ipv6={}&Z={}&hostname={}",
        sid,
        if opts.hdlc_framing { "yes" } else { "no" },
        if opts.ipv4 { "yes" } else { "no" },
        if opts.ipv6 { "yes" } else { "no" },
        urz,
        hostname_b64,
    )
}

/// Run PPP LCP+IPCP negotiation over the (now raw) transport until "network up",
/// returning the negotiator (carrying the negotiated IP/DNS/magic).
///
/// `prebuffered` carries any bytes the server coalesced after the `/myvpn`
/// response (the start of the PPP stream on a real TLS connection); they are
/// processed before reading more from the transport.
/// Negotiate PPP and return the negotiator with the deframer. The deframer may
/// hold the start of a frame that arrived with the last setup bytes, so the data
/// plane must continue from it.
async fn run_ppp(
    transport: &mut dyn Transport,
    prebuffered: &[u8],
) -> Result<(PppNegotiator, F5Deframer), F5Error> {
    let mut negotiator = PppNegotiator::new();
    let mut deframer = F5Deframer::new();

    // Send the initial LCP Config-Request(s).
    for frame in negotiator.start() {
        let wire = f5_encap(&frame);
        send_all(transport, &wire).await?;
    }

    // Process any pre-buffered PPP bytes first.
    if !prebuffered.is_empty() {
        drive_ppp_bytes(transport, &mut negotiator, &mut deframer, prebuffered).await?;
    }

    let mut buf = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    loop {
        if matches!(negotiator.phase(), PppPhase::Up) {
            return Ok((negotiator, deframer));
        }
        if matches!(negotiator.phase(), PppPhase::Terminated) {
            return Err(F5Error::MalformedPpp("PPP terminated during setup".into()));
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(F5Error::MalformedPpp("PPP negotiation timed out".into()));
        }

        let n = match tokio::time::timeout(remaining, transport.recv(&mut buf)).await {
            Ok(Ok(0)) => return Err(F5Error::MalformedPpp("transport closed during PPP".into())),
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(F5Error::MalformedHttp(format!("recv: {}", e))),
            Err(_) => return Err(F5Error::MalformedPpp("PPP negotiation timed out".into())),
        };

        drive_ppp_bytes(transport, &mut negotiator, &mut deframer, &buf[..n]).await?;
    }
}

/// Decode F5 frames from `bytes` and feed each through the negotiator, sending
/// any replies it produces. `deframer` keeps a frame that `bytes` ends inside.
///
/// Tolerant by design (matching openconnect): a frame that fails to decap or
/// parse is logged and skipped rather than failing the whole session. Only a
/// genuinely fatal transport condition aborts PPP.
async fn drive_ppp_bytes(
    transport: &mut dyn Transport,
    negotiator: &mut PppNegotiator,
    deframer: &mut F5Deframer,
    bytes: &[u8],
) -> Result<(), F5Error> {
    if crate::vpn::f5::http::debug_enabled() {
        eprintln!(
            "[f5-ppp] <<< {} raw bytes: {}",
            bytes.len(),
            hex_preview(bytes, 64)
        );
    }

    let frames = match deframer.push(bytes) {
        Ok(f) => f,
        Err(e) => {
            if crate::vpn::f5::http::debug_enabled() {
                eprintln!("[f5-ppp] decap error (skipping): {e}");
            }
            return Ok(());
        }
    };

    for ppp_frame in frames {
        if crate::vpn::f5::http::debug_enabled() {
            eprintln!(
                "[f5-ppp]   frame {} bytes: {}",
                ppp_frame.len(),
                hex_preview(&ppp_frame, 48)
            );
        }
        match negotiator.on_frame(&ppp_frame) {
            Ok(replies) => {
                for reply in replies {
                    let wire = f5_encap(&reply);
                    send_all(transport, &wire).await?;
                }
            }
            Err(e) => {
                // A single unparseable frame must not kill the session.
                if crate::vpn::f5::http::debug_enabled() {
                    eprintln!("[f5-ppp]   frame parse error (skipping): {e}");
                }
            }
        }
    }
    Ok(())
}

/// Render up to `max` bytes of `data` as space-separated hex for diagnostics.
fn hex_preview(data: &[u8], max: usize) -> String {
    let shown = data.len().min(max);
    let mut s: String = data[..shown].iter().map(|b| format!("{b:02x} ")).collect();
    if data.len() > max {
        s.push_str(&format!("... (+{} more)", data.len() - max));
    }
    s.trim_end().to_string()
}

async fn send_all(transport: &mut dyn Transport, data: &[u8]) -> Result<(), F5Error> {
    transport
        .send(data)
        .await
        .map_err(|e| F5Error::MalformedHttp(format!("send: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vpn::f5::config::F5Options;

    /// A backend logged in to an in-memory test server, and its parts.
    #[cfg(feature = "test-actors")]
    struct TestSession {
        backend: NativeF5Backend,
        events: UnboundedReceiver<LifecycleEvent>,
        actor: Arc<crate::vpn::testkit::f5_server_actor::F5ServerActor>,
        tun: crate::vpn::testkit::fake_tun::FakeTunHandle,
    }

    #[cfg(feature = "test-actors")]
    impl TestSession {
        async fn connect(script: crate::vpn::testkit::f5_server_actor::F5ServerScript) -> Self {
            use crate::vpn::backend::Credentials;
            use crate::vpn::testkit::f5_server_actor::{ActorFactory, F5ServerActor};
            use crate::vpn::testkit::fake_tun::FakeTun;

            let actor = Arc::new(F5ServerActor::new(script));
            let (tun, tun_handle) = FakeTun::new();
            let mut backend = NativeF5Backend::with_factory_and_parts(
                Box::new(ActorFactory::new(Arc::clone(&actor))),
                Box::new(tun),
                Box::new(NoopDns),
                "vpn.example.com",
            );
            let events = backend
                .connect(Credentials::new("tester", "1234567890"))
                .unwrap();
            let mut session = Self {
                backend,
                events,
                actor,
                tun: tun_handle,
            };
            session
                .next(|e| matches!(e, LifecycleEvent::Connected { .. }))
                .await;
            session
        }

        /// Wait for the first event that `wanted` accepts.
        async fn next(&mut self, wanted: impl Fn(&LifecycleEvent) -> bool) -> LifecycleEvent {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = self.events.recv().await.expect("the session ended");
                    if wanted(&event) {
                        return event;
                    }
                }
            })
            .await
            .expect("the event arrives")
        }

        /// Send a packet from the OS and wait for the server's echo of it.
        async fn round_trip(&self) {
            let mut packet = vec![0u8; 20];
            packet[0] = 0x45;
            packet[3] = 20;
            let before = self.tun.packets_to_os().len();
            self.tun.inject_from_os(packet);
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.tun.packets_to_os().len() == before {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the echo arrives through the tunnel");
        }
    }

    /// Log in to a server that follows `script`, and return how it ends.
    #[cfg(feature = "test-actors")]
    async fn failed_login(
        script: crate::vpn::testkit::f5_server_actor::F5ServerScript,
    ) -> (
        FailureKind,
        Arc<crate::vpn::testkit::f5_server_actor::F5ServerActor>,
    ) {
        use crate::vpn::backend::Credentials;
        use crate::vpn::testkit::f5_server_actor::{ActorFactory, F5ServerActor};
        use crate::vpn::testkit::fake_tun::FakeTun;

        let actor = Arc::new(F5ServerActor::new(script));
        let mut backend = NativeF5Backend::with_factory_and_parts(
            Box::new(ActorFactory::new(Arc::clone(&actor))),
            Box::new(FakeTun::new().0),
            Box::new(NoopDns),
            "vpn.example.com",
        );
        let mut events = backend
            .connect(Credentials::new("tester", "1234567890"))
            .unwrap();
        loop {
            match events.recv().await.expect("the login ends") {
                LifecycleEvent::Failed { kind, .. } => return (kind, actor),
                other => assert!(!matches!(other, LifecycleEvent::Connected { .. })),
            }
        }
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn rejected_credentials_are_sent_once() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let (kind, actor) = failed_login(F5ServerScript::auth_failure()).await;

        assert_eq!(kind, FailureKind::Authentication);
        assert_eq!(actor.submissions(), 1, "a repeat can lock the account");
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn pages_that_look_alike_before_the_password_are_no_rejection() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let session = TestSession::connect(F5ServerScript {
            notices: 3,
            ..F5ServerScript::default()
        })
        .await;

        assert_eq!(session.actor.submissions(), 1);
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn a_server_that_still_starts_does_not_reject_the_credentials() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let (kind, actor) = failed_login(F5ServerScript {
            starting: true,
            ..F5ServerScript::default()
        })
        .await;

        assert_eq!(kind, FailureKind::Network, "akon tries again later");
        assert_eq!(actor.submissions(), 0);
    }

    /// Serves the login, never answers the first request after it, and serves
    /// everything after that.
    #[cfg(feature = "test-actors")]
    struct StallsAfterLogin {
        inner: crate::vpn::testkit::f5_server_actor::ActorFactory,
        connections: std::sync::atomic::AtomicU32,
    }

    #[cfg(feature = "test-actors")]
    #[async_trait::async_trait]
    impl TransportFactory for StallsAfterLogin {
        async fn connect(&self) -> std::io::Result<Box<dyn Transport>> {
            // The login takes three: the redirect, the form and the answer.
            if self.connections.fetch_add(1, Ordering::SeqCst) == 3 {
                std::future::pending::<()>().await;
            }
            self.inner.connect().await
        }
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_handshake_logs_out_at_once() {
        use crate::vpn::backend::{Credentials, DisconnectReason};
        use crate::vpn::testkit::f5_server_actor::{ActorFactory, F5ServerActor, F5ServerScript};
        use crate::vpn::testkit::fake_tun::FakeTun;

        let actor = Arc::new(F5ServerActor::new(F5ServerScript::default()));
        let mut backend = NativeF5Backend::with_factory_and_parts(
            Box::new(StallsAfterLogin {
                inner: ActorFactory::new(Arc::clone(&actor)),
                connections: Default::default(),
            }),
            Box::new(FakeTun::new().0),
            Box::new(NoopDns),
            "vpn.example.com",
        );
        let mut events = backend
            .connect(Credentials::new("tester", "1234567890"))
            .unwrap();
        while events.recv().await.unwrap() != LifecycleEvent::SessionEstablished {}
        let started = tokio::time::Instant::now();

        backend.disconnect().unwrap();

        let end = loop {
            match events.recv().await.expect("the session reports its end") {
                LifecycleEvent::Disconnected { reason } => break reason,
                other => assert!(!matches!(other, LifecycleEvent::Connected { .. })),
            }
        };
        assert_eq!(end, DisconnectReason::UserRequested);
        assert_eq!(actor.logouts(), 1, "the server keeps no session");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn a_resume_takes_the_tunnel_over_in_place() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let mut session = TestSession::connect(F5ServerScript::default()).await;

        session.backend.resume().await.unwrap();

        assert_eq!(session.actor.upgrades(), 2, "one login tunnel, one resume");
        session
            .next(|e| matches!(e, LifecycleEvent::Connected { .. }))
            .await;
        session.round_trip().await;
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn a_lost_connection_keeps_the_tun_until_a_resume() {
        use crate::vpn::testkit::f5_server_actor::{ActorFactory, F5ServerScript};

        let mut session = TestSession::connect(F5ServerScript::default()).await;
        // Another tunnel takes the session over, so the server ends this one.
        let mut rival = ActorFactory::new(Arc::clone(&session.actor))
            .connect()
            .await
            .unwrap();
        rival
            .send(b"GET /myvpn?sess=x HTTP/1.1\r\nHost: vpn.example.com\r\n\r\n")
            .await
            .unwrap();

        session
            .next(|e| matches!(e, LifecycleEvent::HealthDegraded { .. }))
            .await;
        session.backend.resume().await.unwrap();

        assert_eq!(session.actor.upgrades(), 3);
        session.round_trip().await;
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn requests_during_a_resume_share_one_attempt() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let session = TestSession::connect(F5ServerScript::default()).await;

        let (first, second) = tokio::join!(session.backend.resume(), session.backend.resume());

        assert_eq!((first, second), (Ok(()), Ok(())));
        assert_eq!(session.actor.upgrades(), 2, "one resume connection");
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn a_refused_resume_reports_the_status() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let session = TestSession::connect(F5ServerScript::resume_refused(404)).await;

        let refused = session.backend.resume().await;

        assert!(
            matches!(refused, Err(ResumeError::Refused { status: 404, .. })),
            "{refused:?}"
        );
        session.round_trip().await;
    }

    #[test]
    fn a_resumed_tunnel_matches_on_address_dns_and_routes() {
        let running = TunConfig {
            ipv4: Some("10.20.30.40".into()),
            mtu: Some(1400),
            dns: vec!["10.0.0.53".into()],
            routes: vec!["10.0.0.0/8".into()],
            ..Default::default()
        };
        let resumed = TunConfig {
            mtu: Some(1300),
            ..running.clone()
        };
        assert!(
            same_host_config(&running, &resumed),
            "the MTU does not count"
        );

        for differs in [
            TunConfig {
                ipv4: Some("10.20.30.41".into()),
                ..running.clone()
            },
            TunConfig {
                dns: vec!["10.0.0.54".into()],
                ..running.clone()
            },
            TunConfig {
                routes: vec![],
                ..running.clone()
            },
        ] {
            assert!(!same_host_config(&running, &differs), "{differs:?}");
        }
    }

    /// Run the pump on `link` alone, with no resume support.
    #[cfg(feature = "test-actors")]
    async fn pump_packets(
        link: Link,
        tun: &mut dyn TunDevice,
        shutdown: &Arc<Notify>,
        magic: u32,
    ) -> crate::vpn::backend::DisconnectReason {
        let (events, _events) = mpsc::unbounded_channel();
        pump_reporting(link, tun, shutdown, magic, events).await
    }

    /// Run the pump on `link` alone and send its events to `events`.
    #[cfg(feature = "test-actors")]
    async fn pump_reporting(
        link: Link,
        tun: &mut dyn TunDevice,
        shutdown: &Arc<Notify>,
        magic: u32,
        events: UnboundedSender<LifecycleEvent>,
    ) -> crate::vpn::backend::DisconnectReason {
        pump_configured(link, tun, shutdown, magic, TunConfig::default(), events).await
    }

    /// Run the pump on `link` alone with the host configuration `config`.
    #[cfg(feature = "test-actors")]
    async fn pump_configured(
        link: Link,
        tun: &mut dyn TunDevice,
        shutdown: &Arc<Notify>,
        magic: u32,
        config: TunConfig,
        events: UnboundedSender<LifecycleEvent>,
    ) -> crate::vpn::backend::DisconnectReason {
        let (_requests, resumes) = mpsc::channel(1);
        let mut channels = SessionChannels {
            events,
            shared: Arc::new(Mutex::new(Shared::default())),
            shutdown: Arc::clone(shutdown),
            resumes,
        };
        let mut pump = Pump {
            tun,
            channels: &mut channels,
            ticket: None,
            config,
            ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            device: "tun0".to_string(),
            reported: false,
        };
        pump.run(&mut Some(link), magic, F5Deframer::new()).await
    }

    /// Opens in-memory connections and hands the server ends to the test.
    #[cfg(feature = "test-actors")]
    struct PeerFactory {
        peers: mpsc::UnboundedSender<crate::vpn::testkit::transport::MemoryTransport>,
    }

    #[cfg(feature = "test-actors")]
    impl PeerFactory {
        fn new() -> (
            Self,
            UnboundedReceiver<crate::vpn::testkit::transport::MemoryTransport>,
        ) {
            let (peers, rx) = mpsc::unbounded_channel();
            (Self { peers }, rx)
        }
    }

    #[cfg(feature = "test-actors")]
    #[async_trait::async_trait]
    impl TransportFactory for PeerFactory {
        async fn connect(&self) -> std::io::Result<Box<dyn Transport>> {
            let (client, server) = crate::vpn::testkit::transport::MemoryTransport::pair();
            let _ = self.peers.send(server);
            Ok(Box::new(client))
        }
    }

    /// A connection on a dead path: every send and close waits forever.
    #[cfg(feature = "test-actors")]
    struct StuckTransport;

    #[cfg(feature = "test-actors")]
    #[async_trait::async_trait]
    impl Transport for StuckTransport {
        async fn send(&mut self, _data: &[u8]) -> std::io::Result<()> {
            std::future::pending().await
        }
        async fn recv(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            std::future::pending().await
        }
        async fn close(&mut self) -> std::io::Result<()> {
            std::future::pending().await
        }

        fn split(
            self: Box<Self>,
        ) -> (
            Box<dyn TransportReader>,
            Box<dyn crate::vpn::transport::TransportWriter>,
        ) {
            (Box::new(StuckTransport), Box::new(StuckTransport))
        }
    }

    #[cfg(feature = "test-actors")]
    #[async_trait::async_trait]
    impl TransportReader for StuckTransport {
        async fn recv(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            std::future::pending().await
        }
    }

    #[cfg(feature = "test-actors")]
    #[async_trait::async_trait]
    impl crate::vpn::transport::TransportWriter for StuckTransport {
        async fn send(&mut self, _data: &[u8]) -> std::io::Result<()> {
            std::future::pending().await
        }
        async fn close(&mut self) -> std::io::Result<()> {
            std::future::pending().await
        }
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_send_stuck_on_a_dead_path_does_not_hold_up_a_stop() {
        use crate::vpn::backend::DisconnectReason;
        use crate::vpn::testkit::fake_tun::FakeTun;

        let (mut tun, tun_handle) = FakeTun::new();
        let mut packet = vec![0u8; 20];
        packet[0] = 0x45;
        tun_handle.inject_from_os(packet);
        let shutdown = std::sync::Arc::new(Notify::new());
        let stop = std::sync::Arc::clone(&shutdown);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.notify_one();
        });
        let link = Link::new(Box::new(StuckTransport));
        let started = tokio::time::Instant::now();

        let reason = pump_packets(link, &mut tun, &shutdown, 1).await;

        assert!(matches!(reason, DisconnectReason::UserRequested));
        assert_eq!(started.elapsed(), Duration::from_millis(100));
    }

    #[cfg(feature = "test-actors")]
    async fn read_request(peer: &mut dyn Transport) -> String {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.ends_with(b"\r\n\r\n") {
            let n = peer.recv(&mut buf).await.unwrap();
            assert!(n > 0, "the client closed before the request ended");
            request.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(request).unwrap()
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn a_stop_logs_out_over_a_fresh_connection() {
        use crate::vpn::testkit::transport::MemoryTransport;

        let (tunnel, mut tunnel_peer) = MemoryTransport::pair();
        let (factory, mut fresh) = PeerFactory::new();
        let server = tokio::spawn(async move {
            let mut peer = fresh.recv().await.expect("a fresh connection");
            let request = read_request(&mut peer).await;
            peer.send(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            request
        });

        close_session(
            Some(Link::new(Box::new(tunnel))),
            Some(Arc::new(factory)),
            "vpn.example.com",
            "MRHSession=abc",
            true,
        )
        .await;

        let request = server.await.unwrap();
        assert!(
            request.starts_with("GET /vdesk/hangup.php3?hangup_error=1 HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(request.contains("Cookie: MRHSession=abc\r\n"), "{request}");
        let mut buf = [0u8; 256];
        let n = tunnel_peer.recv(&mut buf).await.unwrap();
        let frame = crate::vpn::f5::framing::f5_decap(&buf[..n]).unwrap();
        let term = crate::vpn::f5::ppp::parse_ppp_frame(&frame[0]).unwrap();
        assert_eq!(
            term.code,
            crate::vpn::f5::ppp::TERMREQ,
            "the tunnel gets an LCP Terminate-Request"
        );
        assert_eq!(
            tunnel_peer.recv(&mut buf).await.unwrap(),
            0,
            "then the tunnel closes"
        );
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn an_abandoned_session_is_not_logged_out() {
        use crate::vpn::testkit::transport::MemoryTransport;

        let (tunnel, _tunnel_peer) = MemoryTransport::pair();
        let (factory, mut fresh) = PeerFactory::new();

        close_session(
            Some(Link::new(Box::new(tunnel))),
            Some(Arc::new(factory)),
            "vpn.example.com",
            "MRHSession=abc",
            false,
        )
        .await;

        assert!(fresh.try_recv().is_err(), "no logout after a drop");
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_stop_on_a_dead_path_ends_within_its_deadlines() {
        let (factory, mut fresh) = PeerFactory::new();
        let _held = tokio::spawn(async move {
            let mut silent = Vec::new();
            while let Some(peer) = fresh.recv().await {
                silent.push(peer);
            }
        });
        let started = tokio::time::Instant::now();

        close_session(
            Some(Link::new(Box::new(StuckTransport))),
            Some(Arc::new(factory)),
            "vpn.example.com",
            "MRHSession=abc",
            true,
        )
        .await;

        assert_eq!(started.elapsed(), CLOSE_DEADLINE + LOGOUT_DEADLINE);
    }

    #[test]
    fn the_pin_address_comes_from_a_literal_ip_only() {
        assert_eq!(
            literal_ipv4("192.0.2.10"),
            Some(Ipv4Addr::new(192, 0, 2, 10))
        );
        assert_eq!(
            literal_ipv4("192.0.2.10:8443"),
            Some(Ipv4Addr::new(192, 0, 2, 10))
        );
        assert_eq!(literal_ipv4("vpn.example.com"), None);
    }

    #[cfg(feature = "test-actors")]
    #[test]
    fn a_pinned_backend_pins_the_resolved_ipv4_address() {
        let (transport, _peer) = crate::vpn::testkit::transport::MemoryTransport::pair();
        let backend = NativeF5Backend::with_transport(Box::new(transport), "vpn.example.com");
        assert_eq!(backend.server_ip, None);

        let pinned = backend.pinned_to("192.0.2.10:443".parse().unwrap());
        assert_eq!(pinned.server_ip, Some(Ipv4Addr::new(192, 0, 2, 10)));

        let v6 = pinned.pinned_to("[2001:db8::10]:443".parse().unwrap());
        assert_eq!(v6.server_ip, None);
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_request_without_an_answer_fails_at_the_deadline() {
        use crate::vpn::testkit::transport::MemoryTransport;

        let (client, _server) = MemoryTransport::pair();
        let mut conn = HttpConn::new(Some(Box::new(client)), None);
        let req = HttpRequest {
            method: "GET",
            path: "/",
            host: "vpn.example.com",
            headers: vec![],
            body: None,
        };
        let started = tokio::time::Instant::now();

        let err = conn.request(&req).await.unwrap_err();

        assert!(err.to_string().contains("no answer within"), "{err}");
        assert_eq!(started.elapsed(), REQUEST_DEADLINE);
        assert!(conn.current.is_none(), "a timed-out connection is dropped");
    }

    #[test]
    fn myvpn_path_has_required_params_and_no_cookie_semantics() {
        let opts = F5Options {
            session_id: Some("SID".into()),
            ur_z: Some("URZ".into()),
            ipv4: true,
            ipv6: false,
            hdlc_framing: false,
            ..Default::default()
        };
        let path = build_myvpn_path(&opts);
        assert!(path.contains("sess=SID"));
        assert!(path.contains("Z=URZ"));
        assert!(path.contains("ipv4=yes"));
        assert!(path.contains("ipv6=no"));
        assert!(path.contains("hdlc_framing=no"));
        assert!(path.contains("hostname="));
    }

    #[test]
    fn failure_mapping() {
        assert_eq!(
            failure_event(&F5Error::AuthFailed("x".into())),
            LifecycleEvent::Failed {
                kind: FailureKind::Authentication,
                detail: "authentication failed: x".into()
            }
        );
        assert!(matches!(
            failure_event(&F5Error::TunnelUpgradeRejected(403)),
            LifecycleEvent::Failed {
                kind: FailureKind::Network,
                ..
            }
        ));
    }

    #[test]
    fn split_host_port_variants() {
        assert_eq!(
            split_host_port("vpn.example.com", 443),
            ("vpn.example.com".into(), 443)
        );
        assert_eq!(
            split_host_port("vpn.example.com:8443", 443),
            ("vpn.example.com".into(), 8443)
        );
        assert_eq!(
            split_host_port("https://vpn.example.com/path", 443),
            ("vpn.example.com".into(), 443)
        );
        assert_eq!(
            split_host_port("10.0.0.1:444", 443),
            ("10.0.0.1".into(), 444)
        );
    }

    #[test]
    fn wrap_ip_selects_proto_by_version() {
        let v4 = wrap_ip_in_ppp(&[0x45, 0, 0, 0]);
        assert_eq!(&v4[..4], &[0xff, 0x03, 0x00, 0x21]);
        let v6 = wrap_ip_in_ppp(&[0x60, 0, 0, 0]);
        assert_eq!(&v6[..4], &[0xff, 0x03, 0x00, 0x57]);
    }

    #[test]
    fn ppp_payload_extracts_ip() {
        // FF 03 0021 <ip>
        let frame = [0xff, 0x03, 0x00, 0x21, 0xde, 0xad];
        assert_eq!(ppp_payload_if_ip(&frame), Some(&[0xde, 0xad][..]));
        // LCP control frame -> not IP
        let lcp = [0xff, 0x03, 0xc0, 0x21, 0x01];
        assert_eq!(ppp_payload_if_ip(&lcp), None);
    }

    // The F5 server's DPD sends LCP Echo-Requests and drops the tunnel (~149 s)
    // unless we answer. The pump must reply to an inbound Echo-Request with an
    // Echo-Reply carrying our magic — this is the liveness signal the server
    // actually waits on.
    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn pump_replies_to_server_echo_request() {
        use crate::vpn::f5::framing::{f5_decap, f5_encap};
        use crate::vpn::f5::ppp::{
            build_ncp_frame, lcp_echo_request, parse_ppp_frame, ECHOREP, PPP_LCP,
        };
        use crate::vpn::testkit::transport::MemoryTransport;
        use crate::vpn::transport::{NoopTun, Transport};

        let (client, mut server) = MemoryTransport::pair();
        let mut tun = NoopTun::default();
        let shutdown = std::sync::Arc::new(Notify::new());
        let magic = 0x0a0b0c0du32;

        let pump = tokio::spawn(async move {
            let link = Link::new(Box::new(client));
            pump_packets(link, &mut tun, &shutdown, magic).await
        });

        // Server sends an Echo-Request (id 42); the pump must answer.
        let req = lcp_echo_request(42, 0x99887766, &[]);
        server
            .send(&f5_encap(&build_ncp_frame(&req)))
            .await
            .expect("send echo-request");

        let mut buf = vec![0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("reply should arrive in bounded time")
            .expect("recv ok");
        let frames = f5_decap(&buf[..n]).expect("valid f5 frame");
        let pkt = parse_ppp_frame(&frames[0]).expect("valid ppp frame");
        assert_eq!(pkt.proto, PPP_LCP);
        assert_eq!(pkt.code, ECHOREP, "pump must answer with an LCP Echo-Reply");
        assert_eq!(pkt.id, 42, "Echo-Reply must echo the request id");

        pump.abort();
    }

    // A TLS read can end inside an F5 frame. The pump must keep the first part and
    // deliver the packet once the rest arrives.
    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn pump_delivers_a_packet_split_across_reads() {
        use crate::vpn::f5::framing::f5_encap;
        use crate::vpn::testkit::fake_tun::FakeTun;
        use crate::vpn::testkit::transport::MemoryTransport;
        use crate::vpn::transport::Transport;

        let (client, mut server) = MemoryTransport::pair();
        let (mut tun, tun_handle) = FakeTun::new();
        let shutdown = std::sync::Arc::new(Notify::new());

        let mut ip_packet = vec![0u8; 20];
        ip_packet[0] = 0x45;
        ip_packet[3] = 20;
        let wire = f5_encap(&wrap_ip_in_ppp(&ip_packet));

        let pump = tokio::spawn(async move {
            let link = Link::new(Box::new(client));
            pump_packets(link, &mut tun, &shutdown, 1).await
        });

        server.send(&wire[..6]).await.expect("send first part");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tun_handle.packets_to_os().is_empty(),
            "half a frame is no packet"
        );

        server.send(&wire[6..]).await.expect("send the rest");
        let delivered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let packets = tun_handle.packets_to_os();
                if !packets.is_empty() {
                    return packets;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the packet should arrive once the frame is complete");
        assert_eq!(delivered, vec![ip_packet]);

        pump.abort();
    }

    /// A memory transport whose send state the test sets.
    #[cfg(feature = "test-actors")]
    struct Watched {
        inner: crate::vpn::testkit::transport::MemoryTransport,
        state: Arc<Mutex<crate::vpn::transport::SendState>>,
    }

    #[cfg(feature = "test-actors")]
    struct ScriptedWatch(Arc<Mutex<crate::vpn::transport::SendState>>);

    #[cfg(feature = "test-actors")]
    impl crate::vpn::transport::SendWatch for ScriptedWatch {
        fn read(&self) -> std::io::Result<crate::vpn::transport::SendState> {
            Ok(*self.0.lock().unwrap())
        }
    }

    #[cfg(feature = "test-actors")]
    #[async_trait::async_trait]
    impl Transport for Watched {
        async fn send(&mut self, data: &[u8]) -> std::io::Result<()> {
            self.inner.send(data).await
        }
        async fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.recv(buf).await
        }
        fn split(
            self: Box<Self>,
        ) -> (
            Box<dyn TransportReader>,
            Box<dyn crate::vpn::transport::TransportWriter>,
        ) {
            Box::new(self.inner).split()
        }
        fn send_watch(&self) -> Option<Box<dyn crate::vpn::transport::SendWatch>> {
            Some(Box::new(ScriptedWatch(Arc::clone(&self.state))))
        }
    }

    #[cfg(feature = "test-actors")]
    fn ip_packet() -> Vec<u8> {
        let mut packet = vec![0u8; 20];
        packet[0] = 0x45;
        packet[3] = 20;
        packet
    }

    /// Wait for the pump's next fault report.
    #[cfg(feature = "test-actors")]
    async fn next_fault(events: &mut UnboundedReceiver<LifecycleEvent>) -> TunnelFault {
        let report = async {
            loop {
                match events.recv().await.expect("the pump is running") {
                    LifecycleEvent::HealthDegraded { fault } => return fault,
                    _ => continue,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(300), report)
            .await
            .expect("the pump reports a fault")
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn unacknowledged_data_is_reported_once_and_the_connection_kept() {
        use crate::vpn::testkit::fake_tun::FakeTun;
        use crate::vpn::testkit::transport::MemoryTransport;
        use crate::vpn::transport::SendState;

        let (client, mut server) = MemoryTransport::pair();
        let state = Arc::new(Mutex::new(SendState {
            unacked: 2,
            since_last_ack: Duration::from_secs(120),
        }));
        let watched = Watched {
            inner: client,
            state: Arc::clone(&state),
        };
        let (mut tun, tun_handle) = FakeTun::new();
        let shutdown = Arc::new(Notify::new());
        let (events, mut reports) = mpsc::unbounded_channel();
        let pump = tokio::spawn(async move {
            let link = Link::new(Box::new(watched));
            pump_reporting(link, &mut tun, &shutdown, 1, events).await
        });
        let start = tokio::time::Instant::now();

        tun_handle.inject_from_os(ip_packet());
        let fault = next_fault(&mut reports).await;

        assert_eq!(fault, TunnelFault::Unacknowledged);
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_secs(3) && waited < Duration::from_secs(4),
            "{waited:?}"
        );

        server
            .send(&f5_encap(&wrap_ip_in_ppp(&ip_packet())))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            tun_handle.packets_to_os(),
            vec![ip_packet()],
            "the suspect connection still delivers"
        );

        tun_handle.inject_from_os(ip_packet());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(
            reports.try_recv().is_err(),
            "the supervisor hears of the fault once"
        );

        pump.abort();
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_server_that_stops_polling_is_reported_silent() {
        use crate::vpn::f5::ppp::{build_ncp_frame, lcp_echo_request};
        use crate::vpn::testkit::transport::MemoryTransport;
        use crate::vpn::transport::NoopTun;

        let (client, mut server) = MemoryTransport::pair();
        let mut tun = NoopTun::default();
        let shutdown = Arc::new(Notify::new());
        let (events, mut reports) = mpsc::unbounded_channel();
        let pump = tokio::spawn(async move {
            let link = Link::new(Box::new(client));
            pump_reporting(link, &mut tun, &shutdown, 1, events).await
        });
        let poll = |id| f5_encap(&build_ncp_frame(&lcp_echo_request(id, 0x99887766, &[])));

        server.send(&poll(1)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        server.send(&poll(2)).await.unwrap();
        let last_poll = tokio::time::Instant::now();
        let fault = next_fault(&mut reports).await;

        assert_eq!(fault, TunnelFault::Silent);
        let quiet = last_poll.elapsed();
        assert!(
            quiet >= Duration::from_secs(65) && quiet <= Duration::from_secs(75),
            "{quiet:?}"
        );

        pump.abort();
    }

    /// What a real server sends 30 s after a resume took over a tunnel that it
    /// still held.
    #[cfg(feature = "test-actors")]
    const NO_NETWORK_PROTOCOLS: &[u8] =
        b"\xff\x03\xc0\x21\x05\x02\x00\x20No network protocols running";

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_terminate_request_is_acknowledged_and_ends_the_connection() {
        use crate::vpn::testkit::transport::MemoryTransport;
        use crate::vpn::transport::NoopTun;

        let (client, mut server) = MemoryTransport::pair();
        let mut tun = NoopTun::default();
        let shutdown = Arc::new(Notify::new());
        let (events, mut reports) = mpsc::unbounded_channel();
        let pump = tokio::spawn(async move {
            let link = Link::new(Box::new(client));
            pump_reporting(link, &mut tun, &shutdown, 1, events).await
        });
        let start = tokio::time::Instant::now();

        server.send(&f5_encap(NO_NETWORK_PROTOCOLS)).await.unwrap();

        assert_eq!(next_fault(&mut reports).await, TunnelFault::Terminated);
        assert!(start.elapsed() < Duration::from_secs(1));
        let mut buf = [0u8; 64];
        let n = server.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], f5_encap(b"\xff\x03\xc0\x21\x06\x02\x00\x04"));
        assert_eq!(server.recv(&mut buf).await.unwrap(), 0, "akon closes it");

        pump.abort();
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test(start_paused = true)]
    async fn a_resume_after_the_server_ends_a_taken_over_tunnel_lasts() {
        use crate::vpn::testkit::f5_server_actor::F5ServerScript;

        let mut session = TestSession::connect(F5ServerScript::default()).await;
        session.backend.resume().await.unwrap();

        // The server drops the old tunnel at the takeover, then ends the new one.
        tokio::time::sleep(Duration::from_secs(29)).await;
        while session.events.try_recv().is_ok() {}
        let ended = session
            .next(|e| matches!(e, LifecycleEvent::HealthDegraded { .. }))
            .await;
        let fault = TunnelFault::Terminated;
        assert_eq!(ended, LifecycleEvent::HealthDegraded { fault });
        session.backend.resume().await.unwrap();
        while session.events.try_recv().is_ok() {}

        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(session.events.try_recv().is_err(), "the tunnel stays up");
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn a_fault_after_a_resume_is_reported_again() {
        use crate::vpn::testkit::f5_server_actor::{ActorFactory, F5ServerScript};

        let mut session = TestSession::connect(F5ServerScript::default()).await;
        let take_over = |actor| async move {
            let mut rival = ActorFactory::new(actor).connect().await.unwrap();
            rival
                .send(b"GET /myvpn?sess=x HTTP/1.1\r\nHost: vpn.example.com\r\n\r\n")
                .await
                .unwrap();
            rival
        };

        let _first = take_over(Arc::clone(&session.actor)).await;
        let lost = session
            .next(|e| matches!(e, LifecycleEvent::HealthDegraded { .. }))
            .await;
        session.backend.resume().await.unwrap();
        let _second = take_over(Arc::clone(&session.actor)).await;
        let lost_again = session
            .next(|e| matches!(e, LifecycleEvent::HealthDegraded { .. }))
            .await;

        let closed = LifecycleEvent::HealthDegraded {
            fault: TunnelFault::Closed,
        };
        assert_eq!((lost, lost_again), (closed.clone(), closed));
    }

    #[cfg(feature = "test-actors")]
    #[tokio::test]
    async fn packets_for_the_server_never_enter_the_tunnel() {
        use crate::vpn::f5::framing::F5Deframer;
        use crate::vpn::testkit::fake_tun::FakeTun;
        use crate::vpn::testkit::transport::MemoryTransport;

        let (client, mut server) = MemoryTransport::pair();
        let (mut tun, tun_handle) = FakeTun::new();
        let shutdown = Arc::new(Notify::new());
        let (events, _reports) = mpsc::unbounded_channel();
        let config = TunConfig {
            server_ip: Some("203.0.113.10".into()),
            ..TunConfig::default()
        };
        let pump = tokio::spawn(async move {
            let link = Link::new(Box::new(client));
            pump_configured(link, &mut tun, &shutdown, 1, config, events).await
        });
        let to = |dest: [u8; 4]| {
            let mut packet = ip_packet();
            packet[16..20].copy_from_slice(&dest);
            packet
        };

        tun_handle.inject_from_os(to([203, 0, 113, 10]));
        tun_handle.inject_from_os(to([198, 51, 100, 7]));

        let mut deframer = F5Deframer::new();
        let mut buf = vec![0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("a frame arrives")
            .unwrap();
        let frames = deframer.push(&buf[..n]).unwrap();
        let delivered: Vec<&[u8]> = frames
            .iter()
            .filter_map(|ppp| ppp_payload_if_ip(ppp))
            .collect();
        assert_eq!(delivered, vec![&to([198, 51, 100, 7])[..]]);

        pump.abort();
    }

    #[test]
    fn only_ipv4_packets_for_the_server_match_the_loop_guard() {
        let server = [203, 0, 113, 10];
        let mut v4 = vec![0u8; 20];
        v4[0] = 0x45;
        v4[16..20].copy_from_slice(&server);
        let mut v6 = v4.clone();
        v6[0] = 0x60;

        assert!(to_server(&v4, server));
        assert!(!to_server(&v4, [203, 0, 113, 11]));
        assert!(!to_server(&v6, server));
        assert!(!to_server(&v4[..19], server));
    }

    mod properties {
        use super::super::*;
        use crate::vpn::f5::ppp::{
            build_ncp_frame, lcp_echo_request, NcpOption, NcpPacket, PPP_IP6CP, PPP_IPCP, PPP_LCP,
        };
        use proptest::collection::vec;
        use proptest::prelude::*;

        const FOLDER: &str = "/([a-z.]{1,8}/){0,3}";

        proptest! {
            #[test]
            fn a_wrapped_packet_unwraps_unchanged_with_any_header_compression(
                mut packet in vec(any::<u8>(), 1..200),
                version in prop_oneof![Just(4u8), Just(6u8)],
            ) {
                packet[0] = version << 4 | packet[0] & 0x0f;
                let frame = wrap_ip_in_ppp(&packet);
                // Whole, without FF 03, and with the protocol in one byte.
                for start in [0, 2, 3] {
                    prop_assert_eq!(ppp_payload_if_ip(&frame[start..]), Some(&packet[..]));
                }
            }

            #[test]
            fn a_control_frame_is_never_delivered_as_a_packet(
                proto in prop_oneof![Just(PPP_LCP), Just(PPP_IPCP), Just(PPP_IP6CP)],
                code in any::<u8>(),
                id in any::<u8>(),
                data in vec(any::<u8>(), 0..50),
            ) {
                let options = vec![NcpOption::new(1, data)];
                let frame = build_ncp_frame(&NcpPacket { proto, code, id, options });
                prop_assert_eq!(ppp_payload_if_ip(&frame), None);
                prop_assert_eq!(ppp_payload_if_ip(&frame[2..]), None);
            }

            #[test]
            fn no_frame_panics_the_packet_helpers(frame in vec(any::<u8>(), 0..60)) {
                if let Some(packet) = ppp_payload_if_ip(&frame) {
                    prop_assert!(frame.ends_with(packet));
                }
                let _ = echo_reply(&frame, 1);
                let _ = to_server(&frame, [203, 0, 113, 10]);
            }

            #[test]
            fn a_server_poll_is_answered_with_its_id_and_our_magic_number(
                id in any::<u8>(),
                theirs in any::<u32>(),
                magic in any::<u32>(),
                data in vec(any::<u8>(), 0..50),
            ) {
                let mut expected = vec![0xf5, 0, 0, 12, 0xff, 0x03, 0xc0, 0x21, 10, id, 0, 8];
                expected.extend(magic.to_be_bytes());
                let poll = build_ncp_frame(&lcp_echo_request(id, theirs, &data));
                prop_assert_eq!(echo_reply(&poll, magic), Some(expected));
            }

            #[test]
            fn a_redirect_always_leads_to_an_absolute_path(
                current in FOLDER,
                location in prop_oneof![
                    any::<String>(),
                    "https?://[a-z.]{0,9}(:[0-9]{1,5})?(/[a-z?=/]{0,9})?",
                ],
            ) {
                let target = resolve_target(&current, &location);
                prop_assert!(target.starts_with('/'), "{target:?}");
            }

            #[test]
            fn a_redirect_resolves_against_the_folder_of_the_current_page(
                folder in FOLDER,
                page in "[a-z.]{0,8}",
                query in "(\\?[a-z=/]{0,9})?",
                host in "[a-z]{1,9}(:[0-9]{1,5})?",
                next in "[a-z.]{1,8}(/[a-z]{1,8})?(\\?[a-z=/]{0,9})?",
            ) {
                let current = format!("{folder}{page}{query}");
                let expected = format!("{folder}{next}");
                let url = format!("https://{host}{expected}");
                for location in [&next, &expected, &url] {
                    prop_assert_eq!(&resolve_target(&current, location), &expected);
                }
            }

            #[test]
            fn a_server_address_splits_into_its_host_and_port(
                scheme in prop_oneof![Just(""), Just("https://"), Just("http://")],
                host in "[a-z][a-z0-9.-]{0,20}|([0-9]{1,3}\\.){3}[0-9]{1,3}",
                port in proptest::option::of(any::<u16>()),
                path in "(/[a-z0-9:/]{0,10})?",
            ) {
                let written = port.map(|port| format!(":{port}")).unwrap_or_default();
                prop_assert_eq!(
                    split_host_port(&format!("{scheme}{host}{written}{path}"), 443),
                    (host, port.unwrap_or(443))
                );
            }

            #[test]
            fn no_server_address_panics_the_splitter(server in any::<String>()) {
                let _ = split_host_port(&server, 443);
                let _ = literal_ipv4(&server);
            }
        }
    }
}

//! Fake F5 BIG-IP server actor — the **ground-truth oracle** for the native F5
//! backend.
//!
//! This actor speaks the real F5 wire protocol over a [`MemoryTransport`]:
//!
//! 1. Serves the HTTP auth form, sets `MRHSession` + `F5_ST` on credential POST.
//! 2. Serves the profile and options XML.
//! 3. Accepts the `GET /myvpn?...` tunnel upgrade with `200` + `X-VPN-client-IP`.
//! 4. Acts as the PPP peer: ACKs the client's LCP Config-Request and NAKs its
//!    IPCP request with a concrete assigned IP + DNS, driving the negotiator to
//!    "network up" — using the *real* [`crate::vpn::f5::framing`] and
//!    [`crate::vpn::f5::ppp`] code so the test exercises the genuine codec.
//!
//! It performs no real I/O and requires no root or network. Drive it by
//! spawning [`F5ServerActor::run`] on a tokio task connected to the backend's
//! transport peer.

use crate::vpn::f5::framing::{f5_encap, F5Deframer};
use crate::vpn::f5::ppp::{
    self, build_ncp_frame, parse_ppp_frame, NcpOption, NcpPacket, CONFACK, CONFNAK, CONFREQ,
    PPP_IP6CP, PPP_IPCP, PPP_LCP,
};
use crate::vpn::transport::Transport;

/// Script controlling how the fake server behaves for a session.
#[derive(Debug, Clone)]
pub struct F5ServerScript {
    /// Whether credentials should be accepted (sets both cookies) or rejected.
    pub accept_auth: bool,
    /// HTTP status returned for the `/myvpn` tunnel upgrade (200/201 = success).
    pub tunnel_status: u16,
    /// HTTP status returned for every later `/myvpn` on the same session: a
    /// resume. A successful resume takes the session over and ends the tunnel
    /// that served it before.
    pub resume_status: u16,
    /// IPv4 address assigned to the client (dotted), reported via header and
    /// offered in IPCP NAK.
    pub assigned_ip: [u8; 4],
    /// DNS server offered in IPCP NAK.
    pub dns: [u8; 4],
    /// Whether HDLC framing is advertised in the options XML.
    pub hdlc: bool,
    /// **Realistic mode**: emulate a real F5 frontend that closes the connection
    /// after every HTTP response (`Connection: close`), redirects the initial
    /// `GET /` to the logon page, and sets an intermediate session cookie before
    /// the credential POST. Requires a *listener-based* harness (a real local
    /// TLS server) so the client can reconnect per request.
    pub realistic: bool,
    /// How often the server sends an LCP Echo-Request on an open tunnel, as
    /// a real F5 server polls every 30 s. `None` sends none.
    pub poll_every: Option<std::time::Duration>,
    /// Answer every login page with HTTP 503, as a server that still starts.
    pub starting: bool,
    /// How many notice pages to show before the login form. Each has one hidden
    /// field and asks for nothing.
    pub notices: u32,
    /// Take each login form once, as a server that checks one-time codes.
    pub one_time_codes: bool,
}

impl Default for F5ServerScript {
    fn default() -> Self {
        Self {
            accept_auth: true,
            tunnel_status: 200,
            resume_status: 200,
            assigned_ip: [10, 20, 30, 40],
            dns: [8, 8, 8, 8],
            hdlc: false,
            realistic: false,
            poll_every: None,
            starting: false,
            notices: 0,
            one_time_codes: false,
        }
    }
}

impl F5ServerScript {
    /// A script that rejects authentication.
    pub fn auth_failure() -> Self {
        Self {
            accept_auth: false,
            ..Self::default()
        }
    }

    /// A script that rejects the tunnel upgrade with the given status.
    pub fn tunnel_rejected(status: u16) -> Self {
        Self {
            tunnel_status: status,
            ..Self::default()
        }
    }

    /// A script that refuses every resume with the given status, as the server
    /// does once the session has expired.
    pub fn resume_refused(status: u16) -> Self {
        Self {
            resume_status: status,
            ..Self::default()
        }
    }

    /// A script emulating real F5 frontend behavior (connection-close, initial
    /// redirect, intermediate cookies). Use with a listener-based harness.
    pub fn realistic() -> Self {
        Self {
            realistic: true,
            ..Self::default()
        }
    }
}

/// How long a tunnel lasts that took over a tunnel the server still held. A real
/// F5 server then ends it with an LCP Terminate-Request that says "No network
/// protocols running", and carries nothing more on the connection.
const TAKEOVER_LIFE: std::time::Duration = std::time::Duration::from_secs(30);

/// Counts one open tunnel until it drops.
struct OpenTunnel<'a>(&'a std::sync::atomic::AtomicU32);

impl Drop for OpenTunnel<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The fake F5 server actor.
pub struct F5ServerActor {
    script: F5ServerScript,
    /// How many `/myvpn` upgrades this session has answered.
    upgrades: std::sync::atomic::AtomicU32,
    /// How many notice pages were shown.
    noticed: std::sync::atomic::AtomicU32,
    /// How many times a client submitted credentials.
    submissions: std::sync::atomic::AtomicU32,
    /// How many logout requests carried the session cookie.
    logouts: std::sync::atomic::AtomicU32,
    /// How many tunnels are open.
    open: std::sync::atomic::AtomicU32,
    /// Ends the tunnel that serves the session when a resume takes it over.
    takeover: tokio::sync::Notify,
    /// The last credentials that a client submitted.
    last_login: std::sync::Mutex<Vec<u8>>,
    /// Whether the session has expired and needs a new login.
    expired: std::sync::atomic::AtomicBool,
    /// Ends the tunnel when the session expires.
    expiry: tokio::sync::Notify,
}

impl F5ServerActor {
    /// Create a server actor with the given script.
    pub fn new(script: F5ServerScript) -> Self {
        Self {
            script,
            upgrades: std::sync::atomic::AtomicU32::new(0),
            noticed: std::sync::atomic::AtomicU32::new(0),
            submissions: std::sync::atomic::AtomicU32::new(0),
            logouts: std::sync::atomic::AtomicU32::new(0),
            open: std::sync::atomic::AtomicU32::new(0),
            takeover: tokio::sync::Notify::new(),
            last_login: std::sync::Mutex::default(),
            expired: std::sync::atomic::AtomicBool::new(false),
            expiry: tokio::sync::Notify::new(),
        }
    }

    /// End the session as a real server does at its time limit: it ends the
    /// tunnel, and answers a resume with HTTP 504 until the next login.
    pub fn expire(&self) {
        self.expired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.expiry.notify_waiters();
    }

    /// How many `/myvpn` upgrades this session has answered.
    pub fn upgrades(&self) -> u32 {
        self.upgrades.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many times a client submitted credentials.
    pub fn submissions(&self) -> u32 {
        self.submissions.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many logout requests carried the session cookie.
    pub fn logouts(&self) -> u32 {
        self.logouts.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Run the full server session over `transport` until the tunnel is up and
    /// PPP has reached the network phase (or auth/tunnel fails). Returns when
    /// the exchange completes or the transport closes.
    pub async fn run<T: Transport + ?Sized>(&self, transport: &mut T) {
        // --- HTTP phase: handle requests until the /myvpn upgrade ---
        loop {
            let request = match read_http_request(transport).await {
                Some(r) => r,
                None => return, // transport closed
            };

            let (method, path) = request_line(&request);

            if path.starts_with("/myvpn") {
                if self.handle_tunnel_upgrade(transport).await {
                    break; // proceed to PPP
                } else {
                    return; // rejected; no tunnel
                }
            } else if method == "POST" {
                // Credential submission.
                self.handle_auth_post(transport, &request).await;
            } else if path.contains("index.php3") {
                self.respond(transport, 200, &[], profile_xml().as_bytes())
                    .await;
            } else if path.contains("connect.php3") {
                self.respond(transport, 200, &[], self.options_xml().as_bytes())
                    .await;
            } else {
                // Initial GET "/" -> login form (no cookies yet).
                self.respond(transport, 200, &[], login_form_html().as_bytes())
                    .await;
            }
        }

        // --- PPP phase: act as the peer ---
        self.run_ppp_peer(transport).await;
    }

    /// Serve a **single** connection in realistic mode: read one HTTP request,
    /// respond with `Connection: close`, and close (return `false`). For the
    /// `/myvpn` request, instead keep the connection open, run the PPP peer, and
    /// return `true` to signal the session is complete.
    ///
    /// A listener-based harness calls this once per accepted TLS connection, so
    /// the reconnecting client experiences the same connection-close behavior a
    /// real F5 frontend exhibits.
    ///
    /// Returns `true` when the tunnel session completed (no more connections
    /// expected), `false` to keep accepting.
    pub async fn serve_one_connection<T: Transport + ?Sized>(&self, transport: &mut T) -> bool {
        let request = match read_http_request(transport).await {
            Some(r) => r,
            None => return false,
        };
        let (method, path) = request_line(&request);
        let has_cookie = request_has_cookie(&request);

        if path.starts_with("/myvpn") {
            if self.handle_tunnel_upgrade(transport).await {
                self.run_ppp_peer(transport).await;
            }
            return true; // session done
        }

        let next_page = has_cookie && (method == "POST" || path.contains("my.logon"));
        if next_page && self.noticed.load(std::sync::atomic::Ordering::SeqCst) < self.script.notices
        {
            self.noticed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.respond_close(transport, 200, &[], NOTICE_HTML.as_bytes())
                .await;
        } else if method == "POST" && !String::from_utf8_lossy(&request).contains("password=") {
            // The last notice is confirmed.
            self.respond_close(transport, 200, &[], login_form_html().as_bytes())
                .await;
        } else if method == "POST" {
            // Credential POST: succeed (set both session cookies) or re-serve form.
            self.submissions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.handle_auth_post_close(transport).await;
        } else if path.contains("index.php3") {
            self.respond_close(transport, 200, &[], profile_xml().as_bytes())
                .await;
        } else if path.contains("connect.php3") {
            self.respond_close(transport, 200, &[], self.options_xml().as_bytes())
                .await;
        } else if path.contains("hangup.php3") && has_cookie {
            self.logouts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.respond_close(transport, 200, &[], b"").await;
        } else if self.script.starting {
            self.respond_close(transport, 503, &[], b"<html>starting</html>")
                .await;
        } else if !has_cookie {
            // Initial GET with no session cookie: redirect to the logon page and
            // set an intermediate (insufficient) MRHSession cookie — exactly the
            // kind of behavior that broke the naive client.
            let headers = [
                ("Location", "/my.logon.php3?outform=xml"),
                ("Set-Cookie", "MRHSession=preauth123; path=/; secure"),
            ];
            self.respond_close(transport, 302, &headers, b"").await;
        } else {
            // Logon page (we have the preauth cookie now): serve the auth form.
            self.respond_close(transport, 200, &[], login_form_html().as_bytes())
                .await;
        }
        false // connection closed; expect a reconnect
    }

    async fn handle_auth_post_close<T: Transport + ?Sized>(&self, transport: &mut T) {
        if self.script.accept_auth {
            let cookies = [
                ("Set-Cookie", "MRHSession=fakesession; path=/; secure"),
                ("Set-Cookie", "F5_ST=1z1z1z1700000000z3600; path=/"),
            ];
            self.respond_close(transport, 200, &cookies, b"<html>ok</html>")
                .await;
        } else {
            self.respond_close(transport, 200, &[], login_form_html().as_bytes())
                .await;
        }
    }

    async fn handle_auth_post<T: Transport + ?Sized>(&self, transport: &mut T, request: &[u8]) {
        let body = request
            .windows(4)
            .position(|end| end == b"\r\n\r\n")
            .map_or(request, |at| &request[at..]);
        let last = std::mem::replace(&mut *self.last_login.lock().unwrap(), body.to_vec());
        let used = self.script.one_time_codes && last == body;
        if self.script.accept_auth && !used {
            self.expired
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let cookies = [
                ("Set-Cookie", "MRHSession=fakesession; path=/; secure"),
                ("Set-Cookie", "F5_ST=1z1z1z1700000000z3600; path=/"),
            ];
            self.respond(transport, 200, &cookies, b"<html>ok</html>")
                .await;
        } else {
            // No cookies set -> client never authenticates.
            self.respond(transport, 200, &[], login_form_html().as_bytes())
                .await;
        }
    }

    /// Answer a `/myvpn` upgrade. Returns whether the tunnel opened. An opened
    /// tunnel takes the session over from any tunnel that served it before.
    async fn handle_tunnel_upgrade<T: Transport + ?Sized>(&self, transport: &mut T) -> bool {
        let earlier = self
            .upgrades
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let status = match earlier {
            _ if self.expired.load(std::sync::atomic::Ordering::SeqCst) => 504,
            0 => self.script.tunnel_status,
            _ => self.script.resume_status,
        };
        let ip = self.script.assigned_ip;
        let ip_str = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        let headers: [(&str, &str); 1] = [("X-VPN-client-IP", &ip_str)];
        self.respond(transport, status, &headers, b"").await;
        let opened = status == 200 || status == 201;
        if opened {
            self.takeover.notify_waiters();
        }
        opened
    }

    /// PPP peer loop: read F5-encapsulated PPP frames, ACK LCP, NAK then ACK
    /// IPCP, using the real framing/ppp codec.
    async fn run_ppp_peer<T: Transport + ?Sized>(&self, transport: &mut T) {
        let mut buf = [0u8; 4096];
        let mut naked_ipcp = false;
        let mut deframer = F5Deframer::new();
        let takeover = self.takeover.notified();
        tokio::pin!(takeover);
        takeover.as_mut().enable();
        let expiry = self.expiry.notified();
        tokio::pin!(expiry);
        expiry.as_mut().enable();
        let mut polls = self
            .script
            .poll_every
            .map(|every| tokio::time::interval_at(tokio::time::Instant::now() + every, every));
        let mut poll_id = 0u8;
        let held = self.open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _open = OpenTunnel(&self.open);
        let life = tokio::time::sleep(TAKEOVER_LIFE);
        tokio::pin!(life);
        let mut ended = false;

        loop {
            let n = tokio::select! {
                // A resume took the session over: this tunnel ends.
                _ = &mut takeover => return,
                _ = async {
                    tokio::select! {
                        () = &mut life, if held > 0 => {}
                        () = &mut expiry => {}
                    }
                }, if !ended => {
                    ended = true;
                    let mut end = build_ncp_frame(&ppp::lcp_terminate_request(2));
                    let reason = b"No network protocols running";
                    end.extend_from_slice(reason);
                    let length = 4 + reason.len();
                    let at = end.len() - length + 2;
                    end[at..at + 2].copy_from_slice(&(length as u16).to_be_bytes());
                    if transport.send(&f5_encap(&end)).await.is_err() {
                        return;
                    }
                    continue;
                }
                _ = next_poll(&mut polls), if !ended => {
                    poll_id = poll_id.wrapping_add(1);
                    let poll = build_ncp_frame(&ppp::lcp_echo_request(poll_id, SERVER_MAGIC, &[]));
                    if transport.send(&f5_encap(&poll)).await.is_err() {
                        return;
                    }
                    continue;
                }
                read = transport.recv(&mut buf) => match read {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                },
            };

            let frames = match deframer.push(&buf[..n]) {
                Ok(f) => f,
                Err(_) => continue,
            };

            for ppp_frame in frames {
                if ended {
                    // Nothing but the acknowledgement matters now.
                    match parse_ppp_frame(&ppp_frame) {
                        Ok(pkt) if pkt.proto == PPP_LCP && pkt.code == ppp::TERMACK => return,
                        _ => continue,
                    }
                }

                // Data-plane: if this is an IP packet, echo it back as a proper
                // reply — SWAP source/destination so the reply is addressed to
                // the client's tunnel IP (otherwise a verbatim echo would arrive
                // with the wrong destination and the client's kernel would not
                // deliver it locally). This makes the round-trip a faithful test
                // of the data plane AND local delivery.
                if is_ppp_ip_frame(&ppp_frame) {
                    let reply = swap_ip_src_dst(&ppp_frame);
                    let wire = f5_encap(&reply);
                    if transport.send(&wire).await.is_err() {
                        return;
                    }
                    continue;
                }

                let pkt = match parse_ppp_frame(&ppp_frame) {
                    Ok(p) => p,
                    Err(_) => continue,
                };

                // An LCP Terminate-Request means the client is tearing down.
                if pkt.proto == PPP_LCP && pkt.code == ppp::TERMREQ {
                    return;
                }

                let replies = self.respond_ppp(&pkt, &mut naked_ipcp);
                for reply in replies {
                    let wire = f5_encap(&reply);
                    if transport.send(&wire).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Produce PPP replies to a client packet (peer behavior).
    fn respond_ppp(&self, pkt: &NcpPacket, naked_ipcp: &mut bool) -> Vec<Vec<u8>> {
        let mut out = Vec::new();

        match (pkt.proto, pkt.code) {
            // Client's LCP Config-Request -> ACK it; also send OUR Config-Request
            // (which the client will ACK) so LCP fully opens.
            (PPP_LCP, CONFREQ) => {
                let ack = NcpPacket {
                    proto: PPP_LCP,
                    code: CONFACK,
                    id: pkt.id,
                    options: pkt.options.clone(),
                };
                out.push(build_ncp_frame(&ack));

                // Our own LCP Config-Request. In realistic mode, include an
                // unknown/proprietary option (tag 0xDF) like a real F5 server,
                // so the client must ACK options it doesn't recognize for LCP to
                // open (the exact path that previously broke parsing).
                // Advertise MRU 1411 (0x0583) like the real appliance, so the
                // client's MTU-from-MRU derivation is exercised end-to-end.
                let mut our_req = ppp::lcp_config_request(200, 0x99887766, 1411);
                if self.script.realistic {
                    our_req.options.push(NcpOption {
                        tag: 0xdf,
                        data: vec![0x11, 0x22],
                    });
                }
                out.push(build_ncp_frame(&our_req));

                // In realistic mode, also run IP6CP in parallel like a real F5,
                // so the client's IP6CP-reject path is exercised end-to-end.
                if self.script.realistic {
                    let ip6cp_req = NcpPacket {
                        proto: PPP_IP6CP,
                        code: CONFREQ,
                        id: 210,
                        options: vec![NcpOption {
                            tag: 1, // interface identifier
                            data: vec![0x28, 0xf8, 0xd2, 0x5d, 0x63, 0x37, 0xb3, 0xc5],
                        }],
                    };
                    out.push(build_ncp_frame(&ip6cp_req));
                }
            }
            // Client ACKs our LCP request -> nothing further for LCP.
            (PPP_LCP, CONFACK) => {}
            // Client's IPCP Config-Request.
            (PPP_IPCP, CONFREQ) => {
                // Whether the client's request already carries the assigned IP
                // AND (in realistic mode) the offered DNS — i.e. it adopted our
                // NAK. Only then do we ACK; otherwise we NAK again. This is what
                // makes the test catch a client that fails to echo NAKed DNS
                // (the real-appliance bug).
                let ip_ok = pkt
                    .option(ppp::IPCP_IPADDR)
                    .map(|o| o.data == self.script.assigned_ip)
                    .unwrap_or(false);
                let dns_ok = !self.script.realistic
                    || pkt
                        .option(ppp::IPCP_DNS1)
                        .map(|o| o.data == self.script.dns)
                        .unwrap_or(false);

                if !*naked_ipcp || !ip_ok || !dns_ok {
                    // NAK with the assigned IP + DNS(1/2) to force adoption.
                    *naked_ipcp = true;
                    let mut options = vec![NcpOption {
                        tag: ppp::IPCP_IPADDR,
                        data: self.script.assigned_ip.to_vec(),
                    }];
                    options.push(NcpOption {
                        tag: ppp::IPCP_DNS1,
                        data: self.script.dns.to_vec(),
                    });
                    if self.script.realistic {
                        // A secondary DNS too, exercising DNS2 adoption.
                        options.push(NcpOption {
                            tag: ppp::IPCP_DNS2,
                            data: vec![
                                self.script.dns[0],
                                self.script.dns[1],
                                self.script.dns[2],
                                self.script.dns[3].wrapping_add(1),
                            ],
                        });
                    }
                    let nak = NcpPacket {
                        proto: PPP_IPCP,
                        code: CONFNAK,
                        id: pkt.id,
                        options,
                    };
                    out.push(build_ncp_frame(&nak));
                } else {
                    // Request carries the assigned IP + DNS -> ACK.
                    let ack = NcpPacket {
                        proto: PPP_IPCP,
                        code: CONFACK,
                        id: pkt.id,
                        options: pkt.options.clone(),
                    };
                    out.push(build_ncp_frame(&ack));

                    // Also send OUR IPCP Config-Request (with the server's
                    // gateway address) so the client ACKs it and both
                    // directions of IPCP complete, bringing the network up.
                    let our_req = NcpPacket {
                        proto: PPP_IPCP,
                        code: CONFREQ,
                        id: 201,
                        options: vec![NcpOption {
                            tag: ppp::IPCP_IPADDR,
                            // Server-side gateway address (last octet .1).
                            data: vec![
                                self.script.assigned_ip[0],
                                self.script.assigned_ip[1],
                                self.script.assigned_ip[2],
                                1,
                            ],
                        }],
                    };
                    out.push(build_ncp_frame(&our_req));
                }
            }
            // Client ACKs our IPCP request — both directions complete.
            (PPP_IPCP, CONFACK) => {}
            _ => {}
        }

        out
    }

    async fn respond<T: Transport + ?Sized>(
        &self,
        transport: &mut T,
        status: u16,
        headers: &[(&str, &str)],
        body: &[u8],
    ) {
        let reason = match status {
            200 => "OK",
            201 => "Created",
            403 => "Forbidden",
            502 => "Bad Gateway",
            504 => "Gateway Timeout",
            _ => "Status",
        };
        let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason);
        for (k, v) in headers {
            head.push_str(&format!("{}: {}\r\n", k, v));
        }
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        let _ = transport.send(&bytes).await;
    }

    /// Like [`respond`](Self::respond) but adds `Connection: close` (the realistic
    /// F5-frontend behavior). The caller closes the transport afterwards.
    async fn respond_close<T: Transport + ?Sized>(
        &self,
        transport: &mut T,
        status: u16,
        headers: &[(&str, &str)],
        body: &[u8],
    ) {
        let reason = match status {
            200 => "OK",
            201 => "Created",
            302 => "Found",
            403 => "Forbidden",
            502 => "Bad Gateway",
            504 => "Gateway Timeout",
            _ => "Status",
        };
        let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason);
        for (k, v) in headers {
            head.push_str(&format!("{}: {}\r\n", k, v));
        }
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        head.push_str("Connection: close\r\n");
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        let _ = transport.send(&bytes).await;
        let _ = transport.close().await;
    }

    fn options_xml(&self) -> String {
        let hdlc = if self.script.hdlc { "yes" } else { "no" };
        format!(
            "<favorite><object>\
<Session_ID>FAKE_SID</Session_ID>\
<ur_Z>FAKE_URZ</ur_Z>\
<IPV4_0>1</IPV4_0>\
<IPV6_0>0</IPV6_0>\
<hdlc_framing>{}</hdlc_framing>\
<DNS0>{}.{}.{}.{}</DNS0>\
<UseDefaultGateway0>1</UseDefaultGateway0>\
</object></favorite>",
            hdlc, self.script.dns[0], self.script.dns[1], self.script.dns[2], self.script.dns[3]
        )
    }
}

/// The magic number the test server puts in its LCP Echo-Requests.
const SERVER_MAGIC: u32 = 0x5e5e_f5f5;

/// Wait for the next server poll, or forever when the server sends none.
async fn next_poll(polls: &mut Option<tokio::time::Interval>) {
    match polls {
        Some(polls) => {
            polls.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Read a single HTTP request (head + any Content-Length body) from transport.
/// Returns the full request bytes, or None if the transport closed.
async fn read_http_request<T: Transport + ?Sized>(transport: &mut T) -> Option<Vec<u8>> {
    let mut acc: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 2048];

    let header_end = loop {
        if let Some(pos) = find_subslice(&acc, b"\r\n\r\n") {
            break pos;
        }
        match transport.recv(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => acc.extend_from_slice(&chunk[..n]),
        }
    };

    let head = String::from_utf8_lossy(&acc[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|l| {
            let lower = l.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);

    let body_start = header_end + 4;
    while acc.len() < body_start + content_length {
        match transport.recv(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => acc.extend_from_slice(&chunk[..n]),
        }
    }

    Some(acc)
}

fn request_line(request: &[u8]) -> (String, String) {
    let text = String::from_utf8_lossy(request);
    let first = text.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    (method, path)
}

/// Whether the request carries a `Cookie:` header (case-insensitive).
fn request_has_cookie(request: &[u8]) -> bool {
    let text = String::from_utf8_lossy(request);
    text.lines()
        .take_while(|l| !l.is_empty())
        .any(|l| l.to_ascii_lowercase().starts_with("cookie:"))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Swap the IPv4 source and destination of the IP packet inside a PPP frame
/// (`FF 03 00 21 <ip>`), recomputing the IPv4 header checksum, so an echo reply
/// is addressed back to the original sender (the client's tunnel IP). Returns
/// the frame unchanged if it isn't a parseable IPv4 packet.
///
/// Because the UDP/TCP checksum covers a pseudo-header that includes the IP
/// src/dst, swapping the addresses invalidates the transport checksum and the
/// receiver's kernel would silently drop the datagram. For UDP we set the
/// checksum to 0 ("no checksum", valid for IPv4 UDP) so the echo is accepted;
/// other protocols are left as-is (the round-trip test uses UDP).
fn swap_ip_src_dst(frame: &[u8]) -> Vec<u8> {
    let mut out = frame.to_vec();
    let mut p = 0usize;
    if out.len() >= 2 && out[0] == 0xff && out[1] == 0x03 {
        p += 2;
    }
    if p >= out.len() {
        return out;
    }
    p += if out[p] & 0x01 == 1 { 1 } else { 2 };
    let ip = p;
    if out.len() < ip + 20 || (out[ip] >> 4) != 4 {
        return out;
    }
    for k in 0..4 {
        out.swap(ip + 12 + k, ip + 16 + k);
    }
    let ihl = ((out[ip] & 0x0f) as usize) * 4;
    if out.len() >= ip + ihl && ihl >= 20 {
        // Recompute the IPv4 header checksum.
        out[ip + 10] = 0;
        out[ip + 11] = 0;
        let mut sum: u32 = 0;
        let mut i = ip;
        while i + 1 < ip + ihl {
            sum += u16::from_be_bytes([out[i], out[i + 1]]) as u32;
            i += 2;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        let csum = !(sum as u16);
        out[ip + 10..ip + 12].copy_from_slice(&csum.to_be_bytes());

        // For UDP (proto 17): also swap the source/destination PORTS so the echo
        // is addressed back to the sender's socket (src_port<->dst_port), and
        // zero the UDP checksum ("no checksum", valid for IPv4 UDP) since the
        // pseudo-header it covered now has swapped addresses. UDP header layout
        // from `ip+ihl`: sport(2) dport(2) len(2) csum(2).
        let proto = out[ip + 9];
        if proto == 17 && out.len() >= ip + ihl + 8 {
            out.swap(ip + ihl, ip + ihl + 2); // sport[0] <-> dport[0]
            out.swap(ip + ihl + 1, ip + ihl + 3); // sport[1] <-> dport[1]
            out[ip + ihl + 6] = 0;
            out[ip + ihl + 7] = 0;
        }
    }
    out
}

/// True if a PPP frame carries an IP (0x21) or IPv6 (0x57) payload, i.e. it is a
/// data-plane packet rather than an NCP control frame.
fn is_ppp_ip_frame(frame: &[u8]) -> bool {
    let rest = if frame.len() >= 2 && frame[0] == 0xff && frame[1] == 0x03 {
        &frame[2..]
    } else {
        frame
    };
    if rest.is_empty() {
        return false;
    }
    let proto = if rest[0] & 0x01 == 1 {
        rest[0] as u16
    } else if rest.len() >= 2 {
        u16::from_be_bytes([rest[0], rest[1]])
    } else {
        return false;
    };
    matches!(proto, 0x0021 | 0x0057)
}

const NOTICE_HTML: &str = "<html><body><form id=\"auth_form\" method=\"post\" \
action=\"/my.policy\"><input type=\"hidden\" name=\"choice\" value=\"1\"/></form></body></html>";

fn login_form_html() -> String {
    "<html><body><form id=\"auth_form\" method=\"post\" action=\"/my.policy\">\
<input type=\"text\" name=\"username\"/>\
<input type=\"password\" name=\"password\"/>\
</form></body></html>"
        .to_string()
}

fn profile_xml() -> String {
    "<favorites type=\"VPN\" limited=\"YES\">\
<favorite id=\"/Common/akon_vpn\"><params>resourcename=/Common/akon_vpn</params></favorite>\
</favorites>"
        .to_string()
}

/// A [`TransportFactory`](crate::vpn::transport::TransportFactory) whose
/// connections an [`F5ServerActor`] serves in memory, one request per
/// connection, like a real F5 frontend. Resumes reach the same actor, so it
/// can count them and take the session over.
pub struct ActorFactory {
    actor: std::sync::Arc<F5ServerActor>,
}

impl ActorFactory {
    /// A factory for connections to `actor`.
    pub fn new(actor: std::sync::Arc<F5ServerActor>) -> Self {
        Self { actor }
    }
}

#[async_trait::async_trait]
impl crate::vpn::transport::TransportFactory for ActorFactory {
    async fn connect(&self) -> std::io::Result<Box<dyn Transport>> {
        let (client, mut server) = crate::vpn::testkit::transport::MemoryTransport::pair();
        let actor = std::sync::Arc::clone(&self.actor);
        tokio::spawn(async move {
            actor.serve_one_connection(&mut server).await;
        });
        Ok(Box::new(client))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vpn::testkit::transport::MemoryTransport;
    use crate::vpn::transport::TransportFactory;

    /// Open a connection, send `/myvpn` and return it with the status code.
    async fn open_tunnel(factory: &ActorFactory) -> (Box<dyn Transport>, u16) {
        let mut conn = factory.connect().await.unwrap();
        conn.send(b"GET /myvpn?sess=abc&Z=0,0 HTTP/1.1\r\nHost: vpn.example.com\r\n\r\n")
            .await
            .unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 512];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = conn.recv(&mut buf).await.unwrap();
            assert!(n > 0, "the server closed before answering");
            head.extend_from_slice(&buf[..n]);
        }
        let status = String::from_utf8_lossy(&head)
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .expect("a status code");
        (conn, status)
    }

    #[tokio::test]
    async fn a_resume_takes_the_session_over_and_ends_the_old_tunnel() {
        let actor = std::sync::Arc::new(F5ServerActor::new(F5ServerScript::default()));
        let factory = ActorFactory::new(std::sync::Arc::clone(&actor));

        let (mut first, first_status) = open_tunnel(&factory).await;
        let (_second, second_status) = open_tunnel(&factory).await;

        assert_eq!((first_status, second_status), (200, 200));
        assert_eq!(actor.upgrades(), 2);
        let mut buf = [0u8; 64];
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), first.recv(&mut buf))
            .await
            .expect("the old tunnel ends");
        assert_eq!(ended.unwrap(), 0);
    }

    #[tokio::test]
    async fn an_expired_session_refuses_the_resume() {
        let actor = std::sync::Arc::new(F5ServerActor::new(F5ServerScript::resume_refused(404)));
        let factory = ActorFactory::new(actor);

        let (_first, first_status) = open_tunnel(&factory).await;
        let (_second, second_status) = open_tunnel(&factory).await;

        assert_eq!((first_status, second_status), (200, 404));
    }

    #[test]
    fn script_defaults_are_successful() {
        let s = F5ServerScript::default();
        assert!(s.accept_auth);
        assert_eq!(s.tunnel_status, 200);
    }

    #[tokio::test]
    async fn serves_login_form_on_root_get() {
        let (mut client, mut server) = MemoryTransport::pair();
        let actor = F5ServerActor::new(F5ServerScript::default());
        let handle = tokio::spawn(async move {
            actor.run(&mut server).await;
        });

        // Client sends GET / and should receive the auth_form.
        use crate::vpn::f5::http::{send_request, HttpRequest};
        let resp = send_request(&mut client, &HttpRequest::get("/", "h"))
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&resp.body).contains("auth_form"));

        drop(client); // closes transport, ends the actor
        let _ = handle.await;
    }
}

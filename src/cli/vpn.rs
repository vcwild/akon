//! VPN connection management commands
//!
//! Native, in-process F5 BIG-IP SSL VPN client. akon runs as the user (keyring
//! intact); the only privilege needed is `CAP_NET_ADMIN` for the TUN device and
//! in-process netlink route configuration, granted via a file capability
//! (`setcap cap_net_admin+ep <akon>`). No `openconnect`, no `sudo`-spawned child.

#[cfg(target_os = "linux")]
use crate::cli::lock::{self, SupervisorLock};
#[cfg(target_os = "linux")]
use crate::cli::one_time_code;
use crate::cli::state_file::{self, StateFile};
use akon_core::auth::password::LoginSecrets;
use akon_core::config::toml_config::{get_config_path, TomlConfig};
use akon_core::error::{AkonError, VpnError};
use colored::Colorize;
use std::fs;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Whether the server rejected the login. The background child reports only the
/// text of its error, so the parent has to look at that.
fn is_rejected_login(error: &VpnError) -> bool {
    match error {
        VpnError::AuthenticationFailed => true,
        VpnError::ConnectionFailed { reason } => reason.starts_with("authentication failed"),
        _ => false,
    }
}

/// Print actionable suggestions based on VPN error type.
fn print_error_suggestions(error: &VpnError) {
    match error {
        rejected if is_rejected_login(rejected) => {
            eprintln!(
                "\n{} {}",
                "[TIP]".bright_yellow(),
                "Suggestions:".bright_white().bold()
            );
            eprintln!("   {} Verify your PIN is correct", "-".bright_blue());
            eprintln!(
                "   {} Check if your TOTP secret is valid",
                "-".bright_blue()
            );
            eprintln!(
                "   {} Run {} to reconfigure credentials",
                "-".bright_blue(),
                "akon setup".bright_cyan()
            );
            eprintln!("   {} Ensure your account is not locked", "-".bright_blue());
            eprintln!(
                "   {} Wait 30 s if another program just logged in with the same code",
                "-".bright_blue()
            );
        }
        VpnError::NetworkError { reason } if reason.contains("SSL") || reason.contains("TLS") => {
            eprintln!(
                "\n{} {}",
                "[TIP]".bright_yellow(),
                "Suggestions:".bright_white().bold()
            );
            eprintln!("   - Check your internet connection");
            eprintln!("   - Verify the VPN server address is correct");
            eprintln!("   - The server may be experiencing issues");
            eprintln!("   - Try again in a few moments");
        }
        VpnError::NetworkError { reason } if reason.contains("Certificate") => {
            eprintln!(
                "\n{} {}",
                "[TIP]".bright_yellow(),
                "Suggestions:".bright_white().bold()
            );
            eprintln!("   - The server certificate may be self-signed");
            eprintln!("   - Contact your VPN administrator for certificate details");
            eprintln!("   - You may need to add the certificate to your trusted store");
        }
        VpnError::NetworkError { reason } if reason.contains("DNS") => {
            eprintln!(
                "\n{} {}",
                "[TIP]".bright_yellow(),
                "Suggestions:".bright_white().bold()
            );
            eprintln!("   - Check your DNS configuration");
            eprintln!("   - Verify the VPN server hostname in config.toml");
            eprintln!("   - Try using the server's IP address instead");
        }
        VpnError::ConnectionFailed { reason }
            if reason.contains("CAP_NET_ADMIN")
                || reason.contains("TUN")
                || reason.contains("Permission") =>
        {
            eprintln!(
                "\n{} {}",
                "[TIP]".bright_yellow(),
                "Suggestions:".bright_white().bold()
            );
            eprintln!(
                "   {} Creating the TUN device needs CAP_NET_ADMIN. Grant it once with:",
                "-".bright_blue()
            );
            eprintln!(
                "       {}",
                "sudo setcap cap_net_admin+ep $(command -v akon)".bright_cyan()
            );
            eprintln!(
                "   {} Then run akon as your normal user (no sudo) so the keyring stays accessible",
                "-".bright_blue()
            );
            eprintln!(
                "   {} Ensure the 'tun' kernel module is loaded: lsmod | grep tun",
                "-".bright_blue()
            );
        }
        _ => {
            eprintln!(
                "\n{} {}",
                "[TIP]".bright_yellow(),
                "Suggestions:".bright_white().bold()
            );
            eprintln!(
                "   {} Check system logs: {}",
                "-".bright_blue(),
                "journalctl -xe".bright_cyan()
            );
            eprintln!(
                "   {} Verify configuration: {}",
                "-".bright_blue(),
                "cat ~/.config/akon/config.toml".bright_cyan()
            );
            eprintln!(
                "   {} Try reconnecting: {}",
                "-".bright_blue(),
                "akon vpn on".bright_cyan()
            );
        }
    }
}

/// Connect using the native, in-process F5 backend.
///
/// The akon process *is* the VPN client: it drives the connection lifecycle,
/// persists connection state, and stays alive carrying the data plane until
/// interrupted (Ctrl-C) or the tunnel ends. Reconnection is supervised
/// **in-process** (no spawned daemon).
#[cfg(target_os = "linux")]
async fn run_vpn_on_native(
    config: &akon_core::config::VpnConfig,
    state_path: &std::path::Path,
) -> Result<(), AkonError> {
    let mut stop = StopSignal::new()?;
    let _lock = take_charge(state_path).await?;
    clean_up_after_crash(state_path)?;
    let secrets = tokio::select! {
        _ = stop.recv() => return Err(stopped_while_connecting()),
        secrets = read_login_secrets(&config.username) => secrets?,
    };
    let Some((mut backend, mut events)) =
        native_connect_once(config, state_path, &secrets, &mut stop, Login::First).await?
    else {
        return Err(stopped_while_connecting());
    };

    println!(
        "\n   {} {} to disconnect",
        "Press".dimmed(),
        "Ctrl-C".bright_cyan()
    );

    // Supervise until a stop.
    let outcome = native_supervise(
        config,
        state_path,
        &mut stop,
        &secrets,
        &mut backend,
        &mut events,
    )
    .await;

    stop_session(&mut backend, &mut events, true).await;
    let _ = state_file::remove(state_path);
    match outcome {
        Ok(()) => {
            println!("{} VPN disconnected", "[OK]".bright_green().bold());
            Ok(())
        }
        Err(e) => {
            eprintln!(
                "{} {}",
                "[ERROR]".bright_red().bold(),
                format!("VPN stopped: {e}").bright_red()
            );
            Err(e)
        }
    }
}

/// Undo what an akon that died left on the host: its pin route, `rp_filter` and
/// DNS. Without this the new session would record them as the host's own
/// settings. Call it with the supervisor lock held, so that no other akon owns
/// them. Fails when another user's file is in the way, because then akon cannot
/// record the new session.
#[cfg(target_os = "linux")]
fn clean_up_after_crash(state_path: &std::path::Path) -> Result<(), AkonError> {
    let state = match state_file::read(state_path) {
        Ok(StateFile::Recorded(state)) => state,
        Ok(StateFile::Missing) => return Ok(()),
        Ok(StateFile::Foreign { owner }) => return Err(state_file_in_the_way(state_path, owner)),
        Err(e) => {
            warn!("cannot read what the last akon left behind: {e}");
            return Ok(());
        }
    };
    // An akon from before the lock can still run.
    let pid = state.get("pid").and_then(|pid| pid.as_u64());
    if !pid.is_some_and(crate::cli::supervision::is_akon) {
        info!("the last akon died; undoing its host changes");
        undo_recorded_session(Some(&state), state_path);
    }
    Ok(())
}

fn state_file_in_the_way(state_path: &std::path::Path, owner: u32) -> AkonError {
    AkonError::Vpn(VpnError::ConnectionFailed {
        reason: state_file::foreign(state_path, owner),
    })
}

/// How long a new supervisor waits for one that is on its way out.
#[cfg(target_os = "linux")]
const LOCK_PATIENCE: Duration = Duration::from_secs(2);

/// How long `vpn on` watches an akon that has no session. After a Ctrl-C during
/// its login, that akon needs up to 4 s to log out.
#[cfg(target_os = "linux")]
const LEAVE_PATIENCE: Duration = Duration::from_secs(5);

/// Another akon that keeps the lock.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum OtherAkon {
    Connecting(u64),
    Connected,
}

/// What the akon that holds the lock does. Returns `None` when there is none, or
/// when it ends within `patience`.
#[cfg(target_os = "linux")]
async fn other_akon(state_path: &std::path::Path, patience: Duration) -> Option<OtherAkon> {
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        let pid = lock::holder(state_path)?;
        let recorded = match state_file::read(state_path) {
            Ok(StateFile::Recorded(state)) => state.get("pid").and_then(|pid| pid.as_u64()),
            _ => None,
        };
        if recorded == Some(pid) {
            return Some(OtherAkon::Connected);
        }
        if tokio::time::Instant::now() >= deadline {
            return Some(OtherAkon::Connecting(pid));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Become the only supervisor on this host, until the lock is dropped.
#[cfg(target_os = "linux")]
async fn take_charge(state_path: &std::path::Path) -> Result<SupervisorLock, AkonError> {
    match SupervisorLock::acquire(state_path, LOCK_PATIENCE).await {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => Err(AkonError::Vpn(VpnError::ConnectionFailed {
            reason: "another akon is already connecting or connected".to_string(),
        })),
        Err(e) => Err(AkonError::Vpn(VpnError::ConnectionFailed {
            reason: format!("cannot take the supervisor lock: {e}"),
        })),
    }
}

#[cfg(target_os = "linux")]
fn stopped_while_connecting() -> AkonError {
    AkonError::Vpn(VpnError::ConnectionFailed {
        reason: "stopped before the VPN was connected".to_string(),
    })
}

/// How long recovery keeps trying to reach the server before a login counts as
/// failed. The next login is at least 70 s away, and a network that just came
/// back can miss the first try.
#[cfg(target_os = "linux")]
const REACH_PATIENCE: Duration = Duration::from_secs(5);

/// The time between two tries to reach the server for one login.
#[cfg(target_os = "linux")]
const REACH_GAP: Duration = Duration::from_secs(1);

/// Run `connect` until it works, or until a try fails with `patience` used up.
/// No credentials are sent yet, so a repeat costs the server one connection.
#[cfg(target_os = "linux")]
async fn reach<T, E: std::fmt::Display, F: std::future::Future<Output = Result<T, E>>>(
    mut connect: impl FnMut() -> F,
    patience: Duration,
) -> Result<T, E> {
    let started = tokio::time::Instant::now();
    loop {
        match connect().await {
            Err(e) if started.elapsed() + REACH_GAP <= patience => {
                warn!("cannot reach the server yet: {e}");
                tokio::time::sleep(REACH_GAP).await;
            }
            done => return done,
        }
    }
}

/// Resolves when the user stops the supervisor: Ctrl-C, SIGTERM from
/// `akon vpn off`, or SIGHUP when the terminal of `--foreground` closes.
#[cfg(target_os = "linux")]
struct StopSignal {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    /// `None` when akon started with SIGHUP ignored, as under `nohup`.
    hangup: Option<tokio::signal::unix::Signal>,
}

#[cfg(target_os = "linux")]
impl StopSignal {
    fn new() -> Result<Self, AkonError> {
        use tokio::signal::unix::{signal, SignalKind};
        let listen = |kind| {
            signal(kind).map_err(|e| {
                AkonError::Vpn(VpnError::ConnectionFailed {
                    reason: format!("cannot listen for stop signals: {e}"),
                })
            })
        };
        Ok(Self {
            interrupt: listen(SignalKind::interrupt())?,
            terminate: listen(SignalKind::terminate())?,
            hangup: match ignores_hangup() {
                true => None,
                false => Some(listen(SignalKind::hangup())?),
            },
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => info!("Ctrl-C received; stopping"),
            _ = self.terminate.recv() => info!("SIGTERM received; stopping"),
            () = hung_up(&mut self.hangup) => {
                // Printing to a terminal that is gone would panic.
                if let Err(e) = akon_core::logging::discard_stdio() {
                    warn!("cannot leave the closed terminal: {e}");
                }
                info!("the terminal closed; stopping");
            }
        }
    }
}

/// Resolves when the terminal closes, if akon listens for that.
#[cfg(target_os = "linux")]
async fn hung_up(hangup: &mut Option<tokio::signal::unix::Signal>) {
    match hangup {
        Some(hangup) => {
            hangup.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// Whether SIGHUP is ignored now.
#[cfg(target_os = "linux")]
fn ignores_hangup() -> bool {
    // SAFETY: with no new action, sigaction only writes the current one to `now`,
    // for which all zeros is a valid value.
    unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut now) == 0
            && now.sa_sigaction == libc::SIG_IGN
    }
}

/// How long a stop waits for the session to log out and undo its host changes.
/// `akon vpn off` sends SIGKILL after 15 s, so this stays below that.
#[cfg(target_os = "linux")]
const STOP_DEADLINE: Duration = Duration::from_secs(14);

/// Stop the session and wait until it has undone its host changes, logging
/// out first when `logout` is set. When it runs out of time, akon replays the
/// teardown plan itself.
#[cfg(target_os = "linux")]
async fn stop_session(
    backend: &mut akon_core::vpn::f5::NativeF5Backend,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<akon_core::vpn::backend::LifecycleEvent>,
    logout: bool,
) {
    use akon_core::vpn::backend::{LifecycleEvent, VpnBackend};
    use akon_core::vpn::f5::teardown::teardown_host;

    if logout {
        let _ = VpnBackend::disconnect(backend);
    } else {
        backend.abandon();
    }
    let finished = tokio::time::timeout(STOP_DEADLINE, async {
        while let Some(event) = events.recv().await {
            if matches!(event, LifecycleEvent::Disconnected { .. }) {
                return;
            }
        }
    })
    .await;
    if finished.is_err() {
        warn!("the session did not finish its teardown within {STOP_DEADLINE:?}; replaying the teardown plan");
        let plan = backend.teardown_plan();
        let _ = tokio::task::spawn_blocking(move || teardown_host(&plan)).await;
    }
}

/// How long `vpn on` waits for the keyring. A locked keyring waits for the user
/// at its unlock prompt.
#[cfg(target_os = "linux")]
const KEYRING_DEADLINE: Duration = Duration::from_secs(30);

/// Read the PIN and TOTP secret once for this supervisor (ADR 0004). The read
/// runs on a blocking thread, and `vpn on` fails if the keyring does not
/// answer within [`KEYRING_DEADLINE`].
#[cfg(target_os = "linux")]
async fn read_login_secrets(username: &str) -> Result<LoginSecrets, AkonError> {
    #[cfg(feature = "test-actors")]
    if let Some(secrets) = akon_core::testhooks::login_secrets() {
        return Ok(secrets);
    }
    let username = username.to_string();
    let read = tokio::task::spawn_blocking(move || LoginSecrets::from_keyring(&username));
    match tokio::time::timeout(KEYRING_DEADLINE, read).await {
        Ok(Ok(secrets)) => secrets,
        Ok(Err(join)) => Err(AkonError::Vpn(VpnError::ConnectionFailed {
            reason: format!("reading the keyring failed: {join}"),
        })),
        Err(_) => Err(AkonError::Vpn(VpnError::ConnectionFailed {
            reason: format!(
                "the keyring did not answer within {}s; unlock it, then run akon vpn on again",
                KEYRING_DEADLINE.as_secs()
            ),
        })),
    }
}

/// Which login this is.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Login {
    /// The one of `vpn on`. The user waits, and so may a parent process.
    First,
    /// A later one, by recovery.
    Recovery,
}

#[cfg(target_os = "linux")]
impl Login {
    /// How long to try to reach the server.
    fn patience(self) -> Duration {
        match self {
            Self::First => Duration::ZERO,
            Self::Recovery => REACH_PATIENCE,
        }
    }
}

/// Connect the native backend once and drive it to `Connected`, persisting state.
/// Every login uses a fresh OTP from `secrets`. Returns `None` when a stop comes
/// first, once the half-made session is undone.
#[cfg(target_os = "linux")]
async fn native_connect_once(
    config: &akon_core::config::VpnConfig,
    state_path: &std::path::Path,
    secrets: &LoginSecrets,
    stop: &mut StopSignal,
    login: Login,
) -> Result<
    Option<(
        akon_core::vpn::f5::NativeF5Backend,
        tokio::sync::mpsc::UnboundedReceiver<akon_core::vpn::backend::LifecycleEvent>,
    )>,
    AkonError,
> {
    use akon_core::vpn::backend::{Credentials, FailureKind, LifecycleEvent, VpnBackend};
    use akon_core::vpn::f5::NativeF5Backend;

    // Only print the connecting banner when running in the foreground; when we
    // are the background child the parent already printed it.
    if std::env::var_os("AKON_BACKGROUND_READY_FILE").is_none() {
        println!(
            "{} {} {}",
            ">>".bright_cyan(),
            "Connecting to VPN server (native F5):"
                .bright_white()
                .bold(),
            config.server.bright_yellow()
        );
    }

    let reached = tokio::select! {
        _ = stop.recv() => return Ok(None),
        reached = reach(|| NativeF5Backend::connect_from_config(config), login.patience()) => reached,
    };
    let mut backend = reached.map_err(|e| {
        error!("native F5 connect failed: {e}");
        AkonError::Vpn(VpnError::ConnectionFailed {
            reason: e.to_string(),
        })
    })?;

    let code_file = one_time_code::path();
    let now = tokio::select! {
        _ = stop.recv() => return Ok(None),
        now = one_time_code::next(&code_file) => now,
    };
    let password = secrets.password_at(now.as_secs())?;
    if let Err(e) = one_time_code::record(&code_file, now) {
        warn!("cannot record the use of a one-time code: {e}");
    }
    let credentials = Credentials::new(config.username.clone(), password.expose());
    let mut events = backend.connect(credentials).map_err(|e| {
        AkonError::Vpn(VpnError::ConnectionFailed {
            reason: e.to_string(),
        })
    })?;

    loop {
        let event = tokio::select! {
            _ = stop.recv() => {
                stop_session(&mut backend, &mut events, true).await;
                return Ok(None);
            }
            event = events.recv() => event,
        };
        let Some(event) = event else {
            break;
        };
        info!("native lifecycle: {:?}", event);
        match event {
            LifecycleEvent::Authenticating => {
                println!("{} Authenticating...", "[AUTH]".bright_magenta());
            }
            LifecycleEvent::Connected { ip, device } => {
                // Persist state first so `vpn status`/`vpn off` see the session
                // immediately (important: before signalling the parent).
                let teardown_plan = backend.teardown_plan();
                let state = serde_json::json!({
                    "ip": ip.to_string(),
                    "device": device,
                    "connected_at": chrono::Utc::now().to_rfc3339(),
                    "pid": std::process::id(),
                    "backend": "native-f5",
                    "server": config.server,
                    "teardown_plan": teardown_plan,
                });
                if let Err(e) =
                    crate::cli::supervision::write_atomic(state_path, &state.to_string())
                {
                    warn!("cannot record the session in {}: {e}", state_path.display());
                }
                let _ = fs::remove_file(crate::cli::supervision::last_stop_path(
                    &crate::cli::background::vpn_log_path(),
                ));

                if login == Login::First {
                    crate::cli::background::leave_terminal();
                    // Signal the parent (if we are running as a background child)
                    // so it can print the summary and return the terminal.
                    crate::cli::background::signal_ready(
                        crate::cli::background::BackgroundReady::Connected {
                            ip: ip.to_string(),
                            device: device.clone(),
                        },
                    );
                }

                // Print only when running in the foreground (parent's stdout is
                // the log file when we are the background child).
                if std::env::var_os("AKON_BACKGROUND_READY_FILE").is_none() {
                    println!(
                        "{} {}",
                        "[OK]".bright_green().bold(),
                        "VPN connection established".bright_green().bold()
                    );
                    println!(
                        "   {} {}",
                        "IP address:".bright_white(),
                        ip.to_string().bright_cyan().bold()
                    );
                }

                // Hand back the live event receiver so the supervisor can react
                // to Disconnected/Failed events immediately (event-driven, not
                // polling).
                return Ok(Some((backend, events)));
            }
            LifecycleEvent::Failed { kind, detail } => {
                error!("native F5 connection failed: {:?}: {}", kind, detail);
                // Signal the parent so it can report the failure.
                if login == Login::First {
                    crate::cli::background::signal_ready(
                        crate::cli::background::BackgroundReady::Failed {
                            message: detail.clone(),
                        },
                    );
                }
                eprintln!(
                    "{} {}",
                    "[ERROR]".bright_red().bold(),
                    format!("Connection failed: {detail}").bright_red()
                );
                return Err(AkonError::Vpn(match kind {
                    FailureKind::Authentication => VpnError::AuthenticationFailed,
                    _ => VpnError::ConnectionFailed { reason: detail },
                }));
            }
            _ => {}
        }
    }

    Err(AkonError::Vpn(VpnError::ConnectionFailed {
        reason: "connection ended before established".to_string(),
    }))
}

#[cfg(target_os = "linux")]
use akon_core::vpn::f5::netwatch::NetChange;

/// Supervise the session until a stop.
///
/// A tunnel connection that is lost or stopped carrying traffic, or an ended
/// session, starts recovery on the ladder. While the
/// physical network is down, recovery waits for it. When the network comes
/// back after a fault, a sleep or with the tunnel connection's local address
/// gone, recovery starts at once. The ladder resumes the session over a new
/// connection first, and logs in again only when the server refuses the
/// resume. Returns an error when recovery gives up, after an authentication
/// rejection or after [`MAX_FAILURES`](akon_core::vpn::recovery::MAX_FAILURES)
/// failed attempts in a row.
///
/// The supervisor keeps its phase and a heartbeat in the state file, so other
/// akon processes can tell whether it is connected, recovering, waiting for
/// the network or frozen. SIGUSR1 makes a recovery's next attempt start now.
#[cfg(target_os = "linux")]
async fn native_supervise(
    config: &akon_core::config::VpnConfig,
    state_path: &std::path::Path,
    stop: &mut StopSignal,
    secrets: &LoginSecrets,
    backend: &mut akon_core::vpn::f5::NativeF5Backend,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<akon_core::vpn::backend::LifecycleEvent>,
) -> Result<(), AkonError> {
    let hurry = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
        .map_err(|e| {
            AkonError::Vpn(VpnError::ConnectionFailed {
                reason: format!("cannot listen for SIGUSR1: {e}"),
            })
        })?;
    let net = Network::watch(backend);
    let mut beat = tokio::time::interval(HEARTBEAT_EVERY);
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sup = Supervisor {
        config,
        state_path,
        stop,
        secrets,
        backend,
        events,
        net,
        record: Supervision::new(state_path),
        hurry,
        beat,
        clock: akon_core::vpn::f5::netwatch::SleepClock::new(),
    };
    sup.run(&mut akon_core::vpn::recovery::Ladder::new(now()))
        .await
}

#[cfg(target_os = "linux")]
use crate::cli::supervision::{Phase, Supervision, HEARTBEAT_EVERY};

/// The supervisor's parts that recovery works with.
#[cfg(target_os = "linux")]
struct Supervisor<'a> {
    config: &'a akon_core::config::VpnConfig,
    state_path: &'a std::path::Path,
    stop: &'a mut StopSignal,
    secrets: &'a LoginSecrets,
    backend: &'a mut akon_core::vpn::f5::NativeF5Backend,
    events: &'a mut tokio::sync::mpsc::UnboundedReceiver<akon_core::vpn::backend::LifecycleEvent>,
    net: Network,
    record: Supervision,
    /// SIGUSR1: start the next recovery attempt now.
    hurry: tokio::signal::unix::Signal,
    beat: tokio::time::Interval,
    clock: akon_core::vpn::f5::netwatch::SleepClock,
}

/// How one recovery attempt ended.
#[cfg(target_os = "linux")]
enum Attempt {
    /// The tunnel carries traffic again.
    Recovered,
    /// A stop came first.
    Stopped,
    /// The attempt did not bring the tunnel back, for this reason.
    Missed(&'static str),
}

/// Wait for `work` and keep the heartbeat going meanwhile.
#[cfg(target_os = "linux")]
async fn beating<F: std::future::Future>(
    record: &mut Supervision,
    beat: &mut tokio::time::Interval,
    work: F,
) -> F::Output {
    tokio::pin!(work);
    loop {
        tokio::select! {
            out = &mut work => return out,
            _ = beat.tick() => record.beat(),
        }
    }
}

/// Drop the events of the connection that a resume just replaced. The pump
/// sends `Connected` when the new connection takes over, so everything up to
/// it is about the old one. A fault left in the channel would start a second,
/// needless recovery.
#[cfg(target_os = "linux")]
fn forget_old_faults(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<akon_core::vpn::backend::LifecycleEvent>,
) {
    use akon_core::vpn::backend::LifecycleEvent;

    while let Ok(event) = events.try_recv() {
        if matches!(event, LifecycleEvent::Connected { .. }) {
            return;
        }
    }
}

#[cfg(target_os = "linux")]
impl Supervisor<'_> {
    /// Watch the session, and recover it whenever it breaks, until a stop.
    async fn run(
        &mut self,
        ladder: &mut akon_core::vpn::recovery::Ladder,
    ) -> Result<(), AkonError> {
        use akon_core::vpn::backend::LifecycleEvent;

        self.record.enter(match self.net.is_up() {
            true => Phase::Connected,
            false => Phase::WaitingForNetwork,
        });
        // A fault that came while the network was down, kept for its return.
        let mut waiting: Option<String> = None;
        // An ended session reports nothing more, and its closed channel answers
        // at once every time.
        let mut ended = false;

        loop {
            let trigger = tokio::select! {
                _ = self.stop.recv() => return Ok(()),
                ev = self.events.recv(), if !ended => {
                    ended = ev.is_none();
                    SuperviseTrigger::Event(ev)
                }
                change = self.net.next() => SuperviseTrigger::Network(change),
                _ = self.beat.tick() => {
                    self.record.beat();
                    continue;
                }
                _ = self.hurry.recv() => {
                    debug!("SIGUSR1 with no recovery in progress");
                    continue;
                }
            };

            let cause = match trigger {
                SuperviseTrigger::Event(Some(LifecycleEvent::HealthDegraded { fault })) => {
                    fault.to_string()
                }
                SuperviseTrigger::Event(Some(LifecycleEvent::Disconnected { reason }))
                    if reason.is_user_requested() =>
                {
                    return Ok(());
                }
                SuperviseTrigger::Event(
                    Some(LifecycleEvent::Disconnected { .. } | LifecycleEvent::Failed { .. })
                    | None,
                ) => "the session ended".to_string(),
                SuperviseTrigger::Event(Some(_)) => continue,
                SuperviseTrigger::Network(NetChange::Down) => {
                    info!("the physical network is down; recovery waits for it");
                    self.record.enter(Phase::WaitingForNetwork);
                    continue;
                }
                SuperviseTrigger::Network(NetChange::Up { slept, addresses }) => {
                    // A recovery that starts here waits for no earlier gap.
                    ladder.network_back();
                    let address_gone = match self.backend.local_ip() {
                        Some(std::net::IpAddr::V4(ip)) => !addresses.contains(&ip),
                        _ => false,
                    };
                    match (waiting.take(), slept, address_gone) {
                        (Some(cause), _, _) => cause,
                        (None, Some(slept), _) => format!("the host slept {} s", slept.as_secs()),
                        (None, None, true) => {
                            "the tunnel connection's local address is gone".to_string()
                        }
                        (None, None, false) => {
                            info!("the physical network is up");
                            self.record.enter(Phase::Connected);
                            continue;
                        }
                    }
                }
            };

            if !self.net.is_up() {
                info!("{cause}; waiting for the physical network");
                self.record.enter(Phase::WaitingForNetwork);
                waiting = Some(cause);
                continue;
            }
            let cause = match self.clock.slept() {
                Some(slept) => {
                    ladder.slept(slept);
                    format!("{cause}, after the host slept {} s", slept.as_secs())
                }
                None => cause,
            };
            warn!("{cause}; recovering");
            println!(
                "{} {}",
                "[RECONNECT]".bright_yellow(),
                format!("Recovering: {cause}").bright_yellow()
            );
            if !self.recover(ladder, &cause).await? {
                return Ok(());
            }
            ended = false;
            // A login brings a new tun, so watch the network for that one.
            self.net.renew(self.backend);
        }
    }

    /// Climb the recovery ladder until the tunnel carries traffic again.
    /// Returns `Ok(true)` once it does and `Ok(false)` on a stop. No attempt
    /// starts while the physical network is down, and a resume starts at once
    /// when it returns.
    async fn recover(
        &mut self,
        ladder: &mut akon_core::vpn::recovery::Ladder,
        cause: &str,
    ) -> Result<bool, AkonError> {
        use akon_core::vpn::recovery::{Rung, Step, MAX_FAILURES};

        let started = now();
        let mut steps: Vec<String> = Vec::new();
        loop {
            if !self.net.is_up() {
                info!("waiting for the physical network");
                self.record.enter(Phase::WaitingForNetwork);
                while !self.net.is_up() {
                    tokio::select! {
                        _ = self.stop.recv() => return Ok(false),
                        _ = self.net.next() => {}
                        _ = self.beat.tick() => self.record.beat(),
                    }
                }
                info!("the physical network is back");
                ladder.network_back();
            }
            if let Some(slept) = self.clock.slept() {
                ladder.slept(slept);
            }
            let asked_at = now();
            match ladder.next(asked_at, jitter()) {
                Step::Stop => {
                    return Err(
                        self.give_up(&format!("{MAX_FAILURES} recovery attempts failed in a row"))
                    )
                }
                Step::Wait(gap) => {
                    debug!("next recovery attempt in {gap:?}");
                    let wake = tokio::time::sleep(gap);
                    tokio::pin!(wake);
                    loop {
                        tokio::select! {
                            _ = self.stop.recv() => return Ok(false),
                            _ = &mut wake => break,
                            change = self.net.next() => {
                                if matches!(change, NetChange::Up { .. }) {
                                    info!("the physical network changed; trying again now");
                                    ladder.network_back();
                                }
                                break;
                            }
                            _ = self.hurry.recv() => {
                                info!("SIGUSR1: trying again now");
                                ladder.hurry();
                                break;
                            }
                            _ = self.beat.tick() => self.record.beat(),
                        }
                    }
                }
                Step::Attempt(rung) => {
                    self.record.enter(Phase::Recovering {
                        reason: cause.to_string(),
                        attempt: ladder.failures() + 1,
                    });
                    ladder.started(rung, asked_at);
                    let (name, outcome) = match rung {
                        Rung::Resume => ("resume", self.try_resume(ladder).await),
                        Rung::Login => ("login", self.try_login(ladder).await?),
                    };
                    let took = (now() - asked_at).as_secs_f64();
                    match outcome {
                        Attempt::Recovered => {
                            steps.push(format!("{name} {took:.1}s ok"));
                            let total = now() - started;
                            info!(
                                signal = %cause,
                                rung = name,
                                outcome = "recovered",
                                total_ms = total.as_millis() as u64,
                                steps = %steps.join(", "),
                                "recovered the tunnel"
                            );
                            self.record.recovered(cause, name, total);
                            return Ok(true);
                        }
                        Attempt::Stopped => return Ok(false),
                        Attempt::Missed(why) => steps.push(format!("{name} {took:.1}s {why}")),
                    }
                }
            }
        }
    }

    /// Resume the session over a new connection.
    async fn try_resume(&mut self, ladder: &mut akon_core::vpn::recovery::Ladder) -> Attempt {
        use akon_core::vpn::f5::ResumeError;

        let resumed = tokio::select! {
            _ = self.stop.recv() => return Attempt::Stopped,
            resumed = beating(&mut self.record, &mut self.beat, self.backend.resume()) => resumed,
        };
        match resumed {
            Ok(()) => {
                info!("resumed the session on a new connection");
                forget_old_faults(self.events);
                ladder.succeeded();
                Attempt::Recovered
            }
            Err(e @ ResumeError::Refused { .. }) => {
                warn!("{e}; logging in again");
                ladder.refused();
                Attempt::Missed("refused")
            }
            Err(e @ (ResumeError::Mismatch | ResumeError::NoSession)) => {
                info!("{e}; logging in again");
                ladder.needs_login();
                Attempt::Missed("needs a login")
            }
            Err(e) => {
                warn!("{e}");
                ladder.failed();
                Attempt::Missed("failed")
            }
        }
    }

    /// Replace the session with a new login.
    async fn try_login(
        &mut self,
        ladder: &mut akon_core::vpn::recovery::Ladder,
    ) -> Result<Attempt, AkonError> {
        stop_session(self.backend, self.events, false).await;
        let login = native_connect_once(
            self.config,
            self.state_path,
            self.secrets,
            self.stop,
            Login::Recovery,
        );
        match beating(&mut self.record, &mut self.beat, login).await {
            Ok(None) => Ok(Attempt::Stopped),
            Ok(Some((backend, events))) => {
                info!("logged in again with a new session");
                *self.backend = backend;
                *self.events = events;
                ladder.succeeded();
                Ok(Attempt::Recovered)
            }
            Err(AkonError::Vpn(VpnError::AuthenticationFailed)) => {
                Err(self.give_up("the server rejected the credentials"))
            }
            Err(e) => {
                warn!("login failed: {e}");
                ladder.failed();
                Ok(Attempt::Missed("failed"))
            }
        }
    }

    /// Record why recovery stopped, tell the user once, and return the error.
    fn give_up(&self, reason: &str) -> AkonError {
        use crate::cli::supervision::{last_stop_path, notify, write_last_stop};

        error!(reason, "recovery gave up");
        let path = last_stop_path(&crate::cli::background::vpn_log_path());
        if let Err(e) = write_last_stop(&path, reason) {
            warn!("cannot write {}: {e}", path.display());
        }
        notify("akon VPN stopped", reason);
        AkonError::Vpn(VpnError::ConnectionFailed {
            reason: reason.to_string(),
        })
    }
}

/// The supervisor's view of the physical network. Without a watch it counts
/// as up and never changes.
#[cfg(target_os = "linux")]
struct Network {
    watch: Option<akon_core::vpn::f5::netwatch::NetWatch>,
    up: bool,
    /// Changes that a test feeds in place of a watch.
    #[cfg(test)]
    script: Option<tokio::sync::mpsc::UnboundedReceiver<NetChange>>,
}

#[cfg(target_os = "linux")]
impl Network {
    /// Watch the network around `backend`'s tun, and keep its server pin.
    fn watch(backend: &akon_core::vpn::f5::NativeF5Backend) -> Self {
        use akon_core::vpn::f5::netwatch::NetWatch;

        let watch = backend.device().and_then(|device| {
            NetWatch::open(&device, backend.server_pin())
                .map_err(|e| warn!("cannot watch the network: {e}"))
                .ok()
        });
        let up = watch.as_ref().map_or(true, NetWatch::is_up);
        Self {
            watch,
            up,
            #[cfg(test)]
            script: None,
        }
    }

    /// Watch again after a recovery, since a login brings a new tun.
    fn renew(&mut self, backend: &akon_core::vpn::f5::NativeF5Backend) {
        #[cfg(test)]
        if self.script.is_some() {
            return;
        }
        *self = Self::watch(backend);
    }

    fn is_up(&self) -> bool {
        self.up
    }

    /// Wait for the next change. Waits forever without a watch.
    async fn next(&mut self) -> NetChange {
        #[cfg(test)]
        if let Some(script) = self.script.as_mut() {
            let change = script.recv().await.expect("the test holds the sender");
            self.up = matches!(change, NetChange::Up { .. });
            return change;
        }
        let Some(watch) = self.watch.as_mut() else {
            return std::future::pending().await;
        };
        let change = watch.next().await;
        self.up = matches!(change, NetChange::Up { .. });
        change
    }
}

/// The time that the ladder counts in: tokio's clock, which a test can pause.
#[cfg(target_os = "linux")]
fn now() -> std::time::Instant {
    tokio::time::Instant::now().into_std()
}

/// A random value from -1 to 1 for the ladder's jitter, taken from the clock.
#[cfg(target_os = "linux")]
fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos % 2001) / 1000.0 - 1.0
}

/// What woke the supervisor's select loop.
#[cfg(target_os = "linux")]
enum SuperviseTrigger {
    Event(Option<akon_core::vpn::backend::LifecycleEvent>),
    Network(NetChange),
}

#[cfg(not(target_os = "linux"))]
async fn run_vpn_on_native(
    _config: &akon_core::config::VpnConfig,
    _state_path: &std::path::Path,
) -> Result<(), AkonError> {
    Err(AkonError::Vpn(VpnError::ConnectionFailed {
        reason: "the native F5 backend is only supported on Linux".to_string(),
    }))
}

/// Connect to the VPN (`akon vpn on`).
pub async fn run_vpn_on(force: bool, foreground: bool) -> Result<(), AkonError> {
    let state_path = state_file::path();

    // Handle an existing session by what its supervisor is doing.
    let recorded = match state_file::read(&state_path) {
        Ok(StateFile::Recorded(state)) => Some(state),
        Ok(StateFile::Foreign { owner }) => {
            return Err(hidden_session(&state_path, owner)
                .unwrap_or_else(|| state_file_in_the_way(&state_path, owner)))
        }
        Ok(StateFile::Missing) => None,
        Err(e) => {
            warn!("going on without the recorded session: {e}");
            None
        }
    };
    if let Some(state) = recorded {
        if let Some(pid) = state.get("pid").and_then(|p| p.as_u64()) {
            match (supervisor_verdict(&state, pid), force) {
                (None, _) => {
                    info!("Found stale connection state (PID {pid}), cleaning up");
                    println!(
                        "{} {}",
                        "[WARN]".bright_yellow(),
                        "Cleaning up stale connection...".dimmed()
                    );
                }
                (Some(_), true) => {
                    info!("Force flag set, disconnecting existing connection and resetting");
                    println!(
                        "{} {}",
                        "[FORCE]".bright_yellow(),
                        "Force reconnection requested - disconnecting first...".bright_yellow()
                    );
                    run_vpn_off().await?;
                }
                (Some(SupervisorVerdict::Frozen { silent }), false) => {
                    warn!("the supervisor (PID {pid}) wrote no heartbeat for {silent:?}; replacing it");
                    println!(
                        "{} {}",
                        "[WARN]".bright_yellow(),
                        format!(
                            "The running akon (PID {pid}) froze {} s ago; replacing it",
                            silent.as_secs()
                        )
                        .bright_yellow()
                    );
                    run_vpn_off().await?;
                }
                (
                    Some(SupervisorVerdict::Recovering {
                        reason,
                        since,
                        attempt,
                    }),
                    false,
                ) => {
                    println!(
                        "{} {}",
                        "[RECONNECT]".bright_yellow(),
                        format!("akon is recovering the tunnel: {reason}").bright_yellow()
                    );
                    println!(
                        "   {} {} ({} ago), attempt {attempt} of {}",
                        "Since:".bright_white(),
                        local_time(since),
                        ago(since),
                        akon_core::vpn::recovery::MAX_FAILURES
                    );
                    // SAFETY: kill(2) only sends a signal to the recorded akon PID.
                    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR1) } == 0 {
                        println!("   {}", "Asked it to try again now.".dimmed());
                    }
                    return Ok(());
                }
                (Some(SupervisorVerdict::WaitingForNetwork { since }), false) => {
                    println!(
                        "{} {}",
                        "[WAIT]".bright_yellow(),
                        format!(
                            "akon is waiting for the physical network since {} ({} ago)",
                            local_time(since),
                            ago(since)
                        )
                        .bright_yellow()
                    );
                    return Ok(());
                }
                (Some(SupervisorVerdict::Connected { .. }), false) => {
                    println!(
                        "{} {}",
                        "[OK]".bright_green().bold(),
                        "VPN is already connected".bright_green()
                    );
                    if let Some(ip) = state.get("ip") {
                        println!(
                            "   {} {}",
                            "IP address:".bright_white(),
                            ip.as_str().unwrap_or("unknown").bright_cyan().bold()
                        );
                    }
                    println!(
                        "\n   {} {} to see full status",
                        "Run".dimmed(),
                        "akon vpn status".bright_cyan()
                    );
                    return Ok(());
                }
            }
        }
    }

    // An akon that is still connecting has no state file yet.
    #[cfg(target_os = "linux")]
    match force {
        true if lock::holder(&state_path).is_some() => {
            run_vpn_off().await?;
        }
        true => {}
        false => match other_akon(&state_path, LEAVE_PATIENCE).await {
            Some(OtherAkon::Connecting(pid)) => {
                println!(
                    "{} {}",
                    "[WAIT]".bright_yellow(),
                    format!("akon (PID {pid}) is already connecting").bright_yellow()
                );
                return Ok(());
            }
            Some(OtherAkon::Connected) => {
                println!(
                    "{} {}",
                    "[OK]".bright_green().bold(),
                    "VPN is already connected".bright_green()
                );
                return Ok(());
            }
            None => {}
        },
    }

    // Load configuration and connect via the native backend.
    let config_path = get_config_path()?;
    let toml_config = TomlConfig::from_file(&config_path)?;
    let config = toml_config.vpn_config;
    info!("Loaded configuration for server: {}", config.server);

    let result = if !foreground {
        #[cfg(target_os = "linux")]
        {
            crate::cli::background::run_vpn_on_background(&config, &state_path).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            run_vpn_on_native(&config, &state_path).await
        }
    } else {
        run_vpn_on_native(&config, &state_path).await
    };

    if let Err(e) = result {
        if let AkonError::Vpn(ve) = &e {
            print_error_suggestions(ve);
        }
        return Err(e);
    }
    Ok(())
}

/// Disconnect and reconcile ALL host networking changes.
///
/// The native backend mutates the host in-process (TUN, routes, rp_filter, DNS).
/// To guarantee a host always recovers connectivity, `vpn off` signals the
/// supervising process (if alive) and replays the persisted [`HostTeardownPlan`]
/// — which works even if the `vpn on` process was SIGKILL'd and never ran its own
/// cleanup. The teardown is idempotent and best-effort, so it is always safe.
pub async fn run_vpn_off() -> Result<(), AkonError> {
    let state_path = state_file::path();
    let Some(session) = find_session(&state_path)? else {
        println!(
            "{} {}",
            "[WARN]".bright_yellow(),
            "No active VPN connection found".bright_white()
        );
        return Ok(());
    };
    if let Some(pid) = session.supervisor.filter(|pid| !may_signal(*pid)) {
        return Err(AkonError::Vpn(VpnError::ConnectionFailed {
            reason: format!(
                "akon (PID {pid}) runs as another user, so you cannot stop it. That user or \
                 root can run `akon vpn off`"
            ),
        }));
    }

    println!(
        "{} {}",
        ">>".bright_cyan(),
        "Disconnecting VPN and restoring host networking..."
            .bright_white()
            .bold()
    );
    let cleanup = stop_recorded_session(&session, &state_path).await;
    match &cleanup {
        Cleanup::Replayed(report) => {
            for action in &report.actions {
                println!("   {} {}", "[CLEAN]".bright_green(), action);
            }
        }
        Cleanup::NothingRecorded => {
            print_warning("No teardown plan recorded; nothing host-level to reconcile");
        }
        Cleanup::LeftToAnotherAkon | Cleanup::Unknown => {
            cleanup.print_problem();
            return Ok(());
        }
    }
    println!(
        "{} {}",
        "[OK]".bright_green().bold(),
        "VPN disconnected; host networking restored"
            .bright_green()
            .bold()
    );
    Ok(())
}

/// Stop a running session before `akon setup` changes the credentials, so no
/// supervisor keeps the old ones in memory (ADR 0004).
pub async fn stop_before_setup() -> Result<(), AkonError> {
    let state_path = state_file::path();
    let Some(session) = find_session(&state_path)? else {
        return Ok(());
    };
    // An akon of another user has that user's credentials.
    if session.supervisor.is_some_and(|pid| !may_signal(pid)) {
        return Ok(());
    }
    println!(
        "{} Disconnecting the VPN before setup; run {} afterwards to reconnect",
        "[..]".bright_yellow(),
        "akon vpn on".bright_cyan()
    );
    stop_recorded_session(&session, &state_path)
        .await
        .print_problem();
    Ok(())
}

/// A session on this host: running, still connecting, or left behind by an
/// akon that died.
struct RecordedSession {
    /// The running supervisor.
    supervisor: Option<u64>,
    /// The state file, which exists once the session was connected.
    state: Option<serde_json::Value>,
}

/// What the end of a session did to the host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
#[must_use]
enum Cleanup {
    /// akon replayed the recorded plan.
    Replayed(akon_core::vpn::f5::TeardownReport),
    /// No plan was recorded.
    NothingRecorded,
    /// Another akon has the lock, so the host's network is its own.
    LeftToAnotherAkon,
    /// The supervisor was killed before it undid its changes, and akon has no plan
    /// to replay.
    Unknown,
}

impl Cleanup {
    /// Say why the host is not restored, when it is not.
    fn print_problem(&self) {
        match self {
            Cleanup::Replayed(_) | Cleanup::NothingRecorded => {}
            Cleanup::LeftToAnotherAkon => print_warning(
                "An akon controls the host's network now, so its settings stay. Run \
                 `akon vpn off` to stop it",
            ),
            Cleanup::Unknown => print_warning(
                "akon hung and was killed, and there is no teardown plan to replay. Its route \
                 to the VPN server, `rp_filter` and DNS can remain. Restart the host to clear \
                 them",
            ),
        }
    }
}

/// Find the session to stop. The lock's holder comes first, since a state file
/// can be left over from an akon that died. A recorded PID counts only while an
/// akon has it, because the system may have given it to another program.
fn find_session(state_path: &std::path::Path) -> Result<Option<RecordedSession>, AkonError> {
    let found = state_file::read(state_path);
    let holder = lock_holder(state_path);
    let state = match found {
        Ok(StateFile::Recorded(state)) => Some(state),
        Ok(StateFile::Missing) => None,
        Ok(StateFile::Foreign { owner }) => {
            warn_about_foreign_state(state_path, owner);
            None
        }
        // A running akon undoes its host changes itself when it stops.
        Err(e) if holder.is_some() => {
            warn!("stopping akon without its state file: {e}");
            None
        }
        Err(e) => return Err(e),
    };
    let supervisor = holder.or_else(|| {
        let pid = state.as_ref()?.get("pid")?.as_u64()?;
        crate::cli::supervision::is_akon(pid).then_some(pid)
    });
    Ok(match (supervisor, state) {
        (None, None) => None,
        (supervisor, state) => Some(RecordedSession { supervisor, state }),
    })
}

/// The akon that holds the lock. Only Linux has the lock.
fn lock_holder(state_path: &std::path::Path) -> Option<u64> {
    #[cfg(target_os = "linux")]
    return lock::holder(state_path);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = state_path;
        None
    }
}

/// Whether this user may stop the process `pid`.
fn may_signal(pid: u64) -> bool {
    use nix::{sys::signal::kill, unistd::Pid};
    is_permitted(kill(Pid::from_raw(pid as i32), None))
}

/// Whether the kernel lets this user send the signal that gave `sent`. A process
/// that has exited counts, because nothing is left to stop.
fn is_permitted(sent: nix::Result<()>) -> bool {
    sent != Err(nix::errno::Errno::EPERM)
}

fn print_warning(text: &str) {
    println!("{} {}", "[WARN]".bright_yellow(), text.bright_white());
}

/// Say that akon leaves another user's state file alone.
fn warn_about_foreign_state(state_path: &std::path::Path, owner: u32) {
    print_warning(&state_file::foreign(state_path, owner));
}

/// The error when another user's file is at the path of the state file while an
/// akon runs that this user may stop. `None` when no such akon runs.
fn hidden_session(state_path: &std::path::Path, owner: u32) -> Option<AkonError> {
    let pid = lock_holder(state_path).filter(|pid| may_signal(*pid))?;
    Some(AkonError::Vpn(VpnError::ConnectionFailed {
        reason: format!(
            "akon (PID {pid}) runs, but {} belongs to another user (uid {owner}), so its \
             state is unknown. Run `akon vpn off` to stop it",
            state_path.display()
        ),
    }))
}

/// How long `vpn off` waits for the supervisor to stop cleanly before it
/// sends SIGKILL.
#[cfg(target_os = "linux")]
const SUPERVISOR_STOP_WAIT: Duration = Duration::from_secs(15);

/// Stop the recorded supervisor, restore host networking from the persisted
/// plan and forget the session. Works even after a SIGKILL of the supervisor.
#[cfg(target_os = "linux")]
async fn stop_recorded_session(session: &RecordedSession, state_path: &std::path::Path) -> Cleanup {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    let mut killed = false;

    // 1) Ask the supervisor to stop. It logs the session out and undoes its
    //    host changes. If it has not exited after 15 s, it is stuck, so akon
    //    kills it and step 2 undoes the host changes instead.
    if let Some(supervisor) = session.supervisor {
        let pid = Pid::from_raw(supervisor as i32);
        let alive = || crate::cli::supervision::is_running(supervisor);
        if alive() {
            info!(pid = pid.as_raw(), "asking the VPN supervisor to stop");
            let _ = kill(pid, Signal::SIGTERM);
            let deadline = tokio::time::Instant::now() + SUPERVISOR_STOP_WAIT;
            while alive() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if alive() {
                warn!(
                    pid = pid.as_raw(),
                    "the VPN supervisor did not stop within {SUPERVISOR_STOP_WAIT:?}; killing it"
                );
                let _ = kill(pid, Signal::SIGKILL);
                killed = true;
            }
        }
    }

    // Nobody else may connect while akon cleans up. When another akon already
    // did, the host's settings are its own, so they stay.
    let _lock = match SupervisorLock::acquire(state_path, LOCK_PATIENCE).await {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            warn!("another akon is connecting; leaving the host's network to it");
            return Cleanup::LeftToAnotherAkon;
        }
        Err(e) => {
            warn!("cannot take the supervisor lock: {e}");
            None
        }
    };

    // 2) Undo the host changes. The supervisor can record its session after
    //    `find_session` read the file, so what the file says now comes first.
    let latest = match state_file::read(state_path) {
        Ok(StateFile::Recorded(state)) => Some(state),
        _ => None,
    };
    match undo_recorded_session(latest.as_ref().or(session.state.as_ref()), state_path) {
        Some(report) => Cleanup::Replayed(report),
        None if killed => Cleanup::Unknown,
        None => Cleanup::NothingRecorded,
    }
}

/// Replay the teardown plan in `state` and remove the state file. This is the
/// authoritative cleanup. It is safe to run when the supervisor already undid
/// some of it, or was killed long ago. Returns `None` when no plan was recorded.
#[cfg(target_os = "linux")]
fn undo_recorded_session(
    state: Option<&serde_json::Value>,
    state_path: &std::path::Path,
) -> Option<akon_core::vpn::f5::TeardownReport> {
    use akon_core::vpn::f5::teardown::{replay_recorded_plan, HostTeardownPlan};

    let plan: HostTeardownPlan = state
        .and_then(|state| state.get("teardown_plan"))
        .and_then(|p| serde_json::from_value(p.clone()).ok())
        .unwrap_or_default();
    let report = (!plan.is_empty()).then(|| replay_recorded_plan(&plan));
    if let Some(report) = &report {
        for action in &report.actions {
            info!(action = %action, "native teardown");
        }
        for warning in &report.warnings {
            warn!(warning = %warning, "native teardown warning");
        }
    }

    // The supervisor already removed it when it stopped cleanly.
    if let Err(e) = state_file::remove(state_path) {
        warn!("failed to remove state file: {e}");
    }
    report
}

#[cfg(not(target_os = "linux"))]
async fn stop_recorded_session(
    _session: &RecordedSession,
    state_path: &std::path::Path,
) -> Cleanup {
    let _ = state_file::remove(state_path);
    Cleanup::NothingRecorded
}

/// The session metadata read from the state file (a snapshot of the connection
/// state machine). The tunnel interface is the authoritative "connected" signal;
/// these are the supporting details for display.
#[derive(Debug, Default, Clone)]
struct StatusRecord {
    device: Option<String>,
    ip: Option<String>,
    connected_at: Option<String>,
    pid: Option<u64>,
}

impl StatusRecord {
    fn from_json(v: &serde_json::Value) -> Self {
        Self {
            device: v.get("device").and_then(|d| d.as_str()).map(String::from),
            ip: v.get("ip").and_then(|d| d.as_str()).map(String::from),
            connected_at: v
                .get("connected_at")
                .and_then(|d| d.as_str())
                .map(String::from),
            pid: v.get("pid").and_then(|p| p.as_u64()),
        }
    }
}

/// What a running supervisor says about itself, or `None` when the recorded
/// PID is no running akon process. A record from before heartbeats counts as
/// connected.
fn supervisor_verdict(state: &serde_json::Value, pid: u64) -> Option<SupervisorVerdict> {
    use crate::cli::supervision::{is_akon, judge, monotonic_ms, record_in};

    if !is_akon(pid) {
        return None;
    }
    Some(match record_in(state) {
        Some(record) => judge(&record, monotonic_ms()),
        None => SupervisorVerdict::Connected {
            last_recovery: None,
        },
    })
}

use crate::cli::supervision::{LastRecovery, SupervisorVerdict};

/// The verdict produced by reconciling the session record against ground truth.
#[derive(Debug, PartialEq, Eq)]
enum StatusVerdict {
    /// A tunnel for the recorded session exists. `ip` is the live address when
    /// available, else the recorded one.
    Connected {
        device: String,
        ip: Option<String>,
        connected_at: Option<String>,
        last_recovery: Option<LastRecovery>,
    },
    /// The supervisor is bringing the tunnel back.
    Recovering {
        reason: String,
        since: chrono::DateTime<chrono::Utc>,
        attempt: u32,
    },
    /// The supervisor waits for the physical network.
    WaitingForNetwork {
        since: chrono::DateTime<chrono::Utc>,
    },
    /// The supervisor lives but stopped writing its heartbeat.
    Frozen { silent: Duration },
    /// A session is recorded but its tunnel interface is gone.
    Stale {
        reason: &'static str,
        ip: Option<String>,
    },
    /// No session recorded.
    NotConnected,
}

/// Pure status decision: reconcile the (optional) session record against the
/// ground-truth `interface_present` and a live interface IP, after what a
/// running supervisor says about itself. Without a running supervisor the
/// tunnel interface is authoritative.
fn evaluate_status(
    record: Option<&StatusRecord>,
    interface_present: bool,
    live_ip: Option<String>,
    supervisor: Option<SupervisorVerdict>,
) -> StatusVerdict {
    let Some(rec) = record else {
        return StatusVerdict::NotConnected;
    };
    let last_recovery = match supervisor {
        Some(SupervisorVerdict::Frozen { silent }) => return StatusVerdict::Frozen { silent },
        Some(SupervisorVerdict::Recovering {
            reason,
            since,
            attempt,
        }) => {
            return StatusVerdict::Recovering {
                reason,
                since,
                attempt,
            }
        }
        Some(SupervisorVerdict::WaitingForNetwork { since }) => {
            return StatusVerdict::WaitingForNetwork { since }
        }
        Some(SupervisorVerdict::Connected { last_recovery }) => last_recovery,
        None => None,
    };
    match &rec.device {
        None => StatusVerdict::Stale {
            reason: "no tunnel device recorded",
            ip: rec.ip.clone(),
        },
        Some(_) if !interface_present => StatusVerdict::Stale {
            reason: "tunnel interface no longer present",
            ip: rec.ip.clone(),
        },
        Some(device) => StatusVerdict::Connected {
            device: device.clone(),
            ip: live_ip.or_else(|| rec.ip.clone()),
            connected_at: rec.connected_at.clone(),
            last_recovery,
        },
    }
}

/// Whether the recorded tunnel interface currently exists (ground truth).
fn tunnel_interface_present(device: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        akon_core::vpn::f5::netlink::interface_exists(device)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = device;
        false
    }
}

/// The live IPv4 currently assigned to the recorded tunnel interface, if any.
fn tunnel_interface_ipv4(device: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        akon_core::vpn::f5::netlink::interface_ipv4(device).map(|ip| ip.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = device;
        None
    }
}

/// Whether a given PID is currently running (advisory only).
fn pid_running(pid: u64) -> bool {
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn print_status_header() {
    println!(
        "{} {} - {}",
        "●".bright_green(),
        "akon-vpn".bright_white().bold(),
        "Akon VPN Connection".bright_white()
    );
}

/// A span of time for a person: `2 days`, `1h 5min`, `3min 2s` or `40s`.
fn human_duration(d: chrono::Duration) -> String {
    match (d.num_days(), d.num_hours(), d.num_minutes()) {
        (days, _, _) if days > 0 => format!("{days} days"),
        (_, hours, minutes) if hours > 0 => format!("{hours}h {}min", minutes % 60),
        (_, _, minutes) if minutes > 0 => format!("{minutes}min {}s", d.num_seconds() % 60),
        _ => format!("{}s", d.num_seconds().max(0)),
    }
}

/// How long ago `at` was.
fn ago(at: chrono::DateTime<chrono::Utc>) -> String {
    human_duration(chrono::Utc::now().signed_duration_since(at))
}

/// `at` in local time, as `vpn status` shows times.
fn local_time(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&chrono::Local)
        .format("%a %Y-%m-%d %H:%M:%S %Z")
        .to_string()
}

fn print_active(state: colored::ColoredString, detail: String) {
    println!("    {} {} {}", "Active:".bright_white(), state, detail);
}

/// Show VPN connection status (`akon vpn status`).
///
/// A running supervisor's own record decides first: recovering, waiting for
/// the network, or frozen when its heartbeat is too old. Otherwise
/// "connected" is decided by the existence of the session's **tunnel
/// interface** (the kernel's truth). After recovery gave up, the last stop's
/// reason is shown.
pub fn run_vpn_status() -> Result<(), AkonError> {
    use chrono::{DateTime, Utc};

    let state_path = state_file::path();

    // No state file -> not connected, or stopped by recovery (exit 1).
    let state = match state_file::read(&state_path)? {
        StateFile::Recorded(state) => Some(state),
        StateFile::Missing => None,
        StateFile::Foreign { owner } => {
            if let Some(e) = hidden_session(&state_path, owner) {
                return Err(e);
            }
            warn_about_foreign_state(&state_path, owner);
            None
        }
    };
    let Some(state) = state else {
        let last_stop_path =
            crate::cli::supervision::last_stop_path(&crate::cli::background::vpn_log_path());
        print_status_header();
        match crate::cli::supervision::read_last_stop(&last_stop_path) {
            Some(stop) => {
                print_active(
                    "inactive (stopped)".bright_red().bold(),
                    format!("since {}; {} ago", local_time(stop.at), ago(stop.at)),
                );
                println!("    {} {}", "Reason:".bright_white(), stop.reason);
            }
            None => print_active(
                "inactive (dead)".bright_red(),
                format!("({})", "not connected".dimmed()),
            ),
        }
        println!();
        println!(
            "  {} Run {} to connect",
            "[TIP]".bright_yellow(),
            "akon vpn on".bright_cyan()
        );
        std::process::exit(1);
    };

    let record = StatusRecord::from_json(&state);
    let present = record
        .device
        .as_deref()
        .map(tunnel_interface_present)
        .unwrap_or(false);
    let live_ip = record.device.as_deref().and_then(tunnel_interface_ipv4);
    let supervisor = record.pid.and_then(|pid| supervisor_verdict(&state, pid));

    print_status_header();
    match evaluate_status(Some(&record), present, live_ip, supervisor) {
        StatusVerdict::NotConnected => {
            print_active(
                "inactive (dead)".bright_red(),
                format!("({})", "not connected".dimmed()),
            );
            std::process::exit(1);
        }
        StatusVerdict::Frozen { silent } => {
            print_active(
                "failed (frozen)".bright_red().bold(),
                format!("(no heartbeat for {} s)", silent.as_secs()),
            );
            println!();
            println!(
                "  {} Run {} to replace the frozen supervisor",
                "[TIP]".bright_yellow(),
                "akon vpn on".bright_cyan()
            );
            std::process::exit(3);
        }
        StatusVerdict::Recovering {
            reason,
            since,
            attempt,
        } => {
            print_active(
                "active (recovering)".bright_yellow().bold(),
                format!("since {}; {} ago", local_time(since), ago(since)),
            );
            println!("    {} {reason}", "Reason:".bright_white());
            println!(
                "   {} {attempt} of {}",
                "Attempt:".bright_white(),
                akon_core::vpn::recovery::MAX_FAILURES
            );
            Ok(())
        }
        StatusVerdict::WaitingForNetwork { since } => {
            print_active(
                "active (waiting for network)".bright_yellow().bold(),
                format!("since {}; {} ago", local_time(since), ago(since)),
            );
            Ok(())
        }
        StatusVerdict::Stale { reason, ip } => {
            print_active(
                "inactive (stale)".bright_yellow().bold(),
                format!("({})", reason.dimmed()),
            );
            if let Some(ip) = ip {
                println!("   {} {}", "Last IP:".dimmed(), ip.bright_cyan());
            }
            println!();
            println!(
                "  {} Run {} to clean up stale state",
                "[TIP]".bright_yellow(),
                "akon vpn off".bright_cyan()
            );
            std::process::exit(2);
        }
        StatusVerdict::Connected {
            device,
            ip,
            connected_at,
            last_recovery,
        } => {
            match connected_at.and_then(|s| s.parse::<DateTime<Utc>>().ok()) {
                Some(at) => print_active(
                    "active (connected)".bright_green().bold(),
                    format!(
                        "since {}; {} ago",
                        local_time(at).bright_white(),
                        ago(at).bright_magenta()
                    ),
                ),
                None => print_active("active (connected)".bright_green().bold(), String::new()),
            }

            // The PID is advisory; note when the recorded owner is gone (the
            // tunnel still exists, so the verdict remains Connected).
            if let Some(pid_num) = record.pid {
                let suffix = if pid_running(pid_num) {
                    String::new()
                } else {
                    " (not running)".to_string()
                };
                println!(
                    "  {} {} (akon native F5){}",
                    "Main PID:".bright_white(),
                    pid_num.to_string().bright_yellow(),
                    suffix.dimmed()
                );
            }

            if let Some(ip) = ip {
                println!(
                    "        {} {}",
                    "IP:".bright_white(),
                    ip.bright_cyan().bold()
                );
            }
            println!("    {} {}", "Device:".bright_white(), device.bright_cyan());
            if let Some(last) = last_recovery {
                println!(
                    "  {} {} ago: {}, by {} in {:.1} s",
                    "Recovered:".bright_white(),
                    ago(last.at),
                    last.signal,
                    last.rung,
                    last.took_ms as f64 / 1000.0
                );
            }

            Ok(())
        }
    }
}

#[cfg(test)]
mod suggestion_tests {
    use super::*;
    use akon_core::vpn::f5::F5Error;

    #[test]
    fn a_login_that_the_background_child_reports_as_rejected_counts() {
        let reported = |error: F5Error| VpnError::ConnectionFailed {
            reason: error.to_string(),
        };

        assert!(is_rejected_login(&reported(F5Error::AuthFailed(
            "x".into()
        ))));
        assert!(!is_rejected_login(&reported(F5Error::LoginUnavailable(
            "x".into()
        ))));
    }
}

#[cfg(test)]
mod status_tests {
    use super::{evaluate_status, StatusRecord, StatusVerdict};
    use crate::cli::supervision::SupervisorVerdict;
    use std::time::Duration;

    fn record(device: Option<&str>, ip: Option<&str>, pid: Option<u64>) -> StatusRecord {
        StatusRecord {
            device: device.map(String::from),
            ip: ip.map(String::from),
            connected_at: Some("2026-01-01T00:00:00Z".into()),
            pid,
        }
    }

    #[test]
    fn no_record_is_not_connected() {
        assert_eq!(
            evaluate_status(None, false, None, None),
            StatusVerdict::NotConnected
        );
        // Even if some interface happens to be present, no record => not connected.
        assert_eq!(
            evaluate_status(None, true, Some("1.2.3.4".into()), None),
            StatusVerdict::NotConnected
        );
    }

    #[test]
    fn record_with_present_interface_is_connected_live_ip_preferred() {
        let rec = record(Some("tun0"), Some("10.0.0.1"), Some(1234));
        let v = evaluate_status(Some(&rec), true, Some("10.20.30.40".into()), None);
        assert_eq!(
            v,
            StatusVerdict::Connected {
                device: "tun0".into(),
                ip: Some("10.20.30.40".into()), // live IP preferred over recorded
                connected_at: Some("2026-01-01T00:00:00Z".into()),
                last_recovery: None,
            }
        );
    }

    #[test]
    fn record_with_present_interface_falls_back_to_recorded_ip() {
        let rec = record(Some("tun0"), Some("10.0.0.1"), None);
        let v = evaluate_status(Some(&rec), true, None, None);
        match v {
            StatusVerdict::Connected { ip, .. } => assert_eq!(ip, Some("10.0.0.1".into())),
            other => panic!("expected Connected, got {other:?}"),
        }
    }

    #[test]
    fn record_with_absent_interface_is_stale() {
        let rec = record(Some("tun0"), Some("10.0.0.1"), Some(1234));
        assert_eq!(
            evaluate_status(Some(&rec), false, None, None),
            StatusVerdict::Stale {
                reason: "tunnel interface no longer present",
                ip: Some("10.0.0.1".into()),
            }
        );
    }

    #[test]
    fn record_without_device_is_stale() {
        let rec = record(None, Some("10.0.0.1"), Some(1234));
        assert_eq!(
            evaluate_status(Some(&rec), false, None, None),
            StatusVerdict::Stale {
                reason: "no tunnel device recorded",
                ip: Some("10.0.0.1".into()),
            }
        );
    }

    // FR-005: the verdict must be independent of the PID.
    #[test]
    fn verdict_is_pid_independent() {
        // Interface present + (any) pid => Connected.
        let with_dead_pid = record(Some("tun0"), Some("10.0.0.1"), Some(999999));
        assert!(matches!(
            evaluate_status(Some(&with_dead_pid), true, None, None),
            StatusVerdict::Connected { .. }
        ));
        // Interface absent + (any) pid => Stale.
        let with_alive_pid = record(Some("tun0"), Some("10.0.0.1"), Some(1));
        assert!(matches!(
            evaluate_status(Some(&with_alive_pid), false, None, None),
            StatusVerdict::Stale { .. }
        ));
    }

    #[test]
    fn a_running_supervisor_decides_before_the_interface() {
        let rec = record(Some("tun0"), Some("10.0.0.1"), Some(1234));
        let since = "2026-12-20T10:00:00Z".parse().unwrap();

        assert_eq!(
            evaluate_status(
                Some(&rec),
                false,
                None,
                Some(SupervisorVerdict::Recovering {
                    reason: "the server closed the tunnel connection".into(),
                    since,
                    attempt: 2,
                })
            ),
            StatusVerdict::Recovering {
                reason: "the server closed the tunnel connection".into(),
                since,
                attempt: 2,
            }
        );
        assert_eq!(
            evaluate_status(
                Some(&rec),
                true,
                None,
                Some(SupervisorVerdict::Frozen {
                    silent: Duration::from_secs(45)
                })
            ),
            StatusVerdict::Frozen {
                silent: Duration::from_secs(45)
            }
        );
        assert_eq!(
            evaluate_status(
                Some(&rec),
                false,
                None,
                Some(SupervisorVerdict::WaitingForNetwork { since })
            ),
            StatusVerdict::WaitingForNetwork { since }
        );
    }

    #[test]
    fn a_connected_supervisor_still_needs_its_interface() {
        let rec = record(Some("tun0"), Some("10.0.0.1"), Some(1234));
        let connected = || {
            Some(SupervisorVerdict::Connected {
                last_recovery: None,
            })
        };

        assert!(matches!(
            evaluate_status(Some(&rec), true, None, connected()),
            StatusVerdict::Connected { .. }
        ));
        assert!(matches!(
            evaluate_status(Some(&rec), false, None, connected()),
            StatusVerdict::Stale { .. }
        ));
    }

    #[test]
    fn durations_read_like_status_output() {
        use super::human_duration;
        use chrono::Duration as D;

        assert_eq!(human_duration(D::seconds(40)), "40s");
        assert_eq!(human_duration(D::seconds(182)), "3min 2s");
        assert_eq!(human_duration(D::minutes(65)), "1h 5min");
        assert_eq!(human_duration(D::days(2)), "2 days");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod session_tests {
    use super::*;

    #[tokio::test]
    async fn vpn_on_waits_for_an_akon_that_is_leaving() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let leaving = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();
        assert!(leaving.is_some());

        let (other, ()) = tokio::join!(other_akon(&path, Duration::from_secs(5)), async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            drop(leaving);
        });

        assert_eq!(other, None);
    }

    #[tokio::test]
    async fn vpn_on_leaves_an_akon_alone_that_keeps_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let _lock = SupervisorLock::acquire(&path, Duration::ZERO)
            .await
            .unwrap();
        let own = u64::from(std::process::id());
        // Left over from an akon that died.
        fs::write(&path, r#"{"pid":1}"#).unwrap();

        let connecting = other_akon(&path, Duration::from_millis(150)).await;
        fs::write(&path, format!(r#"{{"pid":{own}}}"#)).unwrap();
        let connected = other_akon(&path, Duration::from_millis(150)).await;

        assert_eq!(connecting, Some(OtherAkon::Connecting(own)));
        assert_eq!(connected, Some(OtherAkon::Connected));
    }

    #[test]
    fn only_a_refused_signal_means_another_users_akon() {
        use nix::errno::Errno;
        assert!(may_signal(u64::from(std::process::id())));
        assert!(is_permitted(Err(Errno::ESRCH)), "it has exited");
        assert!(!is_permitted(Err(Errno::EPERM)));
    }

    #[tokio::test]
    async fn a_running_akon_can_be_stopped_when_its_state_file_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        fs::write(&state_path, "not JSON").unwrap();
        assert!(find_session(&state_path).is_err(), "nothing to stop");

        let _akon = SupervisorLock::acquire(&state_path, Duration::ZERO)
            .await
            .unwrap();
        let session = find_session(&state_path).unwrap().unwrap();

        assert_eq!(session.supervisor, Some(u64::from(std::process::id())));
        assert_eq!(session.state, None);
    }

    #[tokio::test]
    async fn a_running_akon_is_named_when_another_users_file_hides_it() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        assert!(hidden_session(&state_path, 1001).is_none(), "none runs");

        let _akon = SupervisorLock::acquire(&state_path, Duration::ZERO)
            .await
            .unwrap();
        let error = hidden_session(&state_path, 1001).unwrap().to_string();

        assert!(error.contains(&format!("PID {}", std::process::id())));
        assert!(error.contains("Run `akon vpn off`"), "{error}");
    }

    #[test]
    fn a_reused_pid_is_never_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        // This test process runs, and it is no akon.
        let state = serde_json::json!({ "pid": std::process::id(), "device": "tun0" });
        fs::write(&state_path, state.to_string()).unwrap();

        let session = find_session(&state_path).unwrap().unwrap();

        assert_eq!(session.supervisor, None);
        assert_eq!(session.state, Some(state), "its plan is still replayed");
    }

    #[tokio::test]
    async fn a_dead_session_is_cleaned_up_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        fs::write(&state_path, r#"{"pid":1}"#).unwrap();
        let session = find_session(&state_path).unwrap().unwrap();

        let cleanup = stop_recorded_session(&session, &state_path).await;

        assert!(matches!(cleanup, Cleanup::NothingRecorded), "{cleanup:?}");
        assert!(find_session(&state_path).unwrap().is_none());
    }

    #[test]
    fn a_new_akon_takes_over_the_record_of_a_dead_one() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        fs::write(&state_path, r#"{"pid":1}"#).unwrap();

        clean_up_after_crash(&state_path).unwrap();

        assert!(!state_path.exists());
    }

    #[tokio::test]
    async fn cleaning_up_leaves_a_new_akon_alone() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        fs::write(&state_path, r#"{"pid":1}"#).unwrap();
        let session = find_session(&state_path).unwrap().unwrap();
        let _new_akon = SupervisorLock::acquire(&state_path, Duration::ZERO)
            .await
            .unwrap()
            .unwrap();

        let cleanup = stop_recorded_session(&session, &state_path).await;

        assert!(state_path.exists(), "the state file is the new akon's");
        assert!(matches!(cleanup, Cleanup::LeftToAnotherAkon), "{cleanup:?}");
    }

    #[tokio::test]
    async fn a_session_recorded_after_vpn_off_looked_is_still_undone() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        let still_connecting = RecordedSession {
            supervisor: None,
            state: None,
        };
        // A replay of this plan changes nothing on the host.
        let state = r#"{"pid":1,"teardown_plan":{"device":"tun999999"}}"#;
        fs::write(&state_path, state).unwrap();

        let cleanup = stop_recorded_session(&still_connecting, &state_path).await;

        assert!(matches!(cleanup, Cleanup::Replayed(_)), "{cleanup:?}");
        assert!(!state_path.exists());
    }
}

/// The real supervisor and pump against the in-memory F5 server, with a
/// network that the test scripts. `verification/tla/Recovery.tla` models the
/// same steps.
#[cfg(all(test, feature = "test-actors", target_os = "linux"))]
mod supervisor_tests {
    use super::*;
    use akon_core::types::{OtpSecret, Pin};
    use akon_core::vpn::backend::{Credentials, LifecycleEvent, VpnBackend};
    use akon_core::vpn::f5::dns::NoopDns;
    use akon_core::vpn::f5::NativeF5Backend;
    use akon_core::vpn::recovery::{Ladder, Rung};
    use akon_core::vpn::testkit::f5_server_actor::{ActorFactory, F5ServerActor, F5ServerScript};
    use akon_core::vpn::testkit::fake_tun::{FakeTun, FakeTunHandle};
    use akon_core::vpn::transport::{Transport, TransportFactory};
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

    const SOON: Duration = Duration::from_secs(5);

    /// The way to the server: connections fail while the network is down.
    #[derive(Clone)]
    struct Path {
        actor: Arc<F5ServerActor>,
        up: Arc<AtomicBool>,
        /// Connections that akon tried to open.
        tries: Arc<AtomicU32>,
    }

    #[async_trait::async_trait]
    impl TransportFactory for Path {
        async fn connect(&self) -> std::io::Result<Box<dyn Transport>> {
            self.tries.fetch_add(1, Ordering::SeqCst);
            if !self.up.load(Ordering::SeqCst) {
                return Err(std::io::Error::from_raw_os_error(libc::ENETUNREACH));
            }
            ActorFactory::new(Arc::clone(&self.actor)).connect().await
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        config: akon_core::config::VpnConfig,
        secrets: LoginSecrets,
        stop: StopSignal,
        backend: NativeF5Backend,
        events: UnboundedReceiver<LifecycleEvent>,
        actor: Arc<F5ServerActor>,
        path: Path,
        tun: FakeTunHandle,
        network: UnboundedSender<NetChange>,
        script: Option<UnboundedReceiver<NetChange>>,
    }

    impl Fixture {
        async fn connected() -> Self {
            let actor = Arc::new(F5ServerActor::new(F5ServerScript::default()));
            let path = Path {
                actor: Arc::clone(&actor),
                up: Arc::new(AtomicBool::new(true)),
                tries: Arc::default(),
            };
            let (tun, tun_handle) = FakeTun::new();
            let mut backend = NativeF5Backend::with_factory_and_parts(
                Box::new(path.clone()),
                Box::new(tun),
                Box::new(NoopDns),
                "vpn.example.com",
            );
            let mut events = backend
                .connect(Credentials::new("tester", "1234567890"))
                .unwrap();
            while !matches!(
                events.recv().await.expect("the session starts"),
                LifecycleEvent::Connected { .. }
            ) {}
            let (network, script) = unbounded_channel();
            Self {
                dir: tempfile::tempdir().unwrap(),
                config: akon_core::config::VpnConfig::new(
                    "vpn.example.com".into(),
                    "tester".into(),
                ),
                secrets: LoginSecrets::new(
                    Pin::new("1234".into()).unwrap(),
                    OtpSecret::new("JBSWY3DPEHPK3PXP".into()),
                ),
                stop: StopSignal::new().unwrap(),
                backend,
                events,
                actor,
                path,
                tun: tun_handle,
                network,
                script: Some(script),
            }
        }

        fn supervisor<'a>(&'a mut self, state_path: &'a std::path::Path) -> Supervisor<'a> {
            Supervisor {
                config: &self.config,
                state_path,
                stop: &mut self.stop,
                secrets: &self.secrets,
                backend: &mut self.backend,
                events: &mut self.events,
                net: Network {
                    watch: None,
                    up: true,
                    script: self.script.take(),
                },
                record: Supervision::new(state_path),
                hurry:
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                        .unwrap(),
                beat: tokio::time::interval(HEARTBEAT_EVERY),
                clock: akon_core::vpn::f5::netwatch::SleepClock::new(),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_waits_for_a_server_that_the_first_try_misses() {
        let tries = AtomicU32::new(0);
        let started = tokio::time::Instant::now();

        let reached = reach(
            || async {
                match tries.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => Err("network is unreachable"),
                    n => Ok(n),
                }
            },
            REACH_PATIENCE,
        )
        .await;

        assert_eq!(reached, Ok(2));
        assert_eq!(started.elapsed(), 2 * REACH_GAP);
    }

    #[tokio::test(start_paused = true)]
    async fn reaching_the_server_ends_with_the_patience() {
        let tries = AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let fail = || async {
            tries.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>("network is unreachable")
        };

        assert!(reach(fail, REACH_PATIENCE).await.is_err());
        assert_eq!(started.elapsed(), REACH_PATIENCE);
        assert_eq!(tries.swap(0, Ordering::SeqCst), 6);

        assert!(reach(fail, Duration::ZERO).await.is_err());
        assert_eq!(tries.load(Ordering::SeqCst), 1, "`vpn on` fails at once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_ends_without_a_network_waits_for_it() {
        let mut fixture = Fixture::connected().await;
        let state_path = fixture.dir.path().join("state.json");
        let (tun, network) = (fixture.tun.clone(), fixture.network.clone());
        let mut ladder = Ladder::new(now());
        let mut supervisor = fixture.supervisor(&state_path);
        let story = async {
            network.send(NetChange::Down).unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            tun.close();
            tokio::time::sleep(Duration::from_secs(60)).await;
        };
        let mut polls = 0;
        let mut run = std::pin::pin!(supervisor.run(&mut ladder));
        // The paused clock moves only while every task waits, so a supervisor
        // that spins stops it. A minute of heartbeats takes a few polls.
        let counted = std::future::poll_fn(|cx| {
            polls += 1;
            assert!(polls < 1_000, "the supervisor spins");
            run.as_mut().poll(cx)
        });

        tokio::select! {
            end = counted => panic!("the supervisor ended: {end:?}"),
            () = story => {}
        }
    }

    /// Take the session over, so that the server ends akon's connection.
    async fn rival(actor: &Arc<F5ServerActor>) -> Box<dyn Transport> {
        let mut rival = ActorFactory::new(Arc::clone(actor))
            .connect()
            .await
            .unwrap();
        rival
            .send(b"GET /myvpn?sess=x HTTP/1.1\r\nHost: vpn.example.com\r\n\r\n")
            .await
            .unwrap();
        rival
    }

    #[tokio::test]
    async fn a_network_return_resumes_at_once_after_many_recoveries() {
        let mut fixture = Fixture::connected().await;
        let state_path = fixture.dir.path().join("state.json");
        let actor = Arc::clone(&fixture.actor);
        let network = fixture.network.clone();
        // Seven roams within five minutes: the next gap is 30 s.
        let mut ladder = Ladder::new(Instant::now());
        for _ in 0..7 {
            ladder.started(Rung::Resume, Instant::now());
            ladder.succeeded();
        }
        let before = actor.upgrades();

        network.send(NetChange::Down).unwrap();
        network
            .send(NetChange::Up {
                slept: Some(Duration::from_secs(60)),
                addresses: Default::default(),
            })
            .unwrap();
        let mut supervisor = fixture.supervisor(&state_path);
        let resumed = async {
            while actor.upgrades() == before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };

        tokio::select! {
            end = supervisor.run(&mut ladder) => panic!("the supervisor ended: {end:?}"),
            waited = tokio::time::timeout(SOON, resumed) => {
                waited.expect("the resume starts at once");
            }
        }
    }

    #[tokio::test]
    async fn a_fault_of_the_replaced_connection_starts_no_second_recovery() {
        let mut fixture = Fixture::connected().await;
        let state_path = fixture.dir.path().join("state.json");
        let _rival = rival(&fixture.actor).await;
        // Let the pump put the fault in the channel, as it does while the
        // supervisor already recovers for another reason.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut ladder = Ladder::new(Instant::now());
        let mut supervisor = fixture.supervisor(&state_path);

        let outcome = supervisor.try_resume(&mut ladder).await;

        assert!(matches!(outcome, Attempt::Recovered));
        let left = supervisor.events.try_recv();
        assert!(left.is_err(), "{left:?} is about the old connection");
    }

    #[tokio::test]
    async fn a_fault_of_the_new_connection_is_kept() {
        let mut fixture = Fixture::connected().await;
        let state_path = fixture.dir.path().join("state.json");
        let actor = Arc::clone(&fixture.actor);
        let mut ladder = Ladder::new(Instant::now());
        let mut supervisor = fixture.supervisor(&state_path);
        let outcome = supervisor.try_resume(&mut ladder).await;
        assert!(matches!(outcome, Attempt::Recovered));

        let _rival = rival(&actor).await;

        let event = tokio::time::timeout(SOON, supervisor.events.recv())
            .await
            .expect("the fault arrives");
        assert!(
            matches!(event, Some(LifecycleEvent::HealthDegraded { .. })),
            "{event:?}"
        );
    }

    /// Numbers that look random and are the same for the same seed.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % limit
        }
    }

    /// Wait until a packet from the OS comes back through the tunnel.
    async fn echo(tun: &FakeTunHandle) {
        let mut packet = vec![0u8; 20];
        packet[0] = 0x45;
        packet[3] = 20;
        let before = tun.packets_to_os().len();
        while tun.packets_to_os().len() == before {
            tun.inject_from_os(packet.clone());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Break the path in a random order, then check the promise: traffic flows
    /// within 10 s after the network is back, and akon then leaves the server
    /// alone.
    async fn survive(seed: u64) {
        let mut dice = Dice(seed);
        let mut fixture = Fixture::connected().await;
        let state_path = fixture.dir.path().join("state.json");
        let (actor, path) = (Arc::clone(&fixture.actor), fixture.path.clone());
        let (tun, network) = (fixture.tun.clone(), fixture.network.clone());
        let mut ladder = Ladder::new(now());
        let mut supervisor = fixture.supervisor(&state_path);

        let story = async {
            let up = |slept| NetChange::Up {
                slept,
                addresses: Default::default(),
            };
            for _ in 0..12 {
                match dice.below(4) {
                    0 => drop(rival(&actor).await),
                    1 => {
                        path.up.store(false, Ordering::SeqCst);
                        network.send(NetChange::Down).unwrap();
                    }
                    2 => {
                        path.up.store(true, Ordering::SeqCst);
                        network.send(up(None)).unwrap();
                    }
                    _ => {
                        path.up.store(true, Ordering::SeqCst);
                        network.send(up(Some(Duration::from_secs(60)))).unwrap();
                    }
                }
                tokio::time::sleep(Duration::from_millis(dice.below(20_000))).await;
            }
            if dice.below(2) == 0 {
                // A roam: the network goes, takes the connection along and is
                // back a moment later.
                path.up.store(false, Ordering::SeqCst);
                network.send(NetChange::Down).unwrap();
                drop(rival(&actor).await);
                tokio::time::sleep(Duration::from_millis(dice.below(3_000))).await;
            }
            path.up.store(true, Ordering::SeqCst);
            network.send(up(None)).unwrap();
            tokio::time::timeout(Duration::from_secs(10), echo(&tun))
                .await
                .unwrap_or_else(|_| panic!("seed {seed}: no traffic 10 s after the network"));

            tokio::time::sleep(Duration::from_secs(60)).await;
            let tries = path.tries.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(
                path.tries.load(Ordering::SeqCst),
                tries,
                "seed {seed}: akon opens connections on a working tunnel"
            );
            echo(&tun).await;
        };

        tokio::select! {
            end = supervisor.run(&mut ladder) => panic!("seed {seed}: the supervisor ended: {end:?}"),
            () = story => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn any_order_of_faults_roams_and_sleeps_ends_with_a_working_tunnel() {
        // AKON_TEST_SEEDS=1000..2000 runs others.
        let seeds = std::env::var("AKON_TEST_SEEDS").unwrap_or_else(|_| "0..40".into());
        let (first, end) = seeds.split_once("..").expect("a range like 0..40");
        for seed in first.parse().unwrap()..end.parse().unwrap() {
            survive(seed).await;
        }
    }
}

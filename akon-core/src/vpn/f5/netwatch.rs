//! Watches the host's physical network through rtnetlink, keeps the route that
//! pins the VPN server to it, and tells the supervisor when the network goes
//! down or comes back.
//!
//! - **Network up**: a default route outside the tun, on an interface that is
//!   up and has an IPv4 address. Wi-Fi stays down until its handshake
//!   completes, since its operational state is `DORMANT` until then.
//! - **Bursts**: news about any interface but the tun starts a burst. The watch
//!   waits [`SETTLE`] for the rest of it, then reads the kernel's tables again
//!   and reports only a changed answer.
//! - **Pin repair**: after each burst, when the network is up and the route to
//!   the server is missing, goes into the tun, or leaves through an interface
//!   that cannot carry traffic, the watch pins the server to the current
//!   default gateway again. The kernel can drop the pin without a notice.
//! - **Failed reads**: a read or a pin that fails is repeated after another
//!   [`SETTLE`], since the kernel may send no more news.
//! - **Sleep**: the first report after a suspend that the network is up says
//!   how long the host slept, from the gap between `CLOCK_BOOTTIME` and
//!   `CLOCK_MONOTONIC`.

use crate::vpn::f5::http::debug_log;
use crate::vpn::f5::liveness::boottime;
use crate::vpn::f5::netlink::{
    if_nametoindex, DefaultRoute, NetlinkListener, NetlinkSocket, Route,
};
use std::collections::BTreeSet;
use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::time::Instant;

/// How long a burst of network news may take before the watch reads the
/// kernel's tables.
pub const SETTLE: Duration = Duration::from_millis(500);

/// A gap between the boot clock and the monotonic clock longer than this
/// means the host slept.
pub const SLEEP_GAP: Duration = Duration::from_secs(2);

/// What the supervisor learns from a burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetChange {
    /// The host lost its physical network.
    Down,
    /// The host has a physical network, and it came back, changed or the host
    /// slept.
    Up {
        /// How long the host slept, when it did.
        slept: Option<Duration>,
        /// The host's IPv4 addresses outside the tun.
        addresses: BTreeSet<Ipv4Addr>,
    },
}

/// The kernel's answers the watch reads, so that tests can supply them.
pub trait Kernel {
    fn default_routes(&mut self) -> io::Result<Vec<DefaultRoute>>;
    fn link_usable(&mut self, ifindex: u32) -> io::Result<bool>;
    fn ipv4_addresses(&mut self) -> io::Result<Vec<(u32, Ipv4Addr)>>;
    fn route_to(&mut self, dest: Ipv4Addr) -> io::Result<Option<Route>>;
    /// Route `dest/32` through `via`, replacing any route there.
    fn pin(&mut self, dest: Ipv4Addr, via: DefaultRoute) -> io::Result<()>;
}

impl Kernel for NetlinkSocket {
    fn default_routes(&mut self) -> io::Result<Vec<DefaultRoute>> {
        NetlinkSocket::default_routes(self)
    }
    fn link_usable(&mut self, ifindex: u32) -> io::Result<bool> {
        NetlinkSocket::link_usable(self, ifindex)
    }
    fn ipv4_addresses(&mut self) -> io::Result<Vec<(u32, Ipv4Addr)>> {
        NetlinkSocket::ipv4_addresses(self)
    }
    fn route_to(&mut self, dest: Ipv4Addr) -> io::Result<Option<Route>> {
        NetlinkSocket::route_to(self, dest)
    }
    fn pin(&mut self, dest: Ipv4Addr, via: DefaultRoute) -> io::Result<()> {
        self.route_add_via(dest, 32, via.gateway, via.oif, true)
    }
}

/// One read of the network.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NetState {
    /// The default route that carries traffic, if the network is up.
    uplink: Option<DefaultRoute>,
    addresses: BTreeSet<Ipv4Addr>,
    /// The route to the pinned server.
    server: Option<Route>,
}

/// Reads the network and decides what changed.
struct Evaluator {
    tun: u32,
    /// The server address whose pin the watch keeps.
    server_pin: Option<Ipv4Addr>,
    last: Option<NetState>,
    /// The last read could not pin the server, so the watch reads again soon.
    pin_failed: bool,
}

impl Evaluator {
    fn new(tun: u32, server_pin: Option<Ipv4Addr>) -> Self {
        Self {
            tun,
            server_pin,
            last: None,
            pin_failed: false,
        }
    }

    fn is_up(&self) -> bool {
        self.last
            .as_ref()
            .is_some_and(|state| state.uplink.is_some())
    }

    fn read(&mut self, kernel: &mut dyn Kernel) -> io::Result<NetState> {
        let found = kernel.ipv4_addresses()?;
        let mut uplink = None;
        for route in kernel.default_routes()? {
            let has_address = found.iter().any(|(index, _)| *index == route.oif);
            if route.oif != self.tun && has_address && kernel.link_usable(route.oif)? {
                uplink = Some(route);
                break;
            }
        }
        let addresses = found
            .into_iter()
            .filter(|(index, _)| *index != self.tun)
            .map(|(_, address)| address)
            .collect();
        let server = match self.server_pin {
            Some(server) => self.keep_pin(kernel, server, uplink)?,
            None => None,
        };
        Ok(NetState {
            uplink,
            addresses,
            server,
        })
    }

    /// Pin `server` to `uplink` again when its route cannot reach it. A kernel
    /// that refuses the pin, as it does while the gateway is not reachable yet,
    /// must not hide that the network is up.
    fn keep_pin(
        &mut self,
        kernel: &mut dyn Kernel,
        server: Ipv4Addr,
        uplink: Option<DefaultRoute>,
    ) -> io::Result<Option<Route>> {
        let route = kernel.route_to(server)?;
        let Some(via) = uplink else {
            self.pin_failed = false;
            return Ok(route);
        };
        let broken = match route.and_then(|route| route.oif) {
            None => true,
            Some(oif) if oif == self.tun => true,
            Some(oif) => oif != via.oif && !kernel.link_usable(oif)?,
        };
        if !broken {
            self.pin_failed = false;
            return Ok(route);
        }
        if let Err(e) = kernel.pin(server, via) {
            if !self.pin_failed {
                debug_log!("[net] cannot pin the VPN server yet: {e}");
            }
            self.pin_failed = true;
            return Ok(route);
        }
        self.pin_failed = false;
        debug_log!(
            "[net] pinned the VPN server to the physical network again, through {}",
            via.gateway
        );
        kernel.route_to(server)
    }

    /// Read the network after a burst, and say what the supervisor should
    /// hear.
    fn settle(
        &mut self,
        kernel: &mut dyn Kernel,
        slept: Option<Duration>,
    ) -> io::Result<Option<NetChange>> {
        let state = self.read(kernel)?;
        let changed = self.last.as_ref() != Some(&state);
        let was_up = self.is_up();
        let change = match (state.uplink.is_some(), was_up) {
            (false, true) => Some(NetChange::Down),
            (false, false) => None,
            (true, _) if changed || slept.is_some() => Some(NetChange::Up {
                slept,
                addresses: state.addresses.clone(),
            }),
            (true, _) => None,
        };
        self.last = Some(state);
        Ok(change)
    }
}

/// Tells how long the host slept since the last look.
#[derive(Debug)]
pub struct SleepClock {
    boot: Duration,
    mono: Duration,
}

impl Default for SleepClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepClock {
    pub fn new() -> Self {
        Self {
            boot: boottime(),
            mono: monotonic(),
        }
    }

    /// How long the host slept since the last call, when longer than
    /// [`SLEEP_GAP`].
    pub fn slept(&mut self) -> Option<Duration> {
        self.advance(boottime(), monotonic())
    }

    fn advance(&mut self, boot: Duration, mono: Duration) -> Option<Duration> {
        let gap = boot
            .saturating_sub(self.boot)
            .saturating_sub(mono.saturating_sub(self.mono));
        self.boot = boot;
        self.mono = mono;
        (gap > SLEEP_GAP).then_some(gap)
    }
}

fn monotonic() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Watches the network for one tun.
pub struct NetWatch<K = NetlinkSocket> {
    listener: NetlinkListener,
    kernel: K,
    eval: Evaluator,
    clock: SleepClock,
    /// How long the host slept, until a report that the network is up says so.
    slept: Option<Duration>,
    /// When the current burst settles.
    settles_at: Option<Instant>,
    /// The last read failed, and the log says so.
    read_failed: bool,
}

impl NetWatch {
    /// Start watching. `server_pin` is the server address whose pin the watch
    /// keeps; the teardown plan must remove that route.
    pub fn open(tun: &str, server_pin: Option<Ipv4Addr>) -> io::Result<Self> {
        // Listen first, so that no change slips in between the read and the
        // listening.
        let listener = NetlinkListener::open()?;
        let mut kernel = NetlinkSocket::open()?;
        let mut eval = Evaluator::new(if_nametoindex(tun)?, server_pin);
        eval.settle(&mut kernel, None)?;
        Ok(Self {
            listener,
            kernel,
            eval,
            clock: SleepClock::new(),
            slept: None,
            settles_at: None,
            read_failed: false,
        })
    }
}

impl<K: Kernel> NetWatch<K> {
    /// Whether the network was up at the last read.
    pub fn is_up(&self) -> bool {
        self.eval.is_up()
    }

    /// Wait for the next change. Dropping the future loses nothing: a burst
    /// in progress settles at the next call.
    pub async fn next(&mut self) -> NetChange {
        loop {
            let settles_at = match self.settles_at {
                Some(at) => at,
                None => {
                    if let Err(e) = self.listener.changed(self.eval.tun).await {
                        debug_log!("[net] stopped watching the network: {e}");
                        std::future::pending::<()>().await;
                    }
                    *self.settles_at.insert(Instant::now() + SETTLE)
                }
            };
            tokio::time::sleep_until(settles_at).await;
            self.settles_at = None;
            self.listener.drain();
            if let Some(change) = self.read_now() {
                return change;
            }
        }
    }

    /// Read the network and say what changed. A failed read or pin starts
    /// another burst: the kernel may have no more news, and the change that
    /// this read missed would stay unseen.
    fn read_now(&mut self) -> Option<NetChange> {
        self.slept = match (self.slept, self.clock.slept()) {
            (Some(before), Some(now)) => Some(before + now),
            (before, now) => before.or(now),
        };
        let read = self.eval.settle(&mut self.kernel, self.slept);
        if read.is_err() || self.eval.pin_failed {
            self.settles_at = Some(Instant::now() + SETTLE);
        }
        match read {
            Ok(change) => {
                self.read_failed = false;
                if self.eval.is_up() {
                    self.slept = None;
                }
                change
            }
            Err(e) => {
                if !self.read_failed {
                    debug_log!("[net] reading the network failed, trying again: {e}");
                }
                self.read_failed = true;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TUN: u32 = 9;
    const WIFI: u32 = 3;
    const WIRED: u32 = 4;
    const SERVER: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);

    /// A kernel whose tables the test sets.
    #[derive(Default)]
    struct FakeKernel {
        defaults: Vec<DefaultRoute>,
        usable: Vec<u32>,
        addresses: Vec<(u32, Ipv4Addr)>,
        /// The interface the route to the server leaves through.
        server_oif: Option<u32>,
        pins: Vec<DefaultRoute>,
        /// How many reads of the default routes still fail.
        failing_reads: u32,
        /// How many pins still fail.
        failing_pins: u32,
    }

    impl Kernel for FakeKernel {
        fn default_routes(&mut self) -> io::Result<Vec<DefaultRoute>> {
            if self.failing_reads > 0 {
                self.failing_reads -= 1;
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(self.defaults.clone())
        }
        fn link_usable(&mut self, ifindex: u32) -> io::Result<bool> {
            Ok(self.usable.contains(&ifindex))
        }
        fn ipv4_addresses(&mut self) -> io::Result<Vec<(u32, Ipv4Addr)>> {
            Ok(self.addresses.clone())
        }
        fn route_to(&mut self, _dest: Ipv4Addr) -> io::Result<Option<Route>> {
            Ok(self.server_oif.map(|oif| Route {
                dst_len: 32,
                table: 254,
                gateway: None,
                oif: Some(oif),
                priority: 0,
            }))
        }
        fn pin(&mut self, _dest: Ipv4Addr, via: DefaultRoute) -> io::Result<()> {
            if self.failing_pins > 0 {
                self.failing_pins -= 1;
                return Err(io::Error::from_raw_os_error(libc::ENETUNREACH));
            }
            self.pins.push(via);
            self.server_oif = Some(via.oif);
            Ok(())
        }
    }

    fn wifi_route() -> DefaultRoute {
        DefaultRoute {
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            oif: WIFI,
            priority: 600,
        }
    }

    fn wifi_address() -> (u32, Ipv4Addr) {
        (WIFI, Ipv4Addr::new(192, 168, 1, 20))
    }

    /// A host on Wi-Fi with the tunnel up and the server pinned.
    fn on_wifi() -> FakeKernel {
        FakeKernel {
            defaults: vec![wifi_route()],
            usable: vec![WIFI, TUN],
            addresses: vec![wifi_address(), (TUN, Ipv4Addr::new(10, 20, 30, 40))],
            server_oif: Some(WIFI),
            ..FakeKernel::default()
        }
    }

    /// The host before Wi-Fi is back.
    fn offline() -> FakeKernel {
        FakeKernel {
            usable: vec![TUN],
            ..FakeKernel::default()
        }
    }

    /// A watch that last saw the network down and reads `kernel` next.
    fn watch_after_down(kernel: FakeKernel) -> NetWatch<FakeKernel> {
        let mut eval = Evaluator::new(TUN, Some(SERVER));
        assert_eq!(eval.settle(&mut offline(), None).unwrap(), None);
        NetWatch {
            listener: NetlinkListener::open().unwrap(),
            kernel,
            eval,
            clock: SleepClock::new(),
            slept: None,
            settles_at: Some(Instant::now()),
            read_failed: false,
        }
    }

    async fn next_change(watch: &mut NetWatch<FakeKernel>) -> NetChange {
        tokio::time::timeout(Duration::from_secs(5), watch.next())
            .await
            .expect("the watch reports the change")
    }

    #[tokio::test]
    async fn a_failed_read_is_repeated_until_the_network_shows_up() {
        let mut watch = watch_after_down(FakeKernel {
            failing_reads: 2,
            ..on_wifi()
        });

        assert_eq!(next_change(&mut watch).await, up(None));
        assert!(watch.is_up());
    }

    #[tokio::test]
    async fn a_failed_pin_keeps_the_network_up_and_is_repeated() {
        let mut watch = watch_after_down(FakeKernel {
            failing_pins: 1,
            server_oif: Some(TUN),
            ..on_wifi()
        });

        assert_eq!(next_change(&mut watch).await, up(None));
        assert!(watch.kernel.pins.is_empty(), "the first pin failed");

        // The repaired route is a change of its own.
        assert_eq!(next_change(&mut watch).await, up(None));
        assert_eq!(watch.kernel.pins, vec![wifi_route()]);
    }

    #[tokio::test]
    async fn a_sleep_is_kept_until_the_network_is_back() {
        let mut watch = watch_after_down(offline());
        let night = Duration::from_secs(8 * 3600);
        // The first burst after the wake: Wi-Fi is not back yet.
        watch.slept = Some(night);
        assert_eq!(watch.read_now(), None);

        watch.kernel = on_wifi();
        watch.settles_at = Some(Instant::now());

        assert_eq!(next_change(&mut watch).await, up(Some(night)));
        assert_eq!(watch.slept, None, "reported once");
    }

    fn watching(kernel: &mut FakeKernel) -> Evaluator {
        let mut eval = Evaluator::new(TUN, Some(SERVER));
        assert_eq!(eval.settle(kernel, None).unwrap(), Some(up(None)));
        eval
    }

    fn up(slept: Option<Duration>) -> NetChange {
        NetChange::Up {
            slept,
            addresses: [wifi_address().1].into(),
        }
    }

    #[test]
    fn an_unchanged_network_reports_nothing() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);

        assert_eq!(eval.settle(&mut kernel, None).unwrap(), None);
        assert!(kernel.pins.is_empty());
    }

    #[test]
    fn a_dormant_wifi_link_is_down_even_with_its_route_and_address() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);
        kernel.usable = vec![TUN];

        assert_eq!(
            eval.settle(&mut kernel, None).unwrap(),
            Some(NetChange::Down)
        );
        assert_eq!(eval.settle(&mut kernel, None).unwrap(), None, "down once");
        assert!(kernel.pins.is_empty(), "nothing to pin to");
    }

    #[test]
    fn the_network_coming_back_repins_a_server_route_that_went_into_the_tun() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);
        kernel.defaults.clear();
        kernel.server_oif = Some(TUN);
        assert_eq!(
            eval.settle(&mut kernel, None).unwrap(),
            Some(NetChange::Down)
        );

        kernel.defaults = vec![wifi_route()];
        let change = eval.settle(&mut kernel, None).unwrap();

        assert_eq!(change, Some(up(None)));
        assert_eq!(kernel.pins, vec![wifi_route()]);
    }

    #[test]
    fn a_missing_server_route_is_pinned_again() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);
        kernel.server_oif = None;

        eval.settle(&mut kernel, None).unwrap();

        assert_eq!(kernel.pins, vec![wifi_route()]);
    }

    #[test]
    fn a_pin_on_a_dead_interface_moves_to_the_new_uplink() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);
        let wired = DefaultRoute {
            gateway: Ipv4Addr::new(192, 168, 2, 1),
            oif: WIRED,
            priority: 100,
        };
        kernel.defaults = vec![wired, wifi_route()];
        kernel.usable = vec![WIRED, TUN];
        kernel.addresses = vec![(WIRED, Ipv4Addr::new(192, 168, 2, 20))];

        eval.settle(&mut kernel, None).unwrap();

        assert_eq!(kernel.pins, vec![wired]);
    }

    #[test]
    fn a_working_pin_stays_when_another_uplink_takes_the_default() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);
        let wired = DefaultRoute {
            gateway: Ipv4Addr::new(192, 168, 2, 1),
            oif: WIRED,
            priority: 100,
        };
        kernel.defaults = vec![wired, wifi_route()];
        kernel.usable = vec![WIRED, WIFI, TUN];
        kernel
            .addresses
            .push((WIRED, Ipv4Addr::new(192, 168, 2, 20)));

        let change = eval.settle(&mut kernel, None).unwrap();

        assert!(matches!(change, Some(NetChange::Up { .. })));
        assert!(kernel.pins.is_empty(), "the Wi-Fi path still works");
    }

    #[test]
    fn a_sleep_is_reported_even_when_the_network_looks_the_same() {
        let mut kernel = on_wifi();
        let mut eval = watching(&mut kernel);

        let change = eval
            .settle(&mut kernel, Some(Duration::from_secs(300)))
            .unwrap();

        assert_eq!(change, Some(up(Some(Duration::from_secs(300)))));
    }

    #[test]
    fn without_a_pin_the_server_route_is_left_alone() {
        let mut kernel = on_wifi();
        kernel.server_oif = Some(TUN);
        let mut eval = Evaluator::new(TUN, None);

        eval.settle(&mut kernel, None).unwrap();

        assert!(kernel.pins.is_empty());
    }

    #[test]
    fn the_sleep_clock_reports_time_the_monotonic_clock_missed() {
        let secs = Duration::from_secs;
        let mut clock = SleepClock {
            boot: secs(100),
            mono: secs(90),
        };

        assert_eq!(clock.advance(secs(110), secs(100)), None);
        assert_eq!(clock.advance(secs(111), secs(100)), None, "1 s is noise");
        assert_eq!(clock.advance(secs(420), secs(105)), Some(secs(304)));
    }

    #[tokio::test]
    async fn the_watch_opens_on_loopback_without_privilege() {
        let watch = NetWatch::open("lo", None).unwrap();
        // Whatever the host's network, the first read worked.
        let _ = watch.is_up();
    }
}

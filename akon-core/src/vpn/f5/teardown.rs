//! Host-state teardown reconciler for the native F5 backend.
//!
//! `akon vpn on` mutates host networking to bring up the tunnel:
//!   1. creates a `tun%d` interface (with address, MTU, and — for full tunnel —
//!      the `0.0.0.0/1` + `128.0.0.0/1` default-override routes, plus any split
//!      routes). These are **device-bound** and the kernel removes them
//!      automatically when the TUN fd closes (the device is non-persistent).
//!   2. installs a **server-pin route** `server/32 via <original-gateway>` so the
//!      encrypted tunnel's own packets keep flowing over the real default. This
//!      is **NOT** device-bound, so it must be removed explicitly.
//!   3. loosens `rp_filter` on the tun and on `all` (sysctl).
//!   4. points the host resolver (systemd-resolved/resolvconf) at the VPN DNS.
//!
//! To guarantee a production host can always recover its connectivity, nothing of
//! this may stay after `akon vpn off` — **even if the `vpn on` process was
//! SIGKILL'd / OOM-killed** and its in-memory cleanup never ran. The kernel then
//! removes the tun with its routes and its `rp_filter`. The pin route, the
//! `rp_filter` of `all` and the DNS outlive the process. We therefore persist a
//! [`HostTeardownPlan`] to the state file at connect time, and
//! [`replay_recorded_plan`] undoes these three. [`teardown_host`] undoes the whole
//! plan of a process that still runs. Both are fully **idempotent** and
//! **best-effort**: it is safe to run when nothing is present, and a failure on
//! one step never aborts the others, so partial leaks are always cleaned on the
//! next `off`/`reset`.
//!
//! A plan from the state file is untrusted input. akon holds `CAP_NET_ADMIN`, and
//! any local user can start it with a state file of their own. So a replay does
//! only what akon itself needs undone, whatever the file says (ADR 0006).

use serde::{Deserialize, Serialize};

/// A record of every host mutation made while bringing up the tunnel, persisted
/// so teardown can reconcile the host back to its original state without needing
/// the original process or its in-memory state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTeardownPlan {
    /// The tun interface name (e.g. `tun0`). Deleting it reaps all device-bound
    /// routes (address, default-halves, split routes).
    #[serde(default)]
    pub device: Option<String>,
    /// The index of `device`. The kernel deletes the tun when its akon dies, and
    /// another VPN can take the name. The index tells the two apart. `None` in a
    /// plan from akon 2.
    #[serde(default)]
    pub ifindex: Option<u32>,
    /// Non-device-bound routes to delete explicitly. Each entry is a destination
    /// (CIDR or IP) we added that does NOT die with the interface — notably the
    /// `server/32 via <gw>` pin.
    #[serde(default)]
    pub extra_routes: Vec<String>,
    /// `rp_filter` sysctl keys we changed, with their ORIGINAL values, so we can
    /// restore them exactly (e.g. `("net.ipv4.conf.all.rp_filter", "1")`).
    #[serde(default)]
    pub rp_filter_restore: Vec<(String, String)>,
    /// The interface whose DNS configuration must be reverted (usually the same
    /// as `device`). `None` if DNS was never applied.
    #[serde(default)]
    pub dns_iface: Option<String>,
}

impl HostTeardownPlan {
    /// Whether the interface that has the tun's name now, with index `current`,
    /// belongs to another program.
    fn device_is_foreign(&self, current: Option<u32>) -> bool {
        current.is_some() && current != self.ifindex
    }

    /// The part of a recorded plan that akon may replay for any caller, and one
    /// line for each entry that no akon ever records. `current` is the index of
    /// the interface that has the tun's name now.
    ///
    /// akon also records the tun and its `rp_filter`. They need no replay, because
    /// the kernel deletes the tun when its akon exits. The DNS needs none when
    /// another program has the tun's name by now. All three are left out without a
    /// line.
    #[cfg(target_os = "linux")]
    fn replayable(&self, current: Option<u32>) -> (Self, Vec<String>) {
        let mut refused = Vec::new();
        let mut keep = |allowed: bool, entry: String| {
            if !allowed {
                refused.push(format!("ignored {entry}: akon never records this"));
            }
            allowed
        };

        let extra_routes = self
            .extra_routes
            .iter()
            .filter(|dest| {
                let one_host = matches!(parse_cidr(dest), Some((_, 32)));
                keep(one_host, format!("route {dest:?}"))
            })
            .cloned()
            .collect();
        let rp_filter_restore = self
            .rp_filter_restore
            .iter()
            .filter(|(key, _)| !is_rp_filter_of_a_tun(key))
            .filter(|(key, value)| {
                let known = key == RP_FILTER_ALL && matches!(value.as_str(), "0" | "1" | "2");
                keep(known, format!("sysctl {key:?} = {value:?}"))
            })
            .cloned()
            .collect();
        let dns_iface = self
            .dns_iface
            .as_ref()
            .filter(|iface| {
                let own = is_tun_name(iface) && self.device.as_ref() == Some(iface);
                keep(own, format!("DNS interface {iface:?}"))
            })
            .filter(|_| !self.device_is_foreign(current))
            .cloned();
        if let Some(name) = &self.device {
            keep(is_tun_name(name), format!("device {name:?}"));
        }

        let plan = Self {
            // The caller can know the right index, so the index proves nothing.
            device: None,
            ifindex: None,
            extra_routes,
            rp_filter_restore,
            dns_iface,
        };
        (plan, refused)
    }

    /// True if the plan records no mutations (nothing to undo).
    pub fn is_empty(&self) -> bool {
        self.device.is_none()
            && self.extra_routes.is_empty()
            && self.rp_filter_restore.is_empty()
            && self.dns_iface.is_none()
    }
}

/// The outcome of a teardown attempt: what was undone and any non-fatal problems.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TeardownReport {
    /// Human-readable lines describing each action taken (for logging).
    pub actions: Vec<String>,
    /// Best-effort steps that failed (teardown continues regardless).
    pub warnings: Vec<String>,
}

/// The one host-wide sysctl that akon changes.
#[cfg(target_os = "linux")]
const RP_FILTER_ALL: &str = "net.ipv4.conf.all.rp_filter";

/// Whether `name` is one that the kernel gives to akon's tun, such as `tun0`.
#[cfg(target_os = "linux")]
fn is_tun_name(name: &str) -> bool {
    name.strip_prefix("tun").is_some_and(|number| {
        (1..=9).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(target_os = "linux")]
fn is_rp_filter_of_a_tun(key: &str) -> bool {
    key.strip_prefix("net.ipv4.conf.")
        .and_then(|rest| rest.strip_suffix(".rp_filter"))
        .is_some_and(is_tun_name)
}

/// Undo what an akon that has exited left on the host, from the plan in the state
/// file. Anybody can write such a plan, so this does only what akon needs undone:
/// it removes host routes, restores the host-wide `rp_filter` and reverts the
/// tun's DNS. It reports each entry that no akon records as a warning.
#[cfg(target_os = "linux")]
pub fn replay_recorded_plan(plan: &HostTeardownPlan) -> TeardownReport {
    let current = plan
        .device
        .as_deref()
        .and_then(|device| crate::vpn::f5::netlink::if_nametoindex(device).ok());
    let (plan, refused) = plan.replayable(current);
    let mut report = teardown_host(&plan);
    report.warnings.extend(refused);
    report
}

/// Reconcile the host back to its pre-VPN state from this process's own plan. Use
/// [`replay_recorded_plan`] for a plan from the state file.
///
/// Order matters: revert DNS and remove the explicit (non-device-bound) routes
/// and restore sysctls FIRST, then delete the interface (which reaps the
/// device-bound routes). Every step is best-effort and idempotent.
#[cfg(target_os = "linux")]
pub fn teardown_host(plan: &HostTeardownPlan) -> TeardownReport {
    use crate::vpn::f5::child::status_blocking;
    use crate::vpn::f5::netlink::{if_nametoindex, NetlinkSocket};
    use std::process::Command;

    let mut report = TeardownReport::default();

    // 1) Revert DNS for the tun link and flush the (possibly poisoned) cache so
    //    a stale negative result can't linger. DNS goes through systemd-resolved
    //    (D-Bus/polkit) — NOT CAP_NET_ADMIN — so the `resolvectl` child is fine
    //    rootless. resolved also auto-reverts when the link disappears; we do it
    //    explicitly for resolvconf hosts and to flush caches.
    let foreign =
        plan.device_is_foreign(plan.device.as_deref().and_then(|d| if_nametoindex(d).ok()));
    if let Some(iface) = plan.dns_iface.as_ref().filter(|_| !foreign) {
        // The child output is discarded: when the tun link is already gone
        // (teardown replay after SIGKILL, or the link was removed first)
        // resolved prints `Failed to resolve interface "tunN": No such device`.
        // That is benign, because resolved reverts DNS when the link disappears.
        // Each child is killed after 5 s. When the revert times out the system
        // bus is stuck, so the flush is skipped and the teardown moves on.
        match status_blocking(Command::new("resolvectl").args(["revert", iface])) {
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => report
                .warnings
                .push(format!("DNS on {iface} not reverted: {e}")),
            revert => {
                if revert.map(|status| status.success()).unwrap_or(false) {
                    report.actions.push(format!("reverted DNS on {iface}"));
                }
                // resolvconf fallback (no-op if not present).
                let _ = status_blocking(Command::new("resolvconf").args(["-d", iface]));
                let _ = status_blocking(Command::new("resolvectl").arg("flush-caches"));
                report.actions.push("flushed DNS caches".to_string());
            }
        }
    }

    // Open one netlink socket for the link/route operations (in-process, so it
    // works rootless under a file capability — see ADR 0001).
    let mut nl = NetlinkSocket::open().ok();

    // 2) Remove non-device-bound routes (the server pin) via netlink. Idempotent:
    //    a missing route (ESRCH) is treated as success by `route_del`.
    for dest in &plan.extra_routes {
        match (nl.as_mut(), parse_cidr(dest)) {
            (Some(sock), Some((ip, prefix))) => match sock.route_del(ip, prefix) {
                Ok(()) => report.actions.push(format!("removed route {dest}")),
                Err(e) => report
                    .warnings
                    .push(format!("route {dest} not removed: {e}")),
            },
            (_, None) => report
                .warnings
                .push(format!("route {dest} unparseable; skipped")),
            (None, _) => report
                .warnings
                .push("no netlink socket; routes not removed".to_string()),
        }
    }

    // 3) Restore rp_filter to its original value(s) via /proc/sys (in-process).
    for (key, original) in &plan.rp_filter_restore {
        match std::fs::write(sysctl_proc_path(key), original) {
            Ok(()) => report.actions.push(format!("restored {key}={original}")),
            Err(e) => report
                .warnings
                .push(format!("failed to restore {key}: {e}")),
        }
    }

    // 4) Delete the tun interface LAST via netlink. This reaps the address and
    //    all device-bound routes (default-halves + split routes). A missing
    //    device (ENODEV) is treated as success by `link_del`.
    if let Some(dev) = plan.device.as_ref().filter(|_| !foreign) {
        match (nl.as_mut(), if_nametoindex(dev)) {
            (Some(sock), Ok(ifindex)) => match sock.link_del(ifindex) {
                Ok(()) => report.actions.push(format!(
                    "deleted interface {dev} (reaped device-bound routes)"
                )),
                Err(e) => report.warnings.push(format!("failed to delete {dev}: {e}")),
            },
            // if_nametoindex failing means the device is already gone — fine.
            (_, Err(_)) => {}
            (None, _) => report
                .warnings
                .push("no netlink socket; interface not deleted".to_string()),
        }
    }

    report
}

/// The `/proc/sys` path for a dotted sysctl key.
#[cfg(target_os = "linux")]
fn sysctl_proc_path(key: &str) -> String {
    format!("/proc/sys/{}", key.replace('.', "/"))
}

/// Parse a `dest/prefix` CIDR (or bare IP -> /32) into `(Ipv4Addr, prefix)`.
#[cfg(target_os = "linux")]
fn parse_cidr(s: &str) -> Option<(std::net::Ipv4Addr, u8)> {
    let (ip_part, prefix) = match s.split_once('/') {
        Some((ip, pfx)) => (ip, pfx.parse::<u8>().ok()?),
        None => (s, 32),
    };
    let ip = ip_part.parse::<std::net::Ipv4Addr>().ok()?;
    (prefix <= 32).then_some((ip, prefix))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn empty_plan_is_empty() {
        assert!(HostTeardownPlan::default().is_empty());
    }

    #[test]
    fn non_empty_plan_is_not_empty() {
        let plan = HostTeardownPlan {
            device: Some("tun0".into()),
            ..Default::default()
        };
        assert!(!plan.is_empty());
    }

    #[test]
    fn a_tun_with_another_index_belongs_to_another_program() {
        let plan = |ifindex| HostTeardownPlan {
            device: Some("tun0".into()),
            ifindex,
            ..Default::default()
        };

        assert!(plan(Some(7)).device_is_foreign(Some(9)));
        assert!(!plan(Some(7)).device_is_foreign(Some(7)));
        assert!(!plan(Some(7)).device_is_foreign(None), "it is gone");
        assert!(plan(None).device_is_foreign(Some(9)), "a plan from akon 2");
    }

    /// What akon records for a full tunnel.
    fn recorded() -> HostTeardownPlan {
        HostTeardownPlan {
            device: Some("tun0".into()),
            ifindex: Some(7),
            extra_routes: vec!["203.0.113.10/32".into()],
            rp_filter_restore: vec![
                ("net.ipv4.conf.tun0.rp_filter".into(), "0".into()),
                (RP_FILTER_ALL.into(), "1".into()),
            ],
            dns_iface: Some("tun0".into()),
        }
    }

    #[test]
    fn a_replay_undoes_all_that_outlives_the_tun() {
        let (plan, refused) = recorded().replayable(None);

        assert_eq!(plan.extra_routes, ["203.0.113.10/32"]);
        assert_eq!(
            plan.rp_filter_restore,
            [(RP_FILTER_ALL.to_string(), "1".to_string())]
        );
        assert_eq!(plan.dns_iface.as_deref(), Some("tun0"));
        assert_eq!(refused, Vec::<String>::new(), "akon wrote this plan");
    }

    #[test]
    fn a_replay_leaves_the_dns_of_another_vpn_alone() {
        let dns = |ifindex, current| {
            let plan = HostTeardownPlan {
                ifindex,
                ..recorded()
            };
            plan.replayable(current).0.dns_iface
        };

        assert_eq!(dns(Some(7), Some(9)), None);
        assert_eq!(dns(None, Some(9)), None, "a plan from akon 2");
        assert!(dns(None, None).is_some(), "resolvconf keeps old entries");
        assert!(dns(Some(7), Some(7)).is_some(), "the tun is on its way out");

        let other_name = HostTeardownPlan {
            device: Some("tun5".into()),
            ..recorded()
        };
        assert_eq!(other_name.replayable(None).0.dns_iface, None);
    }

    #[test]
    fn a_forged_plan_has_nothing_to_replay() {
        let forged = HostTeardownPlan {
            device: Some("wg0".into()),
            ifindex: None,
            extra_routes: vec!["10.0.0.0/8".into(), "0.0.0.0/1".into(), "x".into()],
            rp_filter_restore: [
                ("kernel.core_pattern", "|/tmp/x"),
                ("net.ipv4.ip_unprivileged_port_start", "0"),
                ("net.ipv4.conf.all.route_localnet", "1"),
                ("net.ipv4.conf.all.rp_filter", "3"),
                ("net.ipv4.conf.all.rp_filter", "1\n"),
                ("net.ipv4.conf.eth0.rp_filter", "0"),
                ("net/ipv4/conf/all/rp_filter", "0"),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .to_vec(),
            dns_iface: Some("--help".into()),
        };

        let (plan, refused) = forged.replayable(None);

        assert!(plan.is_empty(), "{plan:?}");
        let device_and_dns = 2;
        assert_eq!(
            refused.len(),
            device_and_dns + forged.extra_routes.len() + forged.rp_filter_restore.len(),
            "{refused:?}"
        );
    }

    #[test]
    fn only_the_kernels_tun_names_count() {
        for name in ["tun0", "tun12", "tun999999999"] {
            assert!(is_tun_name(name), "{name}");
        }
        for name in [
            "tun",
            "tunnel0",
            "tun0/../all",
            "tun0.1",
            "wg0",
            "",
            "tun１",
        ] {
            assert!(!is_tun_name(name), "{name}");
        }
    }

    proptest! {
        /// Whatever the state file says, a replay writes one sysctl, with a value
        /// that it takes, and removes only host routes.
        #[test]
        fn no_plan_makes_a_replay_do_more(
            device in prop::option::of("(tun[0-9]{1,3}|wg0|\\PC{0,8})"),
            ifindex in prop::option::of(0u32..4),
            current in prop::option::of(0u32..4),
            extra_routes in prop::collection::vec(
                "([0-9]{1,3}\\.){3}[0-9]{1,3}(/[0-9]{1,2})?|\\PC{0,12}", 0..4),
            rp_filter_restore in prop::collection::vec(
                ("(net|kernel)[./](ipv4[./]conf[./](all|tun0|eth0)[./])?(rp_filter|core_pattern)|\\PC{0,24}",
                 "[0-3]|\\PC{0,4}"),
                0..4),
            dns_iface in prop::option::of("tun[0-9]{1,3}|\\PC{0,8}"),
        ) {
            let plan = HostTeardownPlan {
                device, ifindex, extra_routes, rp_filter_restore, dns_iface,
            };
            let (plan, _) = plan.replayable(current);

            prop_assert!(plan.device.is_none());
            for dest in &plan.extra_routes {
                prop_assert_eq!(parse_cidr(dest).map(|(_, prefix)| prefix), Some(32));
            }
            for (key, value) in &plan.rp_filter_restore {
                prop_assert_eq!(
                    sysctl_proc_path(key), "/proc/sys/net/ipv4/conf/all/rp_filter");
                prop_assert!(["0", "1", "2"].contains(&value.as_str()));
            }
            if let Some(iface) = &plan.dns_iface {
                prop_assert!(current.is_none() || current == ifindex);
                prop_assert!(iface.starts_with("tun"));
                prop_assert!(iface[3..].bytes().all(|b| b.is_ascii_digit()));
            }
        }
    }

    #[test]
    fn plan_round_trips_through_json() {
        let plan = HostTeardownPlan {
            device: Some("tun0".into()),
            ifindex: Some(7),
            extra_routes: vec!["203.0.113.10/32".into()],
            rp_filter_restore: vec![
                ("net.ipv4.conf.all.rp_filter".into(), "1".into()),
                ("net.ipv4.conf.tun0.rp_filter".into(), "0".into()),
            ],
            dns_iface: Some("tun0".into()),
        };
        let json = serde_json::to_string(&plan).expect("serialize");
        let back: HostTeardownPlan = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(plan, back);
    }

    #[test]
    fn plan_deserializes_with_missing_fields() {
        // Forward/backward compatibility: a state file without teardown fields.
        let back: HostTeardownPlan = serde_json::from_str("{}").expect("deserialize empty");
        assert!(back.is_empty());
    }

    #[test]
    fn sysctl_proc_path_maps_dotted_key() {
        assert_eq!(
            sysctl_proc_path("net.ipv4.conf.all.rp_filter"),
            "/proc/sys/net/ipv4/conf/all/rp_filter"
        );
    }

    #[test]
    fn parse_cidr_handles_cidr_and_bare_ip() {
        assert_eq!(
            parse_cidr("10.10.0.0/16"),
            Some(("10.10.0.0".parse().unwrap(), 16))
        );
        assert_eq!(
            parse_cidr("203.0.113.10"),
            Some(("203.0.113.10".parse().unwrap(), 32))
        );
        assert_eq!(parse_cidr("not-an-ip"), None);
        assert_eq!(parse_cidr("10.0.0.0/40"), None); // prefix out of range
    }

    // --- Behavioral coverage for the teardown reconciler (replaces the old
    //     openconnect `cleanup_tests`: "cleanup when nothing running",
    //     idempotency, graceful handling of missing resources). ---

    #[test]
    fn teardown_of_empty_plan_is_a_no_op() {
        // The "no active connection" case: nothing to reconcile, no actions,
        // no warnings, never panics.
        let report = teardown_host(&HostTeardownPlan::default());
        assert!(
            report.actions.is_empty(),
            "empty plan should take no actions"
        );
        assert!(
            report.warnings.is_empty(),
            "empty plan should warn about nothing"
        );
    }

    #[test]
    fn teardown_of_missing_resources_is_graceful_and_idempotent() {
        // A plan pointing at a device/route that does not exist must not panic
        // and must be safe to run repeatedly (idempotent), like reaping orphans
        // when none are running. We use a clearly non-existent tun name and a
        // TEST-NET route so it never touches anything real on the host.
        let plan = HostTeardownPlan {
            device: Some("akon-nope0".into()),
            ifindex: None,
            extra_routes: vec!["192.0.2.123/32".into()],
            rp_filter_restore: vec![],
            // A bogus DNS interface: reverting it makes `resolvectl` emit
            // `Failed to resolve interface "akon-nope0": No such device`. The
            // fix captures the child's output (`.output()`), so this must NOT
            // surface to our terminal — and teardown must still record the
            // cache flush and never panic.
            dns_iface: Some("akon-nope0".into()),
        };
        // Twice, to prove idempotency. Either it cleanly no-ops (resource
        // already absent) or warns — but never panics, and the second run is
        // identical to the first.
        let first = teardown_host(&plan);
        let second = teardown_host(&plan);
        // DNS branch always runs the flush (best-effort) and never warns about
        // the missing interface — the revert noise is swallowed, not surfaced.
        assert!(
            first.actions.iter().any(|a| a.contains("flushed DNS")),
            "DNS teardown should always flush caches: {:?}",
            first.actions
        );
        assert!(
            !first
                .warnings
                .iter()
                .any(|w| w.contains("No such device") || w.contains("resolve interface")),
            "missing DNS interface must not produce a warning: {:?}",
            first.warnings
        );
        assert_eq!(
            first.actions.contains(&"flushed DNS caches".to_string()),
            second.actions.contains(&"flushed DNS caches".to_string()),
            "teardown must be idempotent across runs"
        );
    }
}

//! The network watch against a real kernel, in a throwaway network namespace.
//!
//! Two tun devices stand in for the VPN tun and the physical link. The test
//! drops the server pin and the default route the way a Wi-Fi roam does, and
//! checks that the watch reports the network and puts the pin back.
//!
//! Gated like the real-TUN tests: it runs only with `AKON_RUN_TUN_TESTS=1`
//! inside an isolated namespace, for example
//! `AKON_RUN_TUN_TESTS=1 unshare -rn cargo test -p akon-core --features test-actors --test netwatch_netns_tests`.
#![cfg(all(feature = "test-actors", target_os = "linux"))]

use std::net::Ipv4Addr;
use std::time::Duration;

use akon_core::vpn::f5::netlink::{if_indextoname, if_nametoindex, NetlinkSocket};
use akon_core::vpn::f5::netwatch::{NetChange, NetWatch};
use akon_core::vpn::f5::tun::LinuxTun;

const SERVER: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);
const GATEWAY: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const ANY: Ipv4Addr = Ipv4Addr::UNSPECIFIED;

fn runnable() -> bool {
    if std::env::var("AKON_RUN_TUN_TESTS").as_deref() != Ok("1") {
        eprintln!("skip: set AKON_RUN_TUN_TESTS=1 inside `unshare -rn` to run");
        return false;
    }
    let Ok(mut nl) = NetlinkSocket::open() else {
        return false;
    };
    let isolated = nl.default_routes().is_ok_and(|routes| {
        routes
            .iter()
            .all(|route| if_indextoname(route.oif).as_deref() == Some("lo"))
    });
    if !isolated {
        eprintln!("skip: a real default route is visible; run inside `unshare -rn`");
    }
    isolated
}

fn oif_to_server(nl: &mut NetlinkSocket) -> Option<u32> {
    nl.route_to(SERVER).unwrap().and_then(|route| route.oif)
}

#[tokio::test]
async fn the_watch_follows_the_network_and_keeps_the_pin() {
    if !runnable() {
        return;
    }
    let vpn = LinuxTun::open("akv0").unwrap();
    let phy = LinuxTun::open("akp0").unwrap();
    let mut nl = NetlinkSocket::open().unwrap();
    let vpn_i = if_nametoindex(vpn.name()).unwrap();
    let phy_i = if_nametoindex(phy.name()).unwrap();
    nl.link_up(phy_i).unwrap();
    nl.addr_add(phy_i, Ipv4Addr::new(192, 0, 2, 2), 24).unwrap();
    nl.route_add_via(ANY, 0, GATEWAY, phy_i, true).unwrap();
    nl.link_up(vpn_i).unwrap();
    nl.addr_add(vpn_i, Ipv4Addr::new(10, 20, 30, 40), 32)
        .unwrap();
    nl.route_add_dev(ANY, 1, vpn_i, true).unwrap();
    nl.route_add_dev(Ipv4Addr::new(128, 0, 0, 0), 1, vpn_i, true)
        .unwrap();
    nl.route_add_via(SERVER, 32, GATEWAY, phy_i, true).unwrap();

    let mut watch = NetWatch::open(vpn.name(), Some(SERVER)).unwrap();
    assert!(
        watch.is_up(),
        "a tun with an address and a default route is up"
    );

    // The kernel drops the pin, so the server's packets would enter the tun.
    nl.route_del(SERVER, 32).unwrap();
    assert_eq!(oif_to_server(&mut nl), Some(vpn_i));
    let _ = tokio::time::timeout(Duration::from_secs(2), watch.next()).await;
    assert_eq!(oif_to_server(&mut nl), Some(phy_i), "the pin is back");

    // The physical network goes away.
    nl.route_del(ANY, 0).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(3), watch.next())
        .await
        .expect("the watch reports the network down");
    assert_eq!(change, NetChange::Down);

    // And comes back.
    nl.route_add_via(ANY, 0, GATEWAY, phy_i, true).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(3), watch.next())
        .await
        .expect("the watch reports the network back");
    let NetChange::Up { addresses, .. } = change else {
        panic!("{change:?}");
    };
    assert!(addresses.contains(&Ipv4Addr::new(192, 0, 2, 2)));
    assert!(
        !addresses.contains(&Ipv4Addr::new(10, 20, 30, 40)),
        "not the tun"
    );
}

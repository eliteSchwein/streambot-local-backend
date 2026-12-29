//! Finding Yolobox devices (TS NetworkHelper `getIpAddresses` / `scanDeviceWithPort`): every host
//! of the local /24 ranges plus the configured extra hosts is probed for an open port.
use futures_util::{stream::FuturesUnordered, StreamExt};
use std::{net::Ipv4Addr, time::Duration};
use tokio::{net::TcpStream, time::timeout};

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// A scan range: the first three octets, and the last octets to probe.
#[derive(Debug, PartialEq)]
pub struct Range { pub partial: String, pub first: u32, pub last: u32 }

/// TS `rangeFromAddressNetmask`: only the last octet of network+1 .. broadcast-1 is used, below the
/// first three octets of the address, so a /16 still scans just the own /24 and a /31 or /32 nothing.
pub fn range(address: Ipv4Addr, netmask: Ipv4Addr) -> Option<Range> {
    let (ip, mask) = (u32::from(address), u32::from(netmask));
    let network = ip & mask;
    let broadcast = network | !mask;
    if u64::from(broadcast - network) + 1 < 4 { return None; }
    let [a, b, c, _] = address.octets();
    Some(Range { partial: format!("{a}.{b}.{c}."), first: (network + 1) & 255, last: (broadcast - 1) & 255 })
}

/// Interfaces TS ignores: loopback, VMware and Docker.
fn is_ignored(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["lo", "vmnet", "docker"].iter().any(|prefix| name.strip_prefix(prefix).is_some_and(|rest| rest.chars().all(|ch| ch.is_ascii_digit())))
}

/// Address and netmask of the up, non-internal IPv4 interfaces.
pub fn interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a linked list that is read only until freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 { return found; }
        let mut entry = list;
        while !entry.is_null() {
            let interface = &*entry;
            entry = interface.ifa_next;
            let up = interface.ifa_flags & (libc::IFF_UP | libc::IFF_RUNNING) as u32 == (libc::IFF_UP | libc::IFF_RUNNING) as u32;
            let internal = interface.ifa_flags & libc::IFF_LOOPBACK as u32 != 0;
            if !up || internal || interface.ifa_addr.is_null() || interface.ifa_netmask.is_null() { continue; }
            if i32::from((*interface.ifa_addr).sa_family) != libc::AF_INET { continue; }
            if is_ignored(&std::ffi::CStr::from_ptr(interface.ifa_name).to_string_lossy()) { continue; }
            let ipv4 = |address: *const libc::sockaddr| Ipv4Addr::from(u32::from_be((*(address as *const libc::sockaddr_in)).sin_addr.s_addr));
            found.push((ipv4(interface.ifa_addr), ipv4(interface.ifa_netmask)));
        }
        libc::freeifaddrs(list);
    }
    found
}

/// The scan ranges of the interfaces.
#[cfg(not(test))]
pub fn ranges() -> Vec<Range> { interfaces().into_iter().filter_map(|(address, netmask)| range(address, netmask)).collect() }

/// The tests never sweep the real network: they only probe the hosts they hand in.
#[cfg(test)]
pub fn ranges() -> Vec<Range> { Vec::new() }

async fn is_port_open(host: &str, port: u16) -> bool {
    matches!(timeout(PROBE_TIMEOUT, TcpStream::connect((host, port))).await, Ok(Ok(_)))
}

/// TS `scanDeviceWithPort`: the hosts with `port` open, in the order the probes finish.
pub async fn scan(port: u16, additional: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for range in ranges() { for index in range.first + 1..=range.last { hosts.push(format!("{}{index}", range.partial)); } }
    hosts.extend(additional.iter().cloned());
    let mut probes: FuturesUnordered<_> = hosts.into_iter().map(|host| async move { is_port_open(&host, port).await.then_some(host) }).collect();
    let mut found = Vec::new();
    while let Some(result) = probes.next().await { if let Some(host) = result { found.push(host); } }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_follow_the_ts_arithmetic() {
        let r = |a: &str, m: &str| range(a.parse().unwrap(), m.parse().unwrap());
        assert_eq!(r("192.168.1.20", "255.255.255.0"), Some(Range { partial: "192.168.1.".into(), first: 1, last: 254 }));
        assert_eq!(r("192.168.1.130", "255.255.255.128"), Some(Range { partial: "192.168.1.".into(), first: 129, last: 254 }));
        assert_eq!(r("10.1.2.3", "255.255.0.0"), Some(Range { partial: "10.1.2.".into(), first: 1, last: 254 }));
        assert_eq!(r("10.0.0.5", "255.255.255.252").map(|range| (range.first, range.last)), Some((5, 6)));
        assert_eq!((r("10.0.0.5", "255.255.255.254"), r("10.0.0.5", "255.255.255.255")), (None, None));
    }

    #[test]
    fn some_interfaces_are_ignored() {
        assert!(["lo", "lo0", "docker0", "VMNET8", "vmnet"].iter().all(|name| is_ignored(name)));
        assert!(!["eth0", "wlan0", "docker_gwbridge", "local", "br-1"].iter().any(|name| is_ignored(name)));
    }

    #[tokio::test]
    async fn the_tests_scan_only_the_hosts_they_give() {
        assert!(ranges().is_empty());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!scan(port, &["127.0.0.1".into(), "127.0.0.2".into()]).await.is_empty());
        assert!(scan(1, &["127.0.0.1".into()]).await.is_empty());
    }
}

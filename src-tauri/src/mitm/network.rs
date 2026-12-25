//! Whether this Mac is still where it was.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Connections that are open without being used outlast a shorter nap.
const NAP: Duration = Duration::from_secs(5);

/// When any of this changes, open connections may lead nowhere. Nothing tells
/// whoever holds them, and requests over them would wait for a long time.
#[derive(Debug)]
pub struct Network {
    addresses: Vec<IpAddr>,
    /// How long this Mac slept since it was started.
    asleep: Duration,
}

impl Network {
    pub fn now() -> Self {
        Self {
            addresses: addresses(),
            asleep: clock(libc::CLOCK_MONOTONIC_RAW).saturating_sub(clock(libc::CLOCK_UPTIME_RAW)),
        }
    }

    #[cfg(test)]
    pub fn elsewhere() -> Self {
        Self {
            addresses: vec![IpAddr::from([192, 0, 2, 1])],
            ..Self::now()
        }
    }

    pub fn is_same_as(&self, other: &Self) -> bool {
        self.addresses == other.addresses && self.asleep.abs_diff(other.asleep) < NAP
    }
}

/// Both clocks count from the start of this Mac, but only
/// `CLOCK_MONOTONIC_RAW` goes on while it sleeps.
fn clock(id: libc::clockid_t) -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the call only writes to the struct behind the pointer.
    unsafe { libc::clock_gettime(id, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// The addresses that connections to the internet can have on this side.
fn addresses() -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    let mut list = std::ptr::null_mut();
    // SAFETY: the system fills in a linked list, which stays valid until it is
    // freed. The family of an address tells which struct it is.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return addresses;
        }
        let mut next = list;
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            let Some(address) = entry.ifa_addr.as_ref() else {
                continue;
            };
            let address = match i32::from(address.sa_family) {
                libc::AF_INET => {
                    let address = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                    IpAddr::V4(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)))
                }
                libc::AF_INET6 => {
                    let address = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                    IpAddr::V6(Ipv6Addr::from(address.sin6_addr.s6_addr))
                }
                _ => continue,
            };
            // Those come and go, for example with AirDrop.
            let is_link_local = match address {
                IpAddr::V4(address) => address.is_link_local(),
                IpAddr::V6(address) => address.is_unicast_link_local(),
            };
            if !address.is_loopback() && !is_link_local {
                addresses.push(address);
            }
        }
        libc::freeifaddrs(list);
    }
    addresses.sort_unstable();
    addresses
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_change_counts() {
        let network = |address: [u8; 4], asleep: u64| Network {
            addresses: vec![IpAddr::from(address)],
            asleep: Duration::from_secs(asleep),
        };
        let before = network([192, 0, 2, 1], 100);
        assert!(before.is_same_as(&network([192, 0, 2, 1], 101)));
        assert!(!before.is_same_as(&network([192, 0, 2, 1], 160)));
        assert!(!before.is_same_as(&network([192, 0, 2, 7], 100)));
    }

    #[test]
    fn nothing_changes_by_itself() {
        assert!(Network::now().is_same_as(&Network::now()));
        assert!(clock(libc::CLOCK_UPTIME_RAW) > Duration::ZERO);
    }
}

//! Loopback-only IPv4 probes for the two SpaceNinjaServer listeners.
//!
//! Windows Firewall can prompt for an inbound rule when a process binds a
//! wildcard address. These probes never bind `0.0.0.0`: they first connect to
//! `127.0.0.1`, which reaches both explicit-loopback and wildcard listeners,
//! and then verify that an explicit `127.0.0.1` bind succeeds. Suggestions are
//! re-probed at selection and again before a switch; these checks catch
//! ordinary host conflicts, not races with another process that binds in the
//! few milliseconds after the check.

use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::time::Duration;

use serde::Serialize;

/// Ports currently owned by one live launcher session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LauncherOwnedPorts {
    pub http: u16,
    pub https: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PortState {
    Free,
    Occupied,
    UsedByLauncher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortObservation {
    pub port: u16,
    pub state: PortState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPortPair {
    pub http_port: u16,
    pub https_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPortCheck {
    pub http: PortObservation,
    pub https: PortObservation,
    pub suggested: Option<ServerPortPair>,
    pub session_active: bool,
}

impl ServerPortCheck {
    pub fn has_external_conflict(&self) -> bool {
        self.http.state == PortState::Occupied || self.https.state == PortState::Occupied
    }

    pub fn conflicted_ports(&self) -> Vec<u16> {
        let mut ports = Vec::new();
        if self.http.state == PortState::Occupied {
            ports.push(self.http.port);
        }
        if self.https.state == PortState::Occupied {
            ports.push(self.https.port);
        }
        ports
    }
}

/// Preferred, memorable, non-privileged fallbacks. Each pair is probed only
/// after the configured ports conflict, so no suggestion is guessed.
const FALLBACK_PAIRS: [(u16, u16); 10] = [
    (8080, 8443),
    (8081, 8444),
    (18080, 18443),
    (18081, 18444),
    (28080, 28443),
    (28081, 28444),
    (38080, 38443),
    (38081, 38444),
    (48080, 48443),
    (48081, 48444),
];

fn can_bind(address: Ipv4Addr, port: u16) -> bool {
    TcpListener::bind(SocketAddrV4::new(address, port)).is_ok()
}

/// A short loopback connection reaches a listener bound either to `127.0.0.1`
/// or to `0.0.0.0`, without opening a wildcard socket.
fn loopback_listener_answers(port: u16) -> bool {
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    // A success detects both explicit-loopback and wildcard listeners. A
    // failure is not conclusive by itself: Windows reports a refused loopback
    // connect in more than one ErrorKind, so the explicit loopback bind below
    // remains the authoritative second check for timeouts, denied binds and
    // bound-but-not-listening sockets.
    TcpStream::connect_timeout(&address.into(), Duration::from_millis(75)).is_ok()
}

/// A port is free only when no local listener answers on `127.0.0.1` and an
/// explicit loopback bind succeeds. No wildcard socket is ever opened here.
pub(crate) fn port_is_free(port: u16) -> bool {
    if port == 0 || loopback_listener_answers(port) {
        return false;
    }
    can_bind(Ipv4Addr::LOCALHOST, port)
}

fn observe(port: u16, owned: Option<LauncherOwnedPorts>) -> PortObservation {
    let state = if port_is_free(port) {
        PortState::Free
    } else if owned.is_some_and(|ports| port == ports.http || port == ports.https) {
        PortState::UsedByLauncher
    } else {
        PortState::Occupied
    };
    PortObservation { port, state }
}

fn pair_is_free(pair: ServerPortPair, avoid: Option<LauncherOwnedPorts>) -> bool {
    pair.http_port != 0
        && pair.https_port != 0
        && pair.http_port != pair.https_port
        && avoid.is_none_or(|owned| {
            pair.http_port != owned.http
                && pair.http_port != owned.https
                && pair.https_port != owned.http
                && pair.https_port != owned.https
        })
        && port_is_free(pair.http_port)
        && port_is_free(pair.https_port)
}

fn os_assigned_pair(avoid: Option<LauncherOwnedPorts>) -> Option<ServerPortPair> {
    for _ in 0..16 {
        // Hold the first socket while asking the OS for the second so the
        // assigned ports differ. Both temporary sockets are loopback-only.
        let first = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).ok()?;
        let second = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).ok()?;
        let http_port = first.local_addr().ok()?.port();
        let https_port = second.local_addr().ok()?.port();
        drop(second);
        drop(first);
        let candidate = ServerPortPair {
            http_port,
            https_port,
        };
        if pair_is_free(candidate, avoid) {
            return Some(candidate);
        }
    }
    None
}

/// Check the configured ports and, on a genuine external conflict, return the
/// first fallback pair verified free without any wildcard bind.
pub fn check_ports(
    http_port: u16,
    https_port: u16,
    owned: Option<LauncherOwnedPorts>,
) -> ServerPortCheck {
    let http = observe(http_port, owned);
    let https = observe(https_port, owned);
    let conflict = http.state == PortState::Occupied || https.state == PortState::Occupied;
    let suggested = if conflict {
        FALLBACK_PAIRS
            .iter()
            .map(|&(http_port, https_port)| ServerPortPair {
                http_port,
                https_port,
            })
            .find(|pair| pair_is_free(*pair, owned))
            .or_else(|| os_assigned_pair(owned))
    } else {
        None
    };
    ServerPortCheck {
        http,
        https,
        suggested,
        session_active: owned.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::{PortState, check_ports, port_is_free};
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};

    fn free_port() -> u16 {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn real_loopback_listener_is_detected_and_suggestion_is_verified_free() {
        let occupied = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let occupied_https = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let https_port = occupied_https.local_addr().unwrap().port();
        let check = check_ports(occupied_port, https_port, None);
        assert_eq!(check.http.state, PortState::Occupied);
        assert_eq!(check.http.port, occupied_port);
        assert_eq!(check.https.state, PortState::Occupied);
        assert!(!port_is_free(occupied_port));
        assert!(!port_is_free(https_port));
        assert!(check.has_external_conflict());
        assert_eq!(check.conflicted_ports(), vec![occupied_port, https_port]);
        let suggestion = check.suggested.expect("a verified fallback pair");
        assert_ne!(suggestion.http_port, occupied_port);
        assert_ne!(suggestion.https_port, occupied_port);
        assert!(port_is_free(suggestion.http_port));
        assert!(port_is_free(suggestion.https_port));
        assert_ne!(suggestion.http_port, suggestion.https_port);
    }

    #[test]
    fn wildcard_listener_conflict_is_detected_and_own_session_is_not_external() {
        let occupied = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let mut other = free_port();
        while other == occupied_port {
            other = free_port();
        }
        let check = check_ports(occupied_port, other, None);
        assert_eq!(check.http.state, PortState::Occupied);
        assert!(!port_is_free(occupied_port));
        assert_eq!(check.https.state, PortState::Free);
        let own = check_ports(
            occupied_port,
            other,
            Some(super::LauncherOwnedPorts {
                http: occupied_port,
                https: other,
            }),
        );
        assert_eq!(own.http.state, PortState::UsedByLauncher);
        assert!(!own.has_external_conflict());
        assert!(own.suggested.is_none());
        assert!(own.session_active);
    }

    #[test]
    fn free_configured_pair_has_no_conflict_and_no_suggestion() {
        let http = free_port();
        let mut https = free_port();
        while https == http {
            https = free_port();
        }
        let check = check_ports(http, https, None);
        assert_eq!(check.http.state, PortState::Free);
        assert_eq!(check.https.state, PortState::Free);
        assert!(!check.has_external_conflict());
        assert!(check.suggested.is_none());
    }

    #[test]
    fn production_probes_never_name_a_wildcard_bind_address() {
        let source = include_str!("server_ports.rs");
        let production = source
            .split_once("#[cfg(test)]")
            .expect("test module marker")
            .0;
        assert!(!production.contains("Ipv4Addr::UNSPECIFIED"));
    }
}

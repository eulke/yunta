//! The ports of this machine that belong to somebody already, for a box that opens `localhost`.
//!
//! On macOS a box shares its ports with every program of the person, and only time tells its own
//! servers from the others: what listens before the box starts is not of the box.
//!
//! `lsof` lists what the programs of the same user have. Not `netstat`: macOS gives it an empty
//! list, and no error, when a program that is not Apple's started it. Any list may go the same way,
//! so this one is believed only when it shows a port that this process holds.
//!
//! A service of the whole machine runs as a user of its own, and no list shows it. The system does
//! not give its port to anyone else, so asking for one says whether somebody has it. Asking for
//! every port takes seconds, so only those where a service is usually found are asked. Not a
//! connection, which may start the service behind it.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket};

use tokio::net::TcpSocket;

/// The program of macOS that lists the open files of the user, sockets among them.
const LSOF_BIN: &str = "/usr/sbin/lsof";

/// Where a machine keeps the services of a person: a remote shell, a web server, a database, the
/// Docker API, a local model.
pub const SERVICE_PORTS: [u16; 14] = [
    22, 80, 443, 2375, 2376, 3306, 5432, 6379, 8000, 8080, 8443, 9200, 11434, 27017,
];

/// The first port that is not for the services of the system.
const FIRST_FREE_PORT: u16 = 1024;

/// A port of this machine. Whoever has a number for one protocol leaves it free for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Port {
    Tcp(u16),
    Udp(u16),
}

/// The ports that a program has now: a TCP server, or a UDP socket that takes what anyone sends.
pub(crate) fn ports_in_use() -> io::Result<BTreeSet<Port>> {
    let proof = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let listed = std::process::Command::new(LSOF_BIN)
        .args(["-nPwb", "-iTCP", "-sTCP:LISTEN", "-iUDP", "-FnP"])
        .env_clear()
        .output()?;
    let mut ports = ports_in(&String::from_utf8_lossy(&listed.stdout));
    if !ports.remove(&Port::Tcp(proof.local_addr()?.port())) {
        let why = String::from_utf8_lossy(&listed.stderr);
        return Err(io::Error::other(format!(
            "`{LSOF_BIN}` does not list the ports in use: {}",
            why.trim()
        )));
    }
    let of_services = (1..FIRST_FREE_PORT).chain(SERVICE_PORTS);
    let of_services = of_services.flat_map(|port| [Port::Tcp(port), Port::Udp(port)]);
    ports.extend(of_services.filter(|port| is_taken(*port)));
    Ok(ports)
}

/// The ports in `listed`, the output of `lsof -FnP`: a line with the protocol of each socket, and
/// one with its address.
fn ports_in(listed: &str) -> BTreeSet<Port> {
    let mut ports = BTreeSet::new();
    let mut of = Port::Tcp as fn(u16) -> Port;
    for line in listed.lines() {
        match line.split_at_checked(1) {
            Some(("P", protocol)) => {
                of = if protocol == "UDP" {
                    Port::Udp
                } else {
                    Port::Tcp
                }
            }
            Some(("n", address)) if !address.contains("->") => ports.extend(
                address
                    .rsplit_once(':')
                    .and_then(|(_, port)| port.parse().ok())
                    .map(of),
            ),
            _ => {}
        }
    }
    ports
}

/// Whether a program of any user has `port`, on whatever address of this machine. The system answers
/// for the addresses of one family at a time.
fn is_taken(port: Port) -> bool {
    let (v4, v6) = (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED);
    let bind = |any: IpAddr| match port {
        Port::Tcp(port) => {
            let socket = if any.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            socket.bind((any, port).into())
        }
        Port::Udp(port) => UdpSocket::bind((any, port)).map(drop),
    };
    [v4.into(), v6.into()]
        .into_iter()
        .any(|any| bind(any).is_err_and(|refused| refused.kind() == io::ErrorKind::AddrInUse))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_port_is_in_use_for_its_protocol_where_somebody_listens() {
        let listed = "\
p501
f7
PTCP
n127.0.0.1:5432
f9
PTCP
n[::1]:8080
f12
PUDP
n*:5353
f13
PUDP
n*:*
p777
f4
PUDP
n192.168.0.2:50112->192.168.0.1:53
";
        let expected = [Port::Tcp(5432), Port::Tcp(8080), Port::Udp(5353)];
        assert_eq!(ports_in(listed), expected.into());
    }

    #[test]
    fn a_port_is_taken_while_somebody_has_it_on_any_address() {
        for address in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
            let server = TcpListener::bind(address).unwrap();
            let datagrams = UdpSocket::bind(address).unwrap();
            let held = [
                Port::Tcp(server.local_addr().unwrap().port()),
                Port::Udp(datagrams.local_addr().unwrap().port()),
            ];
            assert!(held.into_iter().all(is_taken), "{address}: {held:?}");
        }
        // Another program can have any one port, but not fifty in a row.
        for of in [Port::Tcp as fn(u16) -> Port, Port::Udp] {
            assert!((20_000..20_050).map(of).any(|port| !is_taken(port)));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_ports_in_use_hold_every_server_and_every_datagram_socket_of_the_user() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let datagrams = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let in_use = ports_in_use().unwrap();
        for held in [
            Port::Tcp(server.local_addr().unwrap().port()),
            Port::Udp(datagrams.local_addr().unwrap().port()),
        ] {
            assert!(in_use.contains(&held), "{held:?}");
        }
    }
}

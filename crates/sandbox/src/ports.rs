//! The ports of this machine that belong to somebody already, for a box that opens `localhost`.
//!
//! On macOS a box shares its ports with every program of the person, and only time tells its own
//! servers from the others: what listens before the box starts is not of the box.
//!
//! `lsof` lists who listens, for the programs of the same user. A service installed for the whole
//! machine runs as a user of its own, so the ports where one is usually found are asked one by one.
//! Not `netstat`: macOS gives it an empty list, and no error, when a program that is not Apple's
//! started it. Any list may go the same way, so this one is believed only when it shows a port
//! that this process holds.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::time::Duration;

/// The program of macOS that lists the open files of the user, sockets among them.
const LSOF_BIN: &str = "/usr/sbin/lsof";

/// Where a machine keeps the services of a person: a remote shell, a web server, a database, the
/// Docker API, a local model.
pub const SERVICE_PORTS: [u16; 14] = [
    22, 80, 443, 2375, 2376, 3306, 5432, 6379, 8000, 8080, 8443, 9200, 11434, 27017,
];

/// The first port that is not the system's. One below it is never of a box, and asking may start
/// the service behind it.
const FIRST_FREE_PORT: u16 = 1024;

/// How long a port may take to say that nobody listens. This machine answers itself in
/// microseconds, so a silent port has somebody behind it.
const ANSWER: Duration = Duration::from_millis(50);

/// The ports where a program listens now.
pub(crate) fn ports_in_use() -> io::Result<BTreeSet<u16>> {
    let proof = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let listed = std::process::Command::new(LSOF_BIN)
        .args(["-nPwb", "-iTCP", "-sTCP:LISTEN", "-iUDP", "-Fn"])
        .env_clear()
        .output()?;
    let mut ports = listening_ports(&String::from_utf8_lossy(&listed.stdout));
    if !ports.remove(&proof.local_addr()?.port()) {
        let why = String::from_utf8_lossy(&listed.stderr);
        return Err(io::Error::other(format!(
            "`{LSOF_BIN}` does not list the ports in use: {}",
            why.trim()
        )));
    }
    ports.extend(
        SERVICE_PORTS
            .into_iter()
            .filter(|port| *port < FIRST_FREE_PORT || somebody_answers(*port)),
    );
    Ok(ports)
}

/// The ports that `listed`, the output of `lsof -Fn`, has somebody on: a TCP server, or a UDP
/// socket that takes what anyone sends.
fn listening_ports(listed: &str) -> BTreeSet<u16> {
    listed
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|address| !address.contains("->"))
        .filter_map(|address| address.rsplit_once(':')?.1.parse().ok())
        .collect()
}

/// Whether a server takes connections from this machine on `port`.
fn somebody_answers(port: u16) -> bool {
    [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ]
    .into_iter()
    .any(
        |address| match TcpStream::connect_timeout(&(address, port).into(), ANSWER) {
            Ok(_) => true,
            Err(err) => err.kind() == io::ErrorKind::TimedOut,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_port_is_in_use_where_somebody_listens() {
        let listed = "\
p501
f7
n127.0.0.1:5432
f9
n[::1]:8080
f12
n*:5353
f13
n*:*
p777
f4
n192.168.0.2:50112->192.168.0.1:53
";
        assert_eq!(listening_ports(listed), BTreeSet::from([5353, 5432, 8080]));
    }

    #[test]
    fn a_port_answers_while_somebody_listens() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        assert!(somebody_answers(port));
        drop(server);
        assert!(!somebody_answers(port));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_ports_in_use_hold_every_server_of_the_user_and_the_ports_of_the_system() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let datagrams = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let in_use = ports_in_use().unwrap();
        for address in [server.local_addr(), datagrams.local_addr()] {
            assert!(in_use.contains(&address.unwrap().port()));
        }
        assert!(in_use.contains(&22));
    }
}

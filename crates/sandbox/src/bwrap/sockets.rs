//! The Unix sockets of the programs of this machine, which a box is kept from.
//!
//! A box has a network of its own, but a Unix socket is reached by its path, and a mount that is
//! read-only does not close it: whoever sees the path connects. The program that listens there is
//! outside the box and does what it is asked with the rights of the person, or of the machine.
//!
//! So a box connects to the sockets in the folders that it writes, which are its own, to those that
//! its confinement names, and to no other. Most are out of its sight already, with the folders
//! where programs keep them. The rest are hidden one by one, from the table that the kernel keeps
//! of those that are open.
//!
//! What the table does not say stays in sight: a socket opened after the box starts, one that was
//! named by a path relative to its program, and one of a program with another network that shares
//! its files.

use std::path::PathBuf;

/// Where the kernel tells the sockets that are open.
const TABLE: &str = "/proc/net/unix";

/// The paths of the sockets that are open on this machine. Another system hides them by other
/// means, and has no such table.
pub(super) fn open_on_this_machine() -> std::io::Result<Vec<PathBuf>> {
    if cfg!(not(target_os = "linux")) {
        return Ok(Vec::new());
    }
    let table = std::fs::read(TABLE).map_err(|error| {
        std::io::Error::new(error.kind(), format!("cannot read `{TABLE}`: {error}"))
    })?;
    Ok(paths_in(&String::from_utf8_lossy(&table)))
}

/// The paths of `table`. A line has the numbers of a socket, and then its path when it has one. A
/// name that starts with `@` is no path, and it is of one network.
fn paths_in(table: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = table
        .lines()
        .filter_map(|line| line.split_once(" /"))
        .map(|(_, path)| PathBuf::from(format!("/{path}")))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_of_the_kernel_says_where_the_sockets_are() {
        let table = "\
Num       RefCount Protocol Flags    Type St Inode Path
0000000000000000: 00000002 00000000 00010000 0001 01 21846 /nix/var/nix/daemon-socket/socket
0000000000000000: 00000003 00000000 00000000 0001 03 41870 /nix/var/nix/daemon-socket/socket
0000000000000000: 00000002 00000000 00010000 0005 01 21850 /home/a person/.agent/agent.sock
0000000000000000: 00000002 00000000 00010000 0001 01 23011 @/tmp/.X11-unix/X0
0000000000000000: 00000003 00000000 00000000 0001 03 36021
0000000000000000: 00000002 00000000 00010000 0001 01 23012 beside-its-program.sock
";
        assert_eq!(
            paths_in(table),
            [
                PathBuf::from("/home/a person/.agent/agent.sock"),
                PathBuf::from("/nix/var/nix/daemon-socket/socket"),
            ]
        );
    }
}

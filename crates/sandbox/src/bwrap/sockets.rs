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
//! The table keeps the path where a program opened its socket, and many open it aside and then move
//! it to its place, so that nobody finds it before it is ready. So where the table names nothing,
//! the sockets around that path are taken for the one that moved.
//!
//! What the table does not say stays in sight: a socket opened after the box starts, one that was
//! moved farther, one that was named by a path relative to its program, and one of a program with
//! another network that shares its files.

use std::collections::BTreeSet;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};

/// Where the kernel tells the sockets that are open.
const TABLE: &str = "/proc/net/unix";

/// Where the sockets that are open on this machine are. Another system hides them by other means,
/// and has no such table.
pub(super) fn open_on_this_machine() -> std::io::Result<BTreeSet<PathBuf>> {
    if cfg!(not(target_os = "linux")) {
        return Ok(BTreeSet::new());
    }
    let table = std::fs::read(TABLE).map_err(|error| {
        std::io::Error::new(error.kind(), format!("cannot read `{TABLE}`: {error}"))
    })?;
    let (mut sockets, moved): (BTreeSet<_>, BTreeSet<_>) =
        paths_in(&String::from_utf8_lossy(&table))
            .into_iter()
            .partition(|path| path.exists());
    let folders: BTreeSet<&Path> = moved.iter().flat_map(|path| folders_around(path)).collect();
    sockets.extend(folders.into_iter().flat_map(sockets_of));
    Ok(sockets)
}

/// Where a socket that is no longer at `path` can be: beside it, or one folder up when it had a
/// folder of its own. That folder can be gone too, and then the first that is there stands for it.
fn folders_around(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors()
        .skip(1)
        .skip_while(|folder| !folder.is_dir())
        .take(2)
}

/// The sockets that stand in `folder`. One that cannot be read shows none to the box either.
fn sockets_of(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_socket()))
        .map(|entry| entry.path())
        .collect()
}

/// The paths of `table`. A line has the numbers of a socket, and then its path when it has one. A
/// name that starts with `@` is no path, and it is of one network.
fn paths_in(table: &str) -> BTreeSet<PathBuf> {
    table
        .lines()
        .filter_map(|line| line.split_once(" /"))
        .map(|(_, path)| PathBuf::from(format!("/{path}")))
        .collect()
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
                "/home/a person/.agent/agent.sock",
                "/nix/var/nix/daemon-socket/socket"
            ]
            .map(PathBuf::from)
            .into()
        );
    }

    /// A program opens its socket under another name, or in a folder of its own that it then
    /// removes or keeps. The table names the path that it had.
    #[test]
    fn a_socket_that_moved_is_found_near_the_path_that_it_had() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(root.join("beside.txt"), "").unwrap();
        for (opened, own_folder_stays) in [("s.new", true), (".new/s", false), (".new/s", true)] {
            let (opened, placed) = (root.join(opened), root.join("s"));
            let own_folder = opened.parent().unwrap();
            std::fs::create_dir_all(own_folder).unwrap();
            let _listener = std::os::unix::net::UnixListener::bind(&opened).unwrap();
            std::fs::rename(&opened, &placed).unwrap();
            if !own_folder_stays {
                std::fs::remove_dir(own_folder).unwrap();
            }
            let found: Vec<PathBuf> = folders_around(&opened).flat_map(sockets_of).collect();
            assert!(found.contains(&placed), "{opened:?}: {found:?}");
            assert!(!found.contains(&root.join("beside.txt")), "{found:?}");
            std::fs::remove_file(&placed).unwrap();
        }
    }
}

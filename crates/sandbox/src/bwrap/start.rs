//! The thread that starts the boxes of Linux.
//!
//! `bwrap --die-with-parent` ends a box together with its daemon, and the kernel takes for the
//! parent of a process the thread that started it. The threads of a runtime come and go, and one
//! that kept something waiting ends a few seconds later with every box that it started. So one
//! thread starts them all, and it lives for as long as the daemon does.
//!
//! `bwrap` reads its filter and its options from two descriptors, which no other program inherits.
//! The options are not arguments because the variables of the box are among them, the keys of the
//! person and of the session too, and any account of the machine reads the arguments of a process.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{mpsc, Mutex, PoisonError};

use command_fds::CommandFdExt;
use tokio::process::{Child, Command};
use tokio::runtime::Handle;

/// A box to start, and where whoever asked for it waits.
struct Order {
    bwrap: Command,
    options: Vec<String>,
    arguments: Vec<String>,
    runtime: Handle,
    answer: mpsc::Sender<io::Result<Child>>,
}

/// Starts `bwrap` with its filter, `options` and `arguments`.
pub(crate) fn start(
    bwrap: Command,
    options: Vec<String>,
    arguments: Vec<String>,
) -> io::Result<Child> {
    let gone = || io::Error::other("the thread that starts the boxes ended");
    let (answer, started) = mpsc::channel();
    let order = Order {
        bwrap,
        options,
        arguments,
        runtime: Handle::current(),
        answer,
    };
    orders()?.send(order).map_err(|_| gone())?;
    yunta_blocking::run(|| started.recv()).map_err(|_| gone())?
}

/// Where the thread takes its orders. The first box starts it.
fn orders() -> io::Result<mpsc::Sender<Order>> {
    static ORDERS: Mutex<Option<mpsc::Sender<Order>>> = Mutex::new(None);
    let mut orders = ORDERS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(orders) = &*orders {
        return Ok(orders.clone());
    }
    let (sender, taken) = mpsc::channel();
    std::thread::Builder::new()
        .name("starts-boxes".to_string())
        .spawn(move || taken.into_iter().for_each(carry_out))?;
    Ok(orders.insert(sender).clone())
}

fn carry_out(order: Order) {
    let Order {
        mut bwrap,
        options,
        arguments,
        runtime,
        answer,
    } = order;
    let _runtime = runtime.enter();
    let started = descriptor_of(&super::seccomp::filter()).and_then(|filter| {
        let options = descriptor_of(&one_after_the_other(options)?)?;
        bwrap
            .args(["--seccomp", &filter.as_raw_fd().to_string()])
            .args(["--args", &options.as_raw_fd().to_string()])
            .args(arguments)
            .preserved_fds(vec![filter, options])
            .spawn()
    });
    // best-effort: a box that nobody waits for ends here, with the answer.
    let _ = answer.send(started);
}

/// A descriptor that reads `bytes`, and that a program has only when it is handed over.
fn descriptor_of(bytes: &[u8]) -> io::Result<OwnedFd> {
    let file = rustix::fs::memfd_create("for-bwrap", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = File::from(file);
    file.write_all(bytes)?;
    file.rewind()?;
    Ok(file.into())
}

/// `options` as `bwrap --args` reads them, where a zero ends each one. An option with a zero inside
/// is an error: what follows it would be an option of its own.
fn one_after_the_other(options: Vec<String>) -> io::Result<Vec<u8>> {
    let mut all = Vec::new();
    for option in options {
        all.extend(CString::new(option)?.into_bytes_with_nul());
    }
    Ok(all)
}

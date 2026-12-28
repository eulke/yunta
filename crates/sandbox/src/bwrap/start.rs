//! The thread that starts the boxes of Linux.
//!
//! `bwrap --die-with-parent` ends a box together with its daemon, and the kernel takes for the
//! parent of a process the thread that started it. The threads of a runtime come and go, and one
//! that kept something waiting ends a few seconds later with every box that it started. So one
//! thread starts them all, and it lives for as long as the daemon does.
//!
//! `bwrap` reads its filter and its options from two descriptors that it inherits. The options are
//! not arguments because the variables of the box are among them, the keys of the person and of the
//! session too, and any account of the machine reads the arguments of a process.
//!
//! Every program that starts while the descriptors are open inherits them. So this thread starts
//! the boxes one after the other: one that had those of another could read its keys, and the other
//! would find them begun, or nothing. What another thread starts at that moment can have them too.
//! It runs outside any box, as the person, who can read the variables of a box anyway.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::AsRawFd;
use std::sync::{mpsc, Mutex, PoisonError};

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
    let started = handed(&super::seccomp::filter()).and_then(|filter| {
        let options = handed(&one_after_the_other(options)?)?;
        bwrap
            .args(["--seccomp", &filter.as_raw_fd().to_string()])
            .args(["--args", &options.as_raw_fd().to_string()])
            .args(arguments)
            .spawn()
    });
    // best-effort: a box that nobody waits for ends here, with the answer.
    let _ = answer.send(started);
}

/// `bytes` in a descriptor for the one `bwrap` that starts while this is open.
fn handed(bytes: &[u8]) -> io::Result<File> {
    // Without `CLOEXEC`, because this is the way it reaches `bwrap`.
    let file = rustix::fs::memfd_create("for-bwrap", rustix::fs::MemfdFlags::empty())?;
    let mut file = File::from(file);
    file.write_all(bytes)?;
    file.rewind()?;
    Ok(file)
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

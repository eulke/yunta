//! The thread that starts the boxes of Linux.
//!
//! `bwrap --die-with-parent` ends a box together with its daemon, and the kernel takes for the
//! parent of a process the thread that started it. The threads of a runtime come and go, and one
//! that kept something waiting ends a few seconds later with every box that it started. So one
//! thread starts them all, and it lives for as long as the daemon does.
//!
//! It starts them one after the other, which their filter needs. `bwrap` reads the filter from a
//! descriptor that it inherits, and so does every other program that starts while the descriptor
//! is open. A box that had the one of another could read from it, and the other `bwrap` would find
//! the filter begun, or nothing.

use std::io;
use std::sync::{mpsc, Mutex, PoisonError};

use tokio::process::{Child, Command};
use tokio::runtime::Handle;

use super::seccomp::OpenFilter;

/// A box to start, and where whoever asked for it waits.
struct Order {
    bwrap: Command,
    arguments: Vec<String>,
    runtime: Handle,
    answer: mpsc::Sender<io::Result<Child>>,
}

/// Starts `bwrap` with its filter and `arguments`.
pub(crate) fn start(bwrap: Command, arguments: Vec<String>) -> io::Result<Child> {
    let gone = || io::Error::other("the thread that starts the boxes ended");
    let (answer, started) = mpsc::channel();
    let order = Order {
        bwrap,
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
        arguments,
        runtime,
        answer,
    } = order;
    let _runtime = runtime.enter();
    let started =
        OpenFilter::new().and_then(|filter| bwrap.args(filter.arguments()).args(arguments).spawn());
    // best-effort: a box that nobody waits for ends here, with the answer.
    let _ = answer.send(started);
}

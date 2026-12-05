//! Level-triggered Unix terminal input reader over `nix::poll` and direct
//! non-blocking `stdin` reads.

mod parse;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::Event;
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use parse::{needs_esc_grace, parse_buffered_with};

/// Interval between `TIOCGWINSZ` size checks while awaiting terminal input.
const RESIZE_CHECK_SLICE: Duration = Duration::from_millis(25);

/// Grace period for disambiguating a bare Escape key from an incoming sequence.
const ESC_GRACE: Duration = Duration::from_millis(20);

/// Upper bound on bytes drained from `stdin` in a single read batch.
const MAX_READ_BATCH: usize = 64 * 1024;

/// Initial capacity of the raw byte staging buffer for incoming terminal reads.
const INITIAL_BUF_CAP: usize = 256;

/// Initial capacity of the parsed terminal event queue.
const INITIAL_QUEUE_CAP: usize = 16;

/// Byte chunk size for each `read(2)` call while draining `stdin`.
const READ_CHUNK_BYTES: usize = 4096;

/// Poll slice duration used by the background terminal reader loop.
const READER_SLICE: Duration = Duration::from_millis(25);

/// Joins the background Unix terminal reader thread cleanly on drop.
pub(crate) struct ReaderGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            // best-effort: a joining worker exits within one poll slice once `stop` is visible.
            let _ = handle.join();
        }
    }
}

/// Spawns a background reader thread pushing decoded terminal events into an
/// unbounded channel and returning `BrokenPipe` when the PTY master closes.
pub(crate) fn spawn_reader() -> io::Result<(ReaderGuard, UnboundedReceiver<io::Result<Event>>)> {
    let mut events = UnixTerminalEvents::new()?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = std::thread::Builder::new()
        .name("yunta-tui-events".to_string())
        .spawn(move || reader_loop(&mut events, &thread_stop, &tx))?;
    Ok((
        ReaderGuard {
            stop,
            handle: Some(handle),
        },
        rx,
    ))
}

fn reader_loop(
    events: &mut UnixTerminalEvents,
    stop: &AtomicBool,
    tx: &mpsc::UnboundedSender<io::Result<Event>>,
) {
    while !stop.load(Ordering::Acquire) {
        match events.poll_next(READER_SLICE) {
            Ok(Some(first)) => {
                if tx.send(Ok(first)).is_err() || !drain_queued(events, tx) {
                    break;
                }
            }
            Ok(None) => {}
            Err(err) => {
                // best-effort: channel receiver may already be dropped during shutdown.
                let _ = tx.send(Err(err));
                break;
            }
        }
    }
}

fn drain_queued(
    events: &mut UnixTerminalEvents,
    tx: &mpsc::UnboundedSender<io::Result<Event>>,
) -> bool {
    loop {
        match events.try_next() {
            Ok(Some(ev)) => {
                if tx.send(Ok(ev)).is_err() {
                    return false;
                }
            }
            Ok(None) => return true,
            Err(err) => {
                // best-effort: channel receiver may already be dropped during shutdown.
                let _ = tx.send(Err(err));
                return false;
            }
        }
    }
}

struct UnixTerminalEvents {
    input: File,
    buf: Vec<u8>,
    queued: VecDeque<Event>,
    last_size: (u16, u16),
    saw_eof: bool,
}

impl UnixTerminalEvents {
    fn new() -> io::Result<Self> {
        let owned = io::stdin().as_fd().try_clone_to_owned()?;
        let input = File::from(owned);
        let last_size = crossterm::terminal::size()?;
        Ok(Self {
            input,
            buf: Vec::with_capacity(INITIAL_BUF_CAP),
            queued: VecDeque::with_capacity(INITIAL_QUEUE_CAP),
            last_size,
            saw_eof: false,
        })
    }

    fn poll_next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        if let Some(ev) = self.pop_or_flush_eof()? {
            return Ok(Some(ev));
        }
        if !self.saw_eof {
            self.read_nonblocking_and_parse(timeout.is_zero())?;
            self.check_resize()?;
            if let Some(ev) = self.queued.pop_front() {
                return Ok(Some(ev));
            }
        }
        if self.saw_eof && self.buf.is_empty() {
            return Err(broken_pipe());
        }
        if timeout.is_zero() {
            return Ok(None);
        }
        self.wait_for_next(Instant::now() + timeout)
    }

    fn pop_or_flush_eof(&mut self) -> io::Result<Option<Event>> {
        if let Some(ev) = self.queued.pop_front() {
            return Ok(Some(ev));
        }
        if self.saw_eof && !self.buf.is_empty() {
            parse_buffered_with(&mut self.buf, &mut self.queued, false, false);
            return Ok(self.queued.pop_front());
        }
        Ok(None)
    }

    fn wait_for_next(&mut self, deadline: Instant) -> io::Result<Option<Event>> {
        loop {
            self.check_resize()?;
            if let Some(ev) = self.queued.pop_front() {
                return Ok(Some(ev));
            }
            if self.saw_eof && self.buf.is_empty() {
                return Err(broken_pipe());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(self.flush_esc_grace());
            }
            let slice = match needs_esc_grace(&self.buf) {
                true => remaining.min(ESC_GRACE),
                false => remaining.min(RESIZE_CHECK_SLICE),
            };
            if let Some(ev) = self.poll_slice(slice)? {
                return Ok(Some(ev));
            }
        }
    }

    fn poll_slice(&mut self, slice: Duration) -> io::Result<Option<Event>> {
        let mut fds = [PollFd::new(self.input.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, to_poll_timeout(slice)) {
            Err(Errno::EINTR) => Ok(None),
            Err(err) => Err(io::Error::from(err)),
            Ok(0) => Ok(self.flush_esc_grace()),
            Ok(_) => self.handle_poll_revents(fds[0].revents().unwrap_or(PollFlags::empty())),
        }
    }

    fn handle_poll_revents(&mut self, revents: PollFlags) -> io::Result<Option<Event>> {
        if revents.contains(PollFlags::POLLIN) {
            self.drain_available_bytes()?;
            parse_buffered_with(
                &mut self.buf,
                &mut self.queued,
                !self.saw_eof,
                !self.saw_eof,
            );
            if !self.saw_eof && needs_esc_grace(&self.buf) && self.queued.is_empty() {
                self.finish_incomplete_sequence()?;
            }
            self.check_resize()?;
            if let Some(ev) = self.queued.pop_front() {
                return Ok(Some(ev));
            }
            if self.saw_eof && self.buf.is_empty() {
                return Err(broken_pipe());
            }
        } else if revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
        {
            self.saw_eof = true;
            parse_buffered_with(&mut self.buf, &mut self.queued, false, false);
            if let Some(ev) = self.queued.pop_front() {
                return Ok(Some(ev));
            }
            return Err(broken_pipe());
        }
        Ok(None)
    }

    fn flush_esc_grace(&mut self) -> Option<Event> {
        if needs_esc_grace(&self.buf) {
            parse_buffered_with(&mut self.buf, &mut self.queued, !self.saw_eof, false);
            return self.queued.pop_front();
        }
        None
    }

    fn try_next(&mut self) -> io::Result<Option<Event>> {
        if let Some(ev) = self.queued.pop_front() {
            return Ok(Some(ev));
        }
        if self.saw_eof {
            if !self.buf.is_empty() {
                parse_buffered_with(&mut self.buf, &mut self.queued, false, false);
                if let Some(ev) = self.queued.pop_front() {
                    return Ok(Some(ev));
                }
            }
            return Err(broken_pipe());
        }
        self.read_nonblocking_and_parse(true)?;
        self.check_resize()?;
        Ok(self.queued.pop_front())
    }

    fn read_nonblocking_and_parse(&mut self, wait_esc_grace: bool) -> io::Result<()> {
        let mut fds = [PollFd::new(self.input.as_fd(), PollFlags::POLLIN)];
        loop {
            match poll(&mut fds, PollTimeout::ZERO) {
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
                Ok(0) => {
                    self.finish_pending_buf(wait_esc_grace)?;
                    return Ok(());
                }
                Ok(_) => {
                    return self.on_immediate_poll(
                        fds[0].revents().unwrap_or(PollFlags::empty()),
                        wait_esc_grace,
                    );
                }
            }
        }
    }

    fn finish_pending_buf(&mut self, wait_esc_grace: bool) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        if wait_esc_grace && needs_esc_grace(&self.buf) {
            self.finish_incomplete_sequence()?;
        } else {
            parse_buffered_with(&mut self.buf, &mut self.queued, true, true);
        }
        Ok(())
    }

    fn on_immediate_poll(&mut self, revents: PollFlags, wait_esc_grace: bool) -> io::Result<()> {
        if revents.contains(PollFlags::POLLIN) {
            self.drain_available_bytes()?;
            parse_buffered_with(
                &mut self.buf,
                &mut self.queued,
                !self.saw_eof,
                !self.saw_eof,
            );
            if !self.saw_eof
                && wait_esc_grace
                && needs_esc_grace(&self.buf)
                && self.queued.is_empty()
            {
                self.finish_incomplete_sequence()?;
            }
            self.check_resize()?;
            if self.saw_eof && self.buf.is_empty() && self.queued.is_empty() {
                return Err(broken_pipe());
            }
            return Ok(());
        }
        if revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL) {
            self.saw_eof = true;
            parse_buffered_with(&mut self.buf, &mut self.queued, false, false);
            if self.queued.is_empty() {
                return Err(broken_pipe());
            }
        }
        Ok(())
    }

    fn finish_incomplete_sequence(&mut self) -> io::Result<()> {
        let grace_end = Instant::now() + ESC_GRACE;
        while needs_esc_grace(&self.buf) && self.queued.is_empty() && !self.saw_eof {
            let remaining = grace_end.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !self.poll_grace_step(remaining)? {
                break;
            }
        }
        if self.queued.is_empty() && !self.buf.is_empty() {
            parse_buffered_with(&mut self.buf, &mut self.queued, !self.saw_eof, false);
        }
        Ok(())
    }

    fn poll_grace_step(&mut self, remaining: Duration) -> io::Result<bool> {
        let mut fds = [PollFd::new(self.input.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, to_poll_timeout(remaining)) {
            Err(Errno::EINTR) => Ok(true),
            Err(err) => Err(io::Error::from(err)),
            Ok(0) => Ok(false),
            Ok(_) => {
                let revents = fds[0].revents().unwrap_or(PollFlags::empty());
                if revents.contains(PollFlags::POLLIN) {
                    self.drain_available_bytes()?;
                    parse_buffered_with(
                        &mut self.buf,
                        &mut self.queued,
                        !self.saw_eof,
                        !self.saw_eof,
                    );
                    Ok(true)
                } else {
                    if revents
                        .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
                    {
                        self.saw_eof = true;
                    }
                    Ok(false)
                }
            }
        }
    }

    fn drain_available_bytes(&mut self) -> io::Result<()> {
        let mut tmp = [0u8; READ_CHUNK_BYTES];
        let mut total = 0usize;
        loop {
            match self.input.read(&mut tmp) {
                Ok(0) => {
                    self.saw_eof = true;
                    break;
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    total += n;
                    if total >= MAX_READ_BATCH {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    self.saw_eof = true;
                    if self.buf.is_empty() && self.queued.is_empty() {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, err));
                    }
                    break;
                }
            }
            if !self.more_pollin()? {
                break;
            }
        }
        Ok(())
    }

    fn more_pollin(&mut self) -> io::Result<bool> {
        let mut fds = [PollFd::new(self.input.as_fd(), PollFlags::POLLIN)];
        loop {
            match poll(&mut fds, PollTimeout::ZERO) {
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
                Ok(0) => return Ok(false),
                Ok(_) => {
                    let revents = fds[0].revents().unwrap_or(PollFlags::empty());
                    if revents.contains(PollFlags::POLLIN) {
                        return Ok(true);
                    }
                    if revents
                        .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
                    {
                        self.saw_eof = true;
                    }
                    return Ok(false);
                }
            }
        }
    }

    fn check_resize(&mut self) -> io::Result<()> {
        match crossterm::terminal::size() {
            Ok(size) => {
                if size != self.last_size {
                    self.last_size = size;
                    self.queued.push_back(Event::Resize(size.0, size.1));
                }
                Ok(())
            }
            Err(err) => {
                if !self.queued.is_empty() || !self.buf.is_empty() || self.has_pollin()? {
                    return Ok(());
                }
                self.ensure_alive()?;
                Err(err)
            }
        }
    }

    fn has_pollin(&self) -> io::Result<bool> {
        let mut fds = [PollFd::new(self.input.as_fd(), PollFlags::POLLIN)];
        loop {
            match poll(&mut fds, PollTimeout::ZERO) {
                Ok(0) => return Ok(false),
                Ok(_) => {
                    return Ok(fds[0]
                        .revents()
                        .unwrap_or(PollFlags::empty())
                        .contains(PollFlags::POLLIN));
                }
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }

    fn ensure_alive(&self) -> io::Result<()> {
        let mut fds = [PollFd::new(self.input.as_fd(), PollFlags::POLLIN)];
        loop {
            match poll(&mut fds, PollTimeout::ZERO) {
                Ok(_) => {
                    let revents = fds[0].revents().unwrap_or(PollFlags::empty());
                    if revents
                        .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
                    {
                        return Err(broken_pipe());
                    }
                    return Ok(());
                }
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }
}

fn broken_pipe() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "terminal input closed")
}

fn to_poll_timeout(timeout: Duration) -> PollTimeout {
    if timeout.is_zero() {
        PollTimeout::ZERO
    } else if let Ok(ms) = u32::try_from(timeout.as_millis()) {
        PollTimeout::try_from(ms.max(1)).unwrap_or(PollTimeout::MAX)
    } else {
        PollTimeout::MAX
    }
}

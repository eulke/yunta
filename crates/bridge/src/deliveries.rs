//! The events of a tool that a bridge handled, and the messages it left there.
//!
//! A tool sends an event again when it is not sure that it arrived, also after the bridge started
//! again. What people ask counts once in the server too, by the same names. This is for the rest: an
//! event that brings nothing to the server, and a message that would be in the tool twice.
//!
//! The names of events and those of messages are kept together, so the two have to differ.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use yunta_protocol::error::ProtocolError;

/// Names kept: days of a busy tool, in less than a megabyte.
const KEPT: usize = 4_096;

/// What was handled, the oldest first, and what is being handled now.
#[derive(Default)]
struct Names {
    in_order: VecDeque<String>,
    handled: BTreeSet<String>,
    at_work: BTreeSet<String>,
}

impl Names {
    fn add(&mut self, name: &str) {
        if !self.handled.insert(name.to_owned()) {
            return;
        }
        self.in_order.push_back(name.to_owned());
        while self.in_order.len() > KEPT {
            if let Some(oldest) = self.in_order.pop_front() {
                self.handled.remove(&oldest);
            }
        }
    }
}

/// The names of what was handled, in a file when the bridge has one, so that a restart forgets none.
pub struct Deliveries {
    names: Mutex<Names>,
    /// Held from the write of a name in the file until it is counted.
    writing: tokio::sync::Mutex<()>,
    file: Option<PathBuf>,
}

/// A name that nobody else handles meanwhile. Dropped, it is free again, also when the tool hung up
/// and nobody waits for its event any more.
struct AtWork<'a> {
    deliveries: &'a Deliveries,
    name: &'a str,
}

impl Drop for AtWork<'_> {
    fn drop(&mut self) {
        self.deliveries.names().at_work.remove(self.name);
    }
}

impl Deliveries {
    /// Reads those that `file` names. One that cannot be read counts as empty.
    pub async fn open(file: Option<PathBuf>) -> Self {
        let mut names = Names::default();
        if let Some(file) = &file {
            let kept = tokio::fs::read_to_string(file).await.unwrap_or_default();
            for name in kept.lines().map(str::trim).filter(|name| !name.is_empty()) {
                names.add(name);
            }
        }
        Self {
            names: Mutex::new(names),
            writing: tokio::sync::Mutex::default(),
            file,
        }
    }

    /// Handles the `event` of the tool that has this `name`, which counts from then on. `None` when
    /// it was handled, or is at work now. One that fails, or that the file cannot keep, is left for
    /// the next time it comes.
    pub async fn handle<Done>(
        &self,
        name: &str,
        event: impl Future<Output = Result<Done, ProtocolError>>,
    ) -> Result<Option<Done>, ProtocolError> {
        let Some(_at_work) = self.begin(name) else {
            return Ok(None);
        };
        let done = event.await?;
        let _writing = self.writing.lock().await;
        self.write_with(name).await?;
        self.names().add(name);
        Ok(Some(done))
    }

    /// Leaves `message` in the tool, unless the one that has this `name` is there already. It counts
    /// as there also when the file cannot keep it: whoever reads it would get it twice.
    pub async fn once(
        &self,
        name: &str,
        message: impl Future<Output = Result<(), ProtocolError>>,
    ) -> Result<(), ProtocolError> {
        let Some(_at_work) = self.begin(name) else {
            return Ok(());
        };
        message.await?;
        let _writing = self.writing.lock().await;
        let written = self.write_with(name).await;
        self.names().add(name);
        written
    }

    /// `None` when `name` was handled, or is at work now.
    fn begin<'a>(&'a self, name: &'a str) -> Option<AtWork<'a>> {
        let mut names = self.names();
        if names.handled.contains(name) || !names.at_work.insert(name.to_owned()) {
            return None;
        }
        Some(AtWork {
            deliveries: self,
            name,
        })
    }

    fn names(&self) -> MutexGuard<'_, Names> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the file with `name` in it. Whoever calls holds `writing` until `name` is counted, or
    /// the next write would leave it out.
    async fn write_with(&self, name: &str) -> Result<(), ProtocolError> {
        let Some(file) = self.file.clone() else {
            return Ok(());
        };
        let mut kept = String::new();
        for name in self
            .names()
            .in_order
            .iter()
            .map(String::as_str)
            .chain([name])
        {
            kept.push_str(name);
            kept.push('\n');
        }
        let written = tokio::task::spawn_blocking(move || write_whole(&file, &kept)).await;
        let written = written.unwrap_or_else(|lost| Err(std::io::Error::other(lost)));
        written.map_err(|error| {
            ProtocolError::internal(format!("cannot keep what the bridge handled: {error}"))
        })
    }
}

/// Writes `text` in `file` so that whoever reads it later finds all of it, or what was there before.
fn write_whole(file: &Path, text: &str) -> std::io::Result<()> {
    let folder = file
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty());
    let folder = folder.unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(folder)?;
    let new = file.with_extension("tmp");
    let mut writing = std::fs::File::create(&new)?;
    writing.write_all(text.as_bytes())?;
    writing.sync_all()?;
    std::fs::rename(&new, file)?;
    // Windows opens no folder as a file.
    if cfg!(unix) {
        std::fs::File::open(folder)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::task::JoinSet;

    /// Whether the event `name` is handled now, because it was not before.
    async fn is_handled(deliveries: &Deliveries, name: &str) -> bool {
        let handled = deliveries.handle(name, async { Ok(()) }).await;
        handled.unwrap().is_some()
    }

    async fn refused() -> Result<(), ProtocolError> {
        Err(ProtocolError::internal("the tool is down"))
    }

    #[tokio::test]
    async fn an_event_counts_once_also_after_a_restart() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("state").join("deliveries.log");
        let deliveries = Deliveries::open(Some(file.clone())).await;
        let event = async {
            assert!(!is_handled(&deliveries, "one").await, "it is at work");
            Ok("done")
        };
        let done = deliveries.handle("one", event).await.unwrap();
        assert_eq!(done, Some("done"));
        assert!(!is_handled(&deliveries, "one").await);

        assert!(deliveries.handle("failed", refused()).await.is_err());
        let again = Deliveries::open(Some(file)).await;
        assert!(!is_handled(&again, "one").await);
        for deliveries in [deliveries, again] {
            assert!(is_handled(&deliveries, "failed").await);
        }
    }

    /// A tool hangs up on a bridge that takes long, and sends the event again.
    #[tokio::test]
    async fn an_event_that_nobody_waits_for_any_more_can_come_again() {
        let deliveries = Deliveries::open(None).await;
        tokio::select! {
            biased;
            _ = deliveries.handle("slow", std::future::pending::<Result<(), _>>()) => {}
            handled = is_handled(&deliveries, "slow") => assert!(!handled, "it is at work"),
        }
        assert!(is_handled(&deliveries, "slow").await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_handled_at_the_same_time_is_all_kept() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("deliveries.log");
        let deliveries = Arc::new(Deliveries::open(Some(file.clone())).await);
        let mut at_work = JoinSet::new();
        for name in 0..32 {
            let deliveries = Arc::clone(&deliveries);
            at_work.spawn(async move { is_handled(&deliveries, &name.to_string()).await });
        }
        assert_eq!(at_work.join_all().await, [true; 32]);
        let again = Deliveries::open(Some(file)).await;
        for name in 0..32 {
            assert!(!is_handled(&again, &name.to_string()).await, "{name}");
        }
    }

    #[tokio::test]
    async fn only_the_oldest_are_forgotten() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("deliveries.log");
        let many: String = (0..KEPT).map(|n| format!("{n}\n")).collect();
        std::fs::write(&file, many).unwrap();
        let deliveries = Deliveries::open(Some(file.clone())).await;
        assert!(!is_handled(&deliveries, "0").await);
        assert!(is_handled(&deliveries, "new").await);
        let again = Deliveries::open(Some(file)).await;
        for deliveries in [deliveries, again] {
            for (name, is_new) in [("new", false), ("1", false), ("0", true)] {
                assert_eq!(is_handled(&deliveries, name).await, is_new, "{name}");
            }
        }
    }

    /// What could not be kept comes again, but a message that is in the tool already does not.
    #[tokio::test]
    async fn a_file_that_cannot_be_written_loses_no_event_and_repeats_no_message() {
        let folder = tempfile::tempdir().unwrap();
        let taken = folder.path().join("taken");
        std::fs::write(&taken, "a file, not a folder").unwrap();
        let deliveries = Deliveries::open(Some(taken.join("deliveries.log"))).await;

        let mut handled = 0;
        for _ in 0..2 {
            let event = async {
                handled += 1;
                Ok(())
            };
            assert!(deliveries.handle("event", event).await.is_err());
        }
        assert_eq!(handled, 2);

        assert!(deliveries.once("message", async { Ok(()) }).await.is_err());
        let twice = async { panic!("the message is there") };
        deliveries.once("message", twice).await.unwrap();

        for _ in 0..2 {
            assert!(deliveries.once("later", refused()).await.is_err());
        }
    }
}

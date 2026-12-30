//! The events of a tool that a bridge handled, and the messages it left there.
//!
//! A tool sends an event again when it is not sure that it arrived, also after the bridge started
//! again. What people ask counts once in the server too, by the same names. This is for the rest: an
//! event that brings nothing to the server, and a message that would be in the tool twice.
//!
//! A tool can also send an event again while the first one is at work, because it waits only a few
//! seconds. That one can still fail, so the second waits to know, and is handled then.
//!
//! A message whose answer is lost on its way back is in the tool and does not count, so it can be
//! there twice: a tool has no way to say that it has it. Leaving it out could tell nobody.
//!
//! The names of events and those of messages are kept together, so the two have to differ.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::OwnedMutexGuard;
use yunta_protocol::bridges::rule;
use yunta_protocol::error::{ErrorCode, ProtocolError};

/// Names kept: days of a busy tool, in less than a megabyte.
const KEPT: usize = 4_096;

/// What was handled, the oldest first, and what is being handled now.
#[derive(Default)]
struct Names {
    in_order: VecDeque<String>,
    handled: BTreeSet<String>,
    /// Each is held by whoever handles that name, and the others wait for it.
    at_work: BTreeMap<String, Arc<tokio::sync::Mutex<()>>>,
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
pub struct Deliveries(Arc<Kept>);

struct Kept {
    names: Mutex<Names>,
    /// Held from the write of a name in the file until it is counted.
    writing: Mutex<()>,
    file: Option<PathBuf>,
}

impl Kept {
    fn names(&self) -> MutexGuard<'_, Names> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes `name` in the file and counts it. With `also_unwritten`, it counts whatever becomes of
    /// the file.
    fn count(&self, name: &str, also_unwritten: bool) -> std::io::Result<()> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let written = self.write_with(name);
        if written.is_ok() || also_unwritten {
            self.names().add(name);
        }
        written
    }

    /// Writes the file with `name` in it. Whoever calls holds `writing` until `name` is counted, or
    /// the next write would leave it out.
    fn write_with(&self, name: &str) -> std::io::Result<()> {
        let Some(file) = &self.file else {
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
        write_whole(file, &kept)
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
        Self(Arc::new(Kept {
            names: Mutex::new(names),
            writing: Mutex::default(),
            file,
        }))
    }

    /// Handles the `event` of the tool that has this `name`, which counts from then on. One that
    /// fails, or that the file cannot keep, is left for the next time it comes.
    ///
    /// An event that counts already is refused as the server refuses an order that comes again, with
    /// [`rule::DELIVERY_SEEN`]. [`webhook::answer`](crate::webhook::answer) tells the tool that it
    /// arrived.
    pub async fn handle<Done>(
        &self,
        name: &str,
        event: impl Future<Output = Result<Done, ProtocolError>>,
    ) -> Result<Done, ProtocolError> {
        let Some(at_work) = self.begin(name).await else {
            let why = format!("Event `{name}` was already handled.");
            let seen = Some(rule::DELIVERY_SEEN);
            return Err(ProtocolError::new(ErrorCode::Conflict, seen, why));
        };
        let done = event.await?;
        self.count(name, at_work, false).await?;
        Ok(done)
    }

    /// Leaves `message` in the tool, unless the one that has this `name` is there already. It counts
    /// as there also when the file cannot keep it: whoever reads it would get it twice.
    pub async fn once(
        &self,
        name: &str,
        message: impl Future<Output = Result<(), ProtocolError>>,
    ) -> Result<(), ProtocolError> {
        let Some(at_work) = self.begin(name).await else {
            return Ok(());
        };
        message.await?;
        self.count(name, at_work, true).await
    }

    /// Waits until nobody else is at work on `name`, and gives it to the caller alone. `None` when it
    /// was handled by then. Dropped, it is free again, also when the tool hung up and nobody waits
    /// for its event any more.
    async fn begin(&self, name: &str) -> Option<OwnedMutexGuard<()>> {
        let at_work = {
            let mut names = self.0.names();
            names.at_work.retain(|_, held| Arc::strong_count(held) > 1);
            Arc::clone(names.at_work.entry(name.to_owned()).or_default())
        };
        let alone = at_work.lock_owned().await;
        (!self.0.names().handled.contains(name)).then_some(alone)
    }

    /// Counts `name`, whose `at_work` is free after that. What is done stays done, so it counts also when
    /// the tool hangs up in the middle and nobody waits for it any more.
    async fn count(
        &self,
        name: &str,
        at_work: OwnedMutexGuard<()>,
        also_unwritten: bool,
    ) -> Result<(), ProtocolError> {
        let (kept, name) = (Arc::clone(&self.0), name.to_owned());
        let counting = tokio::task::spawn_blocking(move || {
            let written = kept.count(&name, also_unwritten);
            drop(at_work);
            written
        });
        let written = counting.await;
        let written = written.unwrap_or_else(|lost| Err(std::io::Error::other(lost)));
        written.map_err(|error| {
            tracing::warn!(%error, "cannot keep what the bridge handled");
            ProtocolError::internal("Could not record the handled bridge delivery on disk.")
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
    use tokio::sync::oneshot;
    use tokio::task::JoinSet;

    /// Whether the event `name` is handled now, because it was not before.
    async fn is_handled(deliveries: &Deliveries, name: &str) -> bool {
        let Err(seen) = deliveries.handle(name, async { Ok(()) }).await else {
            return true;
        };
        assert_eq!(seen.rule.as_deref(), Some(rule::DELIVERY_SEEN), "{seen}");
        false
    }

    async fn refused() -> Result<(), ProtocolError> {
        Err(ProtocolError::internal("the tool is down"))
    }

    #[tokio::test]
    async fn an_event_counts_once_also_after_a_restart() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("state").join("deliveries.log");
        let deliveries = Deliveries::open(Some(file.clone())).await;
        let done = deliveries.handle("one", async { Ok("done") }).await;
        assert_eq!(done.unwrap(), "done");
        assert!(!is_handled(&deliveries, "one").await);

        assert!(deliveries.handle("failed", refused()).await.is_err());
        let again = Deliveries::open(Some(file)).await;
        assert!(!is_handled(&again, "one").await);
        for deliveries in [deliveries, again] {
            assert!(is_handled(&deliveries, "failed").await);
        }
    }

    /// A tool that gets no answer in time sends the event again while the first one is at work.
    #[tokio::test]
    async fn an_event_that_comes_again_waits_for_the_one_at_work() {
        let deliveries = Deliveries::open(None).await;
        for (name, done) in [("kept", Ok(())), ("lost", refused().await)] {
            let is_lost = done.is_err();
            let (ends, end) = oneshot::channel();
            let first = deliveries.handle(name, async { end.await.unwrap() });
            let second = is_handled(&deliveries, name);
            tokio::pin!(first, second);
            tokio::select! {
                biased;
                _ = &mut first => panic!("{name} is at work"),
                _ = &mut second => panic!("{name} waits for the first"),
                () = std::future::ready(()) => {}
            }
            ends.send(done).unwrap();
            assert_eq!(first.await.is_err(), is_lost, "{name}");
            assert_eq!(second.await, is_lost, "{name}");
        }
    }

    /// A tool hangs up on a bridge that takes long, and sends the event again.
    #[tokio::test]
    async fn an_event_that_nobody_waits_for_any_more_can_come_again() {
        let deliveries = Deliveries::open(None).await;
        tokio::select! {
            biased;
            _ = deliveries.handle("slow", std::future::pending::<Result<(), _>>()) => {}
            () = std::future::ready(()) => {}
        }
        assert!(is_handled(&deliveries, "slow").await);
    }

    /// The file is written in a thread for files, and here there is one, which is busy until it is freed.
    #[test]
    fn an_event_counts_also_when_the_tool_hangs_up_while_it_is_written_down() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build();
        runtime.unwrap().block_on(async {
            let folder = tempfile::tempdir().unwrap();
            let file = folder.path().join("deliveries.log");
            let deliveries = Deliveries::open(Some(file.clone())).await;
            let (frees, freed) = std::sync::mpsc::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || freed.recv());
            tokio::select! {
                biased;
                _ = deliveries.handle("one", async { Ok(()) }) => panic!("it is written down"),
                () = std::future::ready(()) => {}
            }
            frees.send(()).unwrap();
            busy.await.unwrap().unwrap();

            assert!(is_handled(&deliveries, "two").await);
            let again = Deliveries::open(Some(file)).await;
            for deliveries in [deliveries, again] {
                for name in ["one", "two"] {
                    assert!(!is_handled(&deliveries, name).await, "{name}");
                }
            }
        });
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

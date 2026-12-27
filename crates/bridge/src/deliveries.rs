//! The events of a tool that a bridge handled, and the messages it left there.
//!
//! A tool sends an event again when it is not sure that it arrived, also after the bridge started
//! again. What people ask counts once in the server too, by the same names. This is for the rest: an
//! event that brings nothing to the server, and a message that would be in the tool twice.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use tokio::sync::Mutex;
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
        self.at_work.remove(name);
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
    writing: Mutex<()>,
    file: Option<PathBuf>,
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
            writing: Mutex::default(),
            file,
        }
    }

    /// Takes `name` to handle it. `false` when it was handled, or is at work now.
    pub async fn begin(&self, name: &str) -> bool {
        let mut names = self.names.lock().await;
        !names.handled.contains(name) && names.at_work.insert(name.to_owned())
    }

    /// Leaves `name` for the next time it comes, because this one failed.
    pub async fn give_up(&self, name: &str) {
        self.names.lock().await.at_work.remove(name);
    }

    /// Counts `name` as handled, from now on and after a restart. When the file cannot be written it
    /// is left for the next time it comes.
    pub async fn finish(&self, name: &str) -> Result<(), ProtocolError> {
        let _writing = self.writing.lock().await;
        let written = self.write_with(name).await;
        let mut names = self.names.lock().await;
        match written {
            Ok(()) => names.add(name),
            Err(_) => drop(names.at_work.remove(name)),
        }
        written
    }

    /// Leaves `message` in the tool, unless the one called `name` is there already. It counts as
    /// there also when the file cannot be written: whoever reads it would get it twice.
    pub async fn once<Left>(&self, name: &str, message: Left) -> Result<(), ProtocolError>
    where
        Left: Future<Output = Result<(), ProtocolError>>,
    {
        if !self.begin(name).await {
            return Ok(());
        }
        if let Err(error) = message.await {
            self.give_up(name).await;
            return Err(error);
        }
        let _writing = self.writing.lock().await;
        let written = self.write_with(name).await;
        self.names.lock().await.add(name);
        written
    }

    /// Writes the file with `name` in it. Whoever calls holds `writing` until `name` is counted, or
    /// the next write would leave it out.
    async fn write_with(&self, name: &str) -> Result<(), ProtocolError> {
        let Some(file) = self.file.clone() else {
            return Ok(());
        };
        let mut kept = String::new();
        {
            let names = self.names.lock().await;
            let earlier = names.in_order.iter().map(String::as_str);
            for name in earlier.chain([name]) {
                kept.push_str(name);
                kept.push('\n');
            }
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

    #[tokio::test]
    async fn a_delivery_counts_once_also_after_a_restart() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("state").join("deliveries.log");
        let deliveries = Deliveries::open(Some(file.clone())).await;
        assert!(deliveries.begin("one").await);
        assert!(!deliveries.begin("one").await, "it is at work");
        deliveries.finish("one").await.unwrap();
        assert!(!deliveries.begin("one").await);

        assert!(deliveries.begin("failed").await);
        deliveries.give_up("failed").await;

        let again = Deliveries::open(Some(file)).await;
        assert!(!again.begin("one").await);
        assert!(again.begin("failed").await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_handled_at_the_same_time_is_all_kept() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("deliveries.log");
        let deliveries = Arc::new(Deliveries::open(Some(file.clone())).await);
        let mut at_work = JoinSet::new();
        for name in 0..32 {
            let deliveries = Arc::clone(&deliveries);
            at_work.spawn(async move { deliveries.finish(&name.to_string()).await });
        }
        for done in at_work.join_all().await {
            done.unwrap();
        }
        let again = Deliveries::open(Some(file)).await;
        for name in 0..32 {
            assert!(!again.begin(&name.to_string()).await, "{name}");
        }
    }

    #[tokio::test]
    async fn only_the_oldest_are_forgotten() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("deliveries.log");
        let many: String = (0..KEPT).map(|n| format!("{n}\n")).collect();
        std::fs::write(&file, many).unwrap();
        let deliveries = Deliveries::open(Some(file.clone())).await;
        assert!(!deliveries.begin("0").await);
        assert!(deliveries.begin("new").await);
        deliveries.finish("new").await.unwrap();
        for deliveries in [deliveries, Deliveries::open(Some(file)).await] {
            assert!(!deliveries.begin("new").await);
            assert!(!deliveries.begin("1").await);
            assert!(deliveries.begin("0").await);
        }
    }

    /// What could not be kept comes again, but a message that is in the tool already does not.
    #[tokio::test]
    async fn a_file_that_cannot_be_written_loses_no_event_and_repeats_no_message() {
        let folder = tempfile::tempdir().unwrap();
        let taken = folder.path().join("taken");
        std::fs::write(&taken, "a file, not a folder").unwrap();
        let deliveries = Deliveries::open(Some(taken.join("deliveries.log"))).await;

        assert!(deliveries.begin("event").await);
        assert!(deliveries.finish("event").await.is_err());
        assert!(deliveries.begin("event").await);

        assert!(deliveries.once("message", async { Ok(()) }).await.is_err());
        let twice = async { panic!("the message is there") };
        deliveries.once("message", twice).await.unwrap();

        let refused = async { Err(ProtocolError::internal("the tool is down")) };
        assert!(deliveries.once("later", refused).await.is_err());
        assert!(deliveries.begin("later").await);
    }
}

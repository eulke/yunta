//! The side chat: a person asks about a run, and the run never knows.
//!
//! A question changes nothing in its run. It appends no event, so an answer somebody is signing
//! stays valid; it takes no lease and no session of the run; and what it spends is the person's,
//! not the run's. What answers is a provider CLI in a box that holds the run's tree, a page
//! about the run and no way out, opened for one turn. The page is written before it, from the
//! run's own record, so a CLI that cannot read a file still answers.
//!
//! The conversation belongs to who asks. No event holds it and nothing pushes it: the one way
//! to it is for that person to ask for it, and a CLI that would keep a copy where an agent can
//! read it does not answer at all.
//!
//! Rejected: asking the agent that works on the run. It would answer with better memory, and its
//! session, its context and its budget would carry a conversation the run has to live with.
//! Rejected too: pushing an answer as it grows on a topic, which every subscriber of the run
//! would have to be kept out of. A reader waits with the mark of what it has.
//!
//! Its map:
//!
//! - `chat`: What the three methods do: read the chat, ask, stop.
//! - `exchange`: One question and what came of it, as the store keeps it.
//! - `answering`: A question from the moment it is recorded until its end is.
//! - `in_flight`: The answers this daemon is giving, and how they are told to stop.
//! - `answerer`: Who answers, and every reason why nobody can.
//! - `session`: The one turn, what it says and what it uses.
//! - `scratch`: The directory the CLI works in, and its box.
//! - `files`: What Yunta reads for a CLI that may run nothing.
//! - `gather`: The run, read from the engine.
//! - `brief`: The page about the run, and the files beside it.
//! - `prompt`: How to answer, and the message a question is sent in.
//! - `references`: What an answer can cite, and its words with the markers read out of them.
//! - `rows`: The rows of the run's thread an answer can take its reader to.
//! - `suggestions`: What is worth asking where the run is.
//! - `spending`: What a person's questions use in a day, and what the day allows.
//! - `places`: The directories a text names, taken out of it.
//!
//! To let another CLI answer, give its profile a way to keep no conversation and a light choice
//! in the provider catalog. Nothing here names a CLI.

mod answerer;
mod answering;
mod brief;
mod chat;
mod exchange;
mod files;
mod gather;
mod in_flight;
mod places;
mod prompt;
mod references;
mod rows;
mod scratch;
mod session;
mod spending;
mod suggestions;

use yunta_domain::id::RunId;
use yunta_store::side_chat::SideChatKey;

use crate::thread::RunReader;

pub(crate) use in_flight::SideSessions;

/// 120 s: the longest a person waits for an answer. An exchange still open after it has nobody
/// behind it.
const LOST_AFTER_MS: i64 = 120_000;

/// Who reads a chat, as the daemon knows them. No caller can say it is somebody else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader {
    pub person: Person,
    /// Who they are to the run, so that the chat says where it is in the words of its thread.
    pub of_run: RunReader,
    /// Can act on the run, which asking takes: it spends.
    pub can_ask: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Person {
    /// Whoever sits at the daemon's machine.
    Local,
    /// Somebody the daemon authenticated.
    Named(String),
}

impl Person {
    /// The name the chat is kept under. A person called `local` is not the local one.
    fn key(&self) -> String {
        match self {
            Self::Local => "local".to_string(),
            Self::Named(name) => format!("name:{name}"),
        }
    }

    /// The name Yunta's gateway writes beside what the person spends.
    fn name(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Named(name) => name,
        }
    }
}

impl Reader {
    fn chat_about(&self, run: &RunId) -> SideChatKey {
        SideChatKey {
            run: run.clone(),
            person: self.person.key(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_can_be_called_the_local_person() {
        assert_ne!(
            Person::Local.key(),
            Person::Named("local".to_string()).key()
        );
        assert_ne!(
            Person::Local.key(),
            Person::Named("name:local".to_string()).key()
        );
    }
}

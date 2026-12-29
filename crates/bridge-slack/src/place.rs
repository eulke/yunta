//! Where in Slack something is asked for: a channel of a team, and the thread when it is in one.
//!
//! Slack names the team, a workspace of its own, in every request. The bridge writes it in all that
//! Yunta keeps for it, the references of its runs, the fact that rules read and the accounts of
//! people. The rejected way was the channel and the person alone: one server can hear from several
//! teams of Slack, and a rule or a link that somebody wrote for one would then hold in all of them.

use std::fmt;

use serde::{Deserialize, Serialize};
use yunta_bridge::domain::id::FactName;
use yunta_bridge::domain::ingestion::Facts;
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::protocol::views::RunView;
use yunta_bridge::{Bridge, Person};

/// The channel something is asked for in, `T012/C345`.
pub(crate) const CHANNEL: FactName = FactName::from_static("channel");

/// `T012/C345`, or `T012/C345/1718.0042` in a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    team: String,
    channel: String,
    /// The time of the first message of the thread, which is how Slack names one.
    thread: Option<String>,
}

impl Place {
    /// The place a request of Slack comes from. A request that does not say its team or its channel
    /// is refused: it would be taken for one of another place.
    pub(crate) fn of_request(
        team: Option<&str>,
        channel: Option<&str>,
        thread: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        let thread = thread.map(str::trim).filter(|thread| !thread.is_empty());
        Ok(Self {
            team: named("team", team)?,
            channel: named("channel", channel)?,
            thread: thread.map(str::to_owned),
        })
    }

    /// The channel that somebody writes as `T012/C345`.
    #[must_use]
    pub fn of_channel(written: &str) -> Option<Self> {
        let (team, channel) = written.split_once('/')?;
        Self::of_request(Some(team), Some(channel), None).ok()
    }

    /// Where `run` is told: its thread, or the channel it was asked for in while it has none. `None`
    /// for a run that nobody asked for in Slack and nothing was said of here.
    pub(crate) fn of_run(bridge: &Bridge, run: &RunView) -> Option<Self> {
        bridge.things_of(run).filter_map(Self::read).last()
    }

    /// The channel that `run` was asked for in. A run that is only told in Slack was asked for in
    /// none: all it has here is its thread.
    pub(crate) fn asked_in(bridge: &Bridge, run: &RunView) -> Option<Self> {
        let first = bridge.things_of(run).find_map(Self::read);
        first.filter(|first| first.thread.is_none())
    }

    /// Reads what [`named`](Self::named) writes. A request in no thread has its own name where the
    /// thread would be, and is told apart by how Slack writes a time.
    fn read(written: &str) -> Option<Self> {
        let mut parts = written.splitn(3, '/');
        let (team, channel, last) = (parts.next()?, parts.next()?, parts.next());
        if team.is_empty() || channel.is_empty() {
            return None;
        }
        Some(Self {
            team: team.into(),
            channel: channel.into(),
            thread: last.filter(|last| is_time(last)).map(str::to_owned),
        })
    }

    pub(crate) fn team(&self) -> &str {
        &self.team
    }

    pub(crate) fn channel(&self) -> &str {
        &self.channel
    }

    pub(crate) fn thread(&self) -> Option<&str> {
        self.thread.as_deref()
    }

    /// The channel, also from a thread of it.
    pub(crate) fn whole_channel(&self) -> Self {
        Self {
            thread: None,
            ..self.clone()
        }
    }

    /// The thread that begins at the message of this channel that has this `time`.
    pub(crate) fn thread_from(&self, time: &str) -> Self {
        Self {
            thread: Some(time.to_owned()),
            ..self.clone()
        }
    }

    /// Whether both are in one channel, in a thread of it or not.
    pub(crate) fn shares_channel_with(&self, other: &Self) -> bool {
        self.team == other.team && self.channel == other.channel
    }

    /// The channel as a rule asks for it.
    pub(crate) fn channel_fact(&self) -> String {
        format!("{}/{}", self.team, self.channel)
    }

    /// What Yunta knows of whatever is asked for here.
    pub(crate) fn facts(&self) -> Facts {
        Facts::from([(CHANNEL, self.channel_fact().into())])
    }

    /// How a `request` made here is named: by its thread, where everything else about it is said, or
    /// by itself when it is in none.
    pub(crate) fn named(&self, request: &str) -> String {
        match self.thread {
            Some(_) => self.to_string(),
            None => format!("{self}/{request}"),
        }
    }

    /// The person who has the id `user` in the team of this place, for something they do here.
    /// `event` is how Slack names what brings it.
    pub(crate) fn person(&self, bridge: &Bridge, user: &str, event: &str) -> Person {
        bridge.person(account(&self.team, user), format!("{self}:{event}"))
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            team,
            channel,
            thread,
        } = self;
        write!(f, "{team}/{channel}")?;
        match thread {
            Some(thread) => write!(f, "/{thread}"),
            None => Ok(()),
        }
    }
}

/// The account of the person who has the id `user` in `team`, as people link it.
pub(crate) fn account(team: &str, user: &str) -> String {
    format!("{team}/{user}")
}

/// The id that a request of Slack says for its `what`.
pub(crate) fn named(what: &str, id: Option<&str>) -> Result<String, ProtocolError> {
    let id = id.map(str::trim).filter(|id| !id.is_empty());
    let id = id.filter(|id| !id.contains('/'));
    id.map(str::to_owned).ok_or_else(|| {
        ProtocolError::invalid(
            "incomplete_slack_request",
            format!("the request does not say which {what} of Slack it comes from"),
        )
    })
}

/// Whether `written` is a time as Slack writes the one of a message, `1718.0042`.
fn is_time(written: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    written
        .split_once('.')
        .is_some_and(|(seconds, rest)| digits(seconds) && digits(rest))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn place(thread: Option<&str>) -> Place {
        Place::of_request(Some("T012"), Some("C345"), thread).unwrap()
    }

    /// A reply finds its run by what the reference says after a restart, so both have to read the
    /// same, and a request in no thread must not pass for one.
    #[test]
    fn a_place_is_read_back_from_its_reference() {
        let in_thread = place(Some("1718000000.004200"));
        assert_eq!(in_thread.to_string(), "T012/C345/1718000000.004200");
        assert_eq!(in_thread.named("trigger"), in_thread.to_string());
        assert_eq!(Place::read(&in_thread.to_string()), Some(in_thread));

        let in_channel = place(None);
        for request in ["trigger", "13345.7384.8088930838d88f", "1718.", "1718.a"] {
            let named = in_channel.named(request);
            assert_eq!(named, format!("T012/C345/{request}"));
            assert_eq!(Place::read(&named), Some(in_channel.clone()));
        }
        for unknown in ["", "T012", "/C345/1718.0042", "T012//1718.0042"] {
            assert_eq!(Place::read(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn a_request_says_its_team_and_its_channel() {
        for (team, channel) in [
            (None, Some("C345")),
            (Some(" "), Some("C345")),
            (Some("T012"), None),
            (Some("T012/C345"), Some("C999")),
        ] {
            let refused = Place::of_request(team, channel, None).unwrap_err();
            let rule = refused.rule.as_deref();
            assert_eq!(
                rule,
                Some("incomplete_slack_request"),
                "{team:?} {channel:?}"
            );
        }
    }
}

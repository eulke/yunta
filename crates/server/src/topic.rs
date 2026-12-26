//! What a subscriber follows, parsed once from the topic it names.
//!
//! Every caller matches on [`Topic`] instead of looking for a prefix, so a topic the daemon does
//! not serve is refused before anybody listens to it. A prefix would accept whatever comes after
//! `run:<id>/`, and a subscriber would wait for words that never arrive.

use yunta_domain::id::RunId;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Topic {
    /// Every run the subscriber may read.
    Runs,
    Run(RunId),
    /// What the agents of one run say and do while they do it.
    Voice(RunId),
    Decisions,
    MergeQueue,
    Initiatives,
}

impl Topic {
    pub(crate) fn parse(topic: &str) -> Result<Self, ProtocolError> {
        let unknown = || {
            ProtocolError::invalid(
                "unknown_topic",
                format!("unknown subscription topic `{topic}`"),
            )
        };
        let Some(of_run) = topic.strip_prefix("run:") else {
            return match topic {
                "runs" => Ok(Self::Runs),
                "decisions" => Ok(Self::Decisions),
                "merge_queue" => Ok(Self::MergeQueue),
                "initiatives" => Ok(Self::Initiatives),
                _ => Err(unknown()),
            };
        };
        let (id, part) = match of_run.split_once('/') {
            Some((id, part)) => (id, Some(part)),
            None => (of_run, None),
        };
        let run = RunId::parse(id).map_err(|_| {
            ProtocolError::invalid(
                "invalid_run_id",
                format!("invalid run id `{id}` in subscription topic `{topic}`"),
            )
        })?;
        match part {
            None => Ok(Self::Run(run)),
            Some("voice") => Ok(Self::Voice(run)),
            Some(_) => Err(unknown()),
        }
    }

    /// The run it belongs to, whose readers alone may follow it.
    pub(crate) fn run(&self) -> Option<&RunId> {
        match self {
            Self::Run(run) | Self::Voice(run) => Some(run),
            Self::Runs | Self::Decisions | Self::MergeQueue | Self::Initiatives => None,
        }
    }

    /// The method that reads the same thing. Who may call it may follow the topic.
    pub(crate) const fn read_by(&self) -> Method {
        match self {
            Self::Runs | Self::Run(_) => Method::RunGet,
            Self::Voice(_) => Method::RunVoice,
            Self::Decisions => Method::DecisionList,
            Self::MergeQueue => Method::MergeQueueStatus,
            Self::Initiatives => Method::InitiativeList,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Reached by: `crates/protocol/src/methods.rs`
    #[test]
    fn every_topic_of_the_protocol_is_known_and_no_other() {
        let run = RunId::example();
        for notification in yunta_protocol::methods::methods_document().notifications {
            for topic in notification.topics {
                let topic = topic.replace("<run_id>", run.as_str());
                Topic::parse(&topic).unwrap();
            }
        }
        for (topic, rule) in [
            (format!("run:{run}/side_chat"), "unknown_topic"),
            (format!("run:{run}/voice/2"), "unknown_topic"),
            (format!("run:{run}/"), "unknown_topic"),
            ("run:/voice".to_string(), "invalid_run_id"),
            ("run".to_string(), "unknown_topic"),
            (String::new(), "unknown_topic"),
        ] {
            let refused = Topic::parse(&topic).unwrap_err();
            assert_eq!(refused.rule.as_deref(), Some(rule), "{topic}");
        }
    }
}

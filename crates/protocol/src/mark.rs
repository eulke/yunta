//! The [`Mark`](yunta_domain::mark::Mark) of each state this crate defines. The states of the domain
//! have theirs beside [`marks!`](yunta_domain::marks).

yunta_domain::marks! {
    crate::thread::VisitState, asks in Waiting {
        Running => Running,
        Done => Done,
        Failed => Failed,
        Stopped => Stopped,
        SentBack => SentBack,
        Asked => Asked,
    }
    crate::thread::ChecksState {
        Running => Running,
        Passed => Done as "passed",
        Asking => FailedNeedsYou,
        Failed => Failed,
    }
    crate::thread::DecisionState, asks in Open {
        Answered => Done as "answered",
        Closed => NotNeeded as "closed",
    }
    crate::side_chat::ExchangeState {
        Answering => Running as "answering",
        Answered => Done as "answered",
        Stopped => Stopped,
        Failed => Failed,
    }
    crate::views::NoteState {
        Pending => NotStarted as "not carried yet",
        WaitingForTask => NotStarted as "waits for its step",
        Carried => Done as "carried",
        ReachedNoSession => Failed as "reached no session",
    }
    crate::methods::ProbeStepState {
        Passed => Done as "passed",
        Failed => Failed,
        NotRun => NotStarted as "not run",
    }
}

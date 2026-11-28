//! See [`super`]. What the walks must meet once they end: every screen one must reach, every
//! page one must scroll and every command a palette must offer, each entry naming the walk it
//! is required of by the place that walk opens the application in ([`OpenedIn`]). One list of
//! each, and each entry names one walk, so none can fall between the two: the walk where
//! nothing is set up for the setup, the signpost and the review a step opens before the field
//! is read, which only that place reaches; the walk of a repository set up for the rest, which
//! both places reach once a setup is written.

use crate::walk::OpenedIn::{self, NotSetUp, SetUp};

/// What a screen the walk must reach shows, and what that screen is: every screen of the
/// application, and every scene of a run's screen, as the log of a run of the walk's home
/// stands at it.
pub(super) const MUST_REACH: [(OpenedIn, &str, &str); 98] = [
    (NotSetUp, "not in a repository", "the signpost"),
    (SetUp, "choose a shape", "a new workflow's shapes"),
    (NotSetUp, "what this repository is", "a setup"),
    (
        NotSetUp,
        "to install as a pack",
        "a setup whose pack is in reach",
    ),
    (
        NotSetUp,
        "out of reach: fatal:",
        "a setup whose pack is out of reach",
    ),
    (
        NotSetUp,
        "`enter` change it",
        "a setup's row that changes, pointed at",
    ),
    (NotSetUp, "`type` the name", "a setup's name typed in place"),
    (NotSetUp, "`type` the base", "a setup's base typed in place"),
    (
        NotSetUp,
        "`←→` adapter",
        "a setup's role, its adapter chosen in place",
    ),
    (
        NotSetUp,
        "`type` the model",
        "a setup's role, its model typed in place",
    ),
    (NotSetUp, "for this repo's CLAUDE.md", "a setup written"),
    (
        NotSetUp,
        "› set up › yunta/fragua",
        "a setup's pack audited before it is installed",
    ),
    (
        NotSetUp,
        "`esc` write without it",
        "a setup's pack, its install confirmed",
    ),
    (
        NotSetUp,
        "Nothing outside .yunta/ was touched",
        "a setup written, what it touched noted",
    ),
    // The field: its first row with nothing under it but its keys, read with no run in sight,
    // so a new run and quitting alone; its trail naming the repository by its path, or this
    // machine.
    (
        SetUp,
        "· **n**\n\n`n` new run · `q` quit",
        "a field read with no run in sight",
    ),
    (SetUp, "**yunta** › /", "the field of this repository"),
    (
        SetUp,
        "**yunta** › this machine",
        "the field of this machine",
    ),
    (SetUp, "## closed\n", "the field with its closed runs"),
    (
        SetUp,
        "needs you, oldest first",
        "the field's runs that need you, a group",
    ),
    (SetUp, "what you can do", "the glance at the run pointed at"),
    (
        SetUp,
        "It closes as cancelled, by you",
        "a run's close asked",
    ),
    (
        SetUp,
        " is not closed: ",
        "a close that names a run it leaves open",
    ),
    (
        SetUp,
        "Nothing to resume: this one waits on a decision.",
        "`r` on a run of the field that waits on a decision",
    ),
    (
        SetUp,
        "It stops now, with every session under it",
        "a run's stop asked",
    ),
    (SetUp, "`j k` node", "a run"),
    (SetUp, "Go on?", "a decision"),
    (
        NotSetUp,
        "`↑↓` scroll · `esc` leave it waiting",
        "the plan's desk review opens on the run's screen",
    ),
    (
        NotSetUp,
        "› REV1EW\n",
        "the run's screen review opens, before its run is read",
    ),
    (
        SetUp,
        "`p` proof · `esc` go back",
        "a plan read from its card in place",
    ),
    (SetUp, "What changed?", "a round"),
    (SetUp, "what you want to build", "the first run"),
    (SetUp, "as the runners in config.yaml say", "a new run"),
    (SetUp, "what runs", "a new run's panel"),
    (
        SetUp,
        "input `ask` is required and has no default",
        "a new run's start refused of an input it names, said under that input's row",
    ),
    (SetUp, "the workflows you can run", "the catalog"),
    (SetUp, "can run here", "a workflow checked"),
    (
        SetUp,
        "What is the new workflow called?",
        "a new workflow named",
    ),
    (SetUp, "fresh.yaml", "a new workflow written"),
    (SetUp, "1 case, 0 failed", "the cases run"),
    (SetUp, "stopped before every case ran", "the cases stopped"),
    (SetUp, "acme/demo", "the packs listed"),
    (SetUp, "none installed", "no pack installed"),
    (
        SetUp,
        "the user's packs · none installed",
        "the user's packs listed",
    ),
    (SetUp, "demo-says", "a pack audited"),
    (SetUp, "## remove acme/demo?\n", "a pack's removal asked"),
    (SetUp, "What is the new pack called?", "a new pack named"),
    (SetUp, "acme/fresh", "a new pack written"),
    (SetUp, "Where is the pack?", "a pack's source asked"),
    (
        SetUp,
        "ships executors it runs",
        "a pack's executors confirmed",
    ),
    (SetUp, "acme/tools · installed", "a pack installed"),
    (SetUp, "receipt of done", "a run's receipt"),
    (SetUp, "intact:", "a run's evidence verified"),
    (SetUp, "page.html", "a run's page for a browser"),
    (SetUp, "nothing here could open it", "a page not shown"),
    (SetUp, "000000 stats", "a run's stats"),
    (
        SetUp,
        "● done · the nodes it runs, in order",
        "a run's graph",
    ),
    (SetUp, "per verified task, oldest", "a workflow's past runs"),
    (SetUp, "no runs of workflow", "a workflow that never ran"),
    (SetUp, "as written", "a workflow's graph"),
    (SetUp, "this machine · ", "the machine's findings"),
    (
        SetUp,
        "It spends a prompt each",
        "a session per binding asked",
    ),
    (
        SetUp,
        "stopped before every session ended",
        "doctor's sessions stopped",
    ),
    (
        SetUp,
        "would reclaim no run",
        "what collecting would reclaim",
    ),
    (SetUp, "removed for good", "a collection asked"),
    (SetUp, "no run to reclaim", "a collection"),
    (SetUp, "Which document's shape?", "the documents' shapes"),
    (SetUp, "the keys a workflow reads", "a document's shape"),
    // A run's scenes, each as the log says it.
    (
        SetUp,
        "◌ tasks  not yet",
        "a session at work, what it hands over not yet handed",
    ),
    (
        SetUp,
        "`test -f fixed.txt`\n\n### what it is doing · 0 calls\n\n**running: attempt 1**",
        "a command at work",
    ),
    (
        SetUp,
        "● **global-pack-install**  Add explicit global pack install target",
        "a loop at work",
    ),
    (SetUp, "## findings · 0 of 4 answered", "the findings"),
    (
        SetUp,
        "- ◆ **Which release train carries it?**\n  - ▸ **this week**",
        "a round of choices",
    ),
    (
        SetUp,
        "answers were refused: answers.yaml",
        "a round whose answers were refused",
    ),
    (SetUp, "◆ **Publish them?**", "a gate's card, with no plan"),
    (SetUp, "◆ **`tests` failed. What now?**", "a failure's card"),
    (
        SetUp,
        "◆ **It asks to touch crates/cli/src/commands/pack_audit.rs**",
        "a scope's card",
    ),
    (SetUp, "### the session says instead", "a departure's card"),
    (
        SetUp,
        "◆ **run `T0KENS` exhausted its token budget**",
        "a token cap's card",
    ),
    (
        SetUp,
        "needs another iteration and its cap is spent",
        "a loop cap's card",
    ),
    (
        SetUp,
        "the run goes on when an engine takes it up",
        "an answer recorded, its resume not yet on the log",
    ),
    (
        SetUp,
        "## implement · loop · executor on mock/gpt-6-luna\n\n▲ **global-pack-install**",
        "a pause on the log, what it asks not yet read",
    ),
    (
        SetUp,
        "the document does not parse at `specs`",
        "a decision whose document cannot be read",
    ),
    (
        SetUp,
        "no option answers it here: settle it where it was raised",
        "a pause whose escalation carries no menu",
    ),
    (SetUp, "it goes on alone at", "a run that wakes alone"),
    (
        SetUp,
        "waiting on its review",
        "a pull request read from its forge",
    ),
    (
        SetUp,
        "a child of PARENT, opened by its node `feat`",
        "a child in its parent's place",
    ),
    (SetUp, "needed  9000 TB", "a run with no room"),
    (SetUp, "### left half done", "a run left half done"),
    (SetUp, "interrupted by a person", "a run a person stopped"),
    (
        SetUp,
        "no process is driving it: the engine that ran it is gone",
        "a stalled run",
    ),
    (
        SetUp,
        "nothing here answers it: answer it there",
        "a question asked at another terminal",
    ),
    (SetUp, "# ● two-steps (default) · created", "a run created"),
    (SetUp, "pull request: #31", "the design's receipt"),
    (SetUp, "## the findings that block", "a report's receipt"),
    (SetUp, "fixed.txt is missing", "a failed run's end"),
    (SetUp, "### its successor", "a promoted run's end"),
    (
        SetUp,
        "### where its log stops making sense",
        "a broken log's end",
    ),
    (
        SetUp,
        "The mode `alpha` leaves it out.",
        "a node the mode leaves out",
    ),
];

/// What each page a stage shows is, by where it stands on the trail, which the walk must
/// scroll: a run's page stands as its handle, which the runs the walk's home made itself
/// end their ids with, and a page about a run or a workflow by its word after the handle or
/// the name. A run's numbers scroll on the design's run, which spent and found enough for
/// them to pass a screen.
pub(super) const MUST_SCROLL: [(OpenedIn, &str, &str); 10] = [
    (SetUp, "000000", "a run's page, its nodes beside it"),
    (SetUp, "receipt", "a run's receipt"),
    (SetUp, "stats", "a run's stats"),
    (SetUp, "history", "a workflow's past runs"),
    (SetUp, "graph", "a graph"),
    (SetUp, "machine", "the machine's findings"),
    (SetUp, "upkeep", "what collecting would reclaim"),
    (SetUp, "workflow", "a document's shape"),
    (SetUp, "acme/demo", "a pack's audit"),
    (
        NotSetUp,
        "yunta/fragua",
        "the audit of the pack a setup installs",
    ),
];

/// What palettes the walk must meet offer, by the command a row names, and where it
/// offers it: one row of every stage that offers acts of its own, and those every stage
/// offers.
pub(super) const MUST_OFFER: [(OpenedIn, &str, &str); 13] = [
    (SetUp, "yunta resume", "the field"),
    (SetUp, "yunta run", "the field"),
    (
        NotSetUp,
        "yunta pack add",
        "the audit of the pack a setup installs",
    ),
    (SetUp, "yunta resolve-gate", "a parked run"),
    (SetUp, "yunta stats", "a run"),
    (SetUp, "yunta open", "a run's page for a browser"),
    (SetUp, "yunta check", "the workflows"),
    (SetUp, "yunta pack audit", "the packs"),
    (SetUp, "yunta doctor --session", "doctor"),
    (SetUp, "yunta gc", "upkeep"),
    (SetUp, "yunta list", "every stage"),
    (SetUp, "yunta doctor", "every stage"),
    (SetUp, "yunta schema", "every stage"),
];

/// The entries of `list` required of the walk of the application opened where `opened_in`
/// says, each as what meets it and what it is.
pub(super) fn of(
    list: &[(OpenedIn, &'static str, &'static str)],
    opened_in: OpenedIn,
) -> Vec<(&'static str, &'static str)> {
    list.iter()
        .filter(|(required_of, _, _)| *required_of == opened_in)
        .map(|(_, met_by, what)| (*met_by, *what))
        .collect()
}

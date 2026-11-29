//! See [`super`]. What the walks must meet once they end: every screen one must reach, every
//! page one must scroll and every command a palette must offer, each entry naming the walk it
//! is required of by the place that walk opens the application in ([`OpenedIn`]). One list of
//! each, and each entry names one walk, so none can fall between them: the walk of a
//! repository never set up for the setup, which only that place reaches; the walk outside any
//! repository for the signpost and the user's packs opened from it; the walk of a repository
//! set up for the rest, which every place reaches once a setup is written. What every place
//! reaches in words of its own, the review a step opens, is required of each walk, an entry a
//! walk, in the words its place shows it.

use crate::walk::OpenedIn::{self, NeverSetUp, Outside, SetUp};

/// What a screen the walk must reach shows, and what that screen is: every screen of the
/// application, and every scene of a run's screen, as the log of a run of the walk's home
/// stands at it.
pub(super) const MUST_REACH: [(OpenedIn, &str, &str); 114] = [
    (Outside, "not in a repository", "the signpost"),
    (SetUp, "choose a shape", "a new workflow's shapes"),
    (NeverSetUp, "what this repository is", "a setup"),
    (
        NeverSetUp,
        "to install as a pack",
        "a setup whose pack is in reach",
    ),
    (
        NeverSetUp,
        "out of reach: fatal:",
        "a setup whose pack is out of reach",
    ),
    (
        NeverSetUp,
        "`enter` change it",
        "a setup's row that changes, pointed at",
    ),
    (
        NeverSetUp,
        "`type` the name",
        "a setup's name typed in place",
    ),
    (
        NeverSetUp,
        "`type` the base",
        "a setup's base typed in place",
    ),
    (
        NeverSetUp,
        "`←→` adapter",
        "a setup's role, its adapter chosen in place",
    ),
    (
        NeverSetUp,
        "`type` the model",
        "a setup's role, its model typed in place",
    ),
    (NeverSetUp, "for this repo's CLAUDE.md", "a setup written"),
    (
        NeverSetUp,
        "› set up › yunta/fragua",
        "a setup's pack audited before it is installed",
    ),
    (
        NeverSetUp,
        "`esc` write without it",
        "a setup's pack, its install confirmed",
    ),
    (
        NeverSetUp,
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
    // The review a step opens, required of every walk: the plan's desk alike in each place;
    // the run's screen before its run is read with its trail alone where the application
    // stands before any field is read, and with the field's call after the trail in a
    // repository set up, where it stands only once the field's first news is folded.
    (
        SetUp,
        "`↑↓` scroll · `esc` leave it waiting",
        "the plan's desk review opens on the run's screen",
    ),
    (
        NeverSetUp,
        "`↑↓` scroll · `esc` leave it waiting",
        "the plan's desk review opens on the run's screen",
    ),
    (
        Outside,
        "`↑↓` scroll · `esc` leave it waiting",
        "the plan's desk review opens on the run's screen",
    ),
    (
        SetUp,
        "› REV1EW · nothing needs you\n",
        "the run's screen review opens, before its run is read",
    ),
    (
        NeverSetUp,
        "› REV1EW\n",
        "the run's screen review opens, before its run is read",
    ),
    (
        Outside,
        "› REV1EW\n",
        "the run's screen review opens, before its run is read",
    ),
    (
        SetUp,
        "`p` proof · `esc` go back",
        "a plan read from its card in place",
    ),
    (SetUp, "What changed?", "a round"),
    // What an act that hands a run on shows where the hand-off works, the run handed on and
    // its engine yet to write its registry: the walk of a repository set up answers them so.
    (
        SetUp,
        "✓ Recorded: go. The gate finishes",
        "a decision sent, the run handed on",
    ),
    (
        SetUp,
        "✓ Recorded: 1 answer.",
        "a round answered, the run handed on",
    ),
    (
        SetUp,
        " resumed, driving forward independently.",
        "a run resumed, handed on",
    ),
    (
        SetUp,
        "· **n**\n\n`j k` move",
        "the field with a run on its way, started here and not yet listed",
    ),
    (
        SetUp,
        "# ● greet (default) · created",
        "a run started here, read as it stands once handed on",
    ),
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
    (
        SetUp,
        "this project reads its own copy",
        "a user's pack the project holds a copy of its own of, listed",
    ),
    (
        SetUp,
        "installing acme/tools among the user's packs",
        "a pack installing among the user's packs",
    ),
    (
        Outside,
        "**yunta** › the user's packs",
        "the user's packs outside any repository",
    ),
    (
        NeverSetUp,
        ", among the user's packs",
        "a setup whose pack is among the user's packs",
    ),
    (
        NeverSetUp,
        "`←→` where it goes",
        "a setup's pack row, where it goes chosen in place",
    ),
    (
        NeverSetUp,
        "to install for every project",
        "a setup whose pack goes for every project",
    ),
    (
        NeverSetUp,
        "among the user's packs, for every project. In this repository",
        "a setup's pack, its install for every project confirmed",
    ),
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
        NeverSetUp,
        "yunta/fragua",
        "the audit of the pack a setup installs",
    ),
];

/// What palettes the walk must meet offer, by the command a row names, and where it
/// offers it: one row of every stage that offers acts of its own, and those every stage
/// offers.
pub(super) const MUST_OFFER: [(OpenedIn, &str, &str); 15] = [
    (SetUp, "yunta resume", "the field"),
    (SetUp, "yunta run", "the field"),
    (
        NeverSetUp,
        "yunta pack add",
        "the audit of the pack a setup installs",
    ),
    (SetUp, "yunta resolve-gate", "a parked run"),
    (SetUp, "yunta stats", "a run"),
    (SetUp, "yunta open", "a run's page for a browser"),
    (SetUp, "yunta check", "the workflows"),
    (SetUp, "yunta pack audit", "the packs"),
    (Outside, "yunta pack list --global", "the signpost"),
    (
        NeverSetUp,
        "yunta pack add --global",
        "the audit of the pack a setup installs for every project",
    ),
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

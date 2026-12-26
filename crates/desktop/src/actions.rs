//! Native GPUI actions, cross-platform keybindings, and OS menu definitions.
//!
//! All workstation shortcuts use `Cmd` on macOS and `Ctrl` on Linux and Windows
//! so single-key editing and terminal input never collide with global navigation.

use gpui::{actions, KeyBinding, Menu, MenuItem, OsAction, SystemMenuType};

actions!(
    yunta_desktop,
    [
        OpenPalette,
        OpenInbox,
        ReturnToWork,
        VerifyReceipt,
        OpenSettings,
        ToggleDiffMode,
        ToggleLeftDock,
        ToggleTerminal,
        MaximizeTerminal,
        ToggleTearOff,
        SplitRight,
        CloseTab,
        NextTab,
        PrevTab,
        FocusSessions,
        FocusFiles,
        FocusComposer,
        InterruptSession,
        OpenInEditor,
        RefreshDaemon,
        CycleTheme,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        NewSession,
        StartRun,
        SendMessage,
        OpenRecord,
        NextPlace,
        PreviousPlace,
        NextUnopenedPlace,
        OpenSideChat,
        DismissOverlay,
        QuitApp,
        EditCut,
        EditCopy,
        EditPaste,
        EditSelectAll,
        EditUndo,
        EditRedo,
    ]
);

/// Human-readable primary modifier label shown in subtle shortcut hints.
#[cfg(target_os = "macos")]
pub const PRIMARY_MOD_LABEL: &str = "Cmd";

/// Human-readable primary modifier label shown in subtle shortcut hints.
#[cfg(not(target_os = "macos"))]
pub const PRIMARY_MOD_LABEL: &str = "Ctrl";

/// Where the primary modifier and Enter press the main button of a run's box. A binding fires
/// again while its key is held, so what a person signs is pressed by the window itself, which can
/// tell. The side chat sends its own text.
const WRITES_TO_A_RUN: &str = "RunWindow && !Confirming && !SideChat";

/// Builds the complete set of OS-appropriate GPUI keybindings for the workstation.
///
/// Shortcuts that collide with embedded shell controls (including `Escape` and, on
/// Linux/Windows, `Ctrl+*` bindings) require `!Terminal` context so focused PTY input
/// passes straight through to the shell while `Ctrl+\`` and `Shift+Escape` stay active.
///
/// The keys of one letter of a run's window have no binding: the system would show them in its
/// menus, and take the letter from the texts. The menus still offer what each one does.
#[must_use]
pub fn build_keybindings() -> Vec<KeyBinding> {
    let non_terminal = Some("!Terminal");

    #[cfg(target_os = "macos")]
    let bindings = vec![
        KeyBinding::new("cmd-i", OpenInbox, None),
        KeyBinding::new("cmd-shift-i", ReturnToWork, None),
        KeyBinding::new("cmd-shift-v", VerifyReceipt, None),
        KeyBinding::new("cmd-k", OpenPalette, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-shift-d", ToggleDiffMode, None),
        KeyBinding::new("cmd-b", ToggleLeftDock, None),
        KeyBinding::new("ctrl-`", ToggleTerminal, None),
        KeyBinding::new("shift-escape", MaximizeTerminal, None),
        KeyBinding::new("cmd-shift-o", ToggleTearOff, None),
        KeyBinding::new("cmd-\\", SplitRight, None),
        KeyBinding::new("cmd-w", CloseTab, None),
        KeyBinding::new("cmd-shift-]", NextTab, None),
        KeyBinding::new("cmd-shift-[", PrevTab, None),
        KeyBinding::new("cmd-1", FocusSessions, None),
        KeyBinding::new("cmd-2", FocusFiles, None),
        KeyBinding::new("cmd-l", FocusComposer, None),
        KeyBinding::new("cmd-.", InterruptSession, None),
        KeyBinding::new("alt-cmd-o", OpenInEditor, None),
        KeyBinding::new("cmd-r", RefreshDaemon, None),
        KeyBinding::new("cmd-shift-t", CycleTheme, None),
        KeyBinding::new("cmd-=", ZoomIn, None),
        KeyBinding::new("cmd-+", ZoomIn, None),
        KeyBinding::new("cmd--", ZoomOut, None),
        KeyBinding::new("cmd-0", ZoomReset, None),
        KeyBinding::new("cmd-n", NewSession, None),
        KeyBinding::new("cmd-enter", StartRun, Some("NewRun")),
        KeyBinding::new("cmd-enter", SendMessage, Some(WRITES_TO_A_RUN)),
        KeyBinding::new("escape", DismissOverlay, non_terminal),
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("cmd-x", EditCut, non_terminal),
        KeyBinding::new("cmd-c", EditCopy, non_terminal),
        KeyBinding::new("cmd-v", EditPaste, non_terminal),
        KeyBinding::new("cmd-a", EditSelectAll, non_terminal),
        KeyBinding::new("cmd-z", EditUndo, non_terminal),
        KeyBinding::new("cmd-shift-z", EditRedo, non_terminal),
    ];

    #[cfg(not(target_os = "macos"))]
    let bindings = vec![
        KeyBinding::new("ctrl-i", OpenInbox, non_terminal),
        KeyBinding::new("ctrl-shift-i", ReturnToWork, non_terminal),
        KeyBinding::new("ctrl-shift-v", VerifyReceipt, non_terminal),
        KeyBinding::new("ctrl-k", OpenPalette, non_terminal),
        KeyBinding::new("ctrl-,", OpenSettings, non_terminal),
        KeyBinding::new("ctrl-shift-d", ToggleDiffMode, non_terminal),
        KeyBinding::new("ctrl-b", ToggleLeftDock, non_terminal),
        KeyBinding::new("ctrl-`", ToggleTerminal, None),
        KeyBinding::new("shift-escape", MaximizeTerminal, None),
        KeyBinding::new("ctrl-shift-o", ToggleTearOff, non_terminal),
        KeyBinding::new("ctrl-\\", SplitRight, non_terminal),
        KeyBinding::new("ctrl-w", CloseTab, non_terminal),
        KeyBinding::new("ctrl-shift-]", NextTab, non_terminal),
        KeyBinding::new("ctrl-shift-[", PrevTab, non_terminal),
        KeyBinding::new("ctrl-1", FocusSessions, non_terminal),
        KeyBinding::new("ctrl-2", FocusFiles, non_terminal),
        KeyBinding::new("ctrl-l", FocusComposer, non_terminal),
        KeyBinding::new("ctrl-.", InterruptSession, non_terminal),
        KeyBinding::new("alt-ctrl-o", OpenInEditor, non_terminal),
        KeyBinding::new("ctrl-r", RefreshDaemon, non_terminal),
        KeyBinding::new("ctrl-shift-t", CycleTheme, non_terminal),
        KeyBinding::new("ctrl-=", ZoomIn, non_terminal),
        KeyBinding::new("ctrl-+", ZoomIn, non_terminal),
        KeyBinding::new("ctrl--", ZoomOut, non_terminal),
        KeyBinding::new("ctrl-0", ZoomReset, non_terminal),
        KeyBinding::new("ctrl-n", NewSession, non_terminal),
        KeyBinding::new("ctrl-enter", StartRun, Some("NewRun")),
        KeyBinding::new("ctrl-enter", SendMessage, Some(WRITES_TO_A_RUN)),
        KeyBinding::new("escape", DismissOverlay, non_terminal),
        KeyBinding::new("ctrl-q", QuitApp, non_terminal),
        KeyBinding::new("ctrl-x", EditCut, non_terminal),
        KeyBinding::new("ctrl-c", EditCopy, non_terminal),
        KeyBinding::new("ctrl-v", EditPaste, non_terminal),
        KeyBinding::new("ctrl-a", EditSelectAll, non_terminal),
        KeyBinding::new("ctrl-z", EditUndo, non_terminal),
        KeyBinding::new("ctrl-shift-z", EditRedo, non_terminal),
    ];

    bindings
}

/// Builds native OS application menus (`Yunta`, `File`, `Edit`, `View`, `Run`, `Window`).
///
/// No item answers a decision: a person reads what they sign in the run's window, and signs there.
/// Every other thing the keys of that window do has its item here.
#[must_use]
pub fn build_app_menus() -> Vec<Menu> {
    vec![
        Menu::new("Yunta").items(vec![
            MenuItem::action("Inbox", OpenInbox),
            MenuItem::action("Return to Work", ReturnToWork),
            MenuItem::action("Verify Receipt", VerifyReceipt),
            MenuItem::action("Switch Session or Jump...", OpenPalette),
            MenuItem::action("Settings...", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Quit Yunta", QuitApp),
        ]),
        Menu::new("File").items(vec![
            MenuItem::action("New run…", NewSession),
            MenuItem::action("Open in Local Editor", OpenInEditor),
            MenuItem::separator(),
            MenuItem::action("Close Active Tab", CloseTab),
        ]),
        Menu::new("Edit").items(vec![
            MenuItem::os_action("Undo", EditUndo, OsAction::Undo),
            MenuItem::os_action("Redo", EditRedo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", EditCut, OsAction::Cut),
            MenuItem::os_action("Copy", EditCopy, OsAction::Copy),
            MenuItem::os_action("Paste", EditPaste, OsAction::Paste),
            MenuItem::os_action("Select All", EditSelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items(vec![
            MenuItem::action("Command Palette", OpenPalette),
            MenuItem::separator(),
            MenuItem::action("Toggle Left Dock", ToggleLeftDock),
            MenuItem::action("Toggle Terminal", ToggleTerminal),
            MenuItem::action("Split Pane Right", SplitRight),
            MenuItem::action("Toggle Unified / Split Diff", ToggleDiffMode),
            MenuItem::separator(),
            MenuItem::action("Cycle Theme", CycleTheme),
            MenuItem::action("Zoom In", ZoomIn),
            MenuItem::action("Zoom Out", ZoomOut),
            MenuItem::action("Reset Zoom", ZoomReset),
        ]),
        Menu::new("Run").items(vec![
            MenuItem::action("Start Run", StartRun),
            MenuItem::action("Send", SendMessage),
            MenuItem::separator(),
            MenuItem::action("Write to the Run", FocusComposer),
            MenuItem::action("Ask in a Side Chat", OpenSideChat),
            MenuItem::action("Interrupt the Agent", InterruptSession),
            MenuItem::separator(),
            MenuItem::action("Next Task or File", NextPlace),
            MenuItem::action("Previous Task or File", PreviousPlace),
            MenuItem::action("Next Unopened Task or File", NextUnopenedPlace),
            MenuItem::action("Record", OpenRecord),
            MenuItem::separator(),
            MenuItem::action("Refresh Daemon State", RefreshDaemon),
        ]),
        Menu::new("Window").items(vec![
            MenuItem::action("Tear Off / Re-dock Active Tab", ToggleTearOff),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::action("Previous Tab", PrevTab),
            MenuItem::separator(),
            MenuItem::action("Focus Sessions", FocusSessions),
            MenuItem::action("Focus Files", FocusFiles),
        ]),
    ]
}

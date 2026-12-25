//! The run's window as the windows of the app hold it: one for each pane, and the way the menus,
//! the palette and the bindings of the app reach it when the keyboard is elsewhere.

use gpui::{prelude::*, Action, App, Context, Div, Entity, FocusHandle, Stateful, Window};
use yunta_domain::id::RunId;

use super::{Key, RunWindowView};
use crate::actions::{NextPlace, NextUnopenedPlace, OpenRecord, OpenSideChat, PreviousPlace};
use crate::connection::DaemonConnection;
use crate::views::new_run::NewRunView;
use crate::workspace::{DesktopStore, WindowOrigin};

/// A pane that shows runs, one at a time. What a person wrote, opened and asked about the others
/// waits for them in the store.
pub struct RunPane {
    around: Around,
    shown: Option<Entity<RunWindowView>>,
}

/// What a pane has around the window of its run.
#[derive(Clone)]
pub(super) struct Around {
    pub(super) origin: WindowOrigin,
    pub(super) new_run: Entity<NewRunView>,
    /// The window of the app.
    pub(super) focus: FocusHandle,
}

impl RunPane {
    /// `new_run` is the New run screen of the same pane, whose box and rail travel to their places
    /// here when its run starts. `around` is the window of the app: what has the focus there when
    /// nothing in it does.
    #[must_use]
    pub const fn new(
        origin: WindowOrigin,
        new_run: Entity<NewRunView>,
        around: FocusHandle,
    ) -> Self {
        let around = Around {
            origin,
            new_run,
            focus: around,
        };
        Self {
            around,
            shown: None,
        }
    }

    /// The window of `run`.
    pub fn window_of(
        &mut self,
        run: &RunId,
        store: &Entity<DesktopStore>,
        connection: &Entity<DaemonConnection>,
        window: &Window,
        cx: &mut App,
    ) -> Entity<RunWindowView> {
        let shown = self.shown.as_ref();
        if let Some(shown) = shown.filter(|shown| shown.read(cx).run() == run) {
            return shown.clone();
        }
        let view = cx.new(|cx| {
            let around = self.around.clone();
            RunWindowView::new(
                run.clone(),
                around,
                store.clone(),
                connection.clone(),
                window,
                cx,
            )
        });
        self.shown = Some(view.clone());
        view
    }

    /// The window of `run`, when this pane painted it last.
    #[must_use]
    pub fn showing(&self, run: &RunId, cx: &App) -> Option<Entity<RunWindowView>> {
        let shown = self.shown.as_ref()?;
        (shown.read(cx).run() == run).then(|| shown.clone())
    }
}

/// `root`, which hands what the menus and the palette ask of a run to its window. `on_show` says
/// which one that is.
pub fn hands_to_the_run<V: 'static>(
    root: Stateful<Div>,
    on_show: fn(&V, &App) -> Option<Entity<RunWindowView>>,
    cx: &Context<V>,
) -> Stateful<Div> {
    let root = hands::<V, OpenRecord>(root, Key::Record, on_show, cx);
    let root = hands::<V, NextPlace>(root, Key::NextPlace, on_show, cx);
    let root = hands::<V, PreviousPlace>(root, Key::PreviousPlace, on_show, cx);
    let root = hands::<V, NextUnopenedPlace>(root, Key::NextUnopened, on_show, cx);
    hands::<V, OpenSideChat>(root, Key::SideChat, on_show, cx)
}

fn hands<V: 'static, A: Action>(
    root: Stateful<Div>,
    key: Key,
    on_show: fn(&V, &App) -> Option<Entity<RunWindowView>>,
    cx: &Context<V>,
) -> Stateful<Div> {
    root.on_action(cx.listener(move |this, _: &A, window: &mut Window, cx| {
        match on_show(this, cx) {
            Some(view) => view.update(cx, |view, cx| view.key(key, window, cx)),
            None => cx.propagate(),
        }
    }))
}

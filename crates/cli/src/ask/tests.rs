//! Terminal host and environment-forwarding tests for interactive prompts.

use super::*;
use surco::doc::Block;

struct MovingPrompt;

impl YuntaAnswerable for MovingPrompt {
    type Answer = ();

    fn press(&mut self, stroke: Stroke) -> Press<Self::Answer> {
        match stroke {
            Stroke::Enter => Press::Moved,
            Stroke::Decline => Press::Decline,
            _ => Press::Stay,
        }
    }

    fn typing(&self) -> bool {
        false
    }

    fn block(&self, _look: &Look) -> Block {
        Block::Lines(Vec::new())
    }
}

#[test]
fn restore_terminal_when_nothing_is_held_is_safe_and_idempotent() {
    restore_terminal();
    restore_terminal();
}

#[test]
fn bridged_marks_just_moved_when_prompt_advances() {
    let mut prompt = MovingPrompt;
    let last_columns = Arc::new(AtomicUsize::new(80));
    let just_moved = Arc::new(AtomicBool::new(false));
    let mut bridged = Bridged {
        inner: &mut prompt,
        last_columns,
        just_moved: Arc::clone(&just_moved),
    };
    assert!(matches!(bridged.press(Stroke::Tab), Press::Stay));
    assert!(!just_moved.load(Ordering::Acquire));
    assert!(matches!(bridged.press(Stroke::Enter), Press::Moved));
    assert!(just_moved.load(Ordering::Acquire));
    assert_eq!(
        bridged.block(&Look::default()),
        SurcoBlock::Lines(Vec::new())
    );
}

#[test]
fn console_surco_env_preserves_colorfgbg_columns_and_yunta_vars() {
    use std::ffi::OsString;
    use surco::look::Width;
    use surco::paint::{ColorWhen, Ground, Layer, Paint};

    let env = Env::of_vars(
        &|name| match name {
            "TERM" => Some(OsString::from("xterm-256color")),
            "COLORFGBG" => Some(OsString::from("0;15")),
            "COLUMNS" => Some(OsString::from("110")),
            "YUNTA_LOOK" => Some(OsString::from("24")),
            "YUNTA_HYPERLINKS" => Some(OsString::from("1")),
            _ => None,
        },
        &[],
    );
    let settled = TerminalEnv::from_env(&env, true);
    let surco_env = surco_terminal_env(&settled, true, true);
    let host = CrosstermHost::new(surco_env.clone()).with_tty(true, true);

    assert_eq!(surco::paint::LOOK_VAR, "YUNTA_LOOK");
    assert_eq!(surco_env.columns(), Some(110));
    assert_eq!(
        surco_env.look(true, None, ColorWhen::Auto).width,
        Width::of(None, Some(110))
    );
    assert_eq!(
        host.look(110).paint,
        Paint::Color {
            layer: Layer::Truecolor(Ground::Light),
            links: true,
        }
    );
}

#[test]
fn console_surco_env_honors_no_color_and_explicit_term_override() {
    use std::ffi::OsString;
    use surco::paint::{ColorWhen, Paint};

    let no_color_env = Env::of_vars(
        &|name| match name {
            "TERM" => Some(OsString::from("xterm-256color")),
            "COLORFGBG" => Some(OsString::from("0;15")),
            "COLUMNS" => Some(OsString::from("110")),
            "NO_COLOR" => Some(OsString::from("1")),
            "YUNTA_LOOK" => Some(OsString::from("24")),
            _ => None,
        },
        &[],
    );
    let mut settled = TerminalEnv::from_env(&no_color_env, true);
    let no_color_surco = surco_terminal_env(&settled, true, true);
    assert_eq!(
        no_color_surco.color_policy(ColorWhen::Auto).paint(true),
        Paint::Plain
    );

    settled.term = Some("dumb".to_string());
    assert!(surco_terminal_env(&settled, true, true).is_dumb());
}

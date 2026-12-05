//! Incremental VT/ANSI/UTF-8 terminal byte parser for Unix raw `stdin` reads.

use std::collections::VecDeque;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

/// ASCII Escape byte opening terminal control sequences.
const ESC: u8 = 0x1b;

/// Upper bound on bytes buffered for an incomplete CSI sequence before skipping.
const MAX_CSI_BYTES: usize = 256;

/// Upper bound on bytes buffered for an incomplete OSC/DCS/PM/APC sequence.
const MAX_OSC_BYTES: usize = 4096;

/// Upper bound on bytes buffered for an incomplete bracketed paste block.
const MAX_PASTE_BYTES: usize = 1024 * 1024;

/// Bracketed paste opening CSI sequence bytes.
const PASTE_OPEN: [u8; 6] = [ESC, b'[', b'2', b'0', b'0', b'~'];

/// Bracketed paste closing CSI sequence bytes.
const PASTE_CLOSE: [u8; 6] = [ESC, b'[', b'2', b'0', b'1', b'~'];

enum ParseStep {
    Event(usize, Event),
    Skip(usize),
    NeedMore,
}

pub(super) fn needs_esc_grace(buf: &[u8]) -> bool {
    buf.first() == Some(&ESC)
        && !buf.starts_with(&PASTE_OPEN)
        && !(buf.len() > 1 && is_incomplete_utf8(&buf[1..]))
}

fn is_incomplete_utf8(buf: &[u8]) -> bool {
    let Some(&first) = buf.first() else {
        return false;
    };
    let expected_len = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return false,
    };
    buf.len() < expected_len
        && buf
            .iter()
            .skip(1)
            .all(|&byte| (byte & 0b1100_0000) == 0b1000_0000)
}

pub(super) fn parse_buffered_with(
    buf: &mut Vec<u8>,
    out: &mut VecDeque<Event>,
    wait_utf8: bool,
    wait_esc: bool,
) {
    while !buf.is_empty() {
        match parse_one(buf, wait_utf8, wait_esc) {
            ParseStep::Event(consumed, ev) => {
                buf.drain(..consumed);
                out.push_back(ev);
            }
            ParseStep::Skip(consumed) => {
                buf.drain(..consumed);
            }
            ParseStep::NeedMore => break,
        }
    }
}

fn parse_one(buf: &[u8], wait_utf8: bool, wait_esc: bool) -> ParseStep {
    let Some(&first) = buf.first() else {
        return ParseStep::NeedMore;
    };
    match first {
        b'\r' => ParseStep::Event(1, Event::Key(KeyCode::Enter.into())),
        b'\t' => ParseStep::Event(1, Event::Key(KeyCode::Tab.into())),
        0x7f => ParseStep::Event(1, Event::Key(KeyCode::Backspace.into())),
        b'\0' => ParseStep::Event(
            1,
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
        ),
        c @ 0x01..=0x1a => ParseStep::Event(
            1,
            Event::Key(KeyEvent::new(
                KeyCode::Char(char::from(c - 0x01 + b'a')),
                KeyModifiers::CONTROL,
            )),
        ),
        c @ 0x1c..=0x1f => ParseStep::Event(
            1,
            Event::Key(KeyEvent::new(
                KeyCode::Char(char::from(c - 0x1c + b'4')),
                KeyModifiers::CONTROL,
            )),
        ),
        ESC => parse_escape(buf, wait_utf8, wait_esc),
        _ => parse_utf8(buf, wait_utf8),
    }
}

fn char_key(ch: char) -> KeyEvent {
    let modifiers = if ch.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    KeyEvent::new(KeyCode::Char(ch), modifiers)
}

fn parse_utf8(buf: &[u8], wait_utf8: bool) -> ParseStep {
    let first = buf[0];
    if first.is_ascii() {
        return ParseStep::Event(1, Event::Key(char_key(char::from(first))));
    }
    let expected_len = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return ParseStep::Skip(1),
    };
    for &byte in buf.iter().take(expected_len).skip(1) {
        if (byte & 0b1100_0000) != 0b1000_0000 {
            return ParseStep::Skip(1);
        }
    }
    if buf.len() < expected_len {
        return match wait_utf8 {
            true => ParseStep::NeedMore,
            false => ParseStep::Skip(1),
        };
    }
    match std::str::from_utf8(&buf[..expected_len]) {
        Ok(s) => match s.chars().next() {
            Some(ch) => ParseStep::Event(expected_len, Event::Key(char_key(ch))),
            None => ParseStep::Skip(expected_len),
        },
        Err(_) => ParseStep::Skip(1),
    }
}

fn parse_escape(buf: &[u8], wait_utf8: bool, wait_esc: bool) -> ParseStep {
    if buf.len() == 1 {
        return match wait_esc {
            true => ParseStep::NeedMore,
            false => ParseStep::Event(1, Event::Key(KeyCode::Esc.into())),
        };
    }
    match buf[1] {
        b'[' => parse_csi(buf, wait_utf8, wait_esc),
        b'O' => parse_ss3(buf, wait_esc),
        ESC => ParseStep::Event(1, Event::Key(KeyCode::Esc.into())),
        b']' | b'P' | b'^' | b'_' => parse_string_seq(buf, wait_esc),
        _ => match parse_one(&buf[1..], wait_utf8, wait_esc) {
            ParseStep::Event(n, Event::Key(mut key)) => {
                key.modifiers |= KeyModifiers::ALT;
                ParseStep::Event(1 + n, Event::Key(key))
            }
            ParseStep::Event(n, other) => ParseStep::Event(1 + n, other),
            ParseStep::Skip(n) => ParseStep::Skip(1 + n),
            ParseStep::NeedMore => ParseStep::NeedMore,
        },
    }
}

fn parse_ss3(buf: &[u8], wait_esc: bool) -> ParseStep {
    if buf.len() == 2 {
        return match wait_esc {
            true => ParseStep::NeedMore,
            false => ParseStep::Event(
                2,
                Event::Key(KeyEvent::new(
                    KeyCode::Char('O'),
                    KeyModifiers::ALT | KeyModifiers::SHIFT,
                )),
            ),
        };
    }
    let code = match buf[2] {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        val @ b'P'..=b'S' => Some(KeyCode::F(1 + (val - b'P'))),
        _ => None,
    };
    match code {
        Some(k) => ParseStep::Event(3, Event::Key(k.into())),
        None => ParseStep::Skip(3),
    }
}

fn parse_string_seq(buf: &[u8], wait_esc: bool) -> ParseStep {
    if buf.len() == 2 && !wait_esc {
        return ParseStep::Event(
            2,
            Event::Key(KeyEvent::new(
                KeyCode::Char(char::from(buf[1])),
                KeyModifiers::ALT,
            )),
        );
    }
    let bel = buf[2..].iter().position(|&b| b == 0x07).map(|p| 2 + p + 1);
    let st = buf[2..]
        .windows(2)
        .position(|w| w == [ESC, b'\\'])
        .map(|p| 2 + p + 2);
    match (bel, st) {
        (Some(a), Some(b)) => ParseStep::Skip(a.min(b)),
        (Some(a), None) | (None, Some(a)) => ParseStep::Skip(a),
        (None, None) if wait_esc && buf.len() < MAX_OSC_BYTES => ParseStep::NeedMore,
        (None, None) => ParseStep::Skip(2),
    }
}

fn parse_csi(buf: &[u8], wait_utf8: bool, wait_esc: bool) -> ParseStep {
    if buf.len() == 2 {
        return match wait_esc {
            true => ParseStep::NeedMore,
            false => ParseStep::Event(
                2,
                Event::Key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::ALT)),
            ),
        };
    }
    if buf.starts_with(&PASTE_OPEN) {
        return parse_paste(buf, wait_utf8);
    }
    if buf[2] == b'[' || buf[2] == b'M' {
        return parse_csi_special(buf, wait_esc);
    }
    let Some(rel_end) = buf[2..].iter().position(|&b| (0x40..=0x7E).contains(&b)) else {
        return match wait_esc && buf.len() < MAX_CSI_BYTES {
            true => ParseStep::NeedMore,
            false => ParseStep::Skip(buf.len().min(MAX_CSI_BYTES)),
        };
    };
    parse_csi_terminated(buf, 2 + rel_end)
}

fn parse_paste(buf: &[u8], wait_utf8: bool) -> ParseStep {
    let body = &buf[PASTE_OPEN.len()..];
    if let Some(pos) = body
        .windows(PASTE_CLOSE.len())
        .position(|w| w == PASTE_CLOSE)
    {
        let text = String::from_utf8_lossy(&body[..pos]).into_owned();
        return ParseStep::Event(
            PASTE_OPEN.len() + pos + PASTE_CLOSE.len(),
            Event::Paste(text),
        );
    }
    if wait_utf8 && buf.len() < MAX_PASTE_BYTES {
        return ParseStep::NeedMore;
    }
    ParseStep::Event(
        buf.len(),
        Event::Paste(String::from_utf8_lossy(body).into_owned()),
    )
}

fn parse_csi_special(buf: &[u8], wait_esc: bool) -> ParseStep {
    if buf[2] == b'[' {
        if buf.len() == 3 {
            return if wait_esc {
                ParseStep::NeedMore
            } else {
                ParseStep::Skip(3)
            };
        }
        return match buf[3] {
            val @ b'A'..=b'E' => {
                ParseStep::Event(4, Event::Key(KeyCode::F(1 + (val - b'A')).into()))
            }
            _ => ParseStep::Skip(4),
        };
    }
    if buf.len() < 6 {
        return if wait_esc {
            ParseStep::NeedMore
        } else {
            ParseStep::Skip(buf.len())
        };
    }
    ParseStep::Skip(6)
}

fn parse_csi_terminated(buf: &[u8], end: usize) -> ParseStep {
    let consumed = end + 1;
    let final_byte = buf[end];
    if end == 2 {
        return parse_csi_bare(final_byte, consumed);
    }
    let Ok(params) = std::str::from_utf8(&buf[2..end]) else {
        return ParseStep::Skip(consumed);
    };
    if params.starts_with(['?', '>', '<', '=']) {
        return ParseStep::Skip(consumed);
    }
    match final_byte {
        b'~' => parse_csi_tilde(params, consumed),
        b'u' => parse_csi_u(params, consumed),
        b'A' | b'B' | b'C' | b'D' | b'F' | b'H' | b'P' | b'Q' | b'R' | b'S' => {
            parse_csi_modified(params, final_byte, consumed)
        }
        _ => ParseStep::Skip(consumed),
    }
}

fn parse_csi_bare(final_byte: u8, consumed: usize) -> ParseStep {
    match final_byte {
        b'A' => ParseStep::Event(consumed, Event::Key(KeyCode::Up.into())),
        b'B' => ParseStep::Event(consumed, Event::Key(KeyCode::Down.into())),
        b'C' => ParseStep::Event(consumed, Event::Key(KeyCode::Right.into())),
        b'D' => ParseStep::Event(consumed, Event::Key(KeyCode::Left.into())),
        b'H' => ParseStep::Event(consumed, Event::Key(KeyCode::Home.into())),
        b'F' => ParseStep::Event(consumed, Event::Key(KeyCode::End.into())),
        b'Z' => ParseStep::Event(
            consumed,
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::BackTab,
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            )),
        ),
        b'I' => ParseStep::Event(consumed, Event::FocusGained),
        b'O' => ParseStep::Event(consumed, Event::FocusLost),
        b'P' => ParseStep::Event(consumed, Event::Key(KeyCode::F(1).into())),
        b'Q' => ParseStep::Event(consumed, Event::Key(KeyCode::F(2).into())),
        b'S' => ParseStep::Event(consumed, Event::Key(KeyCode::F(4).into())),
        _ => ParseStep::Skip(consumed),
    }
}

fn parse_modifiers(mask: u8) -> KeyModifiers {
    let bits = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if bits & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if bits & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if bits & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

fn parse_modifiers_state(mask: u8) -> KeyEventState {
    let bits = mask.saturating_sub(1);
    let mut state = KeyEventState::empty();
    if bits & 64 != 0 {
        state |= KeyEventState::CAPS_LOCK;
    }
    if bits & 128 != 0 {
        state |= KeyEventState::NUM_LOCK;
    }
    state
}

fn parse_kind(kind: u8) -> KeyEventKind {
    match kind {
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn parse_mod_and_kind(part: Option<&str>) -> Option<(KeyModifiers, KeyEventKind, KeyEventState)> {
    let raw = part?;
    let mut sub = raw.split(':');
    let mask: u8 = sub.next()?.parse().ok()?;
    let kind = sub
        .next()
        .and_then(|s| s.parse::<u8>().ok())
        .map_or(KeyEventKind::Press, parse_kind);
    Some((parse_modifiers(mask), kind, parse_modifiers_state(mask)))
}

fn parse_csi_tilde(params: &str, consumed: usize) -> ParseStep {
    let mut split = params.split(';');
    let Some(first) = split.next().and_then(|s| s.parse::<u8>().ok()) else {
        return ParseStep::Skip(consumed);
    };
    let (modifiers, kind, state) = parse_mod_and_kind(split.next()).unwrap_or((
        KeyModifiers::NONE,
        KeyEventKind::Press,
        KeyEventState::NONE,
    ));
    let keycode = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F(v - 10),
        v @ 17..=21 => KeyCode::F(v - 11),
        v @ 23..=26 => KeyCode::F(v - 12),
        v @ 28..=29 => KeyCode::F(v - 15),
        v @ 31..=34 => KeyCode::F(v - 17),
        _ => return ParseStep::Skip(consumed),
    };
    ParseStep::Event(
        consumed,
        Event::Key(KeyEvent::new_with_kind_and_state(
            keycode, modifiers, kind, state,
        )),
    )
}

fn parse_csi_modified(params: &str, final_byte: u8, consumed: usize) -> ParseStep {
    let mut split = params.split(';');
    let first_part = split.next();
    if final_byte == b'R' && !matches!(first_part, Some("" | "1")) {
        return ParseStep::Skip(consumed);
    }
    let (modifiers, kind, state) = parse_mod_and_kind(split.next()).unwrap_or((
        KeyModifiers::NONE,
        KeyEventKind::Press,
        KeyEventState::NONE,
    ));
    let keycode = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'F' => KeyCode::End,
        b'H' => KeyCode::Home,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return ParseStep::Skip(consumed),
    };
    ParseStep::Event(
        consumed,
        Event::Key(KeyEvent::new_with_kind_and_state(
            keycode, modifiers, kind, state,
        )),
    )
}

fn parse_csi_u(params: &str, consumed: usize) -> ParseStep {
    let mut split = params.split(';');
    let mut codepoints = split.next().unwrap_or_default().split(':');
    let Some(codepoint) = codepoints.next().and_then(|s| s.parse::<u32>().ok()) else {
        return ParseStep::Skip(consumed);
    };
    let (mut modifiers, kind, state) = parse_mod_and_kind(split.next()).unwrap_or((
        KeyModifiers::NONE,
        KeyEventKind::Press,
        KeyEventState::NONE,
    ));
    let Some(ch) = char::from_u32(codepoint) else {
        return ParseStep::Skip(consumed);
    };
    let mut keycode = match ch {
        '\u{001b}' => KeyCode::Esc,
        '\r' => KeyCode::Enter,
        '\t' if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        '\t' => KeyCode::Tab,
        '\u{007f}' => KeyCode::Backspace,
        other => KeyCode::Char(other),
    };
    if modifiers.contains(KeyModifiers::SHIFT) {
        if let Some(shifted) = codepoints
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(char::from_u32)
        {
            keycode = KeyCode::Char(shifted);
            modifiers.set(KeyModifiers::SHIFT, false);
        }
    }
    ParseStep::Event(
        consumed,
        Event::Key(KeyEvent::new_with_kind_and_state(
            keycode, modifiers, kind, state,
        )),
    )
}

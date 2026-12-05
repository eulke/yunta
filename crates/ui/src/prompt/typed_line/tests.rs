use surco::width::cell_width;

use crate::prompt::{Edit, Stroke, Typed, TypedLine};

fn typed(strokes: &[Stroke]) -> Typed {
    let mut field = TypedLine::default();
    for stroke in strokes {
        if let Edit::Answered(answer) = field.apply(*stroke) {
            return answer;
        }
    }
    field.answer()
}

fn insert(text: &str) -> Vec<Stroke> {
    text.chars().map(Stroke::Insert).collect()
}

#[test]
fn a_pasted_line_break_joins_the_lines_instead_of_answering() {
    let mut strokes = insert("alpha");
    strokes.push(Stroke::PastedBreak);
    strokes.extend(insert("beta"));
    strokes.push(Stroke::Enter);
    let answer = typed(&strokes);
    assert_eq!(answer.value, "alpha beta");
    assert!(answer.folded, "the answer came from two lines and says so");
}

#[test]
fn a_break_that_ends_a_single_pasted_line_folds_nothing() {
    let mut strokes = insert("alpha");
    strokes.push(Stroke::PastedBreak);
    strokes.push(Stroke::Enter);
    let answer = typed(&strokes);
    assert_eq!(answer.value, "alpha");
    assert!(!answer.folded, "one pasted line is one line");
}

#[test]
fn a_cursor_move_leaves_nothing_of_itself_in_the_answer() {
    let mut strokes = insert("ac");
    strokes.push(Stroke::Left);
    strokes.extend(insert("b"));
    strokes.push(Stroke::Home);
    strokes.push(Stroke::End);
    strokes.push(Stroke::Enter);
    assert_eq!(typed(&strokes).value, "abc");
}

#[test]
fn backspace_and_delete_act_on_the_character_beside_the_cursor() {
    let mut strokes = insert("abXc");
    strokes.push(Stroke::Left);
    strokes.push(Stroke::Backspace);
    strokes.push(Stroke::Enter);
    assert_eq!(typed(&strokes).value, "abc");

    let mut strokes = insert("abXc");
    strokes.push(Stroke::Home);
    strokes.push(Stroke::Delete);
    strokes.push(Stroke::Enter);
    assert_eq!(typed(&strokes).value, "bXc");
}

#[test]
fn an_edit_at_either_end_of_an_empty_line_is_no_edit() {
    let mut field = TypedLine::default();
    for stroke in [
        Stroke::Backspace,
        Stroke::Delete,
        Stroke::Left,
        Stroke::Right,
        Stroke::Home,
        Stroke::End,
    ] {
        field.apply(stroke);
    }
    assert_eq!(field.answer().value, "");
    let (_, after) = field.split();
    assert_eq!(cell_width(&after), 0);
}

#[test]
fn the_cursor_sits_in_cells_even_where_a_character_takes_two() {
    let mut field = TypedLine::default();
    for stroke in insert("実装") {
        field.apply(stroke);
    }
    field.apply(Stroke::Home);
    let (_, after) = field.split();
    assert_eq!(cell_width(&after), 4);
}

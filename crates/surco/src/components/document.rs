//! The blocks a document is built from beyond a surface's own: a titled
//! section of other blocks, a paragraph, a list whose items each carry
//! the same mark, and a file's code, with what it is to the code that
//! stands where it goes when a reader is told.

pub use surco_core::code::{Against, Marks, Part};
pub use surco_core::components::{Lead, Marked, Note, Prose, Title};

use crate::doc::Block;
use crate::line::Line;

/// A section a reader opens when they want what it holds: a task's card
/// under its step, a proof under its heading. A surface that folds draws
/// it closed under its title; every other surface draws it as the section
/// it is.
pub struct Fold(pub Section);

/// What follows a title, one step under it: a medium draws the title
/// and then each block the way it draws any other.
pub struct Section {
    /// What the title is led by, when anything leads it.
    pub lead: Option<Lead>,
    pub title: Line,
    pub blocks: Vec<Block>,
}

/// A file's code, or what of it a reader is shown: where it is, what it
/// is there for, and its lines as written.
pub struct Code {
    /// The file the code is in.
    pub at: String,
    /// What in the file the code is, outermost first: a type, then a
    /// function of it.
    pub within: Vec<String>,
    /// What the code is there for, in words.
    pub what: Option<String>,
    /// The lines shown, as written.
    pub lines: Vec<String>,
    /// How many lines the whole file has, when more than are shown.
    pub whole: usize,
    /// Where the rest is read, when not every line is shown.
    pub rest: Option<String>,
    /// What the code is to the code that stands where it goes today, when a
    /// reader is told: said under its lines with its size, and marked in its
    /// words where it modifies that code.
    pub against: Option<Against>,
}

impl Code {
    /// `code` whole, from the file at `at`.
    pub fn whole(at: impl Into<String>, what: Option<String>, code: &str) -> Self {
        let lines: Vec<String> = code.trim_end().lines().map(str::to_string).collect();
        Code {
            at: at.into(),
            within: Vec::new(),
            what,
            whole: lines.len(),
            lines,
            rest: None,
            against: None,
        }
    }

    /// This code read against `today`, the code that stands where it goes,
    /// word by word in its file's language; `None` where nothing stands
    /// there, which makes all of it new. It reads the lines the code shows,
    /// so it is told of code shown whole.
    pub fn against(mut self, today: Option<&str>) -> Self {
        self.against = Some(match today {
            None => Against::New,
            Some(today) => crate::code::compared(&self.at, &self.lines.join("\n"), today),
        });
        self
    }

    /// This code beside something of its name that stands where it goes,
    /// which is not compared.
    pub fn uncompared(mut self) -> Self {
        self.against = Some(Against::Uncompared);
        self
    }

    /// What is said under the code's lines, a part each: what it is to the
    /// code that stands where it goes, when told, and how many lines it has.
    /// A surface joins them with its separator.
    pub fn footer(&self) -> Vec<String> {
        let against = self
            .against
            .as_ref()
            .map(|against| against.word().to_string());
        let size = (self.whole > 0).then(|| crate::text::counted(self.whole, "line"));
        against.into_iter().chain(size).collect()
    }

    /// This code, as what `within` names inside its file.
    pub fn within(mut self, within: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.within = within.into_iter().map(Into::into).collect();
        self
    }

    /// `code`, the file at `at`, as a review shows it: each test whole and
    /// each function that only sets one up folded to its signature, at
    /// most `shown` lines, and where the whole file is whenever any of it
    /// is hidden. Its size is the file's own.
    pub fn reviewed(
        at: impl Into<String>,
        what: Option<String>,
        code: &str,
        shown: usize,
        whole_at: impl Into<String>,
    ) -> Self {
        let at = at.into();
        let whole_at = whole_at.into();
        let folded = crate::code::folded(&at, code);
        let mut reviewed = Code::whole(at, what, &folded).cut(shown, whole_at.clone());
        reviewed.whole = code.trim_end().lines().count();
        if reviewed.whole > reviewed.lines.len() {
            reviewed.rest.get_or_insert(whole_at);
        }
        reviewed
    }

    /// `code` with at most `shown` of its lines, and where the rest is.
    pub fn cut(mut self, shown: usize, rest: impl Into<String>) -> Self {
        if self.lines.len() > shown {
            self.lines.truncate(shown);
            self.rest = Some(rest.into());
        }
        self
    }

    /// The language a fence names for the file the code is in, by its
    /// extension, so a viewer that colors code colors it right.
    pub fn language(&self) -> &str {
        crate::code::fence(&self.at)
    }
}

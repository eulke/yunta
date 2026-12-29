//! The cases of an option as a person writes them, and the value they make: a line can be blank and
//! a count missing, so not all that is on screen is a value.

use serde_json::Value;
use yunta_domain::settings::LeewayChoice;

/// The places of an option, one a line, and its count of files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Cases {
    pub(super) places: Vec<String>,
    pub(super) files: String,
}

impl Cases {
    /// The ones the layer holds for `way`, and none when it picks another one.
    pub(super) fn of(way: &LeewayChoice) -> Self {
        let places = way.places.iter().flat_map(|list| &list.places);
        let files = way.files.as_ref().and_then(|files| files.most);
        Self {
            places: places.map(ToString::to_string).collect(),
            files: files.map(|most| most.to_string()).unwrap_or_default(),
        }
    }
}

/// What `written` says for `way`. `None` while it lacks the case it needs.
pub(super) fn value_from(way: &LeewayChoice, written: &Cases) -> Option<Value> {
    let places = written.places.iter().map(|place| place.trim());
    let places: Vec<&str> = places.filter(|place| !place.is_empty()).collect();
    // A count too long to be one stays as it is written, for the draft to refuse it.
    let count = written.files.parse::<u64>().map(Value::from);
    let count = count.unwrap_or_else(|_| Value::from(written.files.clone()));
    way.value_with(&places, (!written.files.is_empty()).then_some(count))
}

/// Whether both say the same, whatever lines of theirs are blank.
pub(super) fn says_the_same(way: &LeewayChoice, one: &Cases, other: &Cases) -> bool {
    value_from(way, one) == value_from(way, other)
}

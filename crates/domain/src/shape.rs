//! What keeps a document from being the one its type reads.
//!
//! `serde` stops at the first thing it cannot read, so whoever writes a long document learns its
//! mistakes one at a time. [`read`] leaves the yes or no to the type. When it is no, the JSON
//! Schema of that same type tells the rest: every field that is missing, unknown or of another
//! kind, each at its pointer and with what goes there.
//!
//! A schema does not tell a text or a number that has rules of its own, such as an id or a date.
//! Its type is asked about it, so the two never say different things.
//!
//! To add a document, derive `JsonSchema` on everything it is made of. A type that reads its text
//! by itself goes in `leaves`, or its mistakes are told one at a time again.

use std::borrow::Cow;
use std::fmt;

use indexmap::IndexMap;
use schemars::{schema_for, JsonSchema};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::id::{CommandName, EnvName, FindingId, GateId, OptionId, TaskId};
use crate::outline::enumeration;
use crate::plan::written::{Address, Amount, Day, Degrees, Length};

/// Places named for one mistake: enough to see that a list repeats it.
const PLACES_NAMED: usize = 3;
/// How deep the form of a place goes. What is under it is read where it is asked for.
const FORM_DEPTH: usize = 2;

/// A mistake of a document, as its type sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misfit {
    /// Where it is, as JSON pointers: `/steps/2/takes`, and the empty one is the whole document.
    /// What is missing is named by where it goes, and the same mistake in many places is told once.
    pub at: Vec<String>,
    /// What is there and what goes there.
    pub says: String,
}

/// `/steps/0/takes, /steps/1/takes and 2 more: it is missing. It takes "2h 30m".`
impl fmt::Display for Misfit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let named = self.at.iter().map(|pointer| match pointer.as_str() {
            "" => "the document",
            pointer => pointer,
        });
        let named: Vec<&str> = named.collect();
        let shown = named.get(..PLACES_NAMED).unwrap_or(&named);
        f.write_str(&shown.join(", "))?;
        let more = named.len() - shown.len();
        if more > 0 {
            write!(f, " and {more} more")?;
        }
        write!(f, ": {}", self.says)
    }
}

/// Reads `document` as a `T`, or says everything that keeps it from being one.
pub fn read<T: DeserializeOwned + JsonSchema>(document: &Value) -> Result<T, Vec<Misfit>> {
    T::deserialize(document).map_err(|refused| {
        let schema = Value::from(schema_for!(T));
        let found = misfits(&schema, document);
        if found.is_empty() {
            let says = refused.to_string();
            let at = vec![String::new()];
            return vec![Misfit { at, says }];
        }
        found
    })
}

fn misfits(schema: &Value, document: &Value) -> Vec<Misfit> {
    let mut reader = Reader {
        types: schema.get("$defs").and_then(Value::as_object),
        leaves: leaves(),
        found: IndexMap::new(),
    };
    reader.look(schema, document, "");
    let found = reader.found.into_iter();
    found.map(|(says, at)| Misfit { at, says }).collect()
}

/// A type that reads its text or its number by itself.
struct Leaf {
    /// Its name in a schema.
    name: Cow<'static, str>,
    /// One that it takes, as JSON.
    example: &'static str,
    /// What it says of a value it does not take.
    refusal: fn(&Value) -> Option<String>,
}

fn leaf<T: DeserializeOwned + JsonSchema>(example: &'static str) -> Leaf {
    Leaf {
        name: T::schema_name(),
        example,
        refusal: |value| T::deserialize(value).err().map(|why| why.to_string()),
    }
}

fn leaves() -> Vec<Leaf> {
    vec![
        leaf::<TaskId>(r#""cap-wait""#),
        leaf::<GateId>(r#""approve-plan""#),
        leaf::<OptionId>(r#""approve""#),
        leaf::<FindingId>(r#""01JGFJJZ00FB2VDN7Q5D8G4T2C""#),
        leaf::<CommandName>(r#""test""#),
        leaf::<EnvName>(r#""linux""#),
        leaf::<Length>(r#""2h 30m""#),
        leaf::<Day>(r#""2027-01-04""#),
        leaf::<Address>(r#""step:cap-wait""#),
        leaf::<Amount>("48300"),
        leaf::<Degrees>("-32.89"),
    ]
}

/// What goes in one place of a document.
enum Goes<'s> {
    Anything,
    Leaf(&'static str, fn(&Value) -> Option<String>),
    Text,
    YesOrNo,
    Number,
    /// A whole number between these two.
    Whole {
        least: u64,
        most: u64,
    },
    /// One of a few words.
    Word(Vec<&'s str>),
    /// A list of what this schema says.
    List(&'s Value),
    Fields(Fields<'s>),
    /// Any of these schemas.
    OneOf(Vec<&'s Value>),
}

/// The fields of an object.
struct Fields<'s> {
    /// Each one with whether it has to be there: those first, and the others by name.
    named: IndexMap<&'s str, (&'s Value, bool)>,
    others: Others<'s>,
}

/// What an object does with a field it does not name.
#[derive(Clone, Copy)]
enum Others<'s> {
    Refused,
    Ignored,
    /// Its fields are the entries of a map.
    Read(&'s Value),
}

impl<'s> Goes<'s> {
    const fn fields(&self) -> Option<&Fields<'s>> {
        match self {
            Self::Fields(fields) => Some(fields),
            _ => None,
        }
    }
}

impl<'s> Fields<'s> {
    fn of(schema: &'s Value) -> Self {
        let needed = schema.get("required").and_then(Value::as_array);
        let needed: Vec<&str> = needed
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let named = schema.get("properties").and_then(Value::as_object);
        let named = named.into_iter().flatten();
        let mut named: IndexMap<_, _> = named
            .map(|(name, schema)| (name.as_str(), (schema, needed.contains(&name.as_str()))))
            .collect();
        named.sort_by_cached_key(|name, _| {
            let place = needed.iter().position(|needed| needed == name);
            (place.unwrap_or(needed.len()), *name)
        });
        Self {
            named,
            others: match schema.get("additionalProperties") {
                Some(Value::Bool(false)) => Others::Refused,
                Some(each @ Value::Object(_)) => Others::Read(each),
                _ => Others::Ignored,
            },
        }
    }

    fn shared_with(&self, given: &Map<String, Value>) -> usize {
        let names = given.keys();
        names
            .filter(|name| self.named.contains_key(name.as_str()))
            .count()
    }
}

struct Reader<'s> {
    /// The types the schema names.
    types: Option<&'s Map<String, Value>>,
    leaves: Vec<Leaf>,
    /// Where each mistake is, by what it says.
    found: IndexMap<String, Vec<String>>,
}

impl<'s> Reader<'s> {
    fn add(&mut self, at: String, says: String) {
        self.found.entry(says).or_default().push(at);
    }

    fn goes(&self, schema: &'s Value) -> Goes<'s> {
        if let Some(name) = schema.get("$ref").and_then(Value::as_str) {
            let name = name.trim_start_matches("#/$defs/");
            if let Some(leaf) = self.leaves.iter().find(|leaf| leaf.name == name) {
                return Goes::Leaf(leaf.example, leaf.refusal);
            }
            let named = self.types.and_then(|types| types.get(name));
            return named.map_or(Goes::Anything, |named| self.goes(named));
        }
        if let Some(forms) = forms(schema) {
            let mut forms = forms.filter(|form| !is_null(form)).peekable();
            return match (forms.next(), forms.peek()) {
                (Some(only), None) => self.goes(only),
                (first, _) => Goes::OneOf(first.into_iter().chain(forms).collect()),
            };
        }
        let word = schema.get("const").and_then(Value::as_str);
        let words = schema.get("enum").and_then(Value::as_array);
        if word.is_some() || words.is_some() {
            let words = words.into_iter().flatten().filter_map(Value::as_str);
            return Goes::Word(word.into_iter().chain(words).collect());
        }
        let kind = match schema.get("type") {
            Some(Value::Array(kinds)) => kinds.iter().find(|kind| *kind != "null"),
            kind => kind,
        };
        match kind.and_then(Value::as_str) {
            Some("string") => Goes::Text,
            Some("boolean") => Goes::YesOrNo,
            Some("number") => Goes::Number,
            Some("integer") => Goes::Whole {
                least: schema.get("minimum").and_then(Value::as_u64).unwrap_or(0),
                most: largest(schema),
            },
            Some("array") => schema.get("items").map_or(Goes::Anything, Goes::List),
            Some("object") => Goes::Fields(Fields::of(schema)),
            _ => Goes::Anything,
        }
    }

    fn look(&mut self, schema: &'s Value, value: &Value, at: &str) {
        if value.is_null() && may_be_null(schema) {
            return;
        }
        match (self.goes(schema), value) {
            (Goes::Leaf(example, refusal), value) => {
                if let Some(why) = refusal(value) {
                    self.add(at.to_owned(), format!("{why}. It takes {example}."));
                }
            }
            (Goes::List(each), Value::Array(items)) => {
                for (place, item) in items.iter().enumerate() {
                    self.look(each, item, &format!("{at}/{place}"));
                }
            }
            (Goes::Fields(fields), Value::Object(given)) => self.fields(&fields, given, at),
            (Goes::OneOf(forms), value) => self.one_of(&forms, value, at),
            (goes, value) if is_one(&goes, value) => {}
            (goes, value) => self.does_not_fit(&[goes], Some(value), at),
        }
    }

    fn fields(&mut self, fields: &Fields<'s>, given: &Map<String, Value>, at: &str) {
        for (name, (schema, is_needed)) in &fields.named {
            if *is_needed && !given.contains_key(*name) {
                self.does_not_fit(&[self.goes(schema)], None, &under(at, name));
            }
        }
        for (name, value) in given {
            let named = fields.named.get(name.as_str()).map(|(schema, _)| *schema);
            match (named, fields.others) {
                (Some(schema), _) | (None, Others::Read(schema)) => {
                    self.look(schema, value, &under(at, name));
                }
                (None, Others::Refused) => {
                    let named = fields.named.keys().map(|name| format!("`{name}`"));
                    let named = enumeration(&named.collect::<Vec<_>>(), "and");
                    let says = format!("there is no such field. Its fields are {named}.");
                    self.add(under(at, name), says);
                }
                (None, Others::Ignored) => {}
            }
        }
    }

    /// Looks at `value` as the form its author meant: the one it says it is, or the one it has the
    /// most fields of.
    fn one_of(&mut self, forms: &[&'s Value], value: &Value, at: &str) {
        let forms: Vec<Goes<'s>> = forms.iter().map(|form| self.goes(form)).collect();
        if forms.iter().any(|form| is_one(form, value)) {
            return;
        }
        let objects = forms.iter().filter_map(Goes::fields);
        let objects: Vec<&Fields<'s>> = objects.collect();
        let given = value.as_object();
        if let Some((given, tag)) = given.zip(self.tag_of(&objects)) {
            let said = given.get(tag);
            let word = said.and_then(Value::as_str);
            let mut tagged = objects.iter();
            if let Some(meant) = tagged.find(|form| self.only_word(form, tag) == word) {
                return self.fields(meant, given, at);
            }
            let words = objects.iter().filter_map(|form| self.only_word(form, tag));
            return self.does_not_fit(&[Goes::Word(words.collect())], said, &under(at, tag));
        }
        let has = |form: &Fields| given.map_or(0, |given| form.shared_with(given));
        let most = objects.iter().map(|form| has(form)).max().unwrap_or(0);
        let mut closest = objects.iter().filter(|form| has(form) == most);
        match (given, closest.next(), closest.next()) {
            (Some(given), Some(meant), None) if most > 0 => self.fields(meant, given, at),
            _ => self.does_not_fit(&forms, Some(value), at),
        }
    }

    /// Says that `value`, or nothing, is where one of `forms` goes.
    fn does_not_fit(&mut self, forms: &[Goes<'s>], value: Option<&Value>, at: &str) {
        let forms = forms.iter().map(|form| self.form(form, FORM_DEPTH));
        let forms = enumeration(&forms.collect::<Vec<_>>(), "or");
        let is = value.map_or("it is missing".to_owned(), |value| {
            format!("{} is there", kind_of(value))
        });
        self.add(at.to_owned(), format!("{is}. It takes {forms}."));
    }

    /// The field whose word says which of `forms` an object is.
    fn tag_of(&self, forms: &[&Fields<'s>]) -> Option<&'s str> {
        let mut names = forms.first()?.named.keys().copied();
        names.find(|name| {
            forms
                .iter()
                .all(|form| self.only_word(form, name).is_some())
        })
    }

    /// What `form` takes in `name`, when it is one word and no other.
    fn only_word(&self, form: &Fields<'s>, name: &str) -> Option<&'s str> {
        match self.goes(form.named.get(name)?.0) {
            Goes::Word(words) => words.first().copied().filter(|_| words.len() == 1),
            _ => None,
        }
    }

    /// What goes in a place, as somebody would write it: `{"reason": text, "from": [text]}`. A field
    /// it can do without has a `?`.
    fn form(&self, goes: &Goes<'s>, depth: usize) -> String {
        match goes {
            Goes::Anything => "any value".to_owned(),
            Goes::Leaf(example, _) => (*example).to_owned(),
            Goes::Text => "text".to_owned(),
            Goes::YesOrNo => "true or false".to_owned(),
            Goes::Number => "a number".to_owned(),
            Goes::Whole {
                least,
                most: u64::MAX,
            } => format!("a whole number from {least}"),
            Goes::Whole { least, most } => format!("a whole number from {least} to {most}"),
            Goes::Word(words) => {
                let words: Vec<String> = words.iter().map(|word| format!("\"{word}\"")).collect();
                enumeration(&words, "or")
            }
            Goes::List(each) => format!("[{}]", self.form(&self.goes(each), depth)),
            Goes::OneOf(forms) => {
                let forms = forms.iter().map(|form| self.form(&self.goes(form), depth));
                enumeration(&forms.collect::<Vec<_>>(), "or")
            }
            Goes::Fields(_) if depth == 0 => "{…}".to_owned(),
            Goes::Fields(fields) => {
                let is_whole = depth == FORM_DEPTH;
                let named = fields.named.iter();
                let shown = named.filter(|(_, (_, is_needed))| is_whole || *is_needed);
                let shown = shown.map(|(name, (schema, is_needed))| {
                    let or_not = if *is_needed { "" } else { "?" };
                    let form = self.form(&self.goes(schema), depth - 1);
                    format!("\"{name}\"{or_not}: {form}")
                });
                let mut written: Vec<String> = shown.collect();
                if let Others::Read(each) = fields.others {
                    let form = self.form(&self.goes(each), depth - 1);
                    written.push(format!("\"its-name\": {form}"));
                }
                format!("{{{}}}", written.join(", "))
            }
        }
    }
}

/// The largest whole number that `schema` takes. A schema writes the limit of a small type, and of
/// a larger one it says the name.
fn largest(schema: &Value) -> u64 {
    let written = schema.get("maximum").and_then(Value::as_u64);
    written.unwrap_or_else(|| match schema.get("format").and_then(Value::as_str) {
        Some("int32") => i32::MAX.unsigned_abs().into(),
        Some("uint32") => u32::MAX.into(),
        Some("int64") => i64::MAX.unsigned_abs(),
        _ => u64::MAX,
    })
}

/// The schemas a place takes any of.
fn forms(schema: &Value) -> Option<impl Iterator<Item = &Value>> {
    let forms = schema.get("anyOf").or_else(|| schema.get("oneOf"))?;
    Some(forms.as_array()?.iter())
}

fn is_null(schema: &Value) -> bool {
    schema.get("type").is_some_and(|kind| kind == "null")
}

fn may_be_null(schema: &Value) -> bool {
    let kinds = schema.get("type").and_then(Value::as_array);
    kinds.is_some_and(|kinds| kinds.iter().any(|kind| kind == "null"))
        || forms(schema).is_some_and(|mut forms| forms.any(is_null))
}

/// Whether `value` is what goes in a place with nothing under it.
fn is_one(goes: &Goes, value: &Value) -> bool {
    match (goes, value) {
        (Goes::Anything, _)
        | (Goes::Text, Value::String(_))
        | (Goes::YesOrNo, Value::Bool(_))
        | (Goes::Number, Value::Number(_)) => true,
        (Goes::Whole { least, most }, value) => {
            let number = value.as_u64();
            number.is_some_and(|number| (*least..=*most).contains(&number))
        }
        (Goes::Word(words), Value::String(word)) => words.contains(&word.as_str()),
        (Goes::Leaf(_, refusal), value) => refusal(value).is_none(),
        _ => false,
    }
}

/// `value` as a sentence names it.
fn kind_of(value: &Value) -> String {
    /// Letters of a word that is quoted back. A longer text is not a word.
    const WORD_LETTERS: usize = 40;
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(_) | Value::Number(_) => format!("`{value}`"),
        Value::String(word) if word.chars().count() <= WORD_LETTERS => format!("the text `{word}`"),
        Value::String(_) => "a text".to_owned(),
        Value::Array(_) => "a list".to_owned(),
        Value::Object(_) => "an object".to_owned(),
    }
}

/// The pointer of a field of the object at `at`.
fn under(at: &str, name: &str) -> String {
    format!("{at}/{}", name.replace('~', "~0").replace('/', "~1"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::plan::PlanDocument;

    /// What `read` says of a document it does not take, one line for each mistake. They come in the
    /// order of the document, which this crate built alone does not keep.
    fn told<T: DeserializeOwned + JsonSchema>(document: &Value) -> Vec<String> {
        let refused = read::<T>(document).err().unwrap_or_default();
        let mut told: Vec<_> = refused.iter().map(ToString::to_string).collect();
        told.sort_unstable();
        told
    }

    /// A plan with its shape right and `steps`.
    fn plan_of(steps: &Value) -> Value {
        json!({
            "claim": "Nobody waits more than a minute",
            "why": { "reason": "They wait ten today", "from": ["PAY-418"] },
            "steps": steps,
            "limits": { "same": ["The first tries"] },
            "sources": { "read": ["src/retry.rs"] },
        })
    }

    #[test]
    fn what_is_no_plan_at_all_is_told_of_the_whole_of_it() {
        for (written, there) in [(json!(null), "null"), (json!([]), "a list")] {
            let told = told::<PlanDocument>(&written);
            let [line] = told.as_slice() else {
                panic!("{told:?}");
            };
            let starts = format!("the document: {there} is there. It takes {{\"claim\": text, ");
            assert!(line.starts_with(&starts), "{line}");
        }
    }

    #[test]
    fn a_plan_written_without_its_shape_learns_every_mistake_at_once() {
        let written = json!({
            "summary": "Cap the wait",
            "why": "They wait ten minutes",
            "outcomes": [{ "what": "The wait", "after": "a minute", "checked": 1 }],
            "steps": [
                { "id": "Cap it", "title": "Cap it", "description": "Caps it.", "takes": "short" },
                { "id": "tell", "title": "Tell them", "does": "Tells them.", "takes": "1h",
                  "undo": { "costs": 5 }, "criteria": ["it is told"] },
            ],
            "picture": { "title": "None", "draw": { "kind": "none" } },
            "limits": { "same": "The first tries" },
        });
        assert_eq!(
            told::<PlanDocument>(&written),
            [
                "/claim, /steps/0/does: it is missing. It takes text.",
                "/limits/same: the text `The first tries` is there. It takes [text].",
                "/outcomes/0/checked: `1` is there. It takes {\"step\": \"cap-wait\", \"how\"?: text} \
                 or text.",
                "/picture/draw/kind: the text `none` is there. It takes \"words\", \"screens\", \
                 \"parts\", \"stages\", \"lanes\", \"calendar\", \"route\", \"amounts\", \"tree\", \
                 \"fork\" or \"image\".",
                "/sources: it is missing. It takes {\"read\": [text], \"missed\"?: [text]}.",
                "/steps/0/description: there is no such field. Its fields are `id`, `title`, \
                 `does`, `takes`, `ask_first`, `changes`, `criteria`, `depends_on`, `invariants`, \
                 `leaves`, `not_before`, `notes`, `phase`, `scope`, `undo`, `unproven`, `uses`, \
                 `who` and `wording`.",
                "/steps/0/id: invalid TaskId `Cap it`: must start with a lowercase ASCII letter. \
                 It takes \"cap-wait\".",
                "/steps/0/takes: invalid DurationSpec `short`: must be a non-negative duration \
                 with unit suffix (`s`, `m`, `h`, `d`). It takes \"2h 30m\".",
                "/steps/1/criteria/0: the text `it is told` is there. It takes {\"cmd\": text, \
                 \"proves\": text, \"environment\"?: \"linux\", \"guard\"?: true or false, \
                 \"proof\"?: [text]}, {\"run\": \"test\", \"proves\": text, \"environment\"?: \
                 \"linux\", \"guard\"?: true or false, \"proof\"?: [text]} or {\"gone\": text, \
                 \"in\": text, \"proves\": text}.",
                "/steps/1/undo/costs: `5` is there. It takes text.",
                "/summary: there is no such field. Its fields are `claim`, `why`, `steps`, \
                 `limits`, `sources`, `choices`, `date`, `how`, `look_first`, `meanwhile`, \
                 `money`, `outcomes`, `outside`, `picture`, `risks`, `shapes`, `starts`, \
                 `way_back` and `work_cost`.",
                "/why: the text `They wait ten minutes` is there. It takes {\"reason\": text, \
                 \"from\": [text]}.",
            ]
        );
    }

    #[test]
    fn what_goes_in_a_text_with_rules_of_its_own_keeps_them() {
        for leaf in leaves() {
            let example = serde_json::from_str(leaf.example).unwrap();
            assert_eq!((leaf.refusal)(&example), None, "{}", leaf.name);
        }
    }

    /// A type may take what its schema does not, and then nobody learns of the mistake.
    #[test]
    fn what_a_field_cannot_hold_is_told_with_the_rest() {
        let mut plan = plan_of(&json!([
            { "id": "cap", "title": "Cap it", "does": "Caps the wait.", "takes": "an hour" },
        ]));
        plan["money"] = json!({
            "currency": "$", "title": "The cups", "total": 5, "people": 4_294_967_296_u64,
            "rows": [{ "what": "Cups", "amount": 5 }],
        });
        assert_eq!(
            told::<PlanDocument>(&plan),
            [
                "/money/people: `4294967296` is there. It takes a whole number from 0 to 4294967295.",
                "/steps/0/takes: invalid DurationSpec `an hour`: must be a non-negative duration \
                 with unit suffix (`s`, `m`, `h`, `d`). It takes \"2h 30m\".",
            ]
        );
    }

    #[test]
    fn a_field_nobody_reads_is_told_wherever_it_is() {
        let mut plan = plan_of(&json!([
            { "id": "cap", "title": "Cap it", "does": "Caps the wait.", "takes": "1h" },
        ]));
        plan["outcomes"] = json!([
            { "what": "The wait", "after": "a minute", "checked": { "step": "cap", "who": "Ana" } },
        ]);
        plan["picture"] = json!({ "title": "It ends", "draw": { "kind": "calendar", "weeks": 3 } });
        assert_eq!(
            told::<PlanDocument>(&plan),
            [
                "/outcomes/0/checked/who: there is no such field. Its fields are `step` and `how`.",
                "/picture/draw/weeks: there is no such field. Its fields are `kind`.",
            ]
        );
    }

    #[test]
    fn a_mistake_a_list_repeats_is_told_once_with_its_places() {
        let step = json!({ "id": "cap", "title": "Cap it", "does": "Caps the wait." });
        assert_eq!(
            told::<PlanDocument>(&plan_of(&json!(vec![step; 5]))),
            ["/steps/0/takes, /steps/1/takes, /steps/2/takes and 2 more: it is missing. It takes \"2h 30m\"."]
        );
    }
}

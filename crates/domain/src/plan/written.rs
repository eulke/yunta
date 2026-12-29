//! How a plan writes its numbers and addresses: text and plain numbers an agent types, read into
//! types that compare exactly.

use std::borrow::Cow;
use std::fmt;

use jiff::civil::Date;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::PlanPlace;
use crate::grant::grouped;
use crate::id::DurationSpec;

/// Hundredths in one unit of money, the finest amount a plan writes.
const HUNDREDTHS: f64 = 100.0;
/// Millionths in one degree: about 11 cm on the ground, finer than any plan needs.
const MILLIONTHS: f64 = 1_000_000.0;
/// How far a number may be from a whole count of its finest unit: what `f64` loses on the way.
const LOST_ON_THE_WAY: f64 = 1e-4;

/// An amount of money, or of anything counted with two decimals. Written as a number: `48300`,
/// `1.05`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Amount(i64);

impl Amount {
    #[must_use]
    pub const fn from_hundredths(hundredths: i64) -> Self {
        Self(hundredths)
    }

    #[must_use]
    pub const fn hundredths(self) -> i64 {
        self.0
    }

    /// The sum, or `None` when it does not fit.
    pub fn sum(amounts: impl IntoIterator<Item = Self>) -> Option<Self> {
        let mut amounts = amounts.into_iter();
        let sum = amounts.try_fold(0_i64, |sum, amount| sum.checked_add(amount.0));
        sum.map(Self)
    }
}

/// `48,300`, `1.05`, `-12`: no sign of a currency, which its budget has.
impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = self.0.unsigned_abs();
        let (whole, rest) = (size / 100, size % 100);
        if self.0 < 0 {
            f.write_str("-")?;
        }
        f.write_str(&grouped(whole))?;
        if rest > 0 {
            write!(f, ".{rest:02}")?;
        }
        Ok(())
    }
}

/// A latitude or a longitude. Written as a number: `-32.89`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Degrees(i32);

impl Degrees {
    #[must_use]
    pub fn degrees(self) -> f64 {
        f64::from(self.0) / MILLIONTHS
    }
}

/// `number` as a count of the finest unit it can be written in.
fn counted<E: serde::de::Error>(number: f64, unit: f64, says: &'static str) -> Result<i64, E> {
    let exact = number * unit;
    let whole = exact.round();
    // Every whole number up to 2^53 is exact in an `f64`; beyond it the count would be a guess.
    let fits = whole.abs() <= 9_007_199_254_740_992.0;
    if !fits || (exact - whole).abs() > LOST_ON_THE_WAY {
        return Err(E::custom(says));
    }
    #[allow(clippy::cast_possible_truncation)] // Checked above: whole, and inside 2^53.
    Ok(whole as i64)
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let number = f64::deserialize(from)?;
        counted(number, HUNDREDTHS, "an amount has two decimals at most").map(Self)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        if self.0 % 100 == 0 {
            to.serialize_i64(self.0 / 100)
        } else {
            #[allow(clippy::cast_precision_loss)] // Read back from an `f64` that held it.
            to.serialize_f64(self.0 as f64 / HUNDREDTHS)
        }
    }
}

impl JsonSchema for Amount {
    fn schema_name() -> Cow<'static, str> {
        "Amount".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "number", "multipleOf": 0.01 })
    }
}

impl<'de> Deserialize<'de> for Degrees {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let number = f64::deserialize(from)?;
        if !(-180.0..=180.0).contains(&number) {
            return Err(D::Error::custom("a place is between -180 and 180 degrees"));
        }
        #[allow(clippy::cast_possible_truncation)] // At most 180 million.
        Ok(Self((number * MILLIONTHS).round() as i32))
    }
}

impl Serialize for Degrees {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_f64(self.degrees())
    }
}

impl JsonSchema for Degrees {
    fn schema_name() -> Cow<'static, str> {
        "Degrees".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "number", "minimum": -180, "maximum": 180 })
    }
}

/// Declares the type a schema names where a plan writes a text with rules of its own, and what
/// reads that text.
macro_rules! text_of_a_plan {
    ($(#[$doc:meta])* $name:ident, $read:expr) => {
        $(#[$doc])*
        #[derive(Debug, JsonSchema)]
        pub(crate) struct $name(#[allow(dead_code)] String);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
                let written = String::deserialize(from)?;
                $read(&written).map_err(D::Error::custom)?;
                Ok(Self(written))
            }
        }
    };
}

text_of_a_plan!(
    /// A length of time: `9m`, `2h 30m`, `5d`.
    Length,
    DurationSpec::parse
);
text_of_a_plan!(
    /// A day: `2027-01-04`.
    Day,
    str::parse::<Date>
);
text_of_a_plan!(
    /// A part of the plan, or some items of one that is a list: `choice:dead-address`, `2@risks`.
    Address,
    PlanPlace::parse
);

/// A length of time as text: `9m`, `2h 30m`, `5d`.
pub(super) mod duration {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::id::{DurationSpec, SECS_PER_DAY, SECS_PER_HOUR, SECS_PER_MINUTE};

    /// The shortest text [`DurationSpec::parse`] reads back as the same length.
    pub(in crate::plan) fn text(length: DurationSpec) -> String {
        let mut left = length.as_secs();
        let mut parts = Vec::new();
        for (unit, letter) in [
            (SECS_PER_DAY, 'd'),
            (SECS_PER_HOUR, 'h'),
            (SECS_PER_MINUTE, 'm'),
            (1, 's'),
        ] {
            let count = left / unit;
            left %= unit;
            if count > 0 {
                parts.push(format!("{count}{letter}"));
            }
        }
        if parts.is_empty() {
            return "0m".to_owned();
        }
        parts.join(" ")
    }

    pub(in crate::plan) fn serialize<S: Serializer>(
        length: &DurationSpec,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        to.serialize_str(&text(*length))
    }

    pub(in crate::plan) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<DurationSpec, D::Error> {
        let written = String::deserialize(from)?;
        DurationSpec::parse(&written).map_err(D::Error::custom)
    }
}

/// [`duration`], for a length that may be absent.
pub(super) mod duration_or_none {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::id::DurationSpec;

    pub(in crate::plan) fn serialize<S: Serializer>(
        length: &Option<DurationSpec>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        match length {
            Some(length) => super::duration::serialize(length, to),
            None => to.serialize_none(),
        }
    }

    pub(in crate::plan) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<DurationSpec>, D::Error> {
        let written = Option::<String>::deserialize(from)?;
        let length = written.map(|written| DurationSpec::parse(&written));
        length.transpose().map_err(D::Error::custom)
    }
}

/// A place of the plan as text: `choice:dead-address`, `2@risks`.
pub(super) mod place {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::plan::PlanPlace;

    pub(in crate::plan) fn serialize<S: Serializer>(
        place: &Option<PlanPlace>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        match place {
            Some(place) => to.collect_str(place),
            None => to.serialize_none(),
        }
    }

    pub(in crate::plan) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<PlanPlace>, D::Error> {
        let written = Option::<String>::deserialize(from)?;
        let place = written.map(|written| PlanPlace::parse(&written));
        place.transpose().map_err(D::Error::custom)
    }
}

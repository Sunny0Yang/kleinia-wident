// SPDX-License-Identifier: Apache-2.0
//! Conditions and how they are evaluated against a [`View`].

use std::collections::BTreeSet;

use crate::file::Conditions;
use crate::regex_ffi::Regex;
use crate::view::View;

/// Why a value specification is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValueError {
    value: String,
    reason: String,
}

impl ValueError {
    pub(crate) fn new(value: &str, reason: String) -> Self {
        Self {
            value: value.to_owned(),
            reason,
        }
    }

    /// The offending specification.
    #[cfg(test)]
    pub(crate) fn value(&self) -> &str {
        &self.value
    }

    /// Why it is offending, in one sentence.
    pub(crate) fn reason(&self) -> &str {
        &self.reason
    }
}

/// One comparison applied to every value of an attribute.
#[derive(Debug, Clone)]
pub(crate) enum Single {
    /// Some value equals the literal.
    Equal(String),
    /// The attribute has at least one value.
    Present,
    /// The attribute has no value.
    Absent,
    /// Some value contains a match of the regular expression.
    Regex(Regex),
    /// The attribute has a value and none equals the literal.
    NotEqual(String),
    /// The attribute has a value and none matches the regular expression.
    NotRegex(Regex),
}

impl Single {
    /// Parses one value specification. The grammar is: `!~` negates a
    /// regular expression, `~` introduces one, `null` tests for absence,
    /// `!null` for presence, `!` negates a literal, and anything else is a
    /// literal.
    pub(crate) fn parse(spec: &str) -> Result<Self, ValueError> {
        let invalid = |reason: &str| Err(ValueError::new(spec, reason.to_owned()));
        if let Some(pattern) = spec.strip_prefix("!~") {
            if pattern.is_empty() {
                return invalid("'!~' is not followed by a pattern");
            }
            return Regex::compile(pattern).map(Self::NotRegex);
        }
        if let Some(pattern) = spec.strip_prefix('~') {
            if pattern.is_empty() {
                return invalid("'~' is not followed by a pattern");
            }
            return Regex::compile(pattern).map(Self::Regex);
        }
        match spec {
            "null" => Ok(Self::Absent),
            "!null" => Ok(Self::Present),
            "" => invalid("empty value"),
            "!" => invalid("'!' is not followed by a literal"),
            _ => match spec.strip_prefix('!') {
                Some(literal) => Ok(Self::NotEqual(literal.to_owned())),
                None => Ok(Self::Equal(spec.to_owned())),
            },
        }
    }

    /// Whether the attribute's values satisfy the comparison.
    pub(crate) fn matches(&self, values: &BTreeSet<String>) -> bool {
        match self {
            Self::Equal(literal) => values.contains(literal),
            Self::Present => !values.is_empty(),
            Self::Absent => values.is_empty(),
            Self::Regex(re) => values.iter().any(|value| re.is_match(value)),
            Self::NotEqual(literal) => !values.is_empty() && !values.contains(literal),
            Self::NotRegex(re) => !values.is_empty() && !values.iter().any(|value| re.is_match(value)),
        }
    }

    /// The literal this comparison tests for equality, when it is one.
    pub(crate) fn literal(&self) -> Option<&str> {
        match self {
            Self::Equal(literal) => Some(literal),
            _ => None,
        }
    }
}

/// Every condition on one attribute: they are alternatives.
#[derive(Debug, Clone)]
pub struct Condition {
    /// Attribute name.
    pub key: String,
    alternatives: Vec<Single>,
}

impl Condition {
    fn compile(key: &str, spec: &[String]) -> Result<Self, String> {
        let mut alternatives = Vec::with_capacity(spec.len());
        for one in spec {
            let single = Single::parse(one).map_err(|err| {
                format!("attribute {key:?}, value {spec:?}: {}", err.reason())
            })?;
            alternatives.push(single);
        }
        Ok(Self {
            key: key.to_owned(),
            alternatives,
        })
    }

    /// Whether any comparison holds for the attribute in `view`.
    pub fn holds(&self, view: &View) -> bool {
        self.alternatives.iter().any(|single| single.matches(view.get(&self.key)))
    }

    /// The literals of the equality comparisons among the alternatives.
    pub(crate) fn literals(&self) -> impl Iterator<Item = &str> {
        self.alternatives.iter().filter_map(Single::literal)
    }

    /// Whether any comparison of the condition would hold for a subject
    /// whose attribute is exactly `value`.
    pub(crate) fn admits(&self, value: &str) -> bool {
        let one = BTreeSet::from([value.to_owned()]);
        self.alternatives.iter().any(|single| single.matches(&one))
    }
}

/// The conditions of one rule object: `all` must hold, and when `any` is
/// not empty at least one of its alternatives must hold as well.
#[derive(Debug, Clone, Default)]
pub struct Predicate {
    /// Conditions that must all hold.
    pub all: Vec<Condition>,
    /// Alternatives, each a list of conditions that must all hold.
    pub any: Vec<Vec<Condition>>,
}

impl Predicate {
    pub(crate) fn compile(
        all: Option<&Conditions>,
        any: Option<&[Conditions]>,
    ) -> Result<Self, String> {
        let mut predicate = Predicate::default();
        for (key, spec) in all.into_iter().flatten() {
            predicate.all.push(Condition::compile(key, spec.specs())?);
        }
        for alternative in any.into_iter().flatten() {
            let mut compiled = Vec::with_capacity(alternative.len());
            for (key, spec) in alternative {
                compiled.push(Condition::compile(key, spec.specs())?);
            }
            predicate.any.push(compiled);
        }
        if predicate.all.is_empty() && predicate.any.is_empty() {
            return Err("a rule needs a match object or at least one match_any alternative".to_owned());
        }
        if predicate.any.iter().any(Vec::is_empty) {
            return Err("a match_any alternative without conditions never matches".to_owned());
        }
        Ok(predicate)
    }

    /// Whether the predicate holds, and with how many conditions: all of
    /// `all` plus those of the satisfied alternative with the most. A
    /// larger number means a more specific match.
    pub fn matches(&self, view: &View) -> Option<usize> {
        if !self.all.iter().all(|condition| condition.holds(view)) {
            return None;
        }
        let mut matched = self.all.len();
        if !self.any.is_empty() {
            matched += self
                .any
                .iter()
                .filter(|alternative| alternative.iter().all(|condition| condition.holds(view)))
                .map(Vec::len)
                .max()?;
        }
        Some(matched)
    }

    /// Every condition of the predicate, of `all` and of every alternative.
    pub fn conditions(&self) -> impl Iterator<Item = &Condition> {
        self.all.iter().chain(self.any.iter().flatten())
    }

    /// The conditions that test `key`.
    pub fn conditions_on<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a Condition> + 'a {
        self.conditions().filter(move |condition| condition.key == key)
    }

    /// Every attribute name the predicate tests.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.all
            .iter()
            .chain(self.any.iter().flatten())
            .map(|condition| condition.key.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::ValueSpec;

    fn view(pairs: &[(&str, &[&str])]) -> View {
        let mut view = View::new();
        for (key, values) in pairs {
            view.set(key, values.iter().copied());
        }
        view
    }

    fn single(spec: &str, values: &[&str]) -> bool {
        Single::parse(spec)
            .expect("valid specification")
            .matches(&values.iter().map(|value| (*value).to_owned()).collect())
    }

    #[test]
    fn every_operator_behaves_on_present_and_absent_attributes() {
        let empty: &[&str] = &[];
        // literal equality
        assert!(single("focused", &["focused"]));
        assert!(!single("focused", &["visible"]));
        assert!(!single("focused", empty));
        // negated literal: an absent attribute never satisfies it
        assert!(single("!focused", &["visible"]));
        assert!(!single("!focused", &["focused", "visible"]));
        assert!(!single("!focused", empty));
        // presence and absence
        assert!(single("!null", &["anything"]));
        assert!(!single("!null", empty));
        assert!(single("null", empty));
        assert!(!single("null", &["anything"]));
        // regular expressions, unanchored
        assert!(single("~^app-gnome", &["app-gnome-org.gnome.Nautilus-4242.scope"]));
        assert!(single("~Nautilus", &["app-gnome-org.gnome.Nautilus-4242.scope"]));
        assert!(!single("~^gnome", &["app-gnome-x"]));
        assert!(!single("~Nautilus", empty));
        // negated regular expression
        assert!(single("!~^app-", &["run-1.scope"]));
        assert!(!single("!~^app-", &["app-1.scope", "run-1.scope"]));
        assert!(!single("!~^app-", empty));
        // a literal that looks like a prefix is still a literal
        assert!(single("!null", &["!null"]));
    }

    #[test]
    fn malformed_specifications_are_refused() {
        for bad in ["", "!", "~", "!~"] {
            assert!(Single::parse(bad).is_err(), "{bad:?} must be refused");
        }
        let err = Single::parse("~a(").expect_err("invalid pattern");
        assert_eq!(err.value(), "a(", "the error names the pattern, not the marker");
        // Without the marker the text is a literal, pattern characters included.
        assert!(single("a(", &["a("]));
        assert!(!err.reason().is_empty());
    }

    #[test]
    fn predicate_counts_the_most_specific_satisfied_alternative() {
        let mut all = Conditions::new();
        all.insert("cpu.cores".to_owned(), ValueSpec::one("multi"));
        let mut first = Conditions::new();
        first.insert("attention".to_owned(), ValueSpec::one("!focused"));
        let mut second = Conditions::new();
        second.insert("attention".to_owned(), ValueSpec::one("!focused"));
        second.insert("fullscreen".to_owned(), ValueSpec::one("true"));
        let predicate =
            Predicate::compile(Some(&all), Some(&[first, second])).expect("valid predicate");

        assert_eq!(predicate.matches(&view(&[("cpu.cores", &["multi"]), ("attention", &["background"])])), Some(2));
        assert_eq!(
            predicate.matches(&view(&[("cpu.cores", &["multi"]), ("attention", &["background"]), ("fullscreen", &["true"])])),
            Some(3)
        );
        assert_eq!(predicate.matches(&view(&[("cpu.cores", &["multi"]), ("attention", &["focused"])])), None);
        assert_eq!(predicate.matches(&view(&[("cpu.cores", &["single"]), ("attention", &["background"])])), None);
        assert_eq!(
            predicate.matches(&view(&[("cpu.cores", &["multi"])])),
            None,
            "an absent attribute never satisfies a negated condition"
        );
    }

    #[test]
    fn a_predicate_without_conditions_is_refused() {
        assert!(Predicate::compile(None, None).is_err());
        assert!(Predicate::compile(Some(&Conditions::new()), None).is_err());
        assert!(Predicate::compile(None, Some(&[Conditions::new()])).is_err());
        let mut unknown = Conditions::new();
        unknown.insert("no-such-attribute".to_owned(), ValueSpec::one("x"));
        let predicate = Predicate::compile(Some(&unknown), None).expect("compiles; the key is checked by the loader");
        let tested: Vec<&str> = predicate.keys().collect();
        assert_eq!(tested, ["no-such-attribute"]);
    }
}

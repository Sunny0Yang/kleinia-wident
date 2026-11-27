// SPDX-License-Identifier: Apache-2.0
//! The attribute view a rule is evaluated against.

use std::collections::{BTreeMap, BTreeSet};

/// The facts known about one subject at one moment.
///
/// Every attribute is a set of strings. A single-valued attribute (a
/// desktop id, a level such as `multi`) is a set of at most one element, a
/// multi-valued one (the process names of a subject's tasks) holds as many
/// as exist, and an attribute nothing is known about is simply absent.
/// Absence is what makes the difference between "no" and "not measured":
/// a condition on an absent attribute holds only when it tests for absence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View(BTreeMap<String, BTreeSet<String>>);

impl View {
    /// A view without any attribute.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the values of an attribute. An empty `values` removes the
    /// attribute.
    pub fn set(&mut self, key: &str, values: impl IntoIterator<Item = impl Into<String>>) {
        let set: BTreeSet<String> = values.into_iter().map(Into::into).collect();
        if set.is_empty() {
            self.0.remove(key);
        } else {
            self.0.insert(key.to_owned(), set);
        }
    }

    /// Adds one value to an attribute, creating it when absent.
    pub fn add(&mut self, key: &str, value: impl Into<String>) {
        self.0.entry(key.to_owned()).or_default().insert(value.into());
    }

    /// Removes an attribute.
    pub fn remove(&mut self, key: &str) {
        self.0.remove(key);
    }

    /// The values of an attribute; an empty set when it is absent.
    pub fn get(&self, key: &str) -> &BTreeSet<String> {
        static EMPTY: BTreeSet<String> = BTreeSet::new();
        self.0.get(key).unwrap_or(&EMPTY)
    }

    /// Whether nothing at all is known.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The attributes that are present.
    pub fn present_keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

impl<K: AsRef<str>, V: AsRef<str>> FromIterator<(K, Vec<V>)> for View {
    fn from_iter<I: IntoIterator<Item = (K, Vec<V>)>>(iter: I) -> Self {
        let mut view = View::new();
        for (key, values) in iter {
            view.set(key.as_ref(), values.iter().map(|value| value.as_ref()));
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_and_empty_are_the_same_state() {
        let mut view = View::new();
        assert!(view.get("comm").is_empty());
        view.set("comm", Vec::<String>::new());
        assert!(view.get("comm").is_empty());
        assert!(view.is_empty());
        view.add("comm", "gcc");
        view.add("comm", "ld");
        view.add("comm", "gcc");
        assert_eq!(view.get("comm"), &BTreeSet::from(["gcc".to_owned(), "ld".to_owned()]));
        view.set("comm", ["rustc"]);
        assert_eq!(view.get("comm"), &BTreeSet::from(["rustc".to_owned()]));
        view.remove("comm");
        assert!(view.is_empty());
    }

    #[test]
    fn values_are_deduplicated_and_sorted() {
        let view: View = [("comm", vec!["z", "a", "z"]), ("unit", vec!["x.service"])]
            .into_iter()
            .collect();
        let keys: Vec<&str> = view.present_keys().collect();
        assert_eq!(keys, ["comm", "unit"]);
        let values: Vec<&str> = view.get("comm").iter().map(String::as_str).collect();
        assert_eq!(values, ["a", "z"]);
    }
}

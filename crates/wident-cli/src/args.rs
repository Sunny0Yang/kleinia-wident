// SPDX-License-Identifier: Apache-2.0
//! The arguments of one command, read once.

/// The arguments of one command.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// Every option with the value it was given; flags have the empty
    /// value.
    options: Vec<(String, String)>,
    /// The arguments that are not options.
    operands: Vec<String>,
}

impl Parsed {
    /// Reads `arguments`, which are those after the command's name.
    ///
    /// `valued` are the options that take a value and `flags` those that
    /// stand alone, both spelled with their leading dashes. An option with
    /// a value is written `--name=value` or `--name value`; a value that
    /// starts with `--` needs the form with `=`. A flag is never taken for
    /// a value. `--` ends the options: everything after it is an operand.
    /// An option that is neither valued nor a flag, a valued option without
    /// a value and an operand where none is expected are errors.
    pub fn read(arguments: &[String], valued: &[&str], flags: &[&str]) -> Result<Self, String> {
        let mut parsed = Self::default();
        let mut rest = arguments.iter();
        while let Some(argument) = rest.next() {
            if argument == "--" {
                parsed.operands.extend(rest.cloned());
                break;
            }
            let Some(option) = argument.strip_prefix("--") else {
                parsed.operands.push(argument.clone());
                continue;
            };
            let (name, inline) = match option.split_once('=') {
                Some((name, value)) => (format!("--{name}"), Some(value.to_owned())),
                None => (argument.clone(), None),
            };
            if flags.contains(&name.as_str()) {
                if inline.is_some() {
                    return Err(format!("{name} takes no value"));
                }
                parsed.options.push((name, String::new()));
            } else if valued.contains(&name.as_str()) {
                let value = match inline {
                    Some(value) => value,
                    None => match rest.next() {
                        Some(value) if !value.starts_with("--") => value.clone(),
                        _ => return Err(format!("{name} needs a value")),
                    },
                };
                parsed.options.push((name, value));
            } else {
                return Err(format!("{name} is not an option here"));
            }
        }
        Ok(parsed)
    }

    /// How often the flag `name` was given.
    pub fn count(&self, name: &str) -> usize {
        self.options.iter().filter(|(option, _)| option == name).count()
    }

    /// Whether the flag `name` was given.
    pub fn flag(&self, name: &str) -> bool {
        self.count(name) > 0
    }

    /// The value of `name`, when it was given; `None` when it was not.
    ///
    /// # Panics
    ///
    /// When `name` was given more than once: such an option is read with
    /// [`Parsed::values`], and taking one of several is a mistake of the
    /// command, not of the user.
    pub fn value(&self, name: &str) -> Option<&str> {
        let mut values = self.values(name).into_iter();
        let first = values.next();
        assert!(values.next().is_none(), "{name} was given more than once; read it with values()");
        first
    }

    /// Every value of `name`, in the order they were given.
    pub fn values(&self, name: &str) -> Vec<&str> {
        self.options.iter().filter(|(option, _)| option == name).map(|(_, value)| value.as_str()).collect()
    }

    /// The arguments that are not options.
    pub fn operands(&self) -> &[String] {
        &self.operands
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(arguments: &[&str], valued: &[&str], flags: &[&str]) -> Result<Parsed, String> {
        Parsed::read(&arguments.iter().map(|argument| argument.to_string()).collect::<Vec<_>>(), valued, flags)
    }

    #[test]
    fn a_value_follows_after_a_space_or_an_equals_sign() {
        let parsed = read(&["--out", "a.jsonl", "--rules-dir=b", "--rules-dir", "c", "--anonymize", "rest"], &["--out", "--rules-dir"], &["--anonymize"]).expect("read");
        assert_eq!(parsed.value("--out"), Some("a.jsonl"));
        assert_eq!(parsed.values("--rules-dir"), ["b", "c"]);
        assert!(parsed.flag("--anonymize"));
        assert!(!parsed.flag("--debug"));
        assert_eq!(parsed.operands(), ["rest"]);
    }

    #[test]
    fn a_value_that_starts_with_dashes_needs_the_equals_form_and_two_dashes_end_the_options() {
        let parsed = read(&["--out=--weird-name", "--", "--not-an-option"], &["--out"], &[]).expect("read");
        assert_eq!(parsed.value("--out"), Some("--weird-name"));
        assert_eq!(parsed.operands(), ["--not-an-option"]);
        assert_eq!(read(&["--out", "--anonymize"], &["--out"], &["--anonymize"]), Err("--out needs a value".to_owned()));
    }

    #[test]
    fn what_cannot_be_meant_is_refused_with_the_reason() {
        assert_eq!(read(&["--nope"], &[], &[]), Err("--nope is not an option here".to_owned()));
        assert_eq!(read(&["--anonymize=1"], &[], &["--anonymize"]), Err("--anonymize takes no value".to_owned()));
        assert_eq!(read(&["--out"], &["--out"], &[]), Err("--out needs a value".to_owned()));
        let twice = read(&["--out", "a", "--out=b"], &["--out"], &[]).expect("read");
        assert_eq!(twice.values("--out"), ["a", "b"]);
    }
}

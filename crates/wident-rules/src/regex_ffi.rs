// SPDX-License-Identifier: Apache-2.0
//! POSIX extended regular expressions, through the C library.
//!
//! Rule packs promise POSIX extended syntax, and the C library of the system
//! is the implementation that promise refers to, so no second regex engine
//! is pulled in. Matching is unanchored: the pattern is wrapped by the
//! caller's intent, never by `^` and `$` of its own.

use std::ffi::{CStr, CString};
use std::str;
use std::mem::MaybeUninit;
use std::os::raw::{c_char, c_int};

use crate::predicate::ValueError;

/// A compiled pattern. It is immutable after compilation, which is what
/// makes it safe to share between threads.
#[derive(Debug)]
pub(crate) struct Regex {
    raw: libc::regex_t,
    pattern: CString,
}

// SAFETY: `regex_t` is only written by `regcomp` and only read afterwards;
// `regexec` takes a `*const`.
unsafe impl Send for Regex {}
unsafe impl Sync for Regex {}

impl Regex {
    /// Compiles `pattern` with extended syntax and without capture groups.
    pub(crate) fn compile(pattern: &str) -> Result<Self, ValueError> {
        let c_pattern = CString::new(pattern)
            .map_err(|_| ValueError::new(pattern, "contains a NUL byte".to_owned()))?;
        let mut raw = MaybeUninit::<libc::regex_t>::uninit();
        // SAFETY: `raw` points to writable memory of the size `regcomp`
        // expects and `c_pattern` is a valid NUL-terminated string.
        let rc = unsafe {
            libc::regcomp(
                raw.as_mut_ptr(),
                c_pattern.as_ptr(),
                libc::REG_EXTENDED | libc::REG_NOSUB,
            )
        };
        if rc != 0 {
            let mut buffer = [0 as c_char; 256];
            // SAFETY: on failure `raw` still holds the error code `regerror`
            // reads, and `buffer` is writable for its whole length.
            unsafe {
                libc::regerror(rc, raw.as_ptr(), buffer.as_mut_ptr(), buffer.len());
            }
            // SAFETY: `regerror` NUL-terminates its output.
            let reason = unsafe { CStr::from_ptr(buffer.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(ValueError::new(pattern, reason));
        }
        // SAFETY: `regcomp` returned 0 and has fully initialised `raw`.
        let raw = unsafe { raw.assume_init() };
        Ok(Self { raw, pattern: c_pattern })
    }

    /// Whether `text` contains a match. `text` must not contain a NUL byte;
    /// attribute values never do, because every one of them comes from a
    /// NUL-terminated source.
    pub(crate) fn is_match(&self, text: &str) -> bool {
        debug_assert!(!text.contains('\0'));
        let mut buffer = Vec::with_capacity(text.len() + 1);
        buffer.extend_from_slice(text.as_bytes());
        buffer.push(0);
        // SAFETY: `self.raw` is an initialised compiled pattern, `buffer` is
        // NUL-terminated, and the null match array is allowed with
        // `REG_NOSUB`.
        let rc: c_int = unsafe {
            libc::regexec(
                &self.raw,
                buffer.as_ptr().cast::<c_char>(),
                0,
                std::ptr::null_mut(),
                0,
            )
        };
        rc == 0
    }
}

impl Clone for Regex {
    fn clone(&self) -> Self {
        // A compiled expression cannot be copied byte for byte, because it
        // owns buffers; compiling the same pattern again is the copy.
        let pattern = str::from_utf8(self.pattern.to_bytes()).expect("compiled from UTF-8");
        Self::compile(pattern).expect("a pattern that compiled once compiles again")
    }
}

impl Drop for Regex {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was initialised by a successful `regcomp` and is
        // freed once here.
        unsafe { libc::regfree(&mut self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_is_unanchored_extended_and_case_sensitive() {
        let re = Regex::compile("Nautilus|Files").expect("valid pattern");
        assert!(re.is_match("org.gnome.Nautilus.desktop"));
        assert!(re.is_match("My Files"));
        assert!(!re.is_match("nautilus.desktop"));
        assert!(!re.is_match("NAUTILUS"));
        assert!(!re.is_match("gnome"));

        let re = Regex::compile("^(app|run)-[0-9]+\\.scope$").expect("valid pattern");
        assert!(re.is_match("app-42.scope"));
        assert!(!re.is_match("app-42.scope.extra"));
    }

    #[test]
    fn invalid_patterns_report_the_c_library_reason() {
        let err = Regex::compile("a(").expect_err("unbalanced parenthesis");
        assert_eq!(err.value(), "a(");
        assert!(!err.reason().is_empty());
    }

    #[test]
    fn non_utf8_free_but_unusual_values_match_as_bytes() {
        let re = Regex::compile("名$").expect("valid pattern");
        assert!(re.is_match("窗口标题名"));
        assert!(!re.is_match("标题"));
    }
}

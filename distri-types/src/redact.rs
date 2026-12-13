//! Helpers for `Debug` impls of types that hold a secret (an API key, a token,
//! a password). A secret field is never formatted: it shows as `"[redacted]"`,
//! and an `Option` keeps whether it is set (`Some("[redacted]")` / `None`), which
//! is what a log line needs to explain a failure.

use std::fmt;

/// The text a redacted secret shows as.
pub const REDACTED: &str = "[redacted]";

/// Debug-formats as `"[redacted]"`.
pub struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(REDACTED, f)
    }
}

/// Debug-formats an optional secret as `Some("[redacted]")` or `None`.
pub struct RedactedOpt(pub bool);

impl RedactedOpt {
    pub fn of<T>(value: &Option<T>) -> Self {
        RedactedOpt(value.is_some())
    }
}

impl fmt::Debug for RedactedOpt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 {
            f.debug_tuple("Some").field(&Redacted).finish()
        } else {
            f.write_str("None")
        }
    }
}

/// Debug-formats a header map with its names only: a header can carry a
/// credential (`api-key`, `Authorization`), so no value is shown.
pub struct HeaderNames<'a, K, V>(pub &'a std::collections::HashMap<K, V>);

impl<K: fmt::Debug, V> fmt::Debug for HeaderNames<'_, K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut m = f.debug_map();
        for k in self.0.keys() {
            m.entry(k, &Redacted);
        }
        m.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_opt_keeps_presence_only() {
        assert_eq!(
            format!("{:?}", RedactedOpt::of(&Some("k"))),
            "Some(\"[redacted]\")"
        );
        assert_eq!(format!("{:?}", RedactedOpt::of(&None::<String>)), "None");
    }
}

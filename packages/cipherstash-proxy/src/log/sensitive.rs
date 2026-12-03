//! Redaction for log fields that can carry customer data.
//!
//! Debug logs are useful during development because they show the values flowing through Proxy.
//! The same logs in production would put plaintext into an operator's log pipeline, so redaction is the default.
//!
//! Wrap any log field that can carry a value (a plaintext, a bound parameter, a literal, SQL text, or a protocol message with row or parameter data) in [`Sensitive`]:
//!
//! ```ignore
//! debug!(target: MAPPER, plaintexts = ?Sensitive(&plaintexts));
//! ```
//!
//! Its `Debug` and `Display` print `<redacted>` unless the `log-plaintext` Cargo feature is enabled in a development build.
//! Release builds always redact these fields, including when all features are enabled.
//!
//! Vitamin C's `Redacted` and `OpaqueDebug` always redact, so they cannot be switched on for development builds.

use std::fmt;

/// Whether this build logs the values that [`Sensitive`] wraps.
pub const PLAINTEXT_LOGGING: bool = cfg!(all(proxy_dev_profile, feature = "log-plaintext"));

const REDACTED: &str = "<redacted>";

/// A log field that can carry customer data.
///
/// Prints `<redacted>` unless the `log-plaintext` feature is enabled in a development build.
#[derive(Clone, Copy)]
pub struct Sensitive<T>(pub T);

impl<T: fmt::Debug> fmt::Debug for Sensitive<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if PLAINTEXT_LOGGING {
            self.0.fmt(f)
        } else {
            f.write_str(REDACTED)
        }
    }
}

impl<T: fmt::Display> fmt::Display for Sensitive<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if PLAINTEXT_LOGGING {
            self.0.fmt(f)
        } else {
            f.write_str(REDACTED)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Sensitive;

    // CI runs this test explicitly under --release --all-features.
    #[test]
    #[ignore = "requires the release profile with all features"]
    fn release_with_all_features_redacts_values() {
        assert_eq!(format!("{:?}", Sensitive("hunter2")), "<redacted>");
        assert_eq!(format!("{}", Sensitive("hunter2")), "<redacted>");
    }

    #[cfg(not(all(proxy_dev_profile, feature = "log-plaintext")))]
    #[test]
    fn redacts_debug_and_display_when_plaintext_logging_is_disabled() {
        let value = Sensitive("hunter2");

        assert_eq!(format!("{value:?}"), "<redacted>");
        assert_eq!(format!("{value}"), "<redacted>");
    }

    #[cfg(all(proxy_dev_profile, feature = "log-plaintext"))]
    #[test]
    fn shows_debug_and_display_with_log_plaintext() {
        let value = Sensitive("hunter2");

        assert_eq!(format!("{value:?}"), "\"hunter2\"");
        assert_eq!(format!("{value}"), "hunter2");
    }
}

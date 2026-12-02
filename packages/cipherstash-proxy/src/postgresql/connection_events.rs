//! Log events for the lifecycle of a client connection.
//!
//! Connection events use the `PROTOCOL` target, so `CS_LOG__PROTOCOL_LEVEL` controls them independently of the global log level.

use crate::error::{Error, ErrorChain};
use crate::log::PROTOCOL;
use tracing::{error, info};

/// Logs a client connection to Proxy.
pub fn client_connected(database: &str, client_id: i32) {
    info!(target: PROTOCOL, msg = "Client connected", database, client_id);
}

/// Logs the end of a client connection that stopped with an error.
pub fn connection_ended(err: &Error) {
    match err {
        Error::ConnectionClosed => {
            info!(target: PROTOCOL, msg = "Database connection closed by client");
        }
        Error::CancelRequest => {
            info!(target: PROTOCOL, msg = "Database connection closed after cancel request");
        }
        Error::ConnectionTimeout { .. } => {
            // No message moved either way for the connection timeout, usually a pool's idle connection
            info!(target: PROTOCOL, msg = "Database connection timeout", error = err.to_string());
        }
        _ => {
            error!(target: PROTOCOL, msg = "Database connection error", error = %ErrorChain(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LogConfig, LogLevel};
    use crate::log::{set_format, subscriber};
    use crate::test_helpers::MockMakeWriter;
    use std::time::Duration;
    use tracing::dispatcher::set_default;
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    /// Captures log output with the global level at `info` and the `PROTOCOL` target at `warn`.
    fn capture_with_protocol_warn(f: impl FnOnce()) -> String {
        let make_writer = MockMakeWriter::default();
        let mut config = LogConfig::with_level(LogLevel::Info);
        config.targets.protocol_level = LogLevel::Warn;

        let builder =
            subscriber::builder(&config).with_writer(BoxMakeWriter::new(make_writer.clone()));
        let subscriber = set_format(&config, builder);
        let _default = set_default(&subscriber.into());

        f();
        make_writer.get_string()
    }

    #[test]
    fn protocol_warn_suppresses_informational_connection_events() {
        let output = capture_with_protocol_warn(|| {
            client_connected("localhost:5432", 1);
            connection_ended(&Error::ConnectionClosed);
            connection_ended(&Error::CancelRequest);
            connection_ended(&Error::ConnectionTimeout {
                duration: Duration::from_secs(120),
            });
        });

        assert_eq!(
            output, "",
            "informational connection events should follow the PROTOCOL level"
        );
    }

    #[test]
    fn protocol_warn_keeps_connection_errors_visible() {
        let output = capture_with_protocol_warn(|| {
            connection_ended(&Error::Unknown);
        });

        assert!(output.contains("Database connection error"), "{output}");
        assert!(output.contains(r#""target":"PROTOCOL""#), "{output}");
    }

    #[test]
    fn protocol_warn_leaves_unrelated_info_events_visible() {
        let output = capture_with_protocol_warn(|| {
            info!(msg = "Unrelated info event");
        });

        assert!(output.contains("Unrelated info event"), "{output}");
    }
}

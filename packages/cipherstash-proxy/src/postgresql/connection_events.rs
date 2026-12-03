//! Log events for the lifecycle of a client connection.
//!
//! Routine connects and closes use `PROTOCOL`. Timeouts and unexpected errors follow the global log level.

use crate::error::{Error, ErrorChain};
use crate::log::PROTOCOL;
use tracing::{error, info};

/// Logs a client connection to Proxy.
pub fn client_connected(database: &str, client_id: i32) {
    info!(target: PROTOCOL, msg = "Client connected", database, client_id);
}

/// Logs the end of a client connection that stopped with an error.
pub fn connection_ended(err: &Error, client_id: i32) {
    match err {
        Error::ConnectionClosed => {
            info!(target: PROTOCOL, msg = "Database connection closed by client", client_id);
        }
        Error::CancelRequest => {
            info!(target: PROTOCOL, msg = "Database connection closed after cancel request", client_id);
        }
        Error::ConnectionTimeout { .. } => {
            // Proxy closes the connection when no message moves either way for `connection_timeout`, usually a pool's idle connection.
            // A timeout reports a problem, so it has no target: it follows the global log level and `CS_LOG__PROTOCOL_LEVEL` cannot hide it.
            info!(
                msg = "Database connection timeout",
                client_id,
                error = err.to_string()
            );
        }
        _ => {
            error!(msg = "Database connection error", client_id, error = %ErrorChain(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LogConfig, LogLevel};
    use crate::log::SCHEMA;
    use crate::test_helpers::capture_logs;
    use std::time::Duration;
    use tracing::debug;

    #[test]
    fn client_connected_logs_the_database_and_client_id_on_the_protocol_target() {
        let config = LogConfig::with_level(LogLevel::Info);
        let output = capture_logs(&config, || client_connected("localhost:5432", 42));

        assert!(output.contains("Client connected"), "{output}");
        assert!(output.contains(r#""target":"PROTOCOL""#), "{output}");
        assert!(output.contains(r#""client_id":42"#), "{output}");
        assert!(
            output.contains(r#""database":"localhost:5432""#),
            "{output}"
        );
    }

    #[test]
    fn protocol_warn_suppresses_informational_connection_events() {
        let mut config = LogConfig::with_level(LogLevel::Info);
        config.targets.protocol_level = LogLevel::Warn;
        let output = capture_logs(&config, || {
            client_connected("localhost:5432", 1);
            connection_ended(&Error::ConnectionClosed, 1);
            connection_ended(&Error::CancelRequest, 1);
        });
        assert_eq!(output, "");

        let output = capture_logs(&config, || {
            connection_ended(
                &Error::ConnectionTimeout {
                    duration: Duration::from_secs(120),
                },
                1,
            );
        });

        assert!(output.contains("Database connection timeout"), "{output}");
    }

    #[test]
    fn global_warn_hides_timeouts_and_keeps_errors_visible() {
        let config = LogConfig {
            level: LogLevel::Warn,
            ..LogConfig::default()
        };
        let output = capture_logs(&config, || {
            connection_ended(
                &Error::ConnectionTimeout {
                    duration: Duration::from_secs(120),
                },
                1,
            );
            connection_ended(&Error::Unknown, 1);
        });

        assert!(output.contains("Database connection error"), "{output}");
        assert!(!output.contains("Database connection timeout"), "{output}");
        assert!(!output.contains(r#""target":"PROTOCOL""#), "{output}");
        assert!(output.contains(r#""level":"ERROR""#), "{output}");
    }

    #[test]
    fn protocol_warn_leaves_unrelated_events_on_their_own_levels() {
        let mut config = LogConfig::with_level(LogLevel::Info);
        config.targets.protocol_level = LogLevel::Warn;
        config.targets.schema_level = LogLevel::Debug;
        let output = capture_logs(&config, || {
            info!(msg = "Untargeted info event");
            debug!(msg = "Untargeted debug event");
            debug!(target: SCHEMA, msg = "Schema debug event");
        });

        assert!(
            output.contains("Untargeted info event"),
            "untargeted info should follow the global info level: {output}"
        );
        assert!(
            !output.contains("Untargeted debug event"),
            "untargeted debug should follow the global info level: {output}"
        );
        assert!(
            output.contains("Schema debug event"),
            "SCHEMA debug should follow the SCHEMA debug level: {output}"
        );
    }

    #[test]
    fn connection_ended_events_record_the_client_id() {
        let config = LogConfig::with_level(LogLevel::Info);
        let errors = [
            Error::ConnectionClosed,
            Error::CancelRequest,
            Error::ConnectionTimeout {
                duration: Duration::from_secs(120),
            },
            Error::Unknown,
        ];

        for err in errors {
            let output = capture_logs(&config, || connection_ended(&err, 42));

            assert!(
                output.contains(r#""client_id":42"#),
                "{err:?} should record the client_id: {output}"
            );
        }
    }
}

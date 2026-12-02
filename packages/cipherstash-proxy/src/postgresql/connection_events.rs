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
pub fn connection_ended(err: &Error, client_id: i32) {
    match err {
        Error::ConnectionClosed => {
            info!(target: PROTOCOL, msg = "Database connection closed by client", client_id);
        }
        Error::CancelRequest => {
            info!(target: PROTOCOL, msg = "Database connection closed after cancel request", client_id);
        }
        Error::ConnectionTimeout { .. } => {
            // No message moved either way for the connection timeout, usually a pool's idle connection
            info!(target: PROTOCOL, msg = "Database connection timeout", client_id, error = err.to_string());
        }
        _ => {
            error!(target: PROTOCOL, msg = "Database connection error", client_id, error = %ErrorChain(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LogConfig, LogLevel};
    use crate::log::SCHEMA;
    use crate::log::{set_format, subscriber};
    use crate::test_helpers::MockMakeWriter;
    use std::time::Duration;
    use tracing::debug;
    use tracing::dispatcher::set_default;
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    /// Captures log output with the global level at `info`, the `PROTOCOL` target at `warn` and the `SCHEMA` target at `debug`.
    fn capture_with_protocol_warn(f: impl FnOnce()) -> String {
        let mut config = LogConfig::with_level(LogLevel::Info);
        config.targets.protocol_level = LogLevel::Warn;
        config.targets.schema_level = LogLevel::Debug;
        capture(&config, f)
    }

    fn capture(config: &LogConfig, f: impl FnOnce()) -> String {
        let make_writer = MockMakeWriter::default();
        let builder =
            subscriber::builder(config).with_writer(BoxMakeWriter::new(make_writer.clone()));
        let subscriber = set_format(config, builder);
        let _default = set_default(&subscriber.into());

        f();
        make_writer.get_string()
    }

    #[test]
    fn protocol_warn_suppresses_informational_connection_events() {
        let output = capture_with_protocol_warn(|| {
            client_connected("localhost:5432", 1);
            connection_ended(&Error::ConnectionClosed, 1);
            connection_ended(&Error::CancelRequest, 1);
            connection_ended(
                &Error::ConnectionTimeout {
                    duration: Duration::from_secs(120),
                },
                1,
            );
        });

        assert_eq!(
            output, "",
            "informational connection events should follow the PROTOCOL level"
        );
    }

    #[test]
    fn protocol_warn_keeps_connection_errors_visible() {
        let output = capture_with_protocol_warn(|| {
            connection_ended(&Error::Unknown, 1);
        });

        assert!(output.contains("Database connection error"), "{output}");
        assert!(output.contains(r#""target":"PROTOCOL""#), "{output}");
    }

    #[test]
    fn protocol_warn_leaves_unrelated_events_on_their_own_levels() {
        let output = capture_with_protocol_warn(|| {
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
            let output = capture(&config, || connection_ended(&err, 42));

            assert!(
                output.contains(r#""client_id":42"#),
                "{err:?} should record the client_id: {output}"
            );
        }
    }
}

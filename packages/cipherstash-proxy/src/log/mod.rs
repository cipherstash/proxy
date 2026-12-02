pub mod sensitive;
pub mod subscriber;
pub mod targets;

use crate::config::{LogConfig, LogFormat};
use std::sync::Once;
use tracing::warn;
use tracing_subscriber::{
    fmt::{
        format::{DefaultFields, Format},
        writer::BoxMakeWriter,
        SubscriberBuilder,
    },
    EnvFilter,
};

// Log targets used in logs like `debug!(target: DEVELOPMENT, "Flush message buffer");`
// All targets are now defined in the targets module using the define_log_targets! macro.
pub use targets::{
    AUTHENTICATION, CONFIG, CONTEXT, DECRYPT, DEVELOPMENT, ENCODING, ENCRYPT, ENCRYPT_CONFIG,
    MAPPER, MIGRATE, PROTOCOL, SCHEMA, SLOW_STATEMENTS, ZEROKMS,
};

pub use sensitive::{Sensitive, PLAINTEXT_LOGGING};

static INIT: Once = Once::new();

type Subscriber = Box<dyn tracing::Subscriber + Send + Sync>;

pub fn init(config: LogConfig) {
    INIT.call_once(|| {
        let subscriber = subscriber::builder(&config);
        let subscriber = set_format(&config, subscriber);

        tracing::subscriber::set_global_default(subscriber)
            .expect("Could not set the tracing subscriber");

        warn_if_verbose(&config);
    });
}

/// The log targets set to `debug` or `trace`, with `default` for the default level.
pub(crate) fn verbose_targets(config: &LogConfig) -> Vec<&'static str> {
    let default = subscriber::is_debug(&config.level).then_some("default");
    let targets = targets::log_targets()
        .into_iter()
        .filter(|&target| subscriber::is_debug(&targets::log_level_for(config, target)));
    default.into_iter().chain(targets).collect()
}

/// Warns when any log target is at `debug` or `trace`, which are for development only.
/// The warning says whether this build logs plaintext.
///
/// The warning goes to stderr instead when the `CONFIG` target would filter it out, so that it is never lost.
pub(crate) fn warn_if_verbose(config: &LogConfig) {
    let targets = verbose_targets(config);
    if targets.is_empty() {
        return;
    }

    let message = if PLAINTEXT_LOGGING {
        "Debug or trace logging is enabled, and this build logs plaintext. Debug and trace logging are for development only. Never run a build with the log-plaintext feature in production."
    } else {
        "Debug or trace logging is enabled. Debug and trace logging are for development only. Values are redacted because this build does not include the log-plaintext feature."
    };

    if tracing::enabled!(target: CONFIG, tracing::Level::WARN) {
        warn!(
            target: CONFIG,
            msg = message,
            ?targets,
            plaintext_logging = PLAINTEXT_LOGGING,
        );
    } else {
        eprintln!("WARN {message} targets={targets:?} plaintext_logging={PLAINTEXT_LOGGING}");
    }
}

pub fn set_format(
    config: &LogConfig,
    builder: SubscriberBuilder<DefaultFields, Format, EnvFilter, BoxMakeWriter>,
) -> Subscriber {
    match &config.format {
        LogFormat::Pretty => Box::new(builder.pretty().finish()),
        LogFormat::Structured => Box::new(builder.json().finish()),
        LogFormat::Text => Box::new(builder.finish()),
    }
}

#[cfg(test)]
mod tests {
    use crate::config::LogLevel;

    use super::*;
    use crate::log::targets::{
        LogTargetLevels, AUTHENTICATION, CONTEXT, DEVELOPMENT, MAPPER, PROTOCOL, SCHEMA, ZEROKMS,
    };
    use crate::test_helpers::MockMakeWriter;
    use tracing::dispatcher::set_default;
    use tracing::{debug, error, info, trace, warn};

    #[test]
    fn test_simple_log() {
        let make_writer = MockMakeWriter::default();

        let config = LogConfig::default();

        let subscriber =
            subscriber::builder(&config).with_writer(BoxMakeWriter::new(make_writer.clone()));

        let subscriber = set_format(&config, subscriber);

        let _default = set_default(&subscriber.into());

        error!("error message");

        let log_contents = make_writer.get_string();
        assert!(log_contents.contains("error message"));
    }

    #[test]
    fn test_log_levels() {
        let make_writer = MockMakeWriter::default();

        let config = LogConfig::with_level(LogLevel::Warn);

        let subscriber =
            subscriber::builder(&config).with_writer(BoxMakeWriter::new(make_writer.clone()));

        let subscriber = set_format(&config, subscriber);

        let _default = set_default(&subscriber.into());

        trace!("trace message");
        debug!("debug message");
        info!("info message");
        warn!("warn message");
        error!("error message");

        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("trace message"));
        assert!(!log_contents.contains("debug message"));
        assert!(!log_contents.contains("info message"));
        assert!(log_contents.contains("warn message"));
        assert!(log_contents.contains("error message"));
    }

    // test info level with debug target and error target
    #[test]
    fn test_log_levels_with_targets() {
        let make_writer = MockMakeWriter::default();

        let config = LogConfig {
            format: LogConfig::default_log_format(),
            output: LogConfig::default_log_output(),
            ansi_enabled: LogConfig::default_ansi_enabled(),
            level: LogLevel::Info,
            slow_statements: false,
            slow_statement_min_duration_ms: LogConfig::default_slow_statement_min_duration_ms(),
            slow_db_response_min_duration_ms: LogConfig::default_slow_db_response_min_duration_ms(),
            targets: LogTargetLevels {
                development_level: LogLevel::Info,
                authentication_level: LogLevel::Debug,
                context_level: LogLevel::Error,
                encoding_level: LogLevel::Error,
                encrypt_level: LogLevel::Error,
                encrypt_config_level: LogLevel::Error,
                decrypt_level: LogLevel::Error,
                zerokms_level: LogLevel::Trace,
                migrate_level: LogLevel::Trace,
                protocol_level: LogLevel::Info,
                mapper_level: LogLevel::Info,
                schema_level: LogLevel::Info,
                config_level: LogLevel::Info,
                slow_statements_level: LogLevel::Info,
            },
        };

        let subscriber =
            subscriber::builder(&config).with_writer(BoxMakeWriter::new(make_writer.clone()));

        let subscriber = set_format(&config, subscriber);

        let _default = set_default(&subscriber.into());

        // with development level 'info', info should be logged but not debug
        debug!(target: DEVELOPMENT, "debug/development");
        info!(target: DEVELOPMENT, "info/development");
        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("debug/development"));
        assert!(log_contents.contains("info/development"));

        // with authentication level 'debug', debug should be logged but not trace
        trace!(target: AUTHENTICATION, "trace/authentication");
        debug!(target: AUTHENTICATION, "debug/authentication");
        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("trace/authentication"));
        assert!(log_contents.contains("debug/authentication"));

        // with context level 'error', error should be logged but not warn
        warn!(target: CONTEXT, "warn/context");
        error!(target: CONTEXT, "error/context");
        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("warn/context"));
        assert!(log_contents.contains("error/context"));

        // with zerokms level 'trace', trace should be logged
        trace!(target: ZEROKMS, "trace/zerokms");
        let log_contents = make_writer.get_string();
        assert!(log_contents.contains("trace/zerokms"));

        // with protocol level 'info', info should be logged but not debug
        debug!(target: PROTOCOL, "debug/protocol");
        info!(target: PROTOCOL, "info/protocol");
        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("debug/protocol"));
        assert!(log_contents.contains("info/protocol"));

        // with mapper level 'info', info should be logged but not debug
        debug!(target: MAPPER, "debug/mapper");
        info!(target: MAPPER, "info/mapper");
        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("debug/mapper"));
        assert!(log_contents.contains("info/mapper"));

        // with schema level 'info', info should be logged but not debug
        debug!(target: SCHEMA, "debug/schema");
        info!(target: SCHEMA, "info/schema");
        let log_contents = make_writer.get_string();
        assert!(!log_contents.contains("debug/schema"));
        assert!(log_contents.contains("info/schema"));
    }

    mod given_startup {
        use super::super::{verbose_targets, warn_if_verbose, PLAINTEXT_LOGGING};
        use crate::config::{LogConfig, LogLevel};
        use crate::test_helpers::capture_trace_logs;

        #[test]
        fn warns_when_a_target_is_at_debug() {
            let mut config = LogConfig::with_level(LogLevel::Info);
            config.targets.mapper_level = LogLevel::Debug;

            let logs = capture_trace_logs(|| warn_if_verbose(&config));

            assert!(logs.contains("WARN"), "{logs}");
            assert!(logs.contains("for development only"), "{logs}");
            assert!(logs.contains("MAPPER"), "{logs}");
            assert!(
                logs.contains(&format!("plaintext_logging={PLAINTEXT_LOGGING}")),
                "{logs}"
            );
        }

        #[test]
        fn says_whether_plaintext_logging_is_compiled_in() {
            let config = LogConfig::with_level(LogLevel::Trace);

            let logs = capture_trace_logs(|| warn_if_verbose(&config));

            assert_eq!(
                logs.contains("this build logs plaintext"),
                PLAINTEXT_LOGGING,
                "{logs}"
            );
            assert_eq!(
                logs.contains("Values are redacted"),
                !PLAINTEXT_LOGGING,
                "{logs}"
            );
        }

        #[test]
        fn does_not_warn_at_info() {
            let config = LogConfig::with_level(LogLevel::Info);

            let logs = capture_trace_logs(|| warn_if_verbose(&config));

            assert_eq!(logs, "");
        }

        #[test]
        fn lists_the_default_level_and_each_verbose_target() {
            let mut config = LogConfig::with_level(LogLevel::Info);
            config.level = LogLevel::Trace;
            config.targets.encoding_level = LogLevel::Debug;

            assert_eq!(verbose_targets(&config), vec!["default", "ENCODING"]);
        }
    }

    #[test]
    fn test_log_format_structured() {
        let make_writer = MockMakeWriter::default();

        let mut config = LogConfig::with_level(LogLevel::Info);
        config.format = LogFormat::Structured;

        let subscriber =
            subscriber::builder(&config).with_writer(BoxMakeWriter::new(make_writer.clone()));

        let subscriber = set_format(&config, subscriber);

        let _default = set_default(&subscriber.into());

        info!(msg = "message", value = 42);

        let log_contents = make_writer.get_string();

        assert!(log_contents.contains(r#"fields":{"msg":"message","value":42}"#));
    }
}

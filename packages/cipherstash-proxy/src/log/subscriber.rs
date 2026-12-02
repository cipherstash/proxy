use crate::config::{LogConfig, LogLevel, LogOutput};
use crate::log::targets::{log_level_for, log_targets};
use crate::log::PLAINTEXT_LOGGING;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt::format::{DefaultFields, Format};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::fmt::SubscriberBuilder;
use tracing_subscriber::FmtSubscriber;

/// Log targets of dependencies whose debug and trace events carry values.
///
/// - tokio-postgres logs query text and parameter values, and the migrate command sends customer data through it.
/// - EQL Mapper's trace spans and events print SQL statements and AST nodes, literals included.
const PLAINTEXT_DEPENDENCY_TARGETS: [&str; 4] =
    ["tokio_postgres", "eql_mapper", "eql-mapper", "eqlmapper"];

pub fn builder(
    config: &LogConfig,
) -> SubscriberBuilder<DefaultFields, Format, EnvFilter, BoxMakeWriter> {
    let log_level = config.level.to_owned();

    let mut env_filter: EnvFilter = EnvFilter::builder().parse_lossy(log_level.to_string());

    let mut debug = is_debug(&log_level);

    for &target in log_targets().iter() {
        let level = log_level_for(config, target);

        // If any level is debug, enable debug mode
        if is_debug(&level) {
            debug = true;
        }

        env_filter = env_filter.add_directive(format!("{target}={level}").parse().unwrap());
    }

    // Dependencies cannot wrap their fields in `Sensitive`, so cap the ones
    // whose debug and trace output carries values, unless this build logs
    // plaintext.
    if is_debug(&log_level) && !PLAINTEXT_LOGGING {
        for target in PLAINTEXT_DEPENDENCY_TARGETS {
            env_filter = env_filter.add_directive(format!("{target}=info").parse().unwrap());
        }
    }

    let writer = match config.output {
        LogOutput::Stderr => BoxMakeWriter::new(std::io::stderr),
        LogOutput::Stdout => BoxMakeWriter::new(std::io::stdout),
    };

    let mut builder = FmtSubscriber::builder()
        .with_env_filter(env_filter)
        .with_ansi(config.ansi_enabled)
        .with_writer(writer);

    if debug {
        builder = builder
            .with_thread_ids(true)
            .with_file(true)
            .with_line_number(true);
    };

    builder
}

pub(crate) fn is_debug(level: &LogLevel) -> bool {
    matches!(level, LogLevel::Debug | LogLevel::Trace)
}

#[cfg(test)]
mod tests {
    use crate::test_helpers::{
        assert_secret_logged_only_with_log_plaintext, capture_trace_logs, SECRET,
    };

    #[test]
    fn dependency_debug_and_trace_are_logged_only_with_log_plaintext() {
        let logs = capture_trace_logs(|| {
            tracing::debug!(target: "tokio_postgres::query", "executing {SECRET}");
            tracing::trace!(target: "eql_mapper::inference", "{SECRET}");
            tracing::trace!(target: "eql-mapper::DUMP_NODE", "{SECRET}");
            tracing::trace!(target: "eqlmapper::spans", "{SECRET}");
            tracing::info!(target: "tokio_postgres::connection", "connection info");
        });

        assert!(logs.contains("connection info"), "{logs}");
        assert_secret_logged_only_with_log_plaintext(&logs);
    }

    #[test]
    fn eql_mapper_span_fields_are_logged_only_with_log_plaintext() {
        let logs = capture_trace_logs(|| {
            let span = tracing::span!(
                target: "eqlmapper::spans",
                tracing::Level::TRACE,
                "resolve",
                statement = SECRET
            );
            let _guard = span.enter();
            tracing::info!(target: "MAPPER", "inside the span");
        });

        assert!(logs.contains("inside the span"), "{logs}");
        assert_secret_logged_only_with_log_plaintext(&logs);
    }
}

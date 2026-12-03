use std::io;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
/// This module contains test helpers
use temp_env;
use tracing_subscriber::fmt::MakeWriter;

/// Runs a function with all CS_ environment variables unset
pub(crate) fn with_no_cs_vars<F: FnOnce() -> R, R>(f: F) -> R {
    let cs_vars = std::env::vars()
        .map(|(k, _v)| k)
        .filter(|k| k.starts_with("CS_"))
        .collect::<Vec<_>>();

    temp_env::with_vars_unset(&cs_vars, f)
}

// Mock Writer for flexibly testing the logging behaviour, copy-pasted from
// tracing_subscriber's internal test code (with JSON functionality deleted).
// https://github.com/tokio-rs/tracing/blob/b02a700ba6850ad813f77e65144114f866074a8f/tracing-subscriber/src/fmt/mod.rs#L1247-L1314
pub struct MockWriter {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl MockWriter {
    pub(crate) fn new(buf: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { buf }
    }

    pub(crate) fn map_error<Guard>(err: TryLockError<Guard>) -> io::Error {
        match err {
            TryLockError::WouldBlock => io::Error::from(io::ErrorKind::WouldBlock),
            TryLockError::Poisoned(_) => io::Error::from(io::ErrorKind::Other),
        }
    }

    pub(crate) fn buf(&self) -> io::Result<MutexGuard<'_, Vec<u8>>> {
        self.buf.try_lock().map_err(Self::map_error)
    }
}

impl io::Write for MockWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.buf()?.flush()
    }
}

#[derive(Clone, Default)]
pub struct MockMakeWriter {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl MockMakeWriter {
    pub(crate) fn new(buf: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { buf }
    }

    pub(crate) fn get_string(&self) -> String {
        let mut buf = self.buf.lock().expect("lock shouldn't be poisoned");
        let string = std::str::from_utf8(&buf[..])
            .expect("formatter should not have produced invalid utf-8")
            .to_owned();
        buf.clear();
        string
    }
}

impl<'a> MakeWriter<'a> for MockMakeWriter {
    type Writer = MockWriter;

    fn make_writer(&'a self) -> Self::Writer {
        MockWriter::new(self.buf.clone())
    }
}

/// Runs `f` with every log target at `trace` and returns what it logged.
pub(crate) fn capture_trace_logs<F: FnOnce() -> R, R>(f: F) -> String {
    use crate::config::{LogConfig, LogFormat, LogLevel};
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    let make_writer = MockMakeWriter::default();
    let mut config = LogConfig::with_level(LogLevel::Trace);
    config.format = LogFormat::Text;
    config.ansi_enabled = false;
    let subscriber = crate::log::subscriber::builder(&config)
        .with_writer(BoxMakeWriter::new(make_writer.clone()));
    let subscriber = crate::log::set_format(&config, subscriber);

    tracing::subscriber::with_default(subscriber, f);
    make_writer.get_string()
}

/// A distinctive value for checking whether plaintext reaches the logs.
pub(crate) const SECRET: &str = "zebra-unicorn-4242";

/// Asserts that `logs` contains [`SECRET`] exactly when the `log-plaintext` feature is compiled in.
pub(crate) fn assert_secret_logged_only_with_log_plaintext(logs: &str) {
    assert!(!logs.is_empty(), "expected a log event");
    assert_eq!(
        logs.contains(SECRET),
        crate::log::PLAINTEXT_LOGGING,
        "plaintext in logs must match the log-plaintext feature:\n{logs}"
    );
}

pub(crate) fn capture_logs(config: &crate::config::LogConfig, emit: impl FnOnce()) -> String {
    use crate::config::{LogConfig, LogFormat};
    use crate::log::{set_format, subscriber};
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    let config = LogConfig {
        format: LogFormat::Structured,
        ..config.clone()
    };
    let writer = MockMakeWriter::default();
    let builder = subscriber::builder(&config).with_writer(BoxMakeWriter::new(writer.clone()));
    tracing::dispatcher::with_default(&set_format(&config, builder).into(), emit);
    writer.get_string()
}

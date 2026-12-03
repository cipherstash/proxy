use crate::error::Error;
use crate::log::DEVELOPMENT;
use metrics::{describe_counter, describe_gauge, describe_histogram, gauge, Unit};
use std::net::SocketAddr;
use tracing::{debug, info};

// See https://prometheus.io/docs/practices/naming/
pub const ENCRYPTED_VALUES_TOTAL: &str = "cipherstash_proxy_encrypted_values_total";
pub const ENCRYPTION_ERROR_TOTAL: &str = "cipherstash_proxy_encryption_error_total";
pub const ENCRYPTION_REQUESTS_TOTAL: &str = "cipherstash_proxy_encryption_requests_total";
pub const ENCRYPTION_DURATION_SECONDS: &str = "cipherstash_proxy_encryption_duration_seconds";

pub const DECRYPTED_VALUES_TOTAL: &str = "cipherstash_proxy_decrypted_values_total";
pub const DECRYPTION_ERROR_TOTAL: &str = "cipherstash_proxy_decryption_error_total";
pub const DECRYPTION_REQUESTS_TOTAL: &str = "cipherstash_proxy_decryption_requests_total";
pub const DECRYPTION_DURATION_SECONDS: &str = "cipherstash_proxy_decryption_duration_seconds";

pub const STATEMENTS_TOTAL: &str = "cipherstash_proxy_statements_total";
pub const STATEMENTS_ENCRYPTED_TOTAL: &str = "cipherstash_proxy_statements_encrypted_total";
pub const STATEMENTS_PASSTHROUGH_MAPPING_DISABLED_TOTAL: &str =
    "cipherstash_proxy_statements_passthrough_mapping_disabled_total";
pub const STATEMENTS_PASSTHROUGH_TOTAL: &str = "cipherstash_proxy_statements_passthrough_total";
pub const STATEMENTS_UNMAPPABLE_TOTAL: &str = "cipherstash_proxy_statements_unmappable_total";
pub const STATEMENTS_SESSION_DURATION_SECONDS: &str =
    "cipherstash_proxy_statements_session_duration_seconds";
pub const STATEMENTS_EXECUTION_DURATION_SECONDS: &str =
    "cipherstash_proxy_statements_execution_duration_seconds";
pub const SLOW_STATEMENTS_TOTAL: &str = "cipherstash_proxy_slow_statements_total";

pub const ROWS_TOTAL: &str = "cipherstash_proxy_rows_total";
pub const ROWS_ENCRYPTED_TOTAL: &str = "cipherstash_proxy_rows_encrypted_total";
pub const ROWS_PASSTHROUGH_TOTAL: &str = "cipherstash_proxy_rows_passthrough_total";

pub const CLIENTS_ACTIVE_CONNECTIONS: &str = "cipherstash_proxy_clients_active_connections";
pub const CLIENTS_BYTES_SENT_TOTAL: &str = "cipherstash_proxy_clients_bytes_sent_total";
pub const CLIENTS_BYTES_RECEIVED_TOTAL: &str = "cipherstash_proxy_clients_bytes_received_total";
pub const SERVER_BYTES_SENT_TOTAL: &str = "cipherstash_proxy_server_bytes_sent_total";
pub const SERVER_BYTES_RECEIVED_TOTAL: &str = "cipherstash_proxy_server_bytes_received_total";

pub const KEYSET_CIPHER_INIT_TOTAL: &str = "cipherstash_proxy_keyset_cipher_init_total";
pub const KEYSET_CIPHER_CACHE_HITS_TOTAL: &str = "cipherstash_proxy_keyset_cipher_cache_hits_total";
pub const KEYSET_CIPHER_CACHE_MISS_TOTAL: &str = "cipherstash_proxy_keyset_cipher_cache_miss_total";
pub const KEYSET_CIPHER_INIT_DURATION_SECONDS: &str =
    "cipherstash_proxy_keyset_cipher_init_duration_seconds";

// Exported only by builds with the `jemalloc` feature, read on each scrape.
pub const JEMALLOC_ALLOCATED_BYTES: &str = "cipherstash_proxy_jemalloc_allocated_bytes";
pub const JEMALLOC_ACTIVE_BYTES: &str = "cipherstash_proxy_jemalloc_active_bytes";
pub const JEMALLOC_RESIDENT_BYTES: &str = "cipherstash_proxy_jemalloc_resident_bytes";
pub const JEMALLOC_RETAINED_BYTES: &str = "cipherstash_proxy_jemalloc_retained_bytes";

pub fn start(host: String, port: u16) -> Result<(), Error> {
    let address = format!("{host}:{port}");
    let socket_address: SocketAddr = address.parse().unwrap();

    debug!(target: DEVELOPMENT, msg = "Starting Prometheus exporter", port);

    install(socket_address)?;

    describe_counter!(
        ENCRYPTED_VALUES_TOTAL,
        "Number of individual values that have been encrypted"
    );
    describe_counter!(
        ENCRYPTION_REQUESTS_TOTAL,
        "Number of requests to CipherStash ZeroKMS to encrypt values"
    );
    describe_counter!(
        ENCRYPTION_ERROR_TOTAL,
        "Number of encryption operations that were unsuccessful"
    );
    describe_histogram!(
        ENCRYPTION_DURATION_SECONDS,
        Unit::Seconds,
        "Duration of time CipherStash Proxy spent performing encryption operations"
    );
    describe_counter!(
        DECRYPTED_VALUES_TOTAL,
        "Number of individual values that have been decrypted"
    );
    describe_counter!(
        DECRYPTION_REQUESTS_TOTAL,
        "Number of requests to CipherStash ZeroKMS to decrypt values"
    );
    describe_counter!(
        DECRYPTION_ERROR_TOTAL,
        "Number of decryption operations that were unsuccessful"
    );
    describe_histogram!(
        DECRYPTION_DURATION_SECONDS,
        Unit::Seconds,
        "Duration of time CipherStash Proxy spent performing decryption operations"
    );

    describe_counter!(
        STATEMENTS_TOTAL,
        "Total number of SQL statements processed by CipherStash Proxy"
    );
    describe_counter!(
        STATEMENTS_ENCRYPTED_TOTAL,
        "Number of SQL statements that required encryption"
    );
    describe_counter!(
        STATEMENTS_PASSTHROUGH_MAPPING_DISABLED_TOTAL,
        "Number of SQL statements passed through while mapping was disabled"
    );
    describe_counter!(
        STATEMENTS_PASSTHROUGH_TOTAL,
        "Number of SQL statements that did not require encryption"
    );
    describe_counter!(
        STATEMENTS_UNMAPPABLE_TOTAL,
        "Total number of unmappable SQL statements processed by CipherStash Proxy"
    );
    describe_histogram!(
        STATEMENTS_SESSION_DURATION_SECONDS,
        Unit::Seconds,
        "Duration of time CipherStash Proxy spent processing the statement including encryption, proxied database execution, and decryption"
    );
    describe_histogram!(
        STATEMENTS_EXECUTION_DURATION_SECONDS,
        Unit::Seconds,
        "Duration of time the proxied database spent executing SQL statements"
    );
    describe_counter!(
        SLOW_STATEMENTS_TOTAL,
        "Total number of statements exceeding slow statement threshold"
    );

    describe_counter!(ROWS_TOTAL, "Total number of rows returned to clients");
    describe_counter!(
        ROWS_ENCRYPTED_TOTAL,
        "Number of encrypted rows returned to clients"
    );
    describe_counter!(
        ROWS_PASSTHROUGH_TOTAL,
        "Number of non-encrypted rows returned to clients"
    );

    describe_gauge!(
        CLIENTS_ACTIVE_CONNECTIONS,
        "Current number of connections to CipherStash Proxy from clients"
    );
    describe_counter!(
        CLIENTS_BYTES_SENT_TOTAL,
        "Number of bytes sent from CipherStash Proxy to clients"
    );
    describe_counter!(
        CLIENTS_BYTES_RECEIVED_TOTAL,
        "Number of bytes received by CipherStash Proxy from clients"
    );

    describe_counter!(
        SERVER_BYTES_SENT_TOTAL,
        "Number of bytes CipherStash Proxy sent to the PostgreSQL server"
    );
    describe_counter!(
        SERVER_BYTES_RECEIVED_TOTAL,
        "Number of bytes CipherStash Proxy received from the PostgreSQL server"
    );

    describe_counter!(
        KEYSET_CIPHER_INIT_TOTAL,
        "Number of times a new keyset-scoped cipher has been initialized"
    );
    describe_counter!(
        KEYSET_CIPHER_CACHE_HITS_TOTAL,
        "Number of times a keyset-scoped cipher was found in the cache"
    );
    describe_counter!(
        KEYSET_CIPHER_CACHE_MISS_TOTAL,
        "Number of times a keyset-scoped cipher was not found in the cache, requiring initialization"
    );
    describe_histogram!(
        KEYSET_CIPHER_INIT_DURATION_SECONDS,
        Unit::Seconds,
        "Duration of keyset-scoped cipher initialization (includes ZeroKMS network call)"
    );

    // Prometheus endpoint is empty on startup and looks like an error
    // Explicitly set count to zero
    gauge!(CLIENTS_ACTIVE_CONNECTIONS).set(0);

    info!(msg = "Prometheus exporter started", port);
    Ok(())
}

/// Installs the recorder and the HTTP listener that serves it.
#[cfg(not(all(target_os = "linux", feature = "jemalloc")))]
fn install(address: SocketAddr) -> Result<(), Error> {
    metrics_exporter_prometheus::PrometheusBuilder::new()
        .with_http_listener(address)
        .install()?;
    Ok(())
}

/// Installs the recorder and the HTTP listener that serves it.
///
/// jemalloc builds serve the endpoint themselves, so that jemalloc's counts
/// are read when a scrape arrives rather than on a timer.
#[cfg(all(target_os = "linux", feature = "jemalloc"))]
fn install(address: SocketAddr) -> Result<(), Error> {
    jemalloc::install(address)
}

#[cfg(all(target_os = "linux", feature = "jemalloc"))]
mod jemalloc {
    use super::{
        JEMALLOC_ACTIVE_BYTES, JEMALLOC_ALLOCATED_BYTES, JEMALLOC_RESIDENT_BYTES,
        JEMALLOC_RETAINED_BYTES,
    };
    use crate::allocator::jemalloc::Stats;
    use crate::error::Error;
    use http_body_util::Full;
    use hyper::{
        body::{Bytes, Incoming},
        header::{HeaderValue, CONTENT_TYPE},
        server::conn::http1,
        service::service_fn,
        Request, Response,
    };
    use hyper_util::rt::TokioIo;
    use metrics::{describe_gauge, gauge, Unit};
    use metrics_exporter_prometheus::{BuildError, PrometheusBuilder, PrometheusHandle};
    use std::{convert::Infallible, net::SocketAddr, time::Duration};
    use tokio::net::TcpListener;
    use tracing::warn;

    /// How often the recorder drains its histogram buckets, as the
    /// exporter's own listener does by default.
    const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

    /// Binds the listener first, as the exporter does, so a port in use fails
    /// startup before the global recorder is installed.
    pub(super) fn install(address: SocketAddr) -> Result<(), Error> {
        let listener = std::net::TcpListener::bind(address)
            .and_then(|listener| {
                listener.set_nonblocking(true)?;
                TcpListener::from_std(listener)
            })
            .map_err(|err| BuildError::FailedToCreateHTTPListener(err.to_string()))?;
        let handle = PrometheusBuilder::new().install_recorder()?;

        describe();

        let upkeep = handle.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(UPKEEP_INTERVAL).await;
                upkeep.run_upkeep();
            }
        });
        tokio::spawn(serve(listener, handle));
        Ok(())
    }

    fn describe() {
        describe_gauge!(
            JEMALLOC_ALLOCATED_BYTES,
            Unit::Bytes,
            "Bytes in objects Proxy holds, as jemalloc counts them"
        );
        describe_gauge!(
            JEMALLOC_ACTIVE_BYTES,
            Unit::Bytes,
            "Bytes in jemalloc pages that hold objects"
        );
        describe_gauge!(
            JEMALLOC_RESIDENT_BYTES,
            Unit::Bytes,
            "Bytes in resident pages jemalloc maps, including freed pages it has not returned"
        );
        describe_gauge!(
            JEMALLOC_RETAINED_BYTES,
            Unit::Bytes,
            "Bytes of virtual memory jemalloc keeps mapped after returning it to the operating system"
        );
    }

    async fn serve(listener: TcpListener, handle: PrometheusHandle) {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(err) => {
                    warn!(msg = "Prometheus exporter could not accept a connection", error = %err);
                    continue;
                }
            };
            let handle = handle.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| respond(handle.clone(), request));
                if let Err(err) = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    warn!(msg = "Prometheus exporter connection failed", error = %err);
                }
            });
        }
    }

    /// Answers as the exporter's own listener does: `/health` is a liveness
    /// check and every other path is the metrics page.
    async fn respond(
        handle: PrometheusHandle,
        request: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, Infallible> {
        let body = match request.uri().path() {
            "/health" => "OK".to_string(),
            _ => tokio::task::spawn_blocking(move || scrape(&handle))
                .await
                .unwrap_or_default(),
        };
        let mut response = Response::new(Full::new(Bytes::from(body)));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        Ok(response)
    }

    /// Reads jemalloc's counts into their gauges, then renders every metric.
    pub(super) fn scrape(handle: &PrometheusHandle) -> String {
        match Stats::read() {
            Ok(stats) => {
                gauge!(JEMALLOC_ALLOCATED_BYTES).set(stats.allocated as f64);
                gauge!(JEMALLOC_ACTIVE_BYTES).set(stats.active as f64);
                gauge!(JEMALLOC_RESIDENT_BYTES).set(stats.resident as f64);
                gauge!(JEMALLOC_RETAINED_BYTES).set(stats.retained as f64);
            }
            Err(err) => {
                warn!(msg = "Could not read jemalloc stats", error = %err);
            }
        }
        handle.render()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const JEMALLOC_GAUGES: [&str; 4] = [
        JEMALLOC_ALLOCATED_BYTES,
        JEMALLOC_ACTIVE_BYTES,
        JEMALLOC_RESIDENT_BYTES,
        JEMALLOC_RETAINED_BYTES,
    ];

    async fn get(port: u16, path: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    /// Installs the global recorder, so it is the only test in this crate
    /// that calls `start`.
    #[tokio::test]
    async fn the_endpoint_serves_proxy_metrics_and_jemalloc_gauges_only_in_jemalloc_builds() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        start("127.0.0.1".to_string(), port).unwrap();

        let health = get(port, "/health").await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        assert!(health.ends_with("OK"), "{health}");

        let metrics = get(port, "/metrics").await;
        assert!(metrics.starts_with("HTTP/1.1 200"), "{metrics}");
        assert!(metrics.contains(CLIENTS_ACTIVE_CONNECTIONS), "{metrics}");
        let jemalloc_build = cfg!(all(target_os = "linux", feature = "jemalloc"));
        for name in JEMALLOC_GAUGES {
            assert_eq!(
                metrics.contains(&format!("\n{name} ")),
                jemalloc_build,
                "{name} in {metrics}"
            );
        }
    }

    #[cfg(all(target_os = "linux", feature = "jemalloc"))]
    mod given_a_jemalloc_build {
        use super::super::{jemalloc::scrape, JEMALLOC_ALLOCATED_BYTES};
        use metrics_exporter_prometheus::PrometheusBuilder;

        fn allocated(page: &str) -> f64 {
            page.lines()
                .find_map(|line| line.strip_prefix(&format!("{JEMALLOC_ALLOCATED_BYTES} ")))
                .unwrap()
                .parse()
                .unwrap()
        }

        #[test]
        fn each_scrape_reads_jemalloc_counts_afresh() {
            let _measuring = crate::allocator::jemalloc::MEASURING
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let recorder = PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            metrics::with_local_recorder(&recorder, || {
                let before = allocated(&scrape(&handle));
                let block = vec![1u8; 64 * 1024 * 1024];
                let during = allocated(&scrape(&handle));
                drop(block);

                assert!(
                    during >= before + 32.0 * 1024.0 * 1024.0,
                    "allocated went from {before} to {during} with 64 MiB held"
                );
            });
        }
    }
}

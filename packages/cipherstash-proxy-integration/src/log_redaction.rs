//! A release build of Proxy must never log plaintext, whatever the log level.
//!
//! This test sends a distinctive value through Proxy and then reads the Proxy container's logs.
//! It needs a Proxy built without the `log-plaintext` feature, running in a container named by `PROXY_LOG_CONTAINER`, with every log target at `trace`.
//! `mise run test:integration` sets that up for the main integration run, by setting `PROXY_LOG_FORCE_LEVEL=trace` for `tests/docker-compose.yml`.
//! The test checks that the startup warning lists every log target, which proves each one is at `debug` or `trace`.
//! Without `PROXY_LOG_CONTAINER` the test is skipped locally, because a Proxy started with `mise run proxy` includes `log-plaintext`.
//! In CI, where `CI` is set, a missing `PROXY_LOG_CONTAINER` fails the test instead, so the check cannot stop running unnoticed.

#[cfg(test)]
mod tests {
    use crate::common::{connect_with_tls, random_id, PROXY};
    use std::process::Command;
    use std::time::Duration;

    const CONTAINER_ENV: &str = "PROXY_LOG_CONTAINER";

    fn container_logs(container: &str) -> String {
        let output = Command::new("docker")
            .args(["logs", container])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "docker logs {container} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // Proxy logs to stdout, and docker keeps stderr separately
        let mut logs = String::from_utf8_lossy(&output.stdout).into_owned();
        logs.push_str(&String::from_utf8_lossy(&output.stderr));
        logs
    }

    #[tokio::test]
    async fn release_build_logs_no_plaintext_at_trace() {
        let Ok(container) = std::env::var(CONTAINER_ENV) else {
            // A skip reports as a pass, so CI must never skip: the check would
            // stop running without anyone noticing.
            assert!(
                std::env::var_os("CI").is_none(),
                "{CONTAINER_ENV} must be set in CI; `mise run test:integration` sets it"
            );
            println!("Skipping: set {CONTAINER_ENV} to the name of a Proxy container built without log-plaintext");
            return;
        };

        // Other tests clear the table concurrently, so this test checks the logs,
        // not the rows each query returns.
        let client = connect_with_tls(*PROXY).await;

        let canary = format!("log-canary-{}", uuid::Uuid::new_v4().simple());

        // Extended protocol, with bound parameters
        let extended_id = random_id();
        client
            .query(
                "INSERT INTO encrypted (id, encrypted_text) VALUES ($1, $2)",
                &[&extended_id, &canary],
            )
            .await
            .unwrap();
        client
            .query(
                "SELECT encrypted_text FROM encrypted WHERE id = $1",
                &[&extended_id],
            )
            .await
            .unwrap();
        client
            .query(
                "SELECT id FROM encrypted WHERE encrypted_text = $1",
                &[&canary],
            )
            .await
            .unwrap();

        // Simple protocol, with literals
        let simple_id = random_id();
        client
            .simple_query(&format!(
                "INSERT INTO encrypted (id, encrypted_text) VALUES ({simple_id}, '{canary}')"
            ))
            .await
            .unwrap();
        client
            .simple_query(&format!(
                "SELECT encrypted_text FROM encrypted WHERE id = {simple_id}"
            ))
            .await
            .unwrap();
        client
            .simple_query(&format!(
                "SELECT encrypted_text FROM encrypted WHERE encrypted_text = '{canary}'"
            ))
            .await
            .unwrap();

        // Give the container a moment to flush its log output
        tokio::time::sleep(Duration::from_secs(2)).await;
        let logs = container_logs(&container);

        assert!(
            logs.contains("Debug or trace logging is enabled"),
            "expected the startup warning in the {container} logs"
        );
        // The warning lists each target at debug or trace, quoted, so a target left
        // out of the log level setup fails here instead of skipping its events.
        for target in cipherstash_proxy::log::targets::log_targets() {
            assert!(
                logs.contains(&format!("\"{target}\"")),
                "expected log target {target} at debug or trace in the startup warning in the {container} logs"
            );
        }
        assert!(
            logs.contains("Values are redacted"),
            "{container} must run a build without the log-plaintext feature"
        );
        assert!(
            logs.contains("Rewrite Bind") && logs.contains("Rewrite Query"),
            "expected the mapper debug events in the {container} logs"
        );
        assert!(
            !logs.contains(&canary),
            "{container} logged a plaintext value"
        );
    }
}

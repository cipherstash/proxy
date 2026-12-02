//! RSS growth measurement of a prebuilt Proxy image.
//!
//! Unlike [`crate::soak`], this rig never builds Proxy. It runs a released
//! image unmodified in a Linux container, so the measured process uses the
//! same binary and the same glibc allocator as production. PostgreSQL runs
//! beside it with TLS required, and Proxy verifies the server certificate
//! against a throwaway CA installed through the image's own certificate-bundle
//! entrypoint path.
//!
//! The idle scenario opens zero client connections. The only activity is
//! Proxy's own periodic schema and encrypt-config reloads, so any growth is
//! time-driven. A run can add a Prometheus scraper, which is also periodic and
//! independent of client traffic, or one of the client workloads in
//! [`crate::client`], which the rig process drives through a port published on
//! the host's loopback interface.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    sync::watch,
    task::{self, JoinSet},
};

use crate::{
    client, slope,
    soak::{preflight_output, write_report_atomic},
};

/// Reload cadence Proxy uses when neither reload interval is configured.
pub const DEFAULT_RELOAD_INTERVAL_SECONDS: u64 = 60;

const DATABASE_NAME: &str = "cipherstash";
const DATABASE_USER: &str = "cipherstash";
/// The kernel truncates `/proc/<pid>/comm` to 15 bytes.
const PROXY_COMM: &str = "cipherstash-pro";
/// Proxy's default listener port.
const PROXY_PORT: u16 = 6432;
/// Proxy's default Prometheus port.
const PROMETHEUS_PORT: u16 = 9930;
const PG_HBA: &str = "local all all trust\nhostssl all all all scram-sha-256\n";
const REQUIRED_CREDENTIALS: [&str; 5] = [
    "CS_WORKSPACE_CRN",
    "CS_CLIENT_ACCESS_KEY",
    "CS_DEFAULT_KEYSET_ID",
    "CS_CLIENT_ID",
    "CS_CLIENT_KEY",
];
const OPTIONAL_PASSTHROUGH: [&str; 2] = ["CS_CTS_HOST", "CS_ZEROKMS_HOST"];
const POSTGRES_READY_TIMEOUT: Duration = Duration::from_secs(90);
const PROXY_START_TIMEOUT: Duration = Duration::from_secs(120);
const SECONDS_PER_DAY: f64 = 86_400.0;
const MIB: f64 = 1_048_576.0;

#[derive(Debug, Clone)]
pub struct Config {
    /// Names the report's scenario, the containers, the working directory and
    /// the default report path, so differently named invocations can run at
    /// the same time unless they are given the same `output`.
    pub name: String,
    pub image: String,
    pub postgres_image: String,
    pub duration: Duration,
    pub warmup: Duration,
    pub sample_interval: Duration,
    pub reload_intervals: Vec<u64>,
    /// Enables Proxy's Prometheus exporter and scrapes it at this interval.
    pub scrape_interval: Option<Duration>,
    /// Drives a client workload through Proxy. Without it nothing connects.
    pub client: Option<client::Config>,
    pub memory_limit: String,
    pub proxy_env: Vec<(String, String)>,
    pub output: PathBuf,
    pub keep_containers: bool,
}

#[derive(Debug, Serialize)]
struct Report {
    status: &'static str,
    scenario: String,
    client_connections: usize,
    started_at_unix_seconds: u64,
    requested_duration_seconds: u64,
    warmup_seconds: u64,
    sample_interval_seconds: u64,
    scrape_interval_seconds: Option<u64>,
    image: ImageIdentity,
    postgres_image: String,
    docker_server: String,
    memory_limit: String,
    tls: TlsEvidence,
    extra_proxy_env: Vec<String>,
    runs: Vec<RunReport>,
}

#[derive(Debug, Clone, Serialize)]
struct ImageIdentity {
    reference: String,
    digest: String,
    architecture: String,
    proxy_version: String,
}

#[derive(Debug, Serialize)]
struct TlsEvidence {
    postgres_ssl: bool,
    /// The only TCP rule is `hostssl`, so PostgreSQL rejects plaintext TCP.
    pg_hba: &'static str,
    proxy_with_tls_verification: bool,
    ca_trust: &'static str,
}

#[derive(Debug, Serialize)]
struct RunReport {
    label: String,
    reload_interval_seconds: u64,
    status: &'static str,
    terminal_error: Option<String>,
    proxy_container: Option<ContainerState>,
    elapsed_seconds: f64,
    fit_window_seconds: f64,
    postgres_connections: Connections,
    /// Whether TLS connections after warm-up showed the reloaders running.
    /// Client workloads open TLS connections too, so they cannot show it.
    reload_check: &'static str,
    /// The allocator Proxy logged at startup. Absent for releases that do not
    /// log it.
    allocator: Option<ReportedAllocator>,
    /// Present only when the run scrapes Proxy's Prometheus exporter.
    prometheus_scrapes: Option<Scrapes>,
    /// Present only when a scraped run's Proxy exports jemalloc's counts.
    jemalloc: Option<JemallocGauges>,
    /// Present only when the run drives a client workload.
    client: Option<ClientActivity>,
    rss: Option<Growth>,
    anonymous: Option<Growth>,
    samples: Vec<Sample>,
}

impl RunReport {
    fn new(label: String, reload_interval_seconds: u64) -> Self {
        Self {
            label,
            reload_interval_seconds,
            status: "failed",
            terminal_error: None,
            proxy_container: None,
            elapsed_seconds: 0.0,
            fit_window_seconds: 0.0,
            postgres_connections: Connections::default(),
            reload_check: "not checked: the run did not complete",
            allocator: None,
            prometheus_scrapes: None,
            jemalloc: None,
            client: None,
            rss: None,
            anonymous: None,
            samples: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct ContainerState {
    running: bool,
    oom_killed: bool,
    exit_code: i64,
}

/// Connections PostgreSQL authorised, counted from its `log_connections` output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
struct Connections {
    tls_total: u64,
    /// Unix-socket connections made by the PostgreSQL image's own init scripts.
    non_tls_total: u64,
    tls_in_fit_window: u64,
}

/// Scrapes of Proxy's Prometheus exporter that returned HTTP 200.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
struct Scrapes {
    successful_total: u64,
    failed_total: u64,
    successful_in_fit_window: u64,
}

/// What the client workload did. An operation is one connect for the churn
/// workloads and one query for the pooled workload.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct ClientActivity {
    workload: client::Workload,
    unit: &'static str,
    connections: usize,
    interval_millis: u128,
    operations_total: u64,
    errors_total: u64,
    last_error: Option<String>,
    operations_in_fit_window: u64,
    errors_in_fit_window: u64,
    /// Connections an idle pool held open when sampling ended.
    connections_open_at_end: u64,
    /// The rate `projected_mib_per_day_at_assumed_client_rate` is computed at.
    assumed_operations_per_day: f64,
    /// Whether that rate was given, or is the rate this run achieved.
    assumed_rate_source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sample {
    pub elapsed_millis: u128,
    pub rss_bytes: u64,
    pub anonymous_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Growth {
    first_bytes: u64,
    last_bytes: u64,
    fitted_samples: usize,
    slope_bytes_per_second: f64,
    r_squared: Option<f64>,
    /// Growth per reload interval, in which each of the schema and
    /// encrypt-config reloaders fires once.
    bytes_per_reload: f64,
    /// Growth per PostgreSQL connection observed in the fit window.
    bytes_per_connection: Option<f64>,
    /// Growth per successful Prometheus scrape observed in the fit window.
    bytes_per_scrape: Option<f64>,
    /// Growth per client operation observed in the fit window.
    bytes_per_client_operation: Option<f64>,
    /// `bytes_per_client_operation` at the assumed production rate.
    projected_mib_per_day_at_assumed_client_rate: Option<f64>,
    /// The fitted slope of this run, extrapolated to a day.
    observed_mib_per_day: f64,
    /// The slope fitted to the second half of the fit window only. Startup
    /// settling that outlasts the warm-up inflates `observed_mib_per_day` but
    /// not this.
    second_half_mib_per_day: Option<f64>,
    /// `bytes_per_reload` at the default 60s reload cadence. Equal to
    /// `observed_mib_per_day` only if growth scales with reload count.
    projected_mib_per_day_at_default_intervals: f64,
}

/// The report path used when `--output` is not given.
pub fn default_output(name: &str) -> PathBuf {
    PathBuf::from(format!("target/burn-in/rss-{name}-report.json"))
}

pub async fn run(config: Config) -> Result<()> {
    // One handler for the whole process, installed before any container
    // exists. Rigs watch its flag, so an interrupt that arrives while a rig is
    // busy is seen at its next check instead of being lost.
    let (interrupt, cancel) = watch::channel(false);
    tokio::spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {
                let _ = interrupt.send(true);
            }
            Err(error) => eprintln!("could not install the interrupt handler: {error}"),
        }
        // Keep the sender, so rigs never see the channel close.
        std::future::pending::<()>().await;
    });
    validate(&config)?;
    preflight_output(&config.output).await?;
    let docker_server = docker(&[
        "version",
        "--format",
        "{{.Server.Version}} {{.Server.Os}}/{{.Server.Arch}}",
    ])
    .await
    .context("Docker daemon is not reachable")?;
    let image = identify_image(&config.image).await?;
    ensure_image(&config.postgres_image).await?;
    println!(
        "measuring {} ({}, {}, Proxy {})",
        image.reference, image.digest, image.architecture, image.proxy_version
    );

    let started_at_unix_seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let work_dir = config
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
        .join("rss-rig");

    // Each reload setting gets its own PostgreSQL and Proxy containers, so the
    // runs share wall-clock time without sharing connection counts.
    let mut runs = JoinSet::new();
    let mut labels = HashMap::new();
    for interval in &config.reload_intervals {
        let rig = Rig::new(
            &config,
            *interval,
            &work_dir,
            random_password()?,
            cancel.clone(),
        );
        let label = rig.label.clone();
        labels.insert(runs.spawn(rig.run()).id(), (label, *interval));
    }
    let (mut reports, panicked) = collect_runs(runs, &labels).await;
    if !config.keep_containers {
        // A panicked rig never reached its own cleanup.
        for interval in panicked {
            Rig::new(&config, interval, &work_dir, String::new(), cancel.clone())
                .remove()
                .await;
        }
    }
    reports.sort_by_key(|report| std::cmp::Reverse(report.reload_interval_seconds));

    let completed = reports.iter().all(|report| report.status == "completed");
    let report = Report {
        status: if completed { "completed" } else { "failed" },
        scenario: config.name.clone(),
        client_connections: config.client.as_ref().map_or(0, |client| client.connections),
        started_at_unix_seconds,
        requested_duration_seconds: config.duration.as_secs(),
        warmup_seconds: config.warmup.as_secs(),
        sample_interval_seconds: config.sample_interval.as_secs(),
        scrape_interval_seconds: config.scrape_interval.map(|interval| interval.as_secs()),
        image,
        postgres_image: config.postgres_image.clone(),
        docker_server,
        memory_limit: config.memory_limit.clone(),
        tls: TlsEvidence {
            postgres_ssl: true,
            pg_hba: PG_HBA,
            proxy_with_tls_verification: true,
            ca_trust: "throwaway CA installed by the image entrypoint via CS_DATABASE__INSTALL_AWS_RDS_CERT_BUNDLE",
        },
        extra_proxy_env: config
            .proxy_env
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect(),
        runs: reports,
    };
    write_report_atomic(&config.output, &report).await?;
    print_summary(&report, &config.output);
    anyhow::ensure!(
        completed,
        "at least one run did not complete; see {}",
        config.output.display()
    );
    Ok(())
}

fn validate(config: &Config) -> Result<()> {
    anyhow::ensure!(
        !config.name.is_empty()
            && config
                .name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "--name must be lowercase letters, digits and hyphens, because it names containers"
    );
    anyhow::ensure!(
        config
            .scrape_interval
            .is_none_or(|interval| !interval.is_zero()),
        "--scrape-interval-seconds must be positive"
    );
    if let Some(client) = &config.client {
        anyhow::ensure!(
            !client.interval.is_zero() && client.connections > 0,
            "--client-interval-millis and --client-connections must be positive"
        );
        anyhow::ensure!(
            client
                .assumed_operations_per_day
                .is_none_or(|rate| rate > 0.0),
            "--client-operations-per-day must be positive"
        );
    }
    anyhow::ensure!(
        !config.sample_interval.is_zero(),
        "--sample-interval-seconds must be positive"
    );
    anyhow::ensure!(
        config.duration >= config.warmup + config.sample_interval * 6,
        "--duration-seconds must leave at least six samples after --warmup-seconds"
    );
    anyhow::ensure!(
        !config.reload_intervals.is_empty() && config.reload_intervals.iter().all(|i| *i > 0),
        "--reload-interval-seconds must be positive"
    );
    let mut unique = config.reload_intervals.clone();
    unique.sort_unstable();
    unique.dedup();
    anyhow::ensure!(
        unique.len() == config.reload_intervals.len(),
        "--reload-interval-seconds values must be distinct"
    );
    for name in REQUIRED_CREDENTIALS {
        anyhow::ensure!(
            std::env::var(name).is_ok_and(|value| !value.is_empty()),
            "{name} must be set so Proxy can reach ZeroKMS"
        );
    }
    Ok(())
}

async fn ensure_image(image: &str) -> Result<()> {
    if docker(&["image", "inspect", "--format", "{{.Id}}", image])
        .await
        .is_err()
    {
        docker(&["pull", "--quiet", image])
            .await
            .with_context(|| format!("pulling {image}"))?;
    }
    Ok(())
}

async fn identify_image(image: &str) -> Result<ImageIdentity> {
    ensure_image(image).await?;
    let described = docker(&[
        "image",
        "inspect",
        "--format",
        "{{.Architecture}} {{if .RepoDigests}}{{index .RepoDigests 0}}{{else}}{{.Id}}{{end}}",
        image,
    ])
    .await?;
    let (architecture, digest) = described
        .split_once(' ')
        .context("unexpected docker image inspect output")?;
    let proxy_version = docker(&[
        "run",
        "--rm",
        "--entrypoint",
        "cipherstash-proxy",
        image,
        "--version",
    ])
    .await
    .context("reading the Proxy version from the image")?;
    Ok(ImageIdentity {
        reference: image.to_string(),
        digest: digest.to_string(),
        architecture: architecture.to_string(),
        proxy_version,
    })
}

/// Joins every rig. A rig that panics becomes a failed run instead of ending
/// the measurement, so the other rigs still finish, clean up and report.
async fn collect_runs(
    mut runs: JoinSet<RunReport>,
    labels: &HashMap<task::Id, (String, u64)>,
) -> (Vec<RunReport>, Vec<u64>) {
    let mut reports = Vec::new();
    let mut panicked = Vec::new();
    while let Some(joined) = runs.join_next_with_id().await {
        match joined {
            Ok((_, report)) => reports.push(report),
            Err(error) => {
                let (label, interval) = labels
                    .get(&error.id())
                    .cloned()
                    .unwrap_or_else(|| ("unknown".to_string(), 0));
                let mut report = RunReport::new(label, interval);
                report.terminal_error = Some(format!("rig task panicked: {error}"));
                panicked.push(interval);
                reports.push(report);
            }
        }
    }
    (reports, panicked)
}

/// A fresh database password for each rig, so the loopback port a client
/// workload publishes is not open to anyone who has read this source.
fn random_password() -> Result<String> {
    use std::io::Read;
    let mut bytes = [0_u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("reading /dev/urandom for the rig database password")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Resolves once the process has been interrupted, including when that
/// happened before this was first awaited.
async fn interrupted(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|interrupted| *interrupted).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Client operations per day between two counter snapshots, each taken with
/// the time since sampling started.
fn achieved_per_day(warm: (client::Counts, Duration), total: (client::Counts, Duration)) -> f64 {
    let seconds = total.1.saturating_sub(warm.1).as_secs_f64();
    if seconds > 0.0 {
        total.0.operations.saturating_sub(warm.0.operations) as f64 / seconds * SECONDS_PER_DAY
    } else {
        0.0
    }
}

/// Checks that a completed run's reloaders ran, from the TLS connections
/// PostgreSQL authorised after warm-up.
///
/// Proxy opens a TLS connection to PostgreSQL for every client connect, and
/// before it reads the startup message, so nothing in PostgreSQL's log tells
/// those apart from a reloader's. Under a client workload the check is skipped
/// and the report says so.
fn check_reloads(
    reloads_expected: bool,
    client_workload: bool,
    tls_in_fit_window: u64,
) -> Result<&'static str> {
    if !reloads_expected {
        return Ok("control: no reload expected");
    }
    if client_workload {
        return Ok("not checked: client connections also open TLS connections");
    }
    anyhow::ensure!(
        tls_in_fit_window > 0,
        "Proxy opened no TLS connections to PostgreSQL after warm-up, so its reloaders did not run"
    );
    Ok("verified")
}

/// One reload setting: its containers, network and working files.
struct Rig {
    config: Config,
    reload_interval: u64,
    password: String,
    cancel: watch::Receiver<bool>,
    label: String,
    network: String,
    postgres: String,
    proxy: String,
    scraper: String,
    dir: PathBuf,
}

impl Rig {
    fn new(
        config: &Config,
        reload_interval: u64,
        work_dir: &Path,
        password: String,
        cancel: watch::Receiver<bool>,
    ) -> Self {
        let label = format!("reload-{reload_interval}s");
        let label = format!("{}-{label}", config.name);
        let prefix = format!("burn-in-rss-{label}");
        Self {
            config: config.clone(),
            reload_interval,
            password,
            cancel,
            network: prefix.clone(),
            postgres: format!("{prefix}-postgres"),
            proxy: format!("{prefix}-proxy"),
            scraper: format!("{prefix}-scraper"),
            dir: work_dir.join(&label),
            label,
        }
    }

    async fn run(self) -> RunReport {
        let mut report = RunReport::new(self.label.clone(), self.reload_interval);
        match self.measure(&mut report).await {
            Ok(status) => report.status = status,
            Err(error) => report.terminal_error = Some(format!("{error:#}")),
        }
        report.proxy_container = self.container_state().await.ok();
        if let Ok(logs) = docker_combined(&["logs", &self.proxy]).await {
            report.allocator = reported_allocator(&logs);
        }
        self.save_logs().await;
        if report.status != "completed" {
            if let Ok(logs) = docker_combined(&["logs", "--tail", "40", &self.proxy]).await {
                eprintln!("[{}] last Proxy log lines:\n{logs}", self.label);
            }
        }
        if !self.config.keep_containers {
            self.remove().await;
        }
        self.summarise(&mut report);
        report
    }

    async fn measure(&self, report: &mut RunReport) -> Result<&'static str> {
        let mut cancel = self.cancel.clone();
        let counters = Arc::new(client::Counters::default());
        let setup = async {
            self.remove().await;
            self.write_tls_material().await?;
            docker(&["network", "create", &self.network]).await?;
            self.start_postgres().await?;
            self.start_proxy().await?;
            self.wait_for_proxy_process().await?;
            if let Some(interval) = self.config.scrape_interval {
                self.start_scraper(interval).await?;
            }
            anyhow::Ok(match &self.config.client {
                Some(config) => {
                    let target = self.client_target().await?;
                    client::wait_until_ready(&target, PROXY_START_TIMEOUT).await?;
                    let workload = client::run(config.clone(), target, Arc::clone(&counters));
                    Some(AbortOnDrop(tokio::spawn(workload)))
                }
                None => None,
            })
        };
        // An interrupt during setup still returns through `run`, which removes
        // whatever setup had created.
        let _workload = tokio::select! {
            workload = setup => workload?,
            () = interrupted(&mut cancel) => return Ok("interrupted"),
        };
        println!("[{}] Proxy started; sampling", self.label);

        let mut series = tokio::fs::File::create(self.dir.join("samples.jsonl")).await?;
        let started_at = Instant::now();
        let mut ticker = tokio::time::interval(self.config.sample_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut connections_at_warmup = None;
        let mut scrapes_at_warmup = None;
        let mut client_at_warmup = None;
        let mut next_progress = Duration::ZERO;
        let status = loop {
            tokio::select! {
                _ = ticker.tick() => {}
                () = interrupted(&mut cancel) => break "interrupted",
            }
            let elapsed = started_at.elapsed();
            let sample = match self.sample(started_at).await {
                Ok(sample) => sample,
                Err(error) => {
                    report.terminal_error = Some(format!("{error:#}"));
                    break "proxy_exited";
                }
            };
            series
                .write_all(format!("{}\n", serde_json::to_string(&sample)?).as_bytes())
                .await?;
            if elapsed >= next_progress {
                println!(
                    "[{}] {:>6}s rss {:.2} MiB anonymous {:.2} MiB",
                    self.label,
                    elapsed.as_secs(),
                    sample.rss_bytes as f64 / MIB,
                    sample.anonymous_bytes as f64 / MIB
                );
                next_progress = elapsed + Duration::from_secs(300);
            }
            report.samples.push(sample);
            if connections_at_warmup.is_none() && elapsed >= self.config.warmup {
                connections_at_warmup = Some(self.count_connections().await?);
                client_at_warmup = Some((counters.snapshot(), started_at.elapsed()));
                if self.config.scrape_interval.is_some() {
                    scrapes_at_warmup = Some(self.count_scrapes().await?);
                }
            }
            if elapsed >= self.config.duration {
                break "completed";
            }
        };
        let client_at_end = (counters.snapshot(), started_at.elapsed());
        series.flush().await?;

        let total = self.count_connections().await?;
        report.postgres_connections = Connections {
            tls_in_fit_window: connections_at_warmup
                .map_or(0, |warm| total.tls_total.saturating_sub(warm.tls_total)),
            ..total
        };
        if self.config.scrape_interval.is_some() {
            report.jemalloc = jemalloc_gauges(&docker(&["logs", &self.scraper]).await?);
            let total = self.count_scrapes().await?;
            report.prometheus_scrapes = Some(Scrapes {
                successful_in_fit_window: scrapes_at_warmup.map_or(0, |warm: Scrapes| {
                    total.successful_total.saturating_sub(warm.successful_total)
                }),
                ..total
            });
        }
        if let Some(config) = &self.config.client {
            let warm = client_at_warmup.unwrap_or(client_at_end);
            let total = client_at_end.0;
            let operations_in_fit_window = total.operations.saturating_sub(warm.0.operations);
            let achieved_per_day = achieved_per_day(warm, client_at_end);
            report.client = Some(ClientActivity {
                workload: config.workload,
                unit: config.workload.unit(),
                connections: config.connections,
                interval_millis: config.interval.as_millis(),
                operations_total: total.operations,
                errors_total: total.errors,
                last_error: counters.last_error(),
                operations_in_fit_window,
                errors_in_fit_window: total.errors.saturating_sub(warm.0.errors),
                connections_open_at_end: total.open,
                assumed_operations_per_day: config
                    .assumed_operations_per_day
                    .unwrap_or(achieved_per_day),
                assumed_rate_source: if config.assumed_operations_per_day.is_some() {
                    "given"
                } else {
                    "achieved by this run"
                },
            });
        }
        if status == "completed" {
            anyhow::ensure!(
                report
                    .client
                    .as_ref()
                    .is_none_or(|client| client.workload.was_active(
                        client.operations_in_fit_window,
                        client.connections_open_at_end
                    )),
                "the client workload completed no operation after warm-up"
            );
            // A reload interval longer than the run is the control: Proxy
            // loads once at startup and never reloads while it is measured.
            let reloads_expected = Duration::from_secs(self.reload_interval)
                < self.config.duration - self.config.warmup;
            report.reload_check = check_reloads(
                reloads_expected,
                self.config.client.is_some(),
                report.postgres_connections.tls_in_fit_window,
            )?;
            anyhow::ensure!(
                report
                    .prometheus_scrapes
                    .is_none_or(|scrapes| scrapes.successful_in_fit_window > 0),
                "no Prometheus scrape succeeded after warm-up, so the exporter was not exercised"
            );
        }
        Ok(status)
    }

    fn summarise(&self, report: &mut RunReport) {
        let warmup_millis = self.config.warmup.as_millis();
        let fitted: Vec<&Sample> = report
            .samples
            .iter()
            .filter(|sample| sample.elapsed_millis >= warmup_millis)
            .collect();
        report.elapsed_seconds = report
            .samples
            .last()
            .map_or(0.0, |sample| sample.elapsed_millis as f64 / 1000.0);
        let (Some(first), Some(last)) = (fitted.first(), fitted.last()) else {
            return;
        };
        report.fit_window_seconds = (last.elapsed_millis - first.elapsed_millis) as f64 / 1000.0;
        let drivers = Drivers {
            reload_interval: self.reload_interval,
            connections: report.postgres_connections.tls_in_fit_window,
            scrapes: report
                .prometheus_scrapes
                .map_or(0, |scrapes| scrapes.successful_in_fit_window),
            client_operations: report
                .client
                .as_ref()
                .map_or(0, |client| client.operations_in_fit_window),
            assumed_client_operations_per_day: report
                .client
                .as_ref()
                .map_or(0.0, |client| client.assumed_operations_per_day),
        };
        report.rss = growth(&fitted, |sample| sample.rss_bytes, drivers);
        report.anonymous = growth(&fitted, |sample| sample.anonymous_bytes, drivers);
    }

    /// Generates a throwaway CA and a server certificate for the PostgreSQL
    /// container's network name, which is the host Proxy verifies against.
    async fn write_tls_material(&self) -> Result<()> {
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
        let postgres_dir = self.dir.join("postgres");
        let ca_dir = self.dir.join("ca");
        tokio::fs::create_dir_all(&postgres_dir).await?;
        tokio::fs::create_dir_all(&ca_dir).await?;
        tokio::fs::write(
            self.dir.join("ca.cnf"),
            "[req]\ndistinguished_name=dn\nx509_extensions=v3_ca\nprompt=no\n\
             [dn]\nCN=CipherStash burn-in RSS rig CA\n\
             [v3_ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
        )
        .await?;
        tokio::fs::write(
            self.dir.join("server.ext"),
            format!(
                "subjectAltName=DNS:{}\nbasicConstraints=CA:FALSE\n\
                 keyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
                self.postgres
            ),
        )
        .await?;
        tokio::fs::write(postgres_dir.join("pg_hba.conf"), PG_HBA).await?;

        let subject = format!("/CN={}", self.postgres);
        self.openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "30",
            "-config",
            "ca.cnf",
            "-keyout",
            "ca.key",
            "-out",
            "ca/ca.pem",
        ])
        .await?;
        self.openssl(&[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            &subject,
            "-keyout",
            "postgres/server.key",
            "-out",
            "server.csr",
        ])
        .await?;
        self.openssl(&[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca/ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "30",
            "-extfile",
            "server.ext",
            "-out",
            "postgres/server.pem",
        ])
        .await?;
        Ok(())
    }

    async fn openssl(&self, args: &[&str]) -> Result<()> {
        let output = Command::new("openssl")
            .args(args)
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .output()
            .await
            .context("running openssl; it must be installed to generate the rig certificates")?;
        anyhow::ensure!(
            output.status.success(),
            "openssl {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }

    async fn start_postgres(&self) -> Result<()> {
        let mount = format!("{}:/rig:ro", absolute(&self.dir.join("postgres"))?);
        // The key must be owned by the postgres user, which a read-only bind
        // mount cannot guarantee, so the files are copied inside the container.
        let command = "mkdir /tls && cp /rig/server.pem /rig/server.key /rig/pg_hba.conf /tls/ \
             && chown -R postgres:postgres /tls && chmod 0600 /tls/server.key \
             && exec docker-entrypoint.sh postgres -c ssl=on -c ssl_cert_file=/tls/server.pem \
             -c ssl_key_file=/tls/server.key -c hba_file=/tls/pg_hba.conf -c log_connections=on";
        // The password is passed by name, so it never appears in argv.
        docker_with_env(
            &[
                "run",
                "--detach",
                "--name",
                &self.postgres,
                "--network",
                &self.network,
                "--volume",
                &mount,
                "--env",
                &format!("POSTGRES_DB={DATABASE_NAME}"),
                "--env",
                &format!("POSTGRES_USER={DATABASE_USER}"),
                "--env",
                "POSTGRES_PASSWORD",
                &self.config.postgres_image,
                "sh",
                "-c",
                command,
            ],
            &[("POSTGRES_PASSWORD", &self.password)],
        )
        .await?;

        // The image's init phase listens on the Unix socket only, so a TCP
        // check passes only once the final server is up.
        let deadline = Instant::now() + POSTGRES_READY_TIMEOUT;
        loop {
            let ready = docker(&[
                "exec",
                &self.postgres,
                "pg_isready",
                "--host",
                "127.0.0.1",
                "--username",
                DATABASE_USER,
                "--dbname",
                DATABASE_NAME,
            ])
            .await;
            if ready.is_ok() {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "PostgreSQL container {} did not become ready",
                self.postgres
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn start_proxy(&self) -> Result<()> {
        let mount = format!("{}:/rig:ro", absolute(&self.dir.join("ca"))?);
        let interval = self.reload_interval.to_string();
        let mut env: Vec<(String, String)> = [
            ("CS_DATABASE__HOST", self.postgres.as_str()),
            ("CS_DATABASE__PORT", "5432"),
            ("CS_DATABASE__NAME", DATABASE_NAME),
            ("CS_DATABASE__USERNAME", DATABASE_USER),
            ("CS_DATABASE__WITH_TLS_VERIFICATION", "true"),
            // Proxy 2.2.5 drives both reloaders from the config reload
            // interval. Setting both keeps the rig correct for either reading.
            ("CS_DATABASE__CONFIG_RELOAD_INTERVAL", interval.as_str()),
            ("CS_DATABASE__SCHEMA_RELOAD_INTERVAL", interval.as_str()),
            // Stock entrypoint behaviour: trust the rig CA, install the EQL
            // bundled in the image, and create its example encrypted table.
            ("CS_DATABASE__INSTALL_AWS_RDS_CERT_BUNDLE", "true"),
            ("CS_DATABASE__AWS_BUNDLE_PATH", "/rig/ca.pem"),
            ("CS_DATABASE__INSTALL_EQL", "true"),
            ("CS_DATABASE__INSTALL_EXAMPLE_SCHEMA", "true"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        if self.config.scrape_interval.is_some() {
            env.push(("CS_PROMETHEUS__ENABLED".to_string(), "true".to_string()));
        }
        env.extend(self.config.proxy_env.iter().cloned());

        let mut args: Vec<String> = [
            "run",
            "--detach",
            "--name",
            &self.proxy,
            "--network",
            &self.network,
            "--memory",
            &self.config.memory_limit,
            "--memory-swap",
            &self.config.memory_limit,
            "--volume",
            &mount,
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        if self.config.client.is_some() {
            // The rig process is the client, so it needs a route to Proxy. The
            // port is bound to loopback only and chosen by Docker.
            args.extend(["--publish".to_string(), format!("127.0.0.1::{PROXY_PORT}")]);
        }
        for (name, value) in env {
            args.extend(["--env".to_string(), format!("{name}={value}")]);
        }
        // Credentials are inherited by name so they never appear in argv.
        args.extend(["--env".to_string(), "CS_DATABASE__PASSWORD".to_string()]);
        let optional = OPTIONAL_PASSTHROUGH
            .into_iter()
            .filter(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()));
        for name in REQUIRED_CREDENTIALS.into_iter().chain(optional) {
            args.extend(["--env".to_string(), name.to_string()]);
        }
        args.push(self.config.image.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker_with_env(&args, &[("CS_DATABASE__PASSWORD", &self.password)]).await?;
        Ok(())
    }

    /// Waits for the entrypoint to `exec` Proxy as PID 1.
    ///
    /// No client connection is opened to check readiness, because the idle
    /// scenario must have none. A Proxy that fails to initialise exits, which
    /// the sampling loop reports.
    async fn wait_for_proxy_process(&self) -> Result<()> {
        let deadline = Instant::now() + PROXY_START_TIMEOUT;
        loop {
            if let Ok(comm) = docker(&["exec", &self.proxy, "cat", "/proc/1/comm"]).await {
                if comm == PROXY_COMM {
                    return Ok(());
                }
            }
            let state = self.container_state().await?;
            anyhow::ensure!(
                state.running,
                "Proxy container exited during startup with code {}",
                state.exit_code
            );
            anyhow::ensure!(
                Instant::now() < deadline,
                "the image entrypoint did not start Proxy within {} seconds",
                PROXY_START_TIMEOUT.as_secs()
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Resolves the loopback port Docker published for Proxy's listener.
    async fn client_target(&self) -> Result<client::Target> {
        let published = docker(&["port", &self.proxy, &format!("{PROXY_PORT}/tcp")]).await?;
        let address: SocketAddr = published
            .lines()
            .next()
            .unwrap_or_default()
            .parse()
            .with_context(|| format!("unexpected docker port output: {published}"))?;
        Ok(client::Target {
            address,
            user: DATABASE_USER.to_string(),
            password: self.password.clone(),
            database: DATABASE_NAME.to_string(),
        })
    }

    /// Scrapes Proxy's Prometheus exporter from a separate container on the rig
    /// network, as a remote scraper would, and logs one HTTP status per scrape,
    /// followed by the jemalloc gauges of a jemalloc build.
    ///
    /// The scraper reuses the Proxy image because it ships `curl`. Its
    /// entrypoint is replaced, so no second Proxy runs.
    async fn start_scraper(&self, interval: Duration) -> Result<()> {
        // After each successful scrape, any jemalloc gauges are logged as
        // `<unix seconds> <gauge> <value>`. Builds without jemalloc export none.
        let script = format!(
            "while true; do \
             code=$(curl --silent --output /tmp/metrics --max-time 5 \
             --write-out '%{{http_code}}' http://{}:{PROMETHEUS_PORT}/metrics); \
             echo \"$code\"; \
             if [ \"$code\" = 200 ]; then \
             grep '^cipherstash_proxy_jemalloc_' /tmp/metrics | sed \"s/^/$(date +%s) /\"; \
             fi; \
             sleep {}; done",
            self.proxy,
            interval.as_secs()
        );
        docker(&[
            "run",
            "--detach",
            "--name",
            &self.scraper,
            "--network",
            &self.network,
            "--entrypoint",
            "sh",
            &self.config.image,
            "-c",
            &script,
        ])
        .await?;
        Ok(())
    }

    async fn count_scrapes(&self) -> Result<Scrapes> {
        let logs = docker(&["logs", &self.scraper]).await?;
        Ok(count_scrapes(&logs))
    }

    async fn sample(&self, started_at: Instant) -> Result<Sample> {
        let rollup = docker(&[
            "exec",
            &self.proxy,
            "sh",
            "-c",
            "cat /proc/1/comm /proc/1/smaps_rollup",
        ])
        .await
        .context("Proxy process is no longer running")?;
        let elapsed_millis = started_at.elapsed().as_millis();
        anyhow::ensure!(
            rollup.lines().next() == Some(PROXY_COMM),
            "PID 1 in the Proxy container is not cipherstash-proxy"
        );
        let (rss_bytes, anonymous_bytes) = parse_smaps_rollup(&rollup)?;
        Ok(Sample {
            elapsed_millis,
            rss_bytes,
            anonymous_bytes,
        })
    }

    async fn count_connections(&self) -> Result<Connections> {
        let logs = docker_combined(&["logs", &self.postgres]).await?;
        Ok(count_authorized_connections(&logs))
    }

    async fn container_state(&self) -> Result<ContainerState> {
        let state = docker(&[
            "inspect",
            "--format",
            "{{.State.Running}} {{.State.OOMKilled}} {{.State.ExitCode}}",
            &self.proxy,
        ])
        .await?;
        let mut fields = state.split_whitespace();
        Ok(ContainerState {
            running: fields.next() == Some("true"),
            oom_killed: fields.next() == Some("true"),
            exit_code: fields.next().unwrap_or_default().parse()?,
        })
    }

    async fn save_logs(&self) {
        for (container, file) in [
            (&self.proxy, "proxy.log"),
            (&self.postgres, "postgres.log"),
            (&self.scraper, "scraper.log"),
        ] {
            if let Ok(logs) = docker_combined(&["logs", container]).await {
                let _ = tokio::fs::write(self.dir.join(file), logs).await;
            }
        }
    }

    async fn remove(&self) {
        let _ = docker(&[
            "rm",
            "--force",
            "--volumes",
            &self.scraper,
            &self.proxy,
            &self.postgres,
        ])
        .await;
        let _ = docker(&["network", "rm", &self.network]).await;
    }
}

/// Stops the client workload when the measurement ends, however it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The periodic activity counted in a run's fit window, which growth is
/// expressed per unit of.
#[derive(Debug, Clone, Copy)]
struct Drivers {
    reload_interval: u64,
    connections: u64,
    scrapes: u64,
    client_operations: u64,
    assumed_client_operations_per_day: f64,
}

fn growth(samples: &[&Sample], value: impl Fn(&Sample) -> u64, drivers: Drivers) -> Option<Growth> {
    let points: Vec<(f64, f64)> = samples
        .iter()
        .map(|sample| (sample.elapsed_millis as f64 / 1000.0, value(sample) as f64))
        .collect();
    let fit = slope::fit(&points)?;
    let (first_second, last_second) = (points.first()?.0, points.last()?.0);
    let fit_window_seconds = last_second - first_second;
    let midpoint = first_second + fit_window_seconds / 2.0;
    let second_half: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(second, _)| *second >= midpoint)
        .collect();
    let total_growth = fit.slope_per_second * fit_window_seconds;
    let per = |count: u64| (count > 0).then(|| total_growth / count as f64);
    let bytes_per_reload = fit.slope_per_second * drivers.reload_interval as f64;
    let bytes_per_client_operation = per(drivers.client_operations);
    Some(Growth {
        first_bytes: value(samples.first()?),
        last_bytes: value(samples.last()?),
        fitted_samples: fit.samples,
        slope_bytes_per_second: fit.slope_per_second,
        r_squared: fit.r_squared,
        bytes_per_reload,
        bytes_per_connection: per(drivers.connections),
        bytes_per_scrape: per(drivers.scrapes),
        bytes_per_client_operation,
        projected_mib_per_day_at_assumed_client_rate: bytes_per_client_operation
            .map(|bytes| bytes * drivers.assumed_client_operations_per_day / MIB),
        observed_mib_per_day: fit.slope_per_second * SECONDS_PER_DAY / MIB,
        second_half_mib_per_day: slope::fit(&second_half)
            .map(|fit| fit.slope_per_second * SECONDS_PER_DAY / MIB),
        projected_mib_per_day_at_default_intervals: bytes_per_reload
            * (SECONDS_PER_DAY / DEFAULT_RELOAD_INTERVAL_SECONDS as f64)
            / MIB,
    })
}

/// Extracts total RSS and anonymous memory, in bytes, from `smaps_rollup`.
pub fn parse_smaps_rollup(rollup: &str) -> Result<(u64, u64)> {
    let field = |name: &str| -> Result<u64> {
        let kib = rollup
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next())
            .with_context(|| format!("{name} was absent from smaps_rollup"))?
            .parse::<u64>()?;
        Ok(kib * 1024)
    };
    Ok((field("Rss:")?, field("Anonymous:")?))
}

fn count_authorized_connections(postgres_logs: &str) -> Connections {
    let mut connections = Connections::default();
    for line in postgres_logs
        .lines()
        .filter(|line| line.contains("connection authorized:"))
    {
        if line.contains("SSL enabled") {
            connections.tls_total += 1;
        } else {
            connections.non_tls_total += 1;
        }
    }
    connections
}

/// Counts the HTTP statuses the scraper logged, one line per scrape.
///
/// The jemalloc gauge lines the scraper logs after a successful scrape hold a
/// space, which a status never does, so they are skipped.
fn count_scrapes(scraper_logs: &str) -> Scrapes {
    let mut scrapes = Scrapes::default();
    for line in scraper_logs.lines().map(str::trim) {
        match line {
            "200" => scrapes.successful_total += 1,
            "" => {}
            gauge if gauge.contains(' ') => {}
            _ => scrapes.failed_total += 1,
        }
    }
    scrapes
}

/// jemalloc's counts as a jemalloc build of Proxy exports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
struct JemallocBytes {
    allocated: u64,
    active: u64,
    resident: u64,
    retained: u64,
}

impl JemallocBytes {
    fn field(&mut self, gauge: &str) -> Option<&mut u64> {
        match gauge {
            "cipherstash_proxy_jemalloc_allocated_bytes" => Some(&mut self.allocated),
            "cipherstash_proxy_jemalloc_active_bytes" => Some(&mut self.active),
            "cipherstash_proxy_jemalloc_resident_bytes" => Some(&mut self.resident),
            "cipherstash_proxy_jemalloc_retained_bytes" => Some(&mut self.retained),
            _ => None,
        }
    }
}

/// The jemalloc gauges over a scraped run: the values at the last scrape and
/// the highest value each gauge reached. The full series, one line per gauge
/// per scrape prefixed with the Unix time, is in `scraper.log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct JemallocGauges {
    scrapes: u64,
    last: JemallocBytes,
    peak: JemallocBytes,
}

/// Reads the `<unix seconds> <gauge> <value>` lines the scraper logs. A build
/// without jemalloc exports none, so its runs have no gauges.
fn jemalloc_gauges(scraper_logs: &str) -> Option<JemallocGauges> {
    let mut gauges = JemallocGauges {
        scrapes: 0,
        last: JemallocBytes::default(),
        peak: JemallocBytes::default(),
    };
    for line in scraper_logs.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_time), Some(gauge), Some(value), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(value) = value.parse::<f64>() else {
            continue;
        };
        let value = value as u64;
        let Some(last) = gauges.last.field(gauge) else {
            continue;
        };
        *last = value;
        if let Some(peak) = gauges.peak.field(gauge) {
            *peak = (*peak).max(value);
        }
        if gauge == "cipherstash_proxy_jemalloc_allocated_bytes" {
            gauges.scrapes += 1;
        }
    }
    (gauges.scrapes > 0).then_some(gauges)
}

/// The allocator a Proxy binary says it uses in its startup log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ReportedAllocator {
    allocator: String,
    /// The allocator behind C `malloc`, which the C libraries Proxy links use.
    c_malloc: Option<String>,
}

/// Finds the `Memory allocator` line Proxy logs at startup, in the text or
/// structured log format. Proxy releases before the allocator trial do not
/// log it.
fn reported_allocator(proxy_logs: &str) -> Option<ReportedAllocator> {
    let line = proxy_logs
        .lines()
        .find(|line| line.contains("Memory allocator"))?;
    Some(ReportedAllocator {
        allocator: log_field(line, "allocator")?,
        c_malloc: log_field(line, "c_malloc"),
    })
}

/// The value of `name` in a log line, written `name="value"`, `name=value`
/// or `"name":"value"`.
fn log_field(line: &str, name: &str) -> Option<String> {
    [format!(" {name}="), format!("\"{name}\":")]
        .iter()
        .find_map(|key| line.split_once(key.as_str()))
        .map(|(_, rest)| {
            rest.trim_start_matches('"')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
}

fn absolute(path: &Path) -> Result<String> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    path.to_str()
        .map(str::to_string)
        .context("rig working directory is not valid UTF-8")
}

async fn docker(args: &[&str]) -> Result<String> {
    docker_with_env(args, &[]).await
}

/// Runs `docker` with extra environment, for values passed to containers by
/// name so they stay out of argv.
async fn docker_with_env(args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let output = docker_output(args, env).await?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Container logs arrive on both streams; PostgreSQL logs to stderr.
async fn docker_combined(args: &[&str]) -> Result<String> {
    let output = docker_output(args, &[]).await?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(combined)
}

/// Every path passed to Docker is absolute, so the working directory is left
/// alone. That keeps a cross-compiled rig binary usable on another host, where
/// the build machine's workspace path does not exist.
async fn docker_output(args: &[&str], env: &[(&str, &str)]) -> Result<std::process::Output> {
    let output = Command::new("docker")
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .await
        .context("running docker")?;
    anyhow::ensure!(
        output.status.success(),
        "docker {} failed: {}",
        args.first().copied().unwrap_or_default(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

fn print_summary(report: &Report, output: &Path) {
    println!(
        "\n{} RSS growth of {} (Proxy {}), TLS verified, {} client connections",
        report.scenario,
        report.image.reference,
        report.image.proxy_version,
        report.client_connections
    );
    for run in &report.runs {
        println!(
            "[{}] {} after {:.0}s, {} TLS connections in the {:.0}s fit window",
            run.label,
            run.status,
            run.elapsed_seconds,
            run.postgres_connections.tls_in_fit_window,
            run.fit_window_seconds
        );
        if let Some(allocator) = &run.allocator {
            println!(
                "  Proxy allocator {} (C malloc {})",
                allocator.allocator,
                allocator.c_malloc.as_deref().unwrap_or("not reported")
            );
        }
        if let Some(jemalloc) = run.jemalloc {
            println!(
                "  jemalloc at the last of {} scrapes: allocated {:.2} MiB, active {:.2} MiB, resident {:.2} MiB, retained {:.2} MiB",
                jemalloc.scrapes,
                jemalloc.last.allocated as f64 / MIB,
                jemalloc.last.active as f64 / MIB,
                jemalloc.last.resident as f64 / MIB,
                jemalloc.last.retained as f64 / MIB
            );
        }
        if let Some(scrapes) = run.prometheus_scrapes {
            println!(
                "  {} Prometheus scrapes in the fit window ({} failed in total)",
                scrapes.successful_in_fit_window, scrapes.failed_total
            );
        }
        if let Some(client) = &run.client {
            println!(
                "  {:?}: {} operations ({} each) in the fit window, {} errors; projecting at {:.0} per day ({})",
                client.workload,
                client.operations_in_fit_window,
                client.unit,
                client.errors_in_fit_window,
                client.assumed_operations_per_day,
                client.assumed_rate_source
            );
            if let Some(error) = &client.last_error {
                println!("  last client error: {error}");
            }
        }
        for (name, growth) in [("rss", &run.rss), ("anonymous", &run.anonymous)] {
            let Some(growth) = growth else { continue };
            if let (Some(bytes), Some(projected), Some(client)) = (
                growth.bytes_per_client_operation,
                growth.projected_mib_per_day_at_assumed_client_rate,
                &run.client,
            ) {
                println!(
                    "  {name:<9} {bytes:>10.1} bytes/{}  {projected:>8.2} MiB/day at the assumed client rate",
                    client.unit
                );
            }
            println!(
                "  {name:<9} {:>10.1} bytes/reload  {:>8.2} MiB/day observed  {:>8.2} MiB/day second half  {:>8.2} MiB/day at 60s reloads  R² {}",
                growth.bytes_per_reload,
                growth.observed_mib_per_day,
                growth.second_half_mib_per_day.unwrap_or(f64::NAN),
                growth.projected_mib_per_day_at_default_intervals,
                growth
                    .r_squared
                    .map_or_else(|| "n/a".to_string(), |value| format!("{value:.3}"))
            );
        }
        if let Some(error) = &run.terminal_error {
            println!("  error: {error}");
        }
    }
    println!("report: {}", output.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLLUP: &str = "cipherstash-pro
aaaac0000000-ffffd0000000 ---p 00000000 00:00 0                          [rollup]
Rss:               41280 kB
Pss:               40112 kB
Pss_Anon:          21504 kB
Shared_Clean:       1200 kB
Anonymous:         21504 kB
AnonHugePages:         0 kB
";

    #[test]
    fn parses_rss_and_anonymous_from_smaps_rollup() {
        assert_eq!(
            parse_smaps_rollup(ROLLUP).unwrap(),
            (41_280 * 1024, 21_504 * 1024)
        );
    }

    #[test]
    fn rejects_rollup_without_anonymous() {
        assert!(parse_smaps_rollup("Rss: 10 kB\n").is_err());
    }

    #[test]
    fn counts_tls_and_socket_connections_separately() {
        let logs = "\
LOG:  connection received: host=172.18.0.3 port=40012
LOG:  connection authenticated: identity=\"cipherstash\" method=scram-sha-256
LOG:  connection authorized: user=cipherstash database=cipherstash SSL enabled (protocol=TLSv1.3, cipher=TLS_AES_256_GCM_SHA384, bits=256)
LOG:  connection authorized: user=cipherstash database=cipherstash application_name=psql
LOG:  connection authorized: user=cipherstash database=cipherstash SSL enabled (protocol=TLSv1.3, cipher=TLS_AES_256_GCM_SHA384, bits=256)
";
        assert_eq!(
            count_authorized_connections(logs),
            Connections {
                tls_total: 2,
                non_tls_total: 1,
                tls_in_fit_window: 0,
            }
        );
    }

    #[test]
    fn growth_converts_slope_to_reload_and_daily_rates() {
        // 1 KiB/s for 100 seconds at a 1s reload interval, 200 connections.
        let samples: Vec<Sample> = (0..=10)
            .map(|step| Sample {
                elapsed_millis: step * 10_000,
                rss_bytes: 1_000_000 + u64::try_from(step).unwrap() * 10_240,
                anonymous_bytes: 0,
            })
            .collect();
        let fitted: Vec<&Sample> = samples.iter().collect();
        let drivers = Drivers {
            reload_interval: 1,
            connections: 200,
            scrapes: 50,
            client_operations: 400,
            assumed_client_operations_per_day: 8_192.0,
        };
        let growth = growth(&fitted, |sample| sample.rss_bytes, drivers).unwrap();
        assert!((growth.slope_bytes_per_second - 1024.0).abs() < 1e-6);
        assert!((growth.bytes_per_reload - 1024.0).abs() < 1e-6);
        assert!((growth.bytes_per_connection.unwrap() - 512.0).abs() < 1e-6);
        assert!((growth.bytes_per_scrape.unwrap() - 2048.0).abs() < 1e-6);
        // 256 bytes per client operation at 8,192 operations per day is 2 MiB.
        assert!((growth.bytes_per_client_operation.unwrap() - 256.0).abs() < 1e-6);
        assert!((growth.projected_mib_per_day_at_assumed_client_rate.unwrap() - 2.0).abs() < 1e-6);
        assert!((growth.observed_mib_per_day - 84.375).abs() < 1e-6);
        assert!((growth.second_half_mib_per_day.unwrap() - 84.375).abs() < 1e-6);
        // 1024 bytes per reload at 1,440 reloads per day.
        assert!((growth.projected_mib_per_day_at_default_intervals - 1.40625).abs() < 1e-6);
    }

    #[test]
    fn second_half_slope_ignores_settling_that_outlasts_warmup() {
        // Rises for the first half of the window, then stays flat.
        let samples: Vec<Sample> = (0..=20u64)
            .map(|step| Sample {
                elapsed_millis: u128::from(step) * 10_000,
                rss_bytes: 1_000_000 + step.min(10) * 10_240,
                anonymous_bytes: 0,
            })
            .collect();
        let fitted: Vec<&Sample> = samples.iter().collect();
        let drivers = Drivers {
            reload_interval: 60,
            connections: 0,
            scrapes: 0,
            client_operations: 0,
            assumed_client_operations_per_day: 0.0,
        };
        let growth = growth(&fitted, |sample| sample.rss_bytes, drivers).unwrap();
        assert!(growth.observed_mib_per_day > 20.0);
        assert_eq!(growth.second_half_mib_per_day, Some(0.0));
        assert_eq!(growth.bytes_per_connection, None);
        assert_eq!(growth.bytes_per_scrape, None);
        assert_eq!(growth.bytes_per_client_operation, None);
        assert_eq!(growth.projected_mib_per_day_at_assumed_client_rate, None);
    }

    #[test]
    fn counts_successful_and_failed_scrapes() {
        // curl reports 000 when it cannot connect, as before the exporter is up.
        assert_eq!(
            count_scrapes("000\n200\n200\n\n503\n200\n"),
            Scrapes {
                successful_total: 3,
                failed_total: 2,
                successful_in_fit_window: 0,
            }
        );
    }

    #[test]
    fn counts_scrapes_without_counting_the_jemalloc_gauge_lines() {
        assert_eq!(
            count_scrapes("000\n200\n1733000000 cipherstash_proxy_jemalloc_allocated_bytes 1024\n"),
            Scrapes {
                successful_total: 1,
                failed_total: 1,
                successful_in_fit_window: 0,
            }
        );
    }

    #[test]
    fn reads_the_last_and_peak_jemalloc_gauges_from_the_scraper_log() {
        let logs = "000
200
100 cipherstash_proxy_jemalloc_allocated_bytes 10
100 cipherstash_proxy_jemalloc_active_bytes 20
100 cipherstash_proxy_jemalloc_resident_bytes 40
100 cipherstash_proxy_jemalloc_retained_bytes 80
200
115 cipherstash_proxy_jemalloc_allocated_bytes 30
115 cipherstash_proxy_jemalloc_active_bytes 25
115 cipherstash_proxy_jemalloc_resident_bytes 35
115 cipherstash_proxy_jemalloc_retained_bytes 9e1
";
        assert_eq!(
            jemalloc_gauges(logs),
            Some(JemallocGauges {
                scrapes: 2,
                last: JemallocBytes {
                    allocated: 30,
                    active: 25,
                    resident: 35,
                    retained: 90,
                },
                peak: JemallocBytes {
                    allocated: 30,
                    active: 25,
                    resident: 40,
                    retained: 90,
                },
            })
        );
    }

    #[test]
    fn a_build_without_jemalloc_has_no_gauges_in_the_scraper_log() {
        assert_eq!(jemalloc_gauges("000\n200\n200\n"), None);
    }

    #[test]
    fn reads_the_allocator_proxy_logged_at_startup() {
        let text = "2026-12-02T23:00:00Z  INFO cipherstash_proxy: msg=\"Memory allocator\" allocator=\"jemalloc-unprefixed\" c_malloc=\"jemalloc\"";
        assert_eq!(
            reported_allocator(text),
            Some(ReportedAllocator {
                allocator: "jemalloc-unprefixed".to_string(),
                c_malloc: Some("jemalloc".to_string()),
            })
        );
        let structured = r#"{"timestamp":"2026-12-02T23:00:00Z","level":"INFO","fields":{"msg":"Memory allocator","allocator":"glibc","c_malloc":"glibc"}}"#;
        assert_eq!(
            reported_allocator(structured),
            Some(ReportedAllocator {
                allocator: "glibc".to_string(),
                c_malloc: Some("glibc".to_string()),
            })
        );
    }

    #[test]
    fn a_proxy_that_predates_the_allocator_log_reports_none() {
        assert_eq!(
            reported_allocator("INFO cipherstash_proxy: msg=\"Connected to CipherStash Proxy\""),
            None
        );
    }

    #[tokio::test]
    async fn an_interrupt_sent_before_a_rig_listens_is_not_lost() {
        let (interrupt, mut cancel) = tokio::sync::watch::channel(false);
        interrupt.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), interrupted(&mut cancel))
            .await
            .unwrap();
    }

    #[test]
    fn client_connections_do_not_count_as_reloader_evidence() {
        assert_eq!(
            check_reloads(true, true, 500).unwrap(),
            "not checked: client connections also open TLS connections"
        );
        assert_eq!(check_reloads(true, false, 3).unwrap(), "verified");
        assert!(check_reloads(true, false, 0).is_err());
        assert_eq!(
            check_reloads(false, false, 0).unwrap(),
            "control: no reload expected"
        );
    }

    #[test]
    fn achieved_rate_divides_by_the_time_between_counter_snapshots() {
        let warm = (
            client::Counts {
                operations: 100,
                ..Default::default()
            },
            Duration::from_secs(150),
        );
        let total = (
            client::Counts {
                operations: 200,
                ..Default::default()
            },
            Duration::from_secs(250),
        );
        assert_eq!(achieved_per_day(warm, total), 86_400.0);
        assert_eq!(achieved_per_day(total, total), 0.0);
    }

    #[test]
    fn default_report_path_is_named_after_the_scenario() {
        assert_eq!(
            default_output("idle"),
            PathBuf::from("target/burn-in/rss-idle-report.json")
        );
        assert_eq!(
            default_output("login-churn"),
            PathBuf::from("target/burn-in/rss-login-churn-report.json")
        );
    }

    #[test]
    fn rig_passwords_are_random_hex() {
        let (first, second) = (random_password().unwrap(), random_password().unwrap());
        assert_ne!(first, second);
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn a_panicked_rig_is_reported_and_the_others_still_finish() {
        let mut runs = JoinSet::new();
        let mut labels = std::collections::HashMap::new();
        let panicking = runs.spawn(async { panic!("stdout closed") });
        labels.insert(panicking.id(), ("panics".to_string(), 1));
        let finishing = runs.spawn(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            RunReport::new("finishes".to_string(), 60)
        });
        labels.insert(finishing.id(), ("finishes".to_string(), 60));
        let (reports, panicked) = collect_runs(runs, &labels).await;
        let mut found: Vec<_> = reports
            .iter()
            .map(|r| (r.label.as_str(), r.status))
            .collect();
        found.sort_unstable();
        assert_eq!(found, [("finishes", "failed"), ("panics", "failed")]);
        assert_eq!(panicked, [1]);
        let panic_report = reports.iter().find(|r| r.label == "panics").unwrap();
        assert!(panic_report
            .terminal_error
            .as_deref()
            .unwrap()
            .contains("panicked"));
    }
}

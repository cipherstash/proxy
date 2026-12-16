# Developing CipherStash Proxy

> [!IMPORTANT]
> **Before you quickstart** you need to have this software installed:
>  - [mise](https://mise.jdx.dev/) — see the [installing mise](#installing-mise) instructions
>  - [Docker](https://www.docker.com/) — see Docker's [documentation for installing](https://docs.docker.com/get-started/get-docker/) and ensure that your Docker daemon is running. On *macOS* and *Linux* you can do this by running Docker Desktop.  See: [Docker Desktop docs](https://docs.docker.com/get-started/introduction/get-docker-desktop/). If you have installed Docker without Docker Desktop then you will need to launch `dockerd` manually.

> [!NOTE]
> On macOS, if development fails with `Too many open files`, raise the limit
> for the current shell with `ulimit -n 10240`. Add the command to your shell
> profile if you need the setting to persist.

Local development quickstart:

```shell
# Clone the repo
git clone https://github.com/cipherstash/proxy
cd proxy

# Double check you have all the development dependencies
sh preflight.sh

# Install dependencies
mise trust --yes
mise trust --yes tests
mise install

# Start all postgres instances
mise run postgres:up --extra-args "--detach --wait"

# Install latest eql into database
mise run postgres:setup

# Create a stub mise.local.toml
cat > mise.local.toml << 'EOF'
[env]
CS_WORKSPACE_CRN = ""
CS_CLIENT_KEY = ""
CS_CLIENT_ID = ""
CS_CLIENT_ACCESS_KEY = ""
CS_DEFAULT_KEYSET_ID = ""
EOF

# In your browser:
#  - Sign in to https://dashboard.cipherstash.com
#  - Create or select a workspace
#  - Generate and copy the credentials to your clipboard

# In your terminal:
#  - Paste the credentials into mise.local.toml using your preferred text editor
nano mise.local.toml

# Build and run Proxy
mise run proxy
# exit by hitting ctrl + c

# Run tests
mise run test
```

### How this project is organised

Development is managed through [mise](https://mise.jdx.dev/), both locally and [in CI](https://github.com/cipherstash/proxy/actions).

mise has tasks for:

- Starting and stopping PostgreSQL containers (`postgres:up`, `postgres:down`)
- Starting and stopping Proxy as a process or container (`proxy`, `proxy:up`, `proxy:down`)
- Running hygiene tests (`test:check`, `test:clippy`, `test:format`)
- Running unit tests (`test:unit`)
- Running integration tests (`test:integration`, `test:integration:*`)
- Building binaries (`build:binary`) and Docker images (`build:docker`)
- Creating GitHub releases (`release`) — see [Releasing](#releasing)

These are the important files in the repo:

```
.
├── mise.toml              <-- the main config file for mise
├── mise.local.toml        <-- optional overrides for local customisation of mise
├── proxy.Dockerfile       <-- Dockerfile for building CipherStash Proxy image
├── packages/              <-- Rust packages used to make CipherStash Proxy
├── target/                <-- Rust build artifacts
└── tests/                 <-- integration tests
    ├── docker-compose.yml <-- Docker configuration for running PostgreSQL instances
    ├── mise*.toml         <-- environment variables used by integration tests
    ├── pg/                <-- data and configuration for PostgreSQL instances
    ├── sql/               <-- SQL used to initialise PostgreSQL instances
    ├── tasks/             <-- mise file tasks, used for integration tests
    └── tls/               <-- key material for testing TLS with PostgreSQL
```

> [!IMPORTANT]
> **Before you start developing:** you need to have this software installed:
>  - [Rust](https://www.rust-lang.org/)
>  - [mise](https://mise.jdx.dev/)
>  - [Docker](https://www.docker.com/)

### Installing mise

> [!IMPORTANT]
> You must complete this step to set up a local development environment.

Local development is managed through [mise](https://mise.jdx.dev/).

To install mise:

- If you're on macOS, run `brew install mise`
- If you're on another platform, check out the mise [installation methods documentation](https://mise.jdx.dev/installing-mise.html#installation-methods)

Then add mise to your shell:

```
# If you're running Bash
echo 'eval "$(mise activate bash)"' >> ~/.bashrc

# If you're running Zsh
echo 'eval "$(mise activate zsh)"' >> ~/.zshrc
```

We use [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall) for faster installation of tools installed via `mise` and Cargo.
We install `cargo-binstall` via `mise` when installing development and testing dependencies.

> [!TIP]
> We provide abbreviations for most of the commands that follow.
> For example, `mise run postgres:setup` can be abbreviated to `mise r s`.
> Run `mise tasks --extended` to see the task shortcuts.

### Rust dependencies

> [!IMPORTANT]
> You must complete this step to set up a local development environment.

Install development and testing dependencies (including `cargo-binstall`):

```shell
mise install
```

### Supported Rust versions

CI uses three Rust toolchains:

| Toolchain | Declared in | What CI runs on it |
|---|---|---|
| **Pinned** (currently 1.100.0) | `rust-toolchain.toml` | Formatting, Clippy, unit and integration tests across the full PostgreSQL matrix, burn-in, benchmarks, and release binaries (`mise run build:binary`). |
| **Latest stable** | floating `stable` channel | `Lint (Rust stable)`: formatting and Clippy only. |
| **Minimum supported (MSRV)** (currently 1.100.0) | `rust-version` under `[workspace.package]` in `Cargo.toml` | `Build (Rust MSRV)`: builds the production binary with `cargo build --locked --release --package cipherstash-proxy`. |

The MSRV build and stable lint jobs need no PostgreSQL or credentials. Locally, rustup selects the pinned toolchain automatically from `rust-toolchain.toml`.

The MSRV is 1.100.0 because Proxy uses standard library APIs stabilized in that release, such as `str::trim_prefix`, `Vec::from_fn` and `core::mem::DropGuard`.
The MSRV and the pinned toolchain are currently the same version, so the two jobs differ only in what they run.

To run those checks locally:

```shell
cargo +stable clippy --all --no-deps --all-targets --all-features -- -D warnings

rustup toolchain install 1.100.0 --profile minimal
cargo +1.100.0 build --locked --release --package cipherstash-proxy
```

#### Bumping the pinned toolchain

When `Lint (Rust stable)` fails after a new Rust release, fix the new warnings and update `channel` in `rust-toolchain.toml` to that release in the same pull request. The full matrix then confirms the new pin.

#### Raising the MSRV

The MSRV only goes up deliberately. If `Build (Rust MSRV)` fails because a change, or a dependency update in `Cargo.lock`, needs a newer compiler, either avoid the newer requirement (for example, keep the older dependency version) or raise the MSRV in the same pull request:

1. Update `rust-version` in the root `Cargo.toml`. CI picks up the new value automatically.
2. Update the current MSRV and the reason for it in this section.
3. Add a `### Changed` entry to the `[Unreleased]` section of `CHANGELOG.md` naming the new minimum and why it changed, because it affects anyone building Proxy from source.

Lowering the MSRV requires confirming that `Build (Rust MSRV)` passes on the lower version first.

### PostgreSQL

> [!IMPORTANT]
> You must complete this step to set up a local development environment.

We ship containers for running PostgreSQL in different configurations.
The goal is to minimise the amount of configuration you have to do in local dev.

To start all PostgreSQL instances:

```shell
mise run postgres:up
```

Then set up the schema and functions:

```shell
# install latest eql into database
mise run postgres:setup
```

You can start PostgreSQL containers in a couple of different ways:

```
# Start all postgres instance in the foreground
mise run postgres:up
# exit by hitting ctrl + c

# Start postgres instances individually in the foreground
mise run postgres:up postgres
mise run postgres:up postgres-tls

# Start a postgres instance in the background
mise run postgres:up postgres --extra-args "--detach --wait"

# Stop and remove all containers, networks, and postgres data
mise run postgres:down
```

Configuration for starting PostgreSQL instances is in `tests/docker-compose.yml`

All the data directories for the Docker container live in `tests/pg/data-*`.
They are ephemeral, and ignored in `.gitignore`.

Sometimes the PostgreSQL instances get into an inconsistent state, and need to be reset.
To wipe all PostgreSQL data directories:

```
mise run postgres:destroy_data
```

### Proxy configuration

> [!IMPORTANT]
> You must complete this step to set up a local development environment.

There are two ways to configure Proxy:

- Environment variables that Proxy looks up on startup
- TOML file that Proxy reads on startup

To configure Proxy with environment variables:

```
cp mise.local.example.toml mise.local.toml
$EDITOR mise.local.toml
```

Configure `Auth` and `Encrypt`

To configure Proxy with a TOML file:

```
cp cipherstash-proxy-example.toml cipherstash-proxy.toml
$EDITOR cipherstash-proxy.toml
```

Configure `Auth` and `Encrypt`

#### Logging configuration

Logging can be configured by setting environment variables.

There are "levels" and "targets" in Proxy logging configuration.
The levels set the verbosity.

The possible values are:

- `trace`
- `debug`
- `info`
- `warn`
- `error`

The Proxy-wide default level can be configured by `CS_LOG__LEVEL`.
Default level is `Info`.

Proxy has multiple "log targets" corresponding to the internal domains.

Set log levels for a specific log target to turn on or turn off more verbose logging:

```
Target          | ENV
--------------- | -------------------------------------
DEVELOPMENT     | CS_LOG__DEVELOPMENT_LEVEL
AUTHENTICATION  | CS_LOG__AUTHENTICATION_LEVEL
CONFIG          | CS_LOG__CONFIG_LEVEL
CONTEXT         | CS_LOG__CONTEXT_LEVEL
ENCODING        | CS_LOG__ENCODING_LEVEL
ENCRYPT         | CS_LOG__ENCRYPT_LEVEL
DECRYPT         | CS_LOG__DECRYPT_LEVEL
ENCRYPT_CONFIG  | CS_LOG__ENCRYPT_CONFIG_LEVEL
ZEROKMS         | CS_LOG__ZEROKMS_LEVEL
MIGRATE         | CS_LOG__MIGRATE_LEVEL
PROTOCOL        | CS_LOG__PROTOCOL_LEVEL
MAPPER          | CS_LOG__MAPPER_LEVEL
SCHEMA          | CS_LOG__SCHEMA_LEVEL
SLOW_STATEMENTS | CS_LOG__SLOW_STATEMENTS_LEVEL
```


> [!IMPORTANT]
> The application code must use the 'target' parameter for the per-target log level to work.
> An example: `debug!(target: AUTHENTICATION, "SASL authentication successful");`

#### Debug logging and plaintext

Debug and trace logging are for development only.

Values that can carry customer data are redacted in logs unless a development build enables the `log-plaintext` Cargo feature.
`mise run proxy` enables the feature, so a local Proxy shows plaintexts, bound parameters, literals, SQL text and protocol messages at `debug` and `trace`.
Release builds, the binary that `mise run build:binary` builds, and the published Docker images print `<redacted>` even if all Cargo features are selected.
To run Proxy by hand with plaintext logging, pass the feature to Cargo:

```shell
cargo run --package cipherstash-proxy --features log-plaintext
```

Proxy logs a warning at startup when any target is at `debug` or `trace`, and says whether the build logs plaintext.

### Running Proxy locally

There are two ways to run Proxy locally:

1. **As a process**, most useful for local development
1. **In a container**, used for integration tests

#### Running Proxy locally as a process

Build and run Proxy as a process on your local machine:

```shell
mise run proxy
# exit by hitting ctrl + c
```

Kill any Proxy processes running in the background:

```shell
mise run proxy:kill
```

#### Running Proxy locally in a container

To run Proxy in a container on your local machine:

```shell
mise run proxy:up
# exit by hitting ctrl + c
```

There are two different Proxy containers you can run:

1. One with TLS (`proxy-tls`)
1. One without TLS (`proxy`)

```shell
# Default `proxy:up` behaviour starts the TLS-less Proxy container
mise run proxy:up

# Explicitly starting the TLS-less Proxy container
mise run proxy:up proxy

# Start the Proxy container with TLS
mise run proxy:up proxy-tls
```

You can pass extra arguments to `proxy:up`, to run the Proxy container in the background:

```shell
mise run proxy:up --extra-args "--detach --wait"
```

Any options you pass via `--extra-args` will be passed to `docker compose up` behind the scenes.

When you have Proxy containers running in the background, you can stop them with this:

```shell
mise run proxy:down
```

Running Proxy in a container cross-compiles a binary for Linux and the current architecture (`amd64`, `arm64`), then copies the binary into the container.
We cross-compile binary outside the container because it's generally faster, due to packages already being cached, and slower network and disk IO in Docker.

> [!IMPORTANT]
> **Proxy must always be built from source for testing.** The `proxy:up` task builds a binary from source (`build:binary`), packages it into a Docker image tagged `cipherstash/proxy:latest` (`build:docker`), then starts it via `docker compose up`. The `tests/docker-compose.yml` file uses `pull_policy: never` on the proxy services to ensure Docker never pulls the released image from Docker Hub. If you see an error like `pull access denied` or `image not found`, run `mise run build` first to build the local image.
> The released-image RSS rig is the one exception: it measures published images on purpose, so it pulls them.
> See [`packages/cipherstash-proxy-burn-in/README.md`](packages/cipherstash-proxy-burn-in/README.md).

### Building

Build a binary and Docker image:

```shell
mise run build
```

You can also do those two steps individually.

Build a standalone releasable binary for Proxy, for the current architecture and operating system:

```shell
mise run build:binary
```

Build a Docker image using the binary produced from running `mise run build:binary`:

```shell
# build an image for the current architecture and operating system
mise run build:docker

# build an image for a specific architecure and operating system
mise run build:docker --platform linux/arm64
```

### Tests

There is a wide range of tests for Proxy:

- Hygiene tests (`test:check`, `test:clippy`, `test:format`)
- Unit tests (`test:unit`)
- Integration tests (`test:integration`, `test:integration:*`)

To run all tests:

```shell
# run the full test suite
mise run test
```

To run hygiene tests:

```shell
# check everything compiles
mise run test:check

# run clippy lints
mise run test:clippy

# check rust is formatted correctly
mise run test:format
```

To run unit tests:

```shell
# run all unit tests
mise run test:unit

# run a single unit test
mise run test:unit test_database_as_url
```

To run integration tests:

```
mise run test:integration
```

`mise run test` (which CI runs) stops at the first stage that fails.
The stages run in this order: hygiene, unit tests, then the integration stages (psql, Rust integration, multitenant, showcase, Go, Python).
A failing unit test therefore means no integration test runs, so a red CI run says nothing about the integration suite.
To show that an integration test fails on its own, push it in a commit without any failing unit test.

Integration tests run Proxy with `CS_DEVELOPMENT__ENABLE_MAPPING_ERRORS` unset, which is the production default (off).

#### Integration tests

Integration tests are defined in `tests/tasks/test/`.

Integration tests verify behaviour from a PostgreSQL client (`psql`), to Proxy (running in a container), to a PostgreSQL instance (running in a container).

The integration tests have several runtime dependencies:

- Running PostgreSQL instances (that can be started with `mise run postgres:up`)
- Credentials for CipherStash ZeroKMS (which can be found in the [quickstart](#developing) section)

The `Multitenant` Integration tests require different configuration from the baseline.
The `CS_DEFAULT_KEYSET_ID` value must not be set for the multitenant `SET KEYSET_*` commands to work.

##### Connection pooler compatibility matrix

`mise run test:poolers` builds Proxy from source, checks the Rust compatibility matrix, and requires the complete Go pgx suite to pass on eight supported direct/session-mode configurations.
It needs Docker and the integration credentials, and uses the containers defined in `tests/docker-compose.yml` and `tests/docker-compose.poolers.yml`.
A dedicated PostgreSQL 17 CI job runs the same gate.

The task changes your local containers:

- It starts the `postgres` container with `mise run postgres:up` and leaves it running.
- It rebuilds the `cipherstash/proxy:latest` image from the current source.
- It replaces the dev `proxy` container from `tests/docker-compose.yml` with one configured for the matrix, and starts `proxy-mt`, the PgBouncer and PgCat containers, and one `proxy-via-<pooler>` container per pooler.
- On exit it removes all of those containers, including the dev `proxy` container, unless `POOLERS_KEEP_RUNNING=1` is set.

Stop `proxy-tls` (and anything else listening on port 6432) before running the task, and run `mise run proxy:up` again afterwards if you need the dev Proxy.

The default `POOLERS_GOLANG=supported` rejects `POOLERS_TEST_FILTER` and `POOLERS_SKIP_BUILD`.
For local diagnosis, use `POOLERS_GOLANG=off` for the Rust matrix only, or `POOLERS_GOLANG=informational` to collect Go results across unsupported configurations too.
Only those diagnostic modes permit filters or `POOLERS_SKIP_BUILD=1`; CI requires supported mode.
Logs and Go test evidence remain in `target/pooler-results`, configurable with `POOLERS_RESULTS_DIR`.
Run `python3 tests/tasks/test/pooler_gate_test.py` to check the gate's failure handling without Docker.
See [Connection poolers](docs/reference/connection-poolers.md) for the support boundaries.

##### Language-specific integration tests

To run language-specific integration tests, call:

- `mise run test:integration:lang:golang`
- `mise run test:integration:lang:python`


### Working with Encrypt Query Language (EQL)

The [Encrypt Query Language (EQL)](https://github.com/cipherstash/encrypt-query-language/) is a set of abstractions for transmitting, storing, and interacting with encrypted data and indexes in PostgreSQL.

EQL is a required dependency and the database setup uses the latest release.

To use a different version of EQL, set the path to the desired EQL release file in the `CS_EQL_PATH` environment variable.



#### Convention: PostgreSQL ports

PostgreSQL port numbers are 4 digits:

- The first two digits denote non-TLS (`55`) or TLS (`56`)
- The last two digits denote the version of PostgreSQL

PostgreSQL latest always runs on `5532`.

These are the Postgres instances and ports currently provided:

| Port   | Description                    |
|--------|--------------------------------|
| `5617` | TLS, PostgreSQL version 17     |
| `5532` | non-TLS, Postgres latest       |


#### Convention: PostgreSQL container names

Container names are in the format:

> `postgres-<version>[-tls]`

These are the Postgres instances and names currently provided:

| Name              | Description                    |
|-------------------|--------------------------------|
| `postgres-tls`    | TLS, (PostgreSQL version 17)   |
| `postgres`        | non-TLS, Postgres latest       |


#### Configuration: integration test PostgreSQL and Proxy containers

This project uses `docker compose` to manage containers and networking.

The configuration for those containers is in `tests/docker-compose.yml`.

The proxy services in `tests/docker-compose.yml` use `pull_policy: never` to ensure Docker never pulls the released `cipherstash/proxy:latest` image from Docker Hub. The image must be built locally from source via `mise run proxy:up` (or `mise run build`). This guarantees integration tests always run against the current source code.

The integration tests use the `proxy:up` and `proxy:down` commands documented above to run containers in different configurations.

#### Configuration: configuring PostgreSQL containers in integration tests

All containers use the same credentials and database, defined in `tests/pg/common.env`

```
POSTGRES_DB="cipherstash"
POSTGRES_USER="cipherstash"
PGUSER="cipherstash"
POSTGRES_PASSWORD="p@ssword"
```

PostgreSQL configuration files live at:

- PostgreSQL with TLS: `tests/pg/postgresql-tls.conf`, `tests/pg/pg_hba-tls.conf`
- PostgreSQL without TLS: default configuration shipped with [`postgres` containers](https://hub.docker.com/_/postgres)

Configuration is quite consistent between versions and we shouldn't need many version-specific configurations.

#### Convention: integration test PostgreSQL containers data directories

The data directories used by the PostgreSQL containers can be found at `tests/pg/data-*`.

These directories contain logs and other useful debugging information.

#### Configuration: integration test environment files

Environment files:

- `tests/mise.toml` - default database credentials used by the `docker-compose` services. Does not include a database port (`CS_DATABASE__PORT`). The port is defined in the named environment files.
- `tests/mise.tcp.toml` - credentials used for non-TLS integration tests.
- `tests/mise.tls.toml` -  credentials used for TLS integration tests. Configures the TLS certificate and private key, and ensures the server requires TLS.

If you ever get confused about where your configuration is coming from, run `mise cfg` to get a list of config files in use.

Certificates are generated by `openssl`, and live in `tests/tls/`.


#### Configuration: development endpoints

ZeroKMS and CTS host endpoints can be configured for local development using environment variables.

These are read directly by `cipherstash-client` and do not require proxy configuration:

| Variable | Description |
|---|---|
| `CS_ZEROKMS_HOST` | Override ZeroKMS endpoint (default: resolved from JWT `services` claim) |
| `CS_CTS_HOST` | Override CTS auth endpoint (default: resolved from workspace CRN region) |





## Logging

- Use structured logging
- Use the appropriate targets
- Include the `client_id` where appropriate
- Wrap every field that can carry a value in `log::Sensitive`, such as `debug!(target: MAPPER, plaintexts = ?Sensitive(&plaintexts))`.
  Values include plaintexts, bound parameters, literals, SQL text, and protocol messages with row or parameter data.
  `Sensitive` prints `<redacted>` unless a development build enables the `log-plaintext` feature.

Debug logging is very verbose, and targets allow configuration of granular log levels.

A `target` is a string value that is added to the standard tracing macro calls (`debug!, error!, etc`).
Log levels can be configured for each `target` individually.

### Logging Architecture

The logging system uses a declarative macro approach for managing log targets:

- **Single source of truth**: All log targets are defined in `packages/cipherstash-proxy/src/log/targets.rs` using the `define_log_targets!` macro
- **Automatic generation**: The macro generates target constants, configuration struct fields, and accessor functions
- **Type safety**: Uses a generated `LogTargetLevels` struct with serde flattening for config integration
- **Self-documenting**: Clear separation between core config and target-specific levels

The targets are aligned with the different components and contexts (`PROTOCOL`, `AUTHENTICATION`, `MAPPER`, etc.).

There is a general `DEVELOPMENT` target for logs that don't quite fit into a specific category.

### Adding a New Log Target

To add a new log target, you only need to add **one line** to the macro in `packages/cipherstash-proxy/src/log/targets.rs`:

```rust
define_log_targets!(
    (DEVELOPMENT, development_level),
    (AUTHENTICATION, authentication_level),
    // ... existing targets ...
    (NEW_TARGET, new_target_level), // <- Add this line
);
```

The constant name (e.g., `NEW_TARGET`) is automatically converted to a string value using `stringify!()`, so `NEW_TARGET` becomes `"NEW_TARGET"` for use in logging calls.

This automatically:
- Creates the `NEW_TARGET` constant for use in logging calls
- Generates the `new_target_level` field in `LogTargetLevels` struct
- Creates the environment variable `CS_LOG__NEW_TARGET_LEVEL`
- Adds the target to all logging functions and validation

Add `CS_LOG__NEW_TARGET_LEVEL` to the `proxy-tls` service in `tests/docker-compose.yml` and give `PROXY_LOG_FORCE_LEVEL` precedence, as the other targets do.
The integration run sets every target to `trace` to check that release builds log no plaintext, and docker compose passes only the variables it lists.

### Available targets

```
Target          | ENV
--------------- | -------------------------------------
DEVELOPMENT     | CS_LOG__DEVELOPMENT_LEVEL
AUTHENTICATION  | CS_LOG__AUTHENTICATION_LEVEL
CONFIG          | CS_LOG__CONFIG_LEVEL
CONTEXT         | CS_LOG__CONTEXT_LEVEL
ENCODING        | CS_LOG__ENCODING_LEVEL
ENCRYPT         | CS_LOG__ENCRYPT_LEVEL
DECRYPT         | CS_LOG__DECRYPT_LEVEL
ENCRYPT_CONFIG  | CS_LOG__ENCRYPT_CONFIG_LEVEL
ZEROKMS         | CS_LOG__ZEROKMS_LEVEL
MIGRATE         | CS_LOG__MIGRATE_LEVEL
PROTOCOL        | CS_LOG__PROTOCOL_LEVEL
MAPPER          | CS_LOG__MAPPER_LEVEL
SCHEMA          | CS_LOG__SCHEMA_LEVEL
SLOW_STATEMENTS | CS_LOG__SLOW_STATEMENTS_LEVEL
```

### Example

The default log level for the proxy is `info`.

An `env` variable can be used to configure the logging level.

Configure `debug` for the `MAPPER` target:

```shell
CS_LOG__MAPPER_LEVEL = "debug"
```

Log `debug` output for the `MAPPER` target:

```rust
debug!(
    target: MAPPER,
    client_id = self.context.client_id,
    identifier = ?identifier
);
```

### Implementation Details

The logging system uses these key components:

- **`define_log_targets!` macro** in `log/targets.rs`: Generates all logging infrastructure
- **`LogTargetLevels` struct**: Auto-generated struct containing all target level fields
- **`LogConfig` struct**: Main configuration with `#[serde(flatten)]` integration
- **Target constants**: Exported for use in logging calls (e.g., `MAPPER`, `PROTOCOL`)
- **Environment variables**: Auto-generated from target names (e.g., `CS_LOG__MAPPER_LEVEL`)

## Benchmarks

Benchmarking is integrated into CI, and can be run locally.

The benchmark uses `pgbench` to compare direct access to PostgreSQL against `pgbouncer` and Proxy.
Benchmarks are executed in Docker containers, as the focus is on providing a repeatable baseline for performance.
Your mileage may vary when comparing against a "real-world" production configuration.

The benchmarks use the extended protocol option and cover:
- the default `pgbench` transaction
- insert, update & select of plaintext data
- insert, update & select of encrypted data (CipherStash Proxy only)

The benchmark setup includes the database configuration, but does requires access to a CipherStash account environment.

### Required environment variables
```
CS_WORKSPACE_CRN
CS_CLIENT_ACCESS_KEY
CS_DEFAULT_KEYSET_ID
CS_CLIENT_ID
CS_CLIENT_KEY
```


### Connecting to another environment

Proxy connects to the CipherStash production environment by default.

To connect to an alternative environment, provide the CTS and ZeroKMS host endpoints:

```
CS_CTS_HOST
CS_ZEROKMS_HOST
```


### Running the benchmark

```bash
cd tests/benchmark
mise run benchmark
```

Results are graphed in a file called `benchmark-{YmdHM}.png` where `YmdHM` is a generated timestamp.
Detailed results are generated in `csv` format and in the `results` directory.

## Style Guide

### Testing

#### Use `unwrap()` instead of `expect()` unless providing context
When working with `Result` and `Option` in Rust tests, prefer `unwrap()` over `expect()` unless the error message provides meaningful context.
While both are functionally equivalent, `expect()` can introduce unnecessary noise if its message is generic.
If additional context is necessary, use `expect()` with a clear explanation of why the value should be `Ok` or `Some`.

Reference: [Rust documentation on `expect`](https://doc.rust-lang.org/std/result/enum.Result.html#method.expect)

#### Prefer `assert_eq!` over `assert!` for equality checks
Use `assert_eq!` instead of `assert!` when testing equality in Rust.
While both achieve the same result, `assert_eq!` provides clearer failure messages by displaying the expected and actual values, making debugging easier.



### Errors

- errors are defined in `cipherstash-proxy/src/error.rs`
- not all errors are customer-facing
- for all customer-facing errors ensure there is:
 - a friendly error message
 - an entry in `docs/errors.md`
 - a link in the error message to the appropraite anchor in `docs/errors.md`

#### Keep the errors in one place

Keeping the errors in one place mean that the error structure is
- easier to visualise and understand
- simpler to deduplicate for consistent messaging
- easier to edit messages for consistent tone


#### Align errors to the domain, not the module structure

The error structure attempts to group errors into related problem domains.
eg, the `Protocol` error groups all of the errors originating from interactions with the Postgresql protocol and is used by any module that interacts with the Protocol.
If each module defines errors, it becomes harder to have consistent messaging and more difficult to understand the error flow.


#### Prefer descriptive names and don't use Error

Be kind to your future self and make the error as descriptive as possible

eg `ColumnCouldNotBeEncrypted` over `ColumnError`

Error enum names should contain `Error` but the variants should not.

The enum defines the `Error` for the domain, and the variant describes the error.

eg `ColumnCouldNotBeEncrypted` is a variant of an `EncryptError`.


#### Make errors as friendly as possible, include details and keep a consistent tone

Friendly can be hard when talking about errors, but do your best.


#### Prefer struct definitions

Struct definitions make error message strings slightly clearer.

`UnsupportedParameterType { name: String, oid: u32 }` over `UnsupportedParameterType(String, u32)`

Note: not all errors do this at the moment, and we will change over time.

## Merging into main

A pull request into `main` needs:

- the `Build (Rust MSRV)` check from `test.yml` to pass on the PR. A manually dispatched run of the workflow does not satisfy it;
- one approving review;
- signed commits.

Pushing after an approval does not dismiss it.
The ruleset also requires an extra approval for unattributed changes, so a commit pushed after the approval by an account other than the PR's author can leave the PR blocked until it is approved again.

## Releasing

Releases are published via GitHub Actions when a GitHub release is created.

A release happens in two steps: first a **prepare-release PR** that records the
version and notes, then **tagging** that merged commit.

### 1. Prepare-release PR

On `main`, [release-plz](https://release-plz.dev) opens this PR for you and keeps it up to date.
After every push to `main`, the `Release-plz` workflow opens or updates one PR, titled like `chore: release v3.1.0`, on a `release-plz-*` branch.
It bumps the workspace version (and `Cargo.lock`) from the conventional commits since the last `v*` tag.
To use it:

1. Check the proposed version.
   If it's wrong, for example because a breaking change wasn't marked `feat!:`, edit the version in the PR.
2. Check the dated release section in `CHANGELOG.md`.
   The workflow moves the curated `Unreleased` notes under the version heading whenever release-plz generates the PR.
3. Approve and merge in one sitting.
   release-plz rebuilds the PR whenever `main` moves, and `main` keeps approvals, so an older approval can cover changes you haven't seen.

See [ADR 0001](docs/adr/0001-release-plz-release-pr.md) for the configuration.
To prepare a release by hand instead (always the case on `release/2.2`), open a PR that:

1. Bumps `version` under `[workspace.package]` in the root `Cargo.toml` (and runs
   `cargo update --workspace` so `Cargo.lock` matches).
2. Adds a `## [X.Y.Z]` section to `CHANGELOG.md` describing the user-facing changes.

Both are required: the release tooling (and the release workflow) will refuse to
publish a tag whose version isn't reflected in `Cargo.toml` and `CHANGELOG.md`.

The `Release metadata` check enforces this on the PR itself.
Any PR that changes the workspace version fails until `CHANGELOG.md` has a `## [X.Y.Z]` heading for the new version, usually by renaming `## [Unreleased]` to `## [X.Y.Z] - <release date>`.
PRs that leave the version alone pass without checking anything.
The PR check, the release workflow and `mise run release` all use `.github/scripts/release-metadata.sh`, tested by `mise run test:release-metadata`.

### 2. Cut the release (recommended)

Once the prepare-release PR is merged, from an up-to-date `main`:

```bash
mise run release vX.Y.Z
```

This verifies you're on a clean, in-sync `main`, that `Cargo.toml` and
`CHANGELOG.md` already describe `X.Y.Z`, and that the tag doesn't already exist.
If those checks pass it will:
1. Create a git tag for the version
2. Push the tag to origin
3. Create a GitHub release with auto-generated notes
4. Trigger the release workflow which builds and publishes Docker images

The release workflow re-runs the same version/changelog check (the
`verify-release` job) before building, so a mismatched tag fails fast without
publishing anything.

### Manual release

If you need more control, the steps the task automates are:

```bash
# Create and push the tag (from the merged prepare-release commit on main)
git tag vX.Y.Z
git push origin vX.Y.Z

# Create the GitHub release
gh release create vX.Y.Z --generate-notes
```

### Patch releases of an older line (for example 2.2.x)

Patch releases of an older major or minor line are cut from its maintenance branch (for example `release/2.2`), not from `main`.
`mise run release` refuses any branch but `main`, so use the manual steps, with the prepare-release PR opened against the maintenance branch and the tag created on its merged commit.

The release workflow runs from the tagged commit, so it uses that branch's `release.yml`.
`docker/metadata-action` defaults to `latest=auto`, which tags the image `cipherstash/proxy:latest` for a release tag.
Unless the branch's `release.yml` sets `flavor: latest=false` on its metadata steps, an older-line release moves `latest` off the current line.
Create the GitHub release with `--latest=false`, and pass `--notes-start-tag` with the previous tag on that line so the generated notes do not diff against a newer line's tag:

```bash
gh release create v2.2.6 --target release/2.2 --latest=false --generate-notes --notes-start-tag v2.2.5
```

### Re-releasing a version

If a release fails and you need to re-release the same version:

```bash
# Delete the GitHub release
gh release delete v2.1.9 --yes

# Delete the tag (local and remote)
git tag -d v2.1.9
git push origin :refs/tags/v2.1.9

# Create the release again
mise run release v2.1.9
```

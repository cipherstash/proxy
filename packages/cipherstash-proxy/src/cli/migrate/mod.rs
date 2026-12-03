use crate::error::{Error, ErrorChain};
use crate::log::{Sensitive, MIGRATE};
use crate::tls::NoCertificateVerification;
use crate::TandemConfig;
use postgres_protocol::escape::{escape_identifier, escape_literal};
use rustls::ClientConfig;
use rustls_platform_verifier::ConfigVerifierExt;
use std::error::Error as ClapError;
use std::sync::Arc;
use std::{self};
use tokio_postgres::{Client, NoTls};
use tracing::{debug, error, info, warn};

const ID: &str = "id";
const LOCALHOST: &str = "127.0.0.1";

#[derive(clap::Args, Clone, Debug)]
#[command(version, about, long_about)]
///
/// Encrypt one or more columns in table
/// Requires a running and configured CipherStash Proxy instance.
///
pub struct Migrate {
    ///
    /// Name of database table
    ///
    #[arg(short, long)]
    pub table: String,

    ///
    /// Source and destination columns as space-delimited key pairs `--columns source=destination`
    ///
    #[arg(short, required = true, long, num_args(1..), value_parser = parse_key_val::<String, String>)]
    pub columns: Vec<(String, String)>,

    ///
    /// Primary key column/s
    /// Compound primary keys can be provided as a space delimted list: `--primary-key id user_id`
    ///
    #[arg(short = 'k', long, num_args(1..), value_delimiter = ' ', default_values_t = vec![ID.to_string()])]
    pub primary_key: Vec<String>,

    // Updates `batch_size` records at a time
    #[arg(short, long, default_value_t = 100)]
    pub batch_size: usize,

    /// Run without update. Data is fetched, but updates are not performed.
    #[arg(short, long, default_value_t = false)]
    pub dry_run: bool,

    /// Turn on additional logging output
    #[arg(short, long, default_value_t = false)]
    pub verbose: bool,
}

impl Migrate {
    ///
    /// Returns true if this is not a `dry_run`
    ///
    fn commit(&self) -> bool {
        !self.dry_run
    }

    ///
    /// Run the encryption migration process
    ///
    pub async fn run(&self, config: TandemConfig) -> Result<(), Error> {
        debug!(target: MIGRATE, ?config);

        // Important!!
        // Migrator connects to the the Proxy, not the database directly
        // Build the Proxy connection config from the TandemConfig
        let mut connection_config = tokio_postgres::Config::new();
        connection_config
            .host(&config.server.host) // Proxy/Server host
            .port(config.server.port) // Proxy/Server port
            .user(&config.database.username)
            .password(config.database.password())
            .dbname(&config.database.name);

        let client =
            connect_with_tls(connection_config, config.database.with_tls_verification).await?;

        info!(
            target: MIGRATE,
            msg = "Connected to Database",
            database = config.database.name,
            host = config.server.host,
            port = config.server.port,
            username = config.database.username,
            with_tls_verification = config.database.with_tls_verification,
        );

        info!(target: MIGRATE, msg = "Encrypting table", table = self.table, columns = ?self.columns);

        if !self.commit() {
            warn!(target: MIGRATE, msg = "Dry run is enabled");
        }

        let mut batch_count = 0;
        let mut updated_count = 0;

        let quoted_table = escape_identifier(&self.table);

        let primary_key_idents = self
            .primary_key
            .iter()
            .map(|pk| escape_identifier(pk))
            .collect::<Vec<String>>()
            .join(", ");

        let column_idents = self
            .columns
            .iter()
            .map(|(source_col, _target_col)| escape_identifier(source_col))
            .collect::<Vec<String>>()
            .join(", ");

        let sql =
        format!("SELECT {primary_key_idents}, {column_idents} FROM {quoted_table} ORDER BY {primary_key_idents}");

        if self.commit() {
            client.simple_query("BEGIN;").await?;
        }

        loop {
            let offset = batch_count * self.batch_size;

            let sql = format!("{sql} LIMIT {} OFFSET {offset} FOR UPDATE", self.batch_size);

            if self.verbose {
                info!(target: MIGRATE, msg = "Fetch records to encrypt", table = self.table,  columns = ?self.columns);
            }
            debug!(target: MIGRATE, msg = "Select", sql = %Sensitive(&sql));

            let rows = match client.simple_query(&sql).await {
                Ok(rows) => rows,
                Err(err) => {
                    error!(target: MIGRATE, msg = "Error fetching records", table = self.table, error = %ErrorChain(&err));
                    std::process::exit(exitcode::SOFTWARE);
                }
            };

            let row_count = rows.len() - 1; // Last row is always CommandComplete

            let mut batch = vec![];

            for row in rows {
                match row {
                    tokio_postgres::SimpleQueryMessage::Row(row) => {
                        let primary_key_vals = self
                            .primary_key
                            .iter()
                            .map(|c| row.get(c.as_str()).unwrap_or("").to_owned())
                            .collect::<Vec<String>>();

                        // Get the plaintext value
                        let column_vals = self
                            .columns
                            .iter()
                            .map(|(source_col, _target_col)| {
                                row.get(source_col.as_str()).unwrap_or("").to_owned()
                            })
                            .collect::<Vec<String>>();

                        batch.push((primary_key_vals, column_vals));
                    }
                    tokio_postgres::SimpleQueryMessage::CommandComplete(..) => {}
                    tokio_postgres::SimpleQueryMessage::RowDescription(..) => {}
                    _ => {
                        error!(target: MIGRATE, msg = "Invalid row. This should be impossible.");
                        unreachable!()
                    }
                }
            }

            updated_count += batch.len();
            let update_sql = self.build_update_batch(&batch);

            if self.commit() {
                {
                    client.simple_query(&update_sql).await?;
                    client.simple_query("COMMIT;").await?;
                }
            }

            if row_count < self.batch_size {
                info!(
                    target: MIGRATE,
                    msg = "Encryption complete",
                    updated = updated_count,
                    batches = batch_count+1,
                );

                println!();
                break;
            }

            batch_count += 1;
        }

        Ok(())
    }
}

impl Migrate {
    ///
    /// Build one multi-statement string that updates every row in the batch.
    /// Each batch row is `(primary_key_values, source_column_values)`.
    ///
    fn build_update_batch(&self, batch: &[(Vec<String>, Vec<String>)]) -> String {
        // Batch by building a single statement string
        let mut update_sql = String::from("");
        let mut records = vec![];

        for (primary_key_vals, column_vals) in batch {
            let sql = build_update_statement(
                &self.table,
                &self.columns,
                column_vals,
                &self.primary_key,
                primary_key_vals,
            );
            update_sql.push_str(&sql);
            records.extend(primary_key_vals.to_owned());
        }

        if self.verbose {
            info!(target: MIGRATE, msg = "Encrypting", records = ?Sensitive(&records));
        }

        // The statements carry plaintext source values, so log only the row count.
        debug!(target: MIGRATE, msg = "Update", rows = batch.len());

        update_sql
    }
}

///
/// Build the UPDATE statement for one row.
/// Sets each target column to the row's source column value, matched by primary key.
///
fn build_update_statement(
    table: &str,
    columns: &[(String, String)],
    column_vals: &[String],
    primary_key: &[String],
    primary_key_vals: &[String],
) -> String {
    // Set the col to update to the encrypted column
    // And set the plaintext value to the p value
    let update_str = columns
        .iter()
        .zip(column_vals.iter())
        .map(|((_source_col, target_col), val)| {
            let col = escape_identifier(target_col);
            let val = escape_literal(val);
            format!("{col}={val}")
        })
        .collect::<Vec<String>>()
        .join(", ");

    let where_str = primary_key
        .iter()
        .zip(primary_key_vals.iter())
        .map(|(col, val)| {
            let col = escape_identifier(col);
            let val = escape_literal(val);
            format!("{col}={val}")
        })
        .collect::<Vec<String>>()
        .join(" AND ");

    let table = escape_identifier(table);
    format!("UPDATE {table} SET {update_str} WHERE {where_str};\n")
}

/// Parse a single key-value pair - copied from clap example https://github.com/clap-rs/clap/blob/master/examples/typed-derive.rs#L25
fn parse_key_val<T, U>(s: &str) -> Result<(T, U), Box<dyn ClapError + Send + Sync + 'static>>
where
    T: std::str::FromStr,
    T::Err: ClapError + Send + Sync + 'static,
    U: std::str::FromStr,
    U::Err: ClapError + Send + Sync + 'static,
{
    let pos = s
        .find('=')
        .ok_or_else(|| format!("invalid KEY=value: no `=` found in `{s}`"))?;
    Ok((s[..pos].parse()?, s[pos + 1..].parse()?))
}

pub async fn connect_with_tls(
    connection_config: tokio_postgres::Config,
    with_tls_verification: bool,
) -> Result<Client, Error> {
    let mut tls_config = ClientConfig::with_platform_verifier();

    if !with_tls_verification {
        let mut dangerous = tls_config.dangerous();
        dangerous.set_certificate_verifier(Arc::new(NoCertificateVerification {}));
    }

    let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls_config);
    let (client, connection) = connection_config.connect(tls).await.inspect_err(|_| {
        error!(target: MIGRATE, msg = "Error connecting Encryption Migrator to Proxy");
    })?;

    tokio::spawn(async move {
        if let Err(err) = connection.await {
            error!(target: MIGRATE, msg = "Encryption Migrator connection error", error = %ErrorChain(&err));
        }
    });
    Ok(client)
}

pub async fn connect_with_no_tls(connection_string: &str) -> Result<Client, Error> {
    let (client, connection) = tokio_postgres::connect(connection_string, NoTls)
        .await
        .inspect_err(|_| {
            error!(target: MIGRATE, msg = "Error connecting Encryption Migrator to Proxy");
        })?;

    tokio::spawn(async move {
        if let Err(err) = connection.await {
            error!(target: MIGRATE, msg = "Encryption Migrator connection error", error = %ErrorChain(&err));
        }
    });
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LogConfig, LogLevel};
    use crate::test_helpers::capture_logs;

    fn columns() -> Vec<(String, String)> {
        vec![("name".to_string(), "encrypted_name".to_string())]
    }

    fn primary_key() -> Vec<String> {
        vec![ID.to_string()]
    }

    #[test]
    fn update_statement_escapes_quote_in_source_value() {
        let sql = build_update_statement(
            "users",
            &columns(),
            &["O'Brien".to_string()],
            &primary_key(),
            &["1".to_string()],
        );

        assert_eq!(
            sql,
            "UPDATE \"users\" SET \"encrypted_name\"='O''Brien' WHERE \"id\"='1';\n"
        );
    }

    #[test]
    fn update_statement_keeps_injected_sql_inside_the_literal() {
        let sql = build_update_statement(
            "users",
            &columns(),
            &["x'; DELETE FROM users; --".to_string()],
            &primary_key(),
            &["1".to_string()],
        );

        assert_eq!(
            sql,
            "UPDATE \"users\" SET \"encrypted_name\"='x''; DELETE FROM users; --' WHERE \"id\"='1';\n"
        );
    }

    #[test]
    fn update_statement_quotes_table_and_target_column() {
        let columns = vec![("name".to_string(), "encrypted \"name\"".to_string())];

        let sql = build_update_statement(
            "user accounts",
            &columns,
            &["Alice".to_string()],
            &primary_key(),
            &["1".to_string()],
        );

        assert_eq!(
            sql,
            "UPDATE \"user accounts\" SET \"encrypted \"\"name\"\"\"='Alice' WHERE \"id\"='1';\n"
        );
    }

    #[test]
    fn update_debug_event_does_not_log_source_values() {
        let migrate = Migrate {
            table: "users".to_string(),
            columns: columns(),
            primary_key: primary_key(),
            batch_size: 100,
            dry_run: true,
            verbose: false,
        };

        let mut config = LogConfig::with_level(LogLevel::Info);
        config.targets.migrate_level = LogLevel::Debug;

        let batch = vec![(vec!["1".to_string()], vec!["plaintext-5f3a9c".to_string()])];

        let output = capture_logs(&config, || {
            migrate.build_update_batch(&batch);
        });

        assert!(output.contains(r#""msg":"Update""#), "{output}");
        assert!(
            !output.contains("plaintext-5f3a9c"),
            "source value leaked: {output}"
        );
    }
}

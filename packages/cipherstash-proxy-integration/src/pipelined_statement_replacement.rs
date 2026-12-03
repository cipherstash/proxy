#[cfg(test)]
/// A Bind pipelined after a Sync binds the statement PostgreSQL kept.
///
/// Proxy decides how to encrypt a Bind's values from the statement it expects the name to identify.
/// It applies a Parse or Close of a name as soon as it forwards it, and undoes it if PostgreSQL reports an error.
/// When the client pipelines a Bind into the next batch before those replies arrive, PostgreSQL may have rejected or skipped the change and kept the earlier statement.
/// Proxy must then encrypt the Bind's values for the statement PostgreSQL kept, not for the replacement.
///
/// Each test prepares the name as statement X, sends a replacement Y that PostgreSQL rejects or skips, and binds the name after a Sync, all in one write.
/// X and Y write the same value to different columns, one encrypted and one native, so a Bind encrypted for the wrong statement either fails or stores the value in the wrong form.
/// Each test runs in both directions.
mod tests {
    use crate::common::{connect_for_test, get_database_port, random_id, PROXY};
    use crate::support::raw_connection::{Frontend, RawConnection, Reply};

    const STATEMENT: &str = "s2";
    const VALUE: &str = "hello@cipherstash.com";

    const INSERT_ENCRYPTED: &str = "INSERT INTO encrypted (id, encrypted_text) VALUES ($1, $2)";
    const INSERT_NATIVE: &str = "INSERT INTO encrypted (id, plaintext) VALUES ($1, $2)";

    /// The column a statement writes the value to.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Column {
        Encrypted,
        Native,
    }

    impl Column {
        fn insert(self) -> &'static str {
            match self {
                Column::Encrypted => INSERT_ENCRYPTED,
                Column::Native => INSERT_NATIVE,
            }
        }

        fn other(self) -> Column {
            match self {
                Column::Encrypted => Column::Native,
                Column::Native => Column::Encrypted,
            }
        }
    }

    /// The Bind of the name and its Execute, as the last batch of the pipeline.
    fn bind_and_execute<'a>(values: &'a [&'a str]) -> [Frontend<'a>; 3] {
        [
            Frontend::Bind {
                statement: STATEMENT,
                values,
            },
            Frontend::Execute { portal: "" },
            Frontend::Sync,
        ]
    }

    fn assert_bind_executed(replies: &[Reply]) {
        assert_eq!(
            replies,
            &[
                Reply::BindComplete,
                Reply::CommandComplete("INSERT 0 1".into()),
                Reply::ReadyForQuery('I'),
            ]
        );
    }

    /// Asserts that the row holds the value in `kept`'s column, and nothing in the other.
    ///
    /// Through Proxy, the encrypted column decrypts to the value.
    /// Directly in PostgreSQL, the native column holds the value as written and the encrypted column holds a ciphertext, never the value.
    async fn assert_stored_as(id: i64, kept: Column) {
        let sql = "SELECT encrypted_text, plaintext FROM encrypted WHERE id = $1";

        let proxy = connect_for_test(*PROXY).await;
        let row = proxy.query_one(sql, &[&id]).await.unwrap();
        let through_proxy: (Option<String>, Option<String>) = (row.get(0), row.get(1));

        let postgres = connect_for_test(get_database_port()).await;
        let row = postgres
            .query_one(
                "SELECT encrypted_text::text, plaintext FROM encrypted WHERE id = $1",
                &[&id],
            )
            .await
            .unwrap();
        let in_postgres: (Option<String>, Option<String>) = (row.get(0), row.get(1));

        match kept {
            Column::Encrypted => {
                assert_eq!(through_proxy, (Some(VALUE.to_owned()), None));
                let ciphertext = in_postgres.0.unwrap();
                assert!(!ciphertext.contains(VALUE), "{ciphertext}");
                assert_eq!(in_postgres.1, None);
            }
            Column::Native => {
                assert_eq!(through_proxy, (None, Some(VALUE.to_owned())));
                assert_eq!(in_postgres, (None, Some(VALUE.to_owned())));
            }
        }
    }

    /// Parse `s2` as X, Parse `s2` again as Y, Sync, then Bind `s2`, Execute, Sync, in one write.
    /// PostgreSQL rejects the second Parse because the name already exists, skips to the Sync, and keeps X.
    async fn rejected_reparse_binds_the_statement_postgres_kept(kept: Column) {
        let id = random_id();
        let id_value = id.to_string();
        let values = [id_value.as_str(), VALUE];

        let mut connection = RawConnection::connect(*PROXY).await;
        let mut pipeline = vec![
            Frontend::Parse {
                name: STATEMENT,
                sql: kept.insert(),
            },
            Frontend::Parse {
                name: STATEMENT,
                sql: kept.other().insert(),
            },
            Frontend::Sync,
        ];
        pipeline.extend(bind_and_execute(&values));
        connection.send(&pipeline).await;

        let reparse = connection.read_batch().await;
        println!("replies to Parse X, Parse Y, Sync: {reparse:?}");
        assert_eq!(reparse.len(), 3, "{reparse:?}");
        assert_eq!(reparse[0], Reply::ParseComplete);
        assert_eq!(reparse[1].error_code(), Some("42P05"), "{reparse:?}");
        assert_eq!(reparse[2], Reply::ReadyForQuery('I'));

        let bind = connection.read_batch().await;
        println!("replies to Bind, Execute, Sync: {bind:?}");
        assert_bind_executed(&bind);

        assert_stored_as(id, kept).await;
    }

    /// Prepare `s2` as X and wait for PostgreSQL to confirm it.
    /// Then, in one write, Execute a portal that does not exist, Close `s2`, Parse `s2` as Y, Sync, Bind `s2`, Execute, Sync.
    /// PostgreSQL rejects the Execute, skips the Close and Parse up to the Sync, and keeps X.
    async fn skipped_close_and_reparse_binds_the_statement_postgres_kept(kept: Column) {
        let id = random_id();
        let id_value = id.to_string();
        let values = [id_value.as_str(), VALUE];

        let mut connection = RawConnection::connect(*PROXY).await;
        connection
            .send(&[
                Frontend::Parse {
                    name: STATEMENT,
                    sql: kept.insert(),
                },
                Frontend::Sync,
            ])
            .await;
        let prepare = connection.read_batch().await;
        assert_eq!(
            prepare,
            vec![Reply::ParseComplete, Reply::ReadyForQuery('I')]
        );

        let mut pipeline = vec![
            Frontend::Execute {
                portal: "no_such_portal",
            },
            Frontend::CloseStatement { name: STATEMENT },
            Frontend::Parse {
                name: STATEMENT,
                sql: kept.other().insert(),
            },
            Frontend::Sync,
        ];
        pipeline.extend(bind_and_execute(&values));
        connection.send(&pipeline).await;

        let skipped = connection.read_batch().await;
        println!("replies to Execute, Close, Parse Y, Sync: {skipped:?}");
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        assert_eq!(skipped[0].error_code(), Some("34000"), "{skipped:?}");
        assert_eq!(skipped[1], Reply::ReadyForQuery('I'));

        let bind = connection.read_batch().await;
        println!("replies to Bind, Execute, Sync: {bind:?}");
        assert_bind_executed(&bind);

        assert_stored_as(id, kept).await;
    }

    /// PostgreSQL keeps the encrypted INSERT, so Proxy must encrypt the value, though the last Parse it forwarded was the native INSERT.
    #[tokio::test]
    async fn rejected_reparse_binds_the_encrypted_statement_postgres_kept() {
        rejected_reparse_binds_the_statement_postgres_kept(Column::Encrypted).await;
    }

    /// PostgreSQL keeps the native INSERT, so Proxy must forward the value as written, though the last Parse it forwarded was the encrypted INSERT.
    #[tokio::test]
    async fn rejected_reparse_binds_the_native_statement_postgres_kept() {
        rejected_reparse_binds_the_statement_postgres_kept(Column::Native).await;
    }

    /// PostgreSQL keeps the encrypted INSERT, so Proxy must encrypt the value, though the last Parse it forwarded was the native INSERT.
    #[tokio::test]
    async fn skipped_close_and_reparse_binds_the_encrypted_statement_postgres_kept() {
        skipped_close_and_reparse_binds_the_statement_postgres_kept(Column::Encrypted).await;
    }

    /// PostgreSQL keeps the native INSERT, so Proxy must forward the value as written, though the last Parse it forwarded was the encrypted INSERT.
    #[tokio::test]
    async fn skipped_close_and_reparse_binds_the_native_statement_postgres_kept() {
        skipped_close_and_reparse_binds_the_statement_postgres_kept(Column::Native).await;
    }
}

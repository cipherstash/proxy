//! Proxy applies a change to a `SET CIPHERSTASH.*` setting only once PostgreSQL confirms it, but
//! PostgreSQL runs every later statement under the change. A client can send a statement before
//! the change is confirmed. Proxy must still map that statement under the changed setting, as
//! PostgreSQL will run it, rather than under the setting it last confirmed.
//!
//! These tests turn mapping back on with `SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = false` and
//! send an INSERT into an encrypted column in the same write. If Proxy decided how to handle the
//! INSERT with mapping still disabled, it would forward the plaintext, and PostgreSQL's EQL domain
//! would reject it.

#[cfg(test)]
mod tests {
    use crate::common::{connect_for_test, get_database_port, random_id, trace, PROXY};
    use crate::support::raw_protocol::{RawConnection, Reply};

    const DISABLE_MAPPING: &str = "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true";
    const ENABLE_MAPPING: &str = "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = false";
    /// Proxy forwards each message to PostgreSQL as it reads it, and handles whichever of the
    /// client and PostgreSQL has something to read first. Without this, PostgreSQL could confirm
    /// the SET before Proxy reads the INSERT, and the test would pass whatever Proxy does with an
    /// unconfirmed setting. PostgreSQL sleeps in this query while Proxy reads the rest of what the
    /// client sent, so the SET is still unconfirmed when the INSERT reaches Proxy, unless Proxy
    /// itself waits for the SET's reply before reading on. This is a margin of time and not a
    /// guarantee.
    const BLOCKS_IN_POSTGRESQL: &str = "SELECT pg_sleep(0.5)";

    fn errors(replies: &[Reply]) -> Vec<&Reply> {
        replies
            .iter()
            .filter(|reply| matches!(reply, Reply::Error { .. }))
            .collect()
    }

    /// A value that is not valid JSON, so PostgreSQL's EQL domain rejects it with
    /// `22P02 invalid input syntax for type json` if Proxy forwards it unencrypted
    fn plaintext(id: i64) -> String {
        format!("unconfirmed setting plaintext {id}")
    }

    /// Creates a table of its own for the test, so no other test's `TRUNCATE encrypted` can remove
    /// the row it reads back
    async fn create_encrypted_table(prefix: &str) -> String {
        let table = format!("{prefix}_{}", random_id());
        connect_for_test(*PROXY)
            .await
            .batch_execute(&format!(
                "CREATE TABLE {table} (id bigint PRIMARY KEY, secret eql_v3_text_search)"
            ))
            .await
            .unwrap();
        table
    }

    /// Confirms mapping is disabled on `connection`: PostgreSQL has answered the SET
    async fn disable_mapping(connection: &mut RawConnection) {
        let replies = connection.query(DISABLE_MAPPING).round_trip(1).await;
        assert_eq!(
            replies,
            vec![
                Reply::CommandComplete("SET".to_owned()),
                Reply::ReadyForQuery
            ],
            "mapping is disabled and PostgreSQL confirmed it"
        );
    }

    /// Reads `secret` for `id` back through Proxy on a new connection, with mapping on
    async fn decrypted(table: &str, id: i64) -> Vec<String> {
        connect_for_test(*PROXY)
            .await
            .query(&format!("SELECT secret FROM {table} WHERE id = $1"), &[&id])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// Reads `secret` for `id` from PostgreSQL directly, and asserts it is an EQL ciphertext
    async fn assert_ciphertext_at_rest(table: &str, id: i64, plaintext: &str) {
        let postgres = connect_for_test(get_database_port()).await;
        let sql = format!("SELECT secret::text FROM {table} WHERE id = $1");
        let stored: String = postgres.query_one(&sql, &[&id]).await.unwrap().get(0);

        assert!(
            !stored.contains(plaintext),
            "plaintext reached PostgreSQL: {stored}"
        );
        let payload: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert!(
            payload.get("c").is_some(),
            "PostgreSQL stored no ciphertext: {payload}"
        );
    }

    #[tokio::test]
    async fn extended_insert_pipelined_after_enabling_mapping_is_encrypted() {
        trace();
        let table = create_encrypted_table("unconfirmed_mapping_extended").await;
        let mut connection = RawConnection::connect(*PROXY).await;
        disable_mapping(&mut connection).await;

        let id = random_id();
        let plaintext = plaintext(id);
        let replies = connection
            // PostgreSQL sleeps here while Proxy reads everything below
            .query(BLOCKS_IN_POSTGRESQL)
            // Unconfirmed when Proxy reads the INSERT, unless Proxy waits for its reply
            .query(ENABLE_MAPPING)
            .parse(
                "",
                &format!("INSERT INTO {table} (id, secret) VALUES ($1, $2)"),
            )
            .bind("", "", &[&id.to_string(), &plaintext])
            .execute("")
            .sync()
            .round_trip(3)
            .await;

        assert!(
            errors(&replies).is_empty(),
            "PostgreSQL runs the INSERT with mapping enabled, so Proxy must encrypt its value: {replies:?}"
        );
        assert!(
            replies.contains(&Reply::CommandComplete("SET".to_owned())),
            "the SET succeeds: {replies:?}"
        );
        assert!(
            replies.contains(&Reply::BindComplete),
            "the Bind succeeds: {replies:?}"
        );
        assert!(
            replies.contains(&Reply::CommandComplete("INSERT 0 1".to_owned())),
            "the INSERT succeeds: {replies:?}"
        );
        assert_eq!(
            decrypted(&table, id).await,
            vec![plaintext.clone()],
            "the value was encrypted on the way in and decrypts on the way out"
        );
        assert_ciphertext_at_rest(&table, id, &plaintext).await;
    }

    #[tokio::test]
    async fn simple_insert_pipelined_after_enabling_mapping_is_encrypted() {
        trace();
        let table = create_encrypted_table("unconfirmed_mapping_simple").await;
        let mut connection = RawConnection::connect(*PROXY).await;
        disable_mapping(&mut connection).await;

        let id = random_id();
        let plaintext = plaintext(id);
        // Separate Query messages: Proxy refuses a single Query string that both changes a setting
        // and runs a statement that depends on it
        let replies = connection
            // PostgreSQL sleeps here while Proxy reads everything below
            .query(BLOCKS_IN_POSTGRESQL)
            // Unconfirmed when Proxy reads the INSERT, unless Proxy waits for its reply
            .query(ENABLE_MAPPING)
            .query(&format!(
                "INSERT INTO {table} (id, secret) VALUES ({id}, '{plaintext}')"
            ))
            .round_trip(3)
            .await;

        assert!(
            errors(&replies).is_empty(),
            "PostgreSQL runs the INSERT with mapping enabled, so Proxy must encrypt its value: {replies:?}"
        );
        assert!(
            replies.contains(&Reply::CommandComplete("SET".to_owned())),
            "the SET succeeds: {replies:?}"
        );
        assert!(
            replies.contains(&Reply::CommandComplete("INSERT 0 1".to_owned())),
            "the INSERT succeeds: {replies:?}"
        );
        assert_eq!(
            decrypted(&table, id).await,
            vec![plaintext.clone()],
            "the value was encrypted on the way in and decrypts on the way out"
        );
        assert_ciphertext_at_rest(&table, id, &plaintext).await;
    }
}

/// IMPORTANT
///
/// These tests assume that `CS_DEFAULT_KEYSET_ID` has not been set
///
/// The mise integration task splits the `multitenant` tests so that the config can be changed
///
/// Proxy applies a change of keyset only once PostgreSQL confirms it, but PostgreSQL runs every
/// later statement under the change. A client that sends an encrypted INSERT before the change is
/// confirmed must still have its value encrypted under the new keyset.
#[cfg(test)]
mod tests {
    use crate::common::{connect_for_test, get_database_port, random_id, trace, PROXY};
    use crate::support::raw_protocol::{RawConnection, Reply};
    use cipherstash_client::eql::EqlCiphertextV3;
    use serde_json::Value;
    use uuid::Uuid;

    /// Proxy forwards each message to PostgreSQL as it reads it. PostgreSQL sleeps in this query
    /// while Proxy reads the rest of what the client sent, so the SET is still unconfirmed when
    /// the INSERT reaches Proxy, unless Proxy itself waits for the SET's reply before reading on.
    /// This is a margin of time and not a guarantee.
    const BLOCKS_IN_POSTGRESQL: &str = "SELECT pg_sleep(0.5)";

    fn keyset(var: &str) -> Uuid {
        std::env::var(var)
            .map(|s| Uuid::parse_str(&s).unwrap())
            .unwrap()
    }

    fn set_keyset(keyset: Uuid) -> String {
        format!("SET CIPHERSTASH.KEYSET_ID = '{keyset}'")
    }

    #[tokio::test]
    async fn insert_pipelined_after_changing_keyset_uses_the_new_keyset() {
        trace();
        let keyset_a = keyset("CS_TENANT_KEYSET_ID_1");
        let keyset_b = keyset("CS_TENANT_KEYSET_ID_2");
        assert_ne!(keyset_a, keyset_b, "the test needs two different keysets");

        // A table of its own, so no other test's `TRUNCATE encrypted` can remove the row
        let table = format!("unconfirmed_keyset_{}", random_id());
        let setup = connect_for_test(*PROXY).await;
        setup.batch_execute(&set_keyset(keyset_a)).await.unwrap();
        setup
            .batch_execute(&format!(
                "CREATE TABLE {table} (id bigint PRIMARY KEY, secret eql_v3_text_search)"
            ))
            .await
            .unwrap();

        let mut connection = RawConnection::connect(*PROXY).await;
        let replies = connection.query(&set_keyset(keyset_a)).round_trip(1).await;
        assert_eq!(
            replies,
            vec![
                Reply::CommandComplete("SET".to_owned()),
                Reply::ReadyForQuery
            ],
            "keyset A is selected and PostgreSQL confirmed it"
        );

        let id = random_id();
        let plaintext = format!("unconfirmed keyset plaintext {id}");
        let replies = connection
            // PostgreSQL sleeps here while Proxy reads everything below
            .query(BLOCKS_IN_POSTGRESQL)
            // Unconfirmed when Proxy reads the INSERT, unless Proxy waits for its reply
            .query(&set_keyset(keyset_b))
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
            !replies
                .iter()
                .any(|reply| matches!(reply, Reply::Error { .. })),
            "the SET and the INSERT succeed: {replies:?}"
        );
        assert!(
            replies.contains(&Reply::CommandComplete("INSERT 0 1".to_owned())),
            "the INSERT succeeds: {replies:?}"
        );

        // The stored ciphertext names the keyset it was encrypted under
        let stored = connect_for_test(get_database_port())
            .await
            .query_one(
                &format!("SELECT secret::jsonb FROM {table} WHERE id = $1"),
                &[&id],
            )
            .await
            .unwrap()
            .get::<_, Value>(0);
        assert!(
            !stored.to_string().contains(&plaintext),
            "plaintext reached PostgreSQL: {stored}"
        );
        let keyset_id = match serde_json::from_value(stored.clone()).unwrap() {
            EqlCiphertextV3::Encrypted(payload) => payload.ciphertext.keyset_id,
            EqlCiphertextV3::SteVec(_) => panic!("expected a scalar ciphertext, got {stored}"),
        };
        assert_eq!(
            keyset_id,
            Some(keyset_b),
            "PostgreSQL ran the INSERT after the SET, so Proxy must encrypt under keyset B, not A ({keyset_a}): {stored}"
        );

        // A new connection with keyset B confirmed decrypts the value
        let reader = connect_for_test(*PROXY).await;
        reader.batch_execute(&set_keyset(keyset_b)).await.unwrap();
        let rows = reader
            .query(&format!("SELECT secret FROM {table} WHERE id = $1"), &[&id])
            .await
            .unwrap_or_else(|error| panic!("keyset B could not decrypt the value: {error:?}"));
        let decrypted: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(decrypted, vec![plaintext]);
    }
}

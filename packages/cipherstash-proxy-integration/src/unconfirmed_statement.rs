//! A client can send a batch before PostgreSQL has answered the one before it. If the earlier
//! batch changed a prepared statement and then fails, PostgreSQL skips the change and keeps the
//! statement it replaced. Proxy refuses a later message that uses that statement rather than
//! guess which one PostgreSQL will run.

#[cfg(test)]
mod tests {
    use crate::common::{clear_with_client, connect_for_test, random_id, trace, PROXY};
    use crate::support::raw_protocol::{RawConnection, Reply};

    const INSERT: &str = "INSERT INTO encrypted (id, encrypted_text) VALUES ($1, $2)";
    const SELECT: &str = "SELECT encrypted_text FROM encrypted WHERE id = $1";
    /// Proxy forwards this as written and PostgreSQL fails it, so PostgreSQL rather than Proxy
    /// skips the rest of its batch
    const FAILS_IN_POSTGRESQL: &str = "SELECT 1/0";
    /// Proxy forwards each message to PostgreSQL as it reads it, and handles whichever of the
    /// client and PostgreSQL has something to read first. Without this, PostgreSQL could fail the
    /// first batch before Proxy reads the second, and Proxy would then rightly let the second
    /// through. PostgreSQL sleeps in this statement's Execute while Proxy reads the rest of what
    /// the client sent, so the second batch reaches Proxy while the first is still unanswered.
    /// This is a margin of time and not a guarantee.
    const BLOCKS_IN_POSTGRESQL: &str = "SELECT pg_sleep(0.5)";

    fn errors(replies: &[Reply]) -> Vec<(String, String)> {
        replies
            .iter()
            .filter_map(|reply| match reply {
                Reply::Error { code, message } => Some((code.clone(), message.clone())),
                _ => None,
            })
            .collect()
    }

    async fn stored_text(id: i64) -> Vec<String> {
        let client = connect_for_test(*PROXY).await;
        client
            .query(SELECT, &[&id])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    #[tokio::test]
    async fn bind_after_a_failed_batch_skipped_a_reparse_is_refused() {
        trace();
        clear_with_client(&connect_for_test(*PROXY).await).await;
        let mut connection = RawConnection::connect(*PROXY).await;
        let replies = connection.parse("s1", INSERT).sync().round_trip(1).await;
        assert_eq!(
            replies,
            vec![Reply::ParseComplete, Reply::ReadyForQuery],
            "s1 is prepared as the encrypted INSERT"
        );

        let id = random_id();
        let id_text = id.to_string();
        let replies = connection
            // PostgreSQL sleeps here while Proxy reads everything below
            .parse("sleeping", BLOCKS_IN_POSTGRESQL)
            .bind("", "sleeping", &[])
            .execute("")
            // PostgreSQL then fails this batch before its Close and Parse, and keeps s1 as the
            // INSERT
            .parse("failing", FAILS_IN_POSTGRESQL)
            .bind("", "failing", &[])
            .execute("")
            .close_statement("s1")
            .parse("s1", "SELECT $1::text, $2::text")
            .sync()
            // Sent with the batch above, which PostgreSQL is still sleeping in when Proxy reads
            // this
            .bind("", "s1", &[&id_text, "sent in plaintext"])
            .execute("")
            .sync()
            .round_trip(2)
            .await;

        let errors = errors(&replies);
        assert_eq!(errors.len(), 2, "both batches fail: {replies:?}");
        assert_eq!(
            errors[1].0, "26000",
            "Proxy refuses the Bind with PostgreSQL's code for a missing prepared statement: {replies:?}"
        );
        assert!(
            errors[1]
                .1
                .contains("was changed by an earlier pipelined batch"),
            "the client sees why Proxy refused the Bind: {replies:?}"
        );
        assert!(
            stored_text(id).await.is_empty(),
            "PostgreSQL never ran the INSERT with the value Proxy did not encrypt"
        );

        // Once both batches are answered, Proxy knows s1 is still the INSERT and encrypts for it
        let replies = connection
            .bind("", "s1", &[&id_text, "hello@cipherstash.com"])
            .execute("")
            .sync()
            .round_trip(1)
            .await;
        assert!(
            replies.contains(&Reply::CommandComplete("INSERT 0 1".to_owned())),
            "the INSERT runs once the earlier batch is answered: {replies:?}"
        );
        assert_eq!(
            stored_text(id).await,
            vec!["hello@cipherstash.com".to_owned()],
            "the value was encrypted on the way in and decrypts on the way out"
        );
    }

    #[tokio::test]
    async fn describe_after_a_failed_batch_skipped_a_reparse_is_refused() {
        trace();
        let mut connection = RawConnection::connect(*PROXY).await;
        let replies = connection.parse("s1", INSERT).sync().round_trip(1).await;
        assert_eq!(
            replies,
            vec![Reply::ParseComplete, Reply::ReadyForQuery],
            "s1 is prepared as the encrypted INSERT"
        );

        let replies = connection
            // PostgreSQL sleeps here while Proxy reads everything below
            .parse("sleeping", BLOCKS_IN_POSTGRESQL)
            .bind("", "sleeping", &[])
            .execute("")
            .parse("failing", FAILS_IN_POSTGRESQL)
            .bind("", "failing", &[])
            .execute("")
            .close_statement("s1")
            .parse("s1", "SELECT $1::text, $2::text")
            .sync()
            // Sent with the batch above, which PostgreSQL is still sleeping in when Proxy reads
            // this
            .describe_statement("s1")
            .sync()
            .round_trip(2)
            .await;

        let errors = errors(&replies);
        assert_eq!(errors.len(), 2, "both batches fail: {replies:?}");
        assert_eq!(
            errors[1].0, "26000",
            "Proxy refuses the Describe with PostgreSQL's code for a missing prepared statement: {replies:?}"
        );
        assert!(
            errors[1]
                .1
                .contains("was changed by an earlier pipelined batch"),
            "the client sees why Proxy refused the Describe: {replies:?}"
        );
    }

    #[tokio::test]
    async fn bind_pipelined_after_preparing_a_new_statement_runs() {
        trace();
        clear_with_client(&connect_for_test(*PROXY).await).await;
        let mut connection = RawConnection::connect(*PROXY).await;

        let id = random_id();
        let id_text = id.to_string();
        let replies = connection
            .parse("s2", INSERT)
            .sync()
            // Sent before PostgreSQL answers the Parse: a common pipeline
            .bind("", "s2", &[&id_text, "hello@cipherstash.com"])
            .execute("")
            .sync()
            .round_trip(2)
            .await;

        assert!(
            errors(&replies).is_empty(),
            "if the Parse failed PostgreSQL would have no s2 to bind, so Proxy has nothing to refuse: {replies:?}"
        );
        assert_eq!(
            stored_text(id).await,
            vec!["hello@cipherstash.com".to_owned()],
            "the value was encrypted on the way in and decrypts on the way out"
        );
    }
}

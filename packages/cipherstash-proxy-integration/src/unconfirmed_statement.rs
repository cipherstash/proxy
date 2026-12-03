//! If a batch that changes a prepared statement fails, PostgreSQL skips the change and keeps the
//! statement it replaced. Proxy has already applied the change, so it refuses a later message that
//! uses that statement, until PostgreSQL confirms a later change to it, rather than guess which
//! statement PostgreSQL will run. A batch sent before the failure is reported is refused too.

#[cfg(test)]
mod tests {
    use crate::common::{clear, connect_with_tls, random_id, trace, PROXY};
    use crate::support::raw_protocol::{RawConnection, Reply};

    const INSERT: &str = "INSERT INTO encrypted (id, encrypted_text) VALUES ($1, $2)";
    const SELECT: &str = "SELECT encrypted_text FROM encrypted WHERE id = $1";
    /// Proxy forwards this as written and PostgreSQL fails it, so PostgreSQL rather than Proxy
    /// skips the rest of its batch
    const FAILS_IN_POSTGRESQL: &str = "SELECT 1/0";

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
        let client = connect_with_tls(PROXY).await;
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
        clear().await;
        let mut connection = RawConnection::connect(PROXY).await;
        let replies = connection.parse("s1", INSERT).sync().round_trip(1).await;
        assert_eq!(
            replies,
            vec![Reply::ParseComplete, Reply::ReadyForQuery],
            "s1 is prepared as the encrypted INSERT"
        );

        let id = random_id();
        let id_text = id.to_string();
        let replies = connection
            // PostgreSQL fails this batch before its Close and Parse, and keeps s1 as the INSERT
            .parse("failing", FAILS_IN_POSTGRESQL)
            .bind("", "failing", &[])
            .execute("")
            .close_statement("s1")
            .parse("s1", "SELECT $1::text, $2::text")
            .sync()
            // Sent before PostgreSQL answers the batch above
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
                .contains("may not be the statement PostgreSQL holds"),
            "the client sees why Proxy refused the Bind: {replies:?}"
        );
        assert!(
            stored_text(id).await.is_empty(),
            "PostgreSQL never ran the INSERT with the value Proxy did not encrypt"
        );

        // Proxy keeps no copy of the statement the failed batch would have replaced, so it still
        // refuses s1 once both batches are answered
        let replies = connection
            .bind("", "s1", &[&id_text, "sent in plaintext"])
            .execute("")
            .sync()
            .round_trip(1)
            .await;
        assert_eq!(
            self::errors(&replies)
                .first()
                .map(|(code, _)| code.as_str()),
            Some("26000"),
            "Proxy refuses s1 until it is prepared again: {replies:?}"
        );
        assert!(
            stored_text(id).await.is_empty(),
            "PostgreSQL never ran the INSERT with the value Proxy did not encrypt"
        );

        // Once PostgreSQL confirms s1 is prepared again, Proxy encrypts for it
        let replies = connection
            .close_statement("s1")
            .parse("s1", INSERT)
            .bind("", "s1", &[&id_text, "hello@cipherstash.com"])
            .execute("")
            .sync()
            .round_trip(1)
            .await;
        assert!(
            replies.contains(&Reply::CommandComplete("INSERT 0 1".to_owned())),
            "the INSERT runs once s1 is prepared again: {replies:?}"
        );
        assert_eq!(
            stored_text(id).await,
            vec!["hello@cipherstash.com".to_owned()],
            "the value was encrypted on the way in and decrypts on the way out"
        );
    }

    #[tokio::test]
    async fn bind_after_a_failed_batch_skipped_a_reparse_is_refused_until_prepared_again() {
        trace();
        clear().await;
        let mut connection = RawConnection::connect(PROXY).await;
        let replies = connection.parse("s1", INSERT).sync().round_trip(1).await;
        assert_eq!(
            replies,
            vec![Reply::ParseComplete, Reply::ReadyForQuery],
            "s1 is prepared as the encrypted INSERT"
        );
        let replies = connection
            // PostgreSQL fails this batch before its Close and Parse, and keeps s1 as the INSERT
            .parse("failing", FAILS_IN_POSTGRESQL)
            .bind("", "failing", &[])
            .execute("")
            .close_statement("s1")
            .parse("s1", "SELECT $1::text, $2::text")
            .sync()
            .round_trip(1)
            .await;
        assert_eq!(errors(&replies).len(), 1, "the batch fails: {replies:?}");

        // Sent after the failure is reported, without pipelining
        let id = random_id();
        let id_text = id.to_string();
        let replies = connection
            .bind("", "s1", &[&id_text, "sent in plaintext"])
            .execute("")
            .sync()
            .round_trip(1)
            .await;
        let errors = errors(&replies);
        assert_eq!(
            errors.first().map(|(code, _)| code.as_str()),
            Some("26000"),
            "Proxy refuses the Bind with the code drivers re-prepare on: {replies:?}"
        );
        assert!(
            stored_text(id).await.is_empty(),
            "PostgreSQL never ran the INSERT with the value Proxy did not encrypt"
        );

        // Once PostgreSQL confirms s1 is prepared again, Proxy encrypts for it
        let replies = connection
            .close_statement("s1")
            .parse("s1", INSERT)
            .bind("", "s1", &[&id_text, "hello@cipherstash.com"])
            .execute("")
            .sync()
            .round_trip(1)
            .await;
        assert!(
            replies.contains(&Reply::CommandComplete("INSERT 0 1".to_owned())),
            "the INSERT runs once s1 is prepared again: {replies:?}"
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
        let mut connection = RawConnection::connect(PROXY).await;
        let replies = connection.parse("s1", INSERT).sync().round_trip(1).await;
        assert_eq!(
            replies,
            vec![Reply::ParseComplete, Reply::ReadyForQuery],
            "s1 is prepared as the encrypted INSERT"
        );

        let replies = connection
            .parse("failing", FAILS_IN_POSTGRESQL)
            .bind("", "failing", &[])
            .execute("")
            .close_statement("s1")
            .parse("s1", "SELECT $1::text, $2::text")
            .sync()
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
                .contains("may not be the statement PostgreSQL holds"),
            "the client sees why Proxy refused the Describe: {replies:?}"
        );
    }

    #[tokio::test]
    async fn bind_pipelined_after_preparing_a_new_statement_runs() {
        trace();
        clear().await;
        let mut connection = RawConnection::connect(PROXY).await;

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

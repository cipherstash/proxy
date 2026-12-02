mod backend;
mod frontend;
#[cfg(test)]
mod settings_rollback_tests;

use super::Context;
use crate::{error::Error, proxy::EncryptionService};
use backend::Backend;
use frontend::Frontend;
use pg_proto::{
    BackendMessage, BackendMiddlewareOutput, FrontendMessage, FrontendMiddlewareOutput,
    IntermediaryMiddleware, IntermediaryMiddlewareFactory, OperationId,
};

pub struct CipherStashMiddleware<S: EncryptionService + Clone> {
    frontend: Frontend<S>,
    backend: Backend<S>,
}

#[derive(Clone)]
pub struct CipherStashMiddlewareFactory<S: EncryptionService + Clone>(pub Context<S>);

impl<S, ServerContext, ClientContext> IntermediaryMiddlewareFactory<ServerContext, ClientContext>
    for CipherStashMiddlewareFactory<S>
where
    S: EncryptionService + Clone,
    ServerContext: Sync,
    ClientContext: Sync,
{
    type Handler = CipherStashMiddleware<S>;
    fn create(&self, _: &ServerContext, _: &ClientContext) -> Self::Handler {
        CipherStashMiddleware::new(self.0.clone())
    }
}

impl<S: EncryptionService + Clone> CipherStashMiddleware<S> {
    pub fn new(context: Context<S>) -> Self {
        Self {
            frontend: Frontend::new(context.clone()),
            backend: Backend::new(context),
        }
    }

    async fn intercept_frontend(
        &mut self,
        operation: super::OperationId,
        message: FrontendMessage,
    ) -> Result<FrontendMiddlewareOutput, Error> {
        let query = matches!(message, FrontendMessage::Query(_));
        let output = self.frontend.intercept(operation, message).await?;
        if query
            && matches!(
                output,
                FrontendMiddlewareOutput::Forward(FrontendMessage::Query(_))
                    | FrontendMiddlewareOutput::ForwardThenFlush(FrontendMessage::Query(_))
            )
        {
            self.backend.query_forwarded(operation);
        }
        Ok(output)
    }
}

impl<S, ServerContext, ClientContext> IntermediaryMiddleware<(), ServerContext, ClientContext>
    for CipherStashMiddleware<S>
where
    S: EncryptionService + Clone,
    ServerContext: Sync,
    ClientContext: Sync,
{
    type Error = Error;

    async fn frontend_operation(
        &mut self,
        _: &ServerContext,
        _: &ClientContext,
        _: &mut (),
        operation: OperationId,
        message: FrontendMessage,
    ) -> Result<FrontendMiddlewareOutput, Error> {
        self.intercept_frontend(operation.into(), message).await
    }

    async fn backend_operation(
        &mut self,
        _: &ServerContext,
        _: &ClientContext,
        _: &mut (),
        operation: Option<OperationId>,
        message: BackendMessage,
    ) -> Result<BackendMiddlewareOutput, Error> {
        self.backend
            .intercept(operation.map(Into::into), message)
            .await
    }
}

/// Connection protocol state must stay bounded however long a client connection lives.
///
/// Each test drives the frontend and backend middleware with the messages a client and
/// PostgreSQL exchange for one pattern, many times over on one connection.
#[cfg(test)]
mod tests {
    use super::CipherStashMiddleware;
    use crate::{
        config::TandemConfig,
        error::Error,
        postgresql::{
            context::{ProtocolStateSizes, Statement},
            test_operation_id, Column, Context, KeysetIdentifier, OperationId,
        },
        proxy::{schema::committed_store_from_ddl, EncryptConfig, EncryptionService},
    };
    use bytes::Bytes;
    use eql_mapper::Schema;
    use pg_proto::{
        BackendMessage, BackendMiddlewareOutput, Bind, Close, Describe, DescribeTarget, Execute,
        FrontendMessage, FrontendMiddlewareOutput, Parse, TransactionStatus,
    };
    use std::sync::Arc;
    use tokio::sync::mpsc;

    const ITERATIONS: usize = 200;

    mod connection_model;

    #[derive(Clone)]
    struct TestService;

    #[async_trait::async_trait]
    impl EncryptionService for TestService {
        async fn encrypt(
            &self,
            _keyset_id: Option<KeysetIdentifier>,
            _plaintexts: Vec<Option<cipherstash_client::encryption::Plaintext>>,
            _columns: &[Option<Column>],
        ) -> Result<Vec<Option<crate::EqlOutput>>, Error> {
            Ok(vec![])
        }

        async fn decrypt(
            &self,
            _keyset_id: Option<KeysetIdentifier>,
            _ciphertexts: Vec<Option<crate::EqlCiphertext>>,
        ) -> Result<Vec<Option<cipherstash_client::encryption::Plaintext>>, Error> {
            Ok(vec![])
        }

        async fn decrypt_inbound_eql(
            &self,
            _keyset_id: Option<KeysetIdentifier>,
            _ciphertexts: Vec<Option<crate::EqlCiphertext>>,
        ) -> Result<Vec<Option<cipherstash_client::encryption::Plaintext>>, Error> {
            Ok(vec![])
        }
    }

    struct Connection {
        middleware: CipherStashMiddleware<TestService>,
        context: Context<TestService>,
        /// SQL the tests prepare: it reads an encrypted column when the schema has one
        select: &'static str,
        /// Whether the statements the tests prepare are stored as encrypted statements
        encrypted: bool,
    }

    /// The `encrypted` table from the integration test schema
    fn encrypted_table_ddl() -> &'static str {
        const SCHEMA: &str = include_str!("../../../../../tests/sql/schema.sql");
        let start = SCHEMA.find("CREATE TABLE encrypted (").unwrap();
        let end = start + SCHEMA[start..].find(");").unwrap() + 2;
        &SCHEMA[start..end]
    }

    impl Connection {
        /// A connection with no encrypt config, so every statement is passthrough
        fn new() -> Self {
            Self::with_config(TandemConfig::for_testing())
        }

        fn with_config(config: TandemConfig) -> Self {
            let (reload_sender, _) = mpsc::unbounded_channel();
            let context = Context::new(
                1,
                Arc::new(config),
                Arc::new(EncryptConfig::default()),
                Arc::new(Schema::new("public")),
                Arc::new(rustls::RootCertStore::empty()),
                TestService,
                reload_sender,
            );
            Self::with_context(context, "select 1", false)
        }

        /// A connection whose schema has the integration tests' `encrypted` table, so the
        /// statements the tests prepare are stored as encrypted statements
        fn encrypted() -> Self {
            let (reload_sender, _) = mpsc::unbounded_channel();
            let context = Context::new_with_schema_store(
                1,
                Arc::new(TandemConfig::for_testing()),
                committed_store_from_ddl(encrypted_table_ddl()),
                Arc::new(rustls::RootCertStore::empty()),
                TestService,
                reload_sender,
            );
            Self::with_context(context, "SELECT encrypted_text FROM encrypted", true)
        }

        fn with_context(
            context: Context<TestService>,
            select: &'static str,
            encrypted: bool,
        ) -> Self {
            Self {
                middleware: CipherStashMiddleware::new(context.clone()),
                context,
                select,
                encrypted,
            }
        }

        /// Whether the connection still holds the named statement. An encrypted connection
        /// must also still hold its Statement, or the next Bind would skip encryption.
        fn holds_statement(&self, name: &'static [u8]) -> bool {
            let name = Bytes::from_static(name);
            let held = self
                .context
                .test_statement_metrics_scope(&name)
                .unwrap()
                .is_some();
            if self.encrypted {
                assert_eq!(self.context.get_statement(&name).unwrap().is_some(), held);
            }
            held
        }

        /// Client sends a message; returns the operation pg-proto assigns it
        async fn client(&mut self, message: FrontendMessage) -> OperationId {
            self.client_output(message).await.0
        }

        /// Client sends a message; returns its operation and what Proxy sends PostgreSQL
        async fn client_output(
            &mut self,
            message: FrontendMessage,
        ) -> (OperationId, FrontendMiddlewareOutput) {
            let operation = test_operation_id();
            let output = self
                .middleware
                .intercept_frontend(operation, message)
                .await
                .unwrap();
            (operation, output)
        }

        /// PostgreSQL responds to an operation; returns what Proxy sends the client
        async fn server(
            &mut self,
            operation: OperationId,
            message: BackendMessage,
        ) -> BackendMiddlewareOutput {
            self.middleware
                .backend
                .intercept(Some(operation), message)
                .await
                .unwrap()
        }

        async fn parse(&mut self, statement: &'static [u8]) -> OperationId {
            self.client(FrontendMessage::Parse(Parse {
                statement: Bytes::from_static(statement),
                query: Bytes::from_static(self.select.as_bytes()),
                parameter_types: vec![],
            }))
            .await
        }

        async fn parse_named(&mut self, statement: String) -> OperationId {
            self.client(FrontendMessage::Parse(Parse {
                statement: Bytes::from(statement),
                query: Bytes::from_static(self.select.as_bytes()),
                parameter_types: vec![],
            }))
            .await
        }

        async fn parse_sql(&mut self, statement: &'static [u8], sql: String) -> OperationId {
            self.client(FrontendMessage::Parse(Parse {
                statement: Bytes::from_static(statement),
                query: Bytes::from(sql),
                parameter_types: vec![],
            }))
            .await
        }

        /// Parse, Bind, Execute and Sync `sql` as the unnamed statement, with PostgreSQL's
        /// responses
        async fn extended(&mut self, sql: String, tag: &'static [u8]) {
            let parse = self.parse_sql(b"", sql).await;
            let bind = self.bind(Bytes::new(), Bytes::new()).await;
            let execute = self.execute(Bytes::new()).await;
            let sync = self.client(FrontendMessage::Sync).await;
            self.server(parse, BackendMessage::ParseComplete).await;
            self.server(bind, BackendMessage::BindComplete).await;
            self.server(execute, command_complete(tag)).await;
            self.server(sync, ready(TransactionStatus::Idle)).await;
        }

        async fn bind(&mut self, statement: Bytes, portal: Bytes) -> OperationId {
            self.client(bind_message(statement, portal)).await
        }

        async fn execute(&mut self, portal: Bytes) -> OperationId {
            self.client(FrontendMessage::Execute(Execute {
                portal,
                max_rows: 0,
            }))
            .await
        }

        async fn query(&mut self, sql: &str) -> OperationId {
            self.client(FrontendMessage::Query(Bytes::from(sql.to_owned())))
                .await
        }

        fn sizes(&self) -> ProtocolStateSizes {
            self.context
                .protocol_state_sizes(self.middleware.backend.pending_query_count())
        }
    }

    fn command_complete(tag: &'static [u8]) -> BackendMessage {
        BackendMessage::CommandComplete(Bytes::from_static(tag))
    }

    fn ready(status: TransactionStatus) -> BackendMessage {
        BackendMessage::ReadyForQuery(status)
    }

    fn error() -> BackendMessage {
        BackendMessage::ErrorResponse(crate::postgresql::diagnostics::invalid_sql_statement(
            "error".to_owned(),
        ))
    }

    /// Runs a harness test against a passthrough connection and against one whose statements
    /// read an encrypted column
    macro_rules! both_configs {
        (async fn $name:ident($connect:ident) $body:block) => {
            mod $name {
                use super::*;

                async fn run($connect: fn() -> Connection) $body

                #[tokio::test]
                async fn plaintext() {
                    run(Connection::new).await
                }

                #[tokio::test]
                async fn encrypted() {
                    run(Connection::encrypted).await
                }
            }
        };
    }

    #[tokio::test]
    async fn encrypted_connection_stores_the_statements_it_prepares() {
        let mut connection = Connection::encrypted();
        prepare(&mut connection, &["a1"]).await;
        let a1 = Bytes::from_static(b"a1");
        assert!(connection.context.get_statement(&a1).unwrap().is_some());

        let mut connection = Connection::new();
        prepare(&mut connection, &["a1"]).await;
        assert!(connection.context.get_statement(&a1).unwrap().is_none());
    }

    both_configs! {
        async fn prepare_and_describe_without_execute_retains_nothing(connect) {
            let mut connection = connect();
            for _ in 0..ITERATIONS {
                let parse = connection.parse(b"").await;
                let describe = connection
                    .client(FrontendMessage::Describe(Describe {
                        target: DescribeTarget::Statement,
                        name: Bytes::new(),
                    }))
                    .await;
                let sync = connection.client(FrontendMessage::Sync).await;

                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection.server(describe, BackendMessage::NoData).await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;
            }
            // Only the unnamed statement's own state remains
            assert!(connection.sizes().statement_metrics <= 1);
            assert_eq!(connection.sizes().operations, 0);
        }
    }

    both_configs! {
        async fn executing_a_prepared_statement_retains_nothing(connect) {
            let mut connection = connect();
            let parse = connection.parse(b"S_1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            let prepared = connection.sizes();

            for _ in 0..ITERATIONS {
                let bind = connection
                    .bind(Bytes::from_static(b"S_1"), Bytes::new())
                    .await;
                let execute = connection.execute(Bytes::new()).await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection.server(bind, BackendMessage::BindComplete).await;
                connection
                    .server(execute, command_complete(b"SELECT 1"))
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;
            }
            // Only the prepared statement's own state remains
            assert_eq!(connection.sizes(), prepared);
        }
    }

    both_configs! {
        async fn pipelined_batch_failing_part_way_retains_nothing(connect) {
            let mut connection = connect();
            for _ in 0..ITERATIONS {
                let mut operations = vec![];
                for _ in 0..2 {
                    let parse = connection.parse(b"").await;
                    let bind = connection.bind(Bytes::new(), Bytes::new()).await;
                    let execute = connection.execute(Bytes::new()).await;
                    operations.push((parse, bind, execute));
                }
                let sync = connection.client(FrontendMessage::Sync).await;

                // The first Execute fails; PostgreSQL skips the rest until Sync
                let (parse, bind, execute) = operations[0];
                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection.server(bind, BackendMessage::BindComplete).await;
                connection.server(execute, error()).await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;
            }
            let sizes = connection.sizes();
            assert_eq!(sizes.operations, 0);
            assert_eq!(sizes.portals, 0);
            assert_eq!(sizes.portal_operations, 0);
            assert!(sizes.statement_metrics <= 1);
        }
    }

    both_configs! {
        async fn unique_named_portals_retain_nothing(connect) {
            let mut connection = connect();
            let parse = connection.parse(b"S_1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::InTransaction))
                .await;

            for i in 0..ITERATIONS {
                let portal = Bytes::from(format!("C_{i}"));
                let bind = connection
                    .bind(Bytes::from_static(b"S_1"), portal.clone())
                    .await;
                let execute = connection.execute(portal.clone()).await;
                let close = connection
                    .client(FrontendMessage::Close(Close {
                        target: DescribeTarget::Portal,
                        name: portal,
                    }))
                    .await;
                let sync = connection.client(FrontendMessage::Sync).await;

                connection.server(bind, BackendMessage::BindComplete).await;
                connection
                    .server(execute, command_complete(b"SELECT 1"))
                    .await;
                connection
                    .server(close, BackendMessage::CloseComplete)
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::InTransaction))
                    .await;
            }
            let sizes = connection.sizes();
            assert_eq!(sizes.operations, 0);
            assert_eq!(sizes.portals, 0);
            assert_eq!(sizes.portal_operations, 0);
        }
    }

    both_configs! {
        async fn sql_deallocate_retains_nothing(connect) {
            let mut connection = connect();
            for i in 0..ITERATIONS {
                let name = format!("_pg3_{i}");
                let parse = connection.parse_named(name.clone()).await;
                let bind = connection
                    .bind(Bytes::from(name.clone()), Bytes::new())
                    .await;
                let execute = connection.execute(Bytes::new()).await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection.server(bind, BackendMessage::BindComplete).await;
                connection
                    .server(execute, command_complete(b"SELECT 1"))
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;

                let query = connection.query(&format!("DEALLOCATE {name}")).await;
                connection
                    .server(query, command_complete(b"DEALLOCATE"))
                    .await;
                connection
                    .server(query, ready(TransactionStatus::Idle))
                    .await;
            }
            assert_eq!(connection.sizes(), ProtocolStateSizes::default());
        }
    }

    both_configs! {
        async fn sql_deallocate_all_and_discard_all_retain_nothing(connect) {
            for (sql, tag) in [
                ("DEALLOCATE ALL", &b"DEALLOCATE ALL"[..]),
                ("DISCARD ALL", &b"DISCARD ALL"[..]),
            ] {
                let mut connection = connect();
                for i in 0..ITERATIONS {
                    let parse = connection.parse_named(format!("a{i}")).await;
                    let sync = connection.client(FrontendMessage::Sync).await;
                    connection
                        .server(parse, BackendMessage::ParseComplete)
                        .await;
                    connection
                        .server(sync, ready(TransactionStatus::Idle))
                        .await;
                }

                let query = connection.query(sql).await;
                connection
                    .server(
                        query,
                        BackendMessage::CommandComplete(Bytes::from_static(tag)),
                    )
                    .await;
                connection
                    .server(query, ready(TransactionStatus::Idle))
                    .await;

                assert_eq!(connection.sizes(), ProtocolStateSizes::default(), "{sql}");
            }
        }
    }

    both_configs! {
        async fn closed_statements_and_portals_retain_nothing(connect) {
            let mut connection = connect();
            for i in 0..ITERATIONS {
                let name = Bytes::from(format!("s{i}"));
                let portal = Bytes::from(format!("p{i}"));
                let parse = connection.parse_named(format!("s{i}")).await;
                let bind = connection.bind(name.clone(), portal.clone()).await;
                let close_portal = connection
                    .client(FrontendMessage::Close(Close {
                        target: DescribeTarget::Portal,
                        name: portal,
                    }))
                    .await;
                let close_statement = connection
                    .client(FrontendMessage::Close(Close {
                        target: DescribeTarget::Statement,
                        name,
                    }))
                    .await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection.server(bind, BackendMessage::BindComplete).await;
                connection
                    .server(close_portal, BackendMessage::CloseComplete)
                    .await;
                connection
                    .server(close_statement, BackendMessage::CloseComplete)
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;
            }
            assert_eq!(connection.sizes(), ProtocolStateSizes::default());
        }
    }

    /// Parse and Sync each named statement, with PostgreSQL's responses
    async fn prepare(connection: &mut Connection, names: &[&str]) {
        for name in names {
            let parse = connection.parse_named((*name).to_owned()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
        }
    }

    fn statement_names(connection: &Connection) -> Vec<String> {
        let mut names = connection.context.statement_operation_names();
        names.sort();
        names
    }

    both_configs! {
        async fn multi_statement_query_deallocates_each_statement(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1", "a2", "a3"]).await;

            let query = connection.query("DEALLOCATE a1; DEALLOCATE a2").await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert_eq!(statement_names(&connection), vec!["a3"]);
            assert_eq!(connection.sizes().operations, 0);
        }
    }

    both_configs! {
        async fn simple_query_releases_the_unnamed_statement(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["", "a1"]).await;
            let select = connection.select;

            // PostgreSQL runs a simple Query in the unnamed statement, dropping the client's
            let query = connection.query(select).await;
            assert_eq!(connection.sizes().pending_queries, 1);
            connection
                .server(query, command_complete(b"SELECT 1"))
                .await;
            assert_eq!(connection.sizes().pending_queries, 0);
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert!(!connection.holds_statement(b""));
            assert_eq!(statement_names(&connection), vec!["a1"]);
        }
    }

    both_configs! {
        async fn earlier_pipelined_failure_does_not_restore_the_unnamed_statement_a_query_released(connect) {
            let mut connection = connect();
            prepare(&mut connection, &[""]).await;
            let select = connection.select;

            let failed = connection.parse_named("a1".to_owned()).await;
            // PostgreSQL skips this Parse after the failure, so it never answers it
            connection.parse(b"").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            let query = connection.query(select).await;
            connection.server(failed, error()).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            connection
                .server(query, command_complete(b"SELECT 1"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert!(!connection.holds_statement(b""));
            assert!(statement_names(&connection).is_empty());
        }
    }

    both_configs! {
        async fn reparse_pipelined_after_deallocate_finishes_the_old_metrics(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            assert_eq!(connection.sizes().statement_metrics, 1);

            let query = connection.query("DEALLOCATE a1").await;
            let parse = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            // Only the metrics of the statement prepared again remain
            assert_eq!(statement_names(&connection), vec!["a1"]);
            assert_eq!(connection.sizes().statement_metrics, 1);
        }
    }

    both_configs! {
        async fn skipped_close_after_deallocate_all_does_not_restore_the_statement(connect) {
            let mut connection = connect();
            let deallocate = connection
                .parse_sql(b"deallocate", "DEALLOCATE ALL".to_owned())
                .await;
            let parse = connection.parse(b"a1").await;
            let bind = connection
                .bind(Bytes::from_static(b"deallocate"), Bytes::new())
                .await;
            let execute = connection.execute(Bytes::new()).await;
            let failed = connection.execute(Bytes::new()).await;
            // PostgreSQL skips this Close after the failure
            connection
                .client(FrontendMessage::Close(Close {
                    target: DescribeTarget::Statement,
                    name: Bytes::from_static(b"a1"),
                }))
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(deallocate, BackendMessage::ParseComplete)
                .await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection
                .server(execute, command_complete(b"DEALLOCATE ALL"))
                .await;
            connection.server(failed, error()).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            // DEALLOCATE ALL removed `a1`, so rolling back the skipped Close must not restore it
            assert!(statement_names(&connection).is_empty());
            assert!(!connection.holds_statement(b"a1"));
        }
    }

    both_configs! {
        async fn refused_query_releases_the_unnamed_portal(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            let begin = connection.query("BEGIN").await;
            connection.server(begin, command_complete(b"BEGIN")).await;
            connection
                .server(begin, ready(TransactionStatus::InTransaction))
                .await;
            let bind = connection
                .bind(Bytes::from_static(b"a1"), Bytes::new())
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection
                .server(sync, ready(TransactionStatus::InTransaction))
                .await;
            assert_eq!(connection.sizes().portals, 1);

            // Proxy refuses the Query, and PostgreSQL drops the unnamed portal to run the
            // refusal in its place
            let query = connection
                .query("SET CIPHERSTASH.KEYSET_ID = 'not-a-uuid'")
                .await;
            connection.server(query, error()).await;
            connection
                .server(query, ready(TransactionStatus::FailedTransaction))
                .await;

            assert_eq!(connection.sizes().portals, 0);
        }
    }

    both_configs! {
        async fn query_failing_part_way_keeps_the_statements_it_did_not_deallocate(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1", "a2"]).await;

            let query = connection
                .query("DEALLOCATE a1; SELECT 1/0; DEALLOCATE a2")
                .await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection.server(query, error()).await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert_eq!(statement_names(&connection), vec!["a2"]);
            assert_eq!(connection.sizes().operations, 0);
        }
    }

    both_configs! {
        async fn deallocate_folds_unquoted_names_and_keeps_quoted_ones(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["Mixed", "upper", "UPPER"]).await;

            let query = connection
                .query(r#"DEALLOCATE "Mixed"; DEALLOCATE UPPER"#)
                .await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert_eq!(statement_names(&connection), vec!["UPPER"]);
        }
    }

    both_configs! {
        async fn deallocate_prepare_removes_the_statement(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1", "a2"]).await;

            let query = connection.query("DEALLOCATE PREPARE a1").await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert_eq!(statement_names(&connection), vec!["a2"]);
            assert!(!connection.holds_statement(b"a1"));
            assert!(connection.holds_statement(b"a2"));
        }
    }

    both_configs! {
        async fn deallocation_that_does_not_match_the_command_tag_removes_nothing(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1", "a2"]).await;

            // Proxy queued DEALLOCATE a1 and DEALLOCATE a2, but PostgreSQL reports DEALLOCATE ALL
            let query = connection.query("DEALLOCATE a1; DEALLOCATE a2").await;
            connection
                .server(query, command_complete(b"DEALLOCATE ALL"))
                .await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            // Out of step with PostgreSQL, so nothing is applied: keeping statements is safe
            assert_eq!(statement_names(&connection), vec!["a1", "a2"]);
            assert_eq!(connection.sizes().operations, 0);
        }
    }

    #[tokio::test]
    async fn sql_deallocate_all_keeps_a_statement_with_no_recorded_parse() {
        let mut connection = Connection::new();
        // An encrypted statement whose Parse operation was never recorded
        connection
            .context
            .test_add_statement(
                Bytes::from_static(b"s1"),
                Statement::new(vec![], vec![], vec![], vec![], vec![]),
            )
            .unwrap();

        let query = connection.query("DEALLOCATE ALL").await;
        connection
            .server(query, command_complete(b"DEALLOCATE ALL"))
            .await;
        connection
            .server(query, ready(TransactionStatus::Idle))
            .await;

        // Keeping it can only leak; removing it would let its next Bind through unencrypted
        assert_eq!(connection.sizes().prepared_statements, 1);
    }

    both_configs! {
        async fn extended_protocol_sql_deallocate_retains_nothing(connect) {
            let mut connection = connect();
            let mut after_first = None;
            for i in 0..ITERATIONS {
                let name = format!("_pg3_{i}");
                let parse = connection.parse_named(name.clone()).await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;

                connection
                    .extended(format!("DEALLOCATE {name}"), b"DEALLOCATE")
                    .await;
                after_first.get_or_insert_with(|| connection.sizes());
            }
            // Only the unnamed statement holding the last DEALLOCATE remains
            assert_eq!(connection.sizes(), after_first.unwrap());
            assert_eq!(connection.sizes().prepared_statements, 1);
        }
    }

    both_configs! {
        async fn extended_protocol_deallocate_all_and_discard_all_retain_nothing(connect) {
            for (sql, tag) in [
                ("DEALLOCATE ALL", &b"DEALLOCATE ALL"[..]),
                ("DISCARD ALL", &b"DISCARD ALL"[..]),
            ] {
                let mut connection = connect();
                for i in 0..ITERATIONS {
                    let parse = connection.parse_named(format!("a{i}")).await;
                    let sync = connection.client(FrontendMessage::Sync).await;
                    connection
                        .server(parse, BackendMessage::ParseComplete)
                        .await;
                    connection
                        .server(sync, ready(TransactionStatus::Idle))
                        .await;
                }

                let tag = Bytes::copy_from_slice(tag);
                let parse = connection.parse_sql(b"", sql.to_owned()).await;
                let bind = connection.bind(Bytes::new(), Bytes::new()).await;
                let execute = connection.execute(Bytes::new()).await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection.server(bind, BackendMessage::BindComplete).await;
                connection
                    .server(execute, BackendMessage::CommandComplete(tag))
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;

                // Only the unnamed statement that ran the deallocation remains
                assert_eq!(connection.sizes().prepared_statements, 1, "{sql}");
                assert_eq!(connection.sizes().portals, 0, "{sql}");
            }
        }
    }

    both_configs! {
        async fn sql_deallocate_all_keeps_the_unnamed_statement(connect) {
            let mut connection = connect();
            let unnamed = connection.parse(b"").await;
            let named = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(unnamed, BackendMessage::ParseComplete)
                .await;
            connection
                .server(named, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            // Through the extended protocol, because a simple Query releases the unnamed
            // statement itself
            let parse = connection
                .parse_sql(b"deallocate", "DEALLOCATE ALL".to_owned())
                .await;
            let bind = connection
                .bind(Bytes::from_static(b"deallocate"), Bytes::new())
                .await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection
                .server(execute, command_complete(b"DEALLOCATE ALL"))
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.holds_statement(b""));
            assert!(!connection.holds_statement(b"a1"));
            assert!(!connection.holds_statement(b"deallocate"));
        }
    }

    both_configs! {
        async fn failed_sql_deallocate_keeps_the_statement(connect) {
            let mut connection = connect();
            let parse = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::InTransaction))
                .await;

            // DEALLOCATE inside a failed transaction
            let query = connection.query("DEALLOCATE a1").await;
            connection.server(query, error()).await;
            connection
                .server(query, ready(TransactionStatus::FailedTransaction))
                .await;

            assert!(connection.holds_statement(b"a1"));
            assert_eq!(connection.sizes().operations, 0);
        }
    }

    both_configs! {
        async fn sql_deallocate_keeps_a_statement_prepared_after_it(connect) {
            let mut connection = connect();
            let parse = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            let query = connection.query("DEALLOCATE a1").await;
            // The client prepares the name again before PostgreSQL confirms the DEALLOCATE
            let parse = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;

            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.holds_statement(b"a1"));
        }
    }

    both_configs! {
        async fn failed_parse_after_sql_deallocate_does_not_restore_the_statement(connect) {
            let mut connection = connect();
            let parse = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            let query = connection.query("DEALLOCATE a1").await;
            // The client prepares the name again before PostgreSQL confirms the DEALLOCATE,
            // and PostgreSQL rejects that Parse
            let parse = connection.parse(b"a1").await;
            let sync = connection.client(FrontendMessage::Sync).await;

            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;
            connection.server(parse, error()).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            // PostgreSQL has no statement `a1`, so Proxy must not restore the deallocated one
            assert!(!connection.holds_statement(b"a1"));
            assert_eq!(connection.sizes().settings_statements, 0);
            assert_eq!(connection.sizes().prepared_statements, 0);
        }
    }

    both_configs! {
        async fn failed_close_keeps_the_statement_releasable_by_sql_deallocate(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["s1"]).await;

            // An earlier message in the batch fails, so PostgreSQL skips the Close and keeps `s1`
            let parse = connection.parse(b"z").await;
            connection
                .client(FrontendMessage::Close(Close {
                    target: DescribeTarget::Statement,
                    name: Bytes::from_static(b"s1"),
                }))
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(parse, error()).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.holds_statement(b"s1"));

            let query = connection.query("DEALLOCATE s1").await;
            connection
                .server(query, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;
            // Released with the statement, not leaked for the life of the connection
            assert!(!connection.holds_statement(b"s1"));
            assert_eq!(statement_names(&connection), Vec::<String>::new());
        }
    }

    both_configs! {
        async fn failed_reparse_keeps_the_deallocation_of_the_retained_statement(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["x"]).await;
            let parse = connection.parse_sql(b"d", "DEALLOCATE x".to_owned()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            // PostgreSQL rejects a second Parse of `d` and keeps the first
            let parse = connection.parse_sql(b"d", "SELECT 1".to_owned()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(parse, error()).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            let bind = connection
                .bind(Bytes::from_static(b"d"), Bytes::new())
                .await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection
                .server(execute, command_complete(b"DEALLOCATE"))
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            assert_eq!(statement_names(&connection), vec!["d".to_owned()]);
        }
    }

    /// Prepares `d` as DDL, has PostgreSQL acknowledge it, then re-prepares `d` as `sql`,
    /// which never reaches PostgreSQL or is rejected by it
    async fn reprepare_ddl(connection: &mut Connection, sql: &str, rejected_by_postgresql: bool) {
        let parse = connection
            .parse_sql(b"d", "CREATE TABLE reparsed (id int)".to_owned())
            .await;
        let sync = connection.client(FrontendMessage::Sync).await;
        connection
            .server(parse, BackendMessage::ParseComplete)
            .await;
        connection
            .server(sync, ready(TransactionStatus::Idle))
            .await;

        let parse = connection.parse_sql(b"d", sql.to_owned()).await;
        let sync = connection.client(FrontendMessage::Sync).await;
        if rejected_by_postgresql {
            connection.server(parse, error()).await;
        }
        connection
            .server(sync, ready(TransactionStatus::Idle))
            .await;
    }

    /// Executing `d` must still be known to run its DDL
    async fn assert_executes_ddl(connection: &mut Connection) {
        connection
            .bind(Bytes::from_static(b"d"), Bytes::new())
            .await;
        connection.execute(Bytes::new()).await;
        assert!(connection.context.schema_ddl_in_flight());
    }

    both_configs! {
        async fn executing_a_prepared_ddl_statement_waits_for_its_outcome(connect) {
            let mut connection = connect();
            let parse = connection
                .parse_sql(b"d", "CREATE TABLE reparsed (id int)".to_owned())
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            assert_executes_ddl(&mut connection).await;
        }
    }

    both_configs! {
        async fn reparse_rejected_by_postgresql_keeps_the_schema_intent_of_the_retained_statement(connect) {
            let mut connection = connect();
            // PostgreSQL rejects a second Parse of `d` and keeps the DDL
            reprepare_ddl(&mut connection, "SELECT 1", true).await;
            assert_executes_ddl(&mut connection).await;
        }
    }

    both_configs! {
        async fn reparse_refused_by_proxy_refuses_the_retained_statement(connect) {
            let mut connection = connect();
            // Proxy refuses the second Parse of `d` before forwarding it, and forgets `d`
            reprepare_ddl(&mut connection, "SET CIPHERSTASH.KEYSET_ID = 'not-a-uuid'", false).await;

            // So it cannot run the DDL PostgreSQL still holds as `d` without knowing
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"d"), Bytes::new())).await;
            let FrontendMiddlewareOutput::Forward(FrontendMessage::Bind(forwarded)) = output else {
                panic!("expected a Bind, got {output:?}");
            };
            assert_ne!(forwarded.statement, Bytes::from_static(b"d"));
        }
    }

    fn bind_message(statement: impl Into<Bytes>, portal: impl Into<Bytes>) -> FrontendMessage {
        FrontendMessage::Bind(Bind {
            portal: portal.into(),
            statement: statement.into(),
            parameter_formats: vec![],
            parameters: vec![],
            result_formats: vec![],
        })
    }

    both_configs! {
        async fn bind_to_a_statement_proxy_did_not_see_prepared_fails_closed(connect) {
            let mut connection = connect();

            let (bind, output) = connection.client_output(bind_message(Bytes::from_static(b"missing"), Bytes::new())).await;
            connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;

            // Proxy cannot tell whether the statement needs encryption, so its values never
            // reach PostgreSQL under that name
            let FrontendMiddlewareOutput::Forward(FrontendMessage::Bind(forwarded)) = output else {
                panic!("expected a Bind, got {output:?}");
            };
            assert_ne!(forwarded.statement, Bytes::from_static(b"missing"));

            // PostgreSQL rejects the redirected Bind, and the client sees Proxy's error
            let output = connection.server(bind, error()).await;
            let BackendMiddlewareOutput::Forward(BackendMessage::ErrorResponse(response)) = output
            else {
                panic!("expected an ErrorResponse, got {output:?}");
            };
            let code = response.fields.iter().find(|field| field.code == b'C').unwrap();
            assert_eq!(code.value, Bytes::from_static(b"26000"));
            let message = response.fields.iter().find(|field| field.code == b'M').unwrap();
            let expected = crate::error::MappingError::UnknownPreparedStatement {
                name: "missing".to_owned(),
            };
            assert_eq!(message.value, Bytes::from(expected.to_string()));
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            // The connection stays usable
            prepare(&mut connection, &["a1"]).await;
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;
            let FrontendMiddlewareOutput::Forward(FrontendMessage::Bind(forwarded)) = output else {
                panic!("expected a Bind, got {output:?}");
            };
            assert_eq!(forwarded.statement, Bytes::from_static(b"a1"));
        }
    }

    /// Close `name` in the current batch
    async fn close_statement(connection: &mut Connection, name: &'static [u8]) -> OperationId {
        connection
            .client(FrontendMessage::Close(Close {
                target: DescribeTarget::Statement,
                name: Bytes::from_static(name),
            }))
            .await
    }

    /// The name of the statement a Bind Proxy forwarded names
    fn forwarded_bind_statement(output: &FrontendMiddlewareOutput) -> Bytes {
        let FrontendMiddlewareOutput::Forward(FrontendMessage::Bind(forwarded)) = output else {
            panic!("expected a Bind, got {output:?}");
        };
        forwarded.statement.clone()
    }

    /// The message Proxy forwarded, with or without a flush after it
    fn forwarded(output: &FrontendMiddlewareOutput) -> &FrontendMessage {
        match output {
            FrontendMiddlewareOutput::Forward(message)
            | FrontendMiddlewareOutput::ForwardThenFlush(message) => message,
            output => panic!("expected a forwarded message, got {output:?}"),
        }
    }

    /// The name a Describe Proxy forwarded names
    fn forwarded_describe_name(output: &FrontendMiddlewareOutput) -> Bytes {
        let FrontendMessage::Describe(describe) = forwarded(output) else {
            panic!("expected a Describe, got {output:?}");
        };
        describe.name.clone()
    }

    /// The portal an Execute Proxy forwarded names
    fn forwarded_execute_portal(output: &FrontendMiddlewareOutput) -> Bytes {
        let FrontendMessage::Execute(execute) = forwarded(output) else {
            panic!("expected an Execute, got {output:?}");
        };
        execute.portal.clone()
    }

    fn describe_message(target: DescribeTarget, name: &'static [u8]) -> FrontendMessage {
        FrontendMessage::Describe(Describe {
            target,
            name: Bytes::from_static(name),
        })
    }

    /// The SQLSTATE and message of the error Proxy sends the client in place of PostgreSQL's
    async fn refusal(connection: &mut Connection, operation: OperationId) -> (Bytes, Bytes) {
        let output = connection.server(operation, error()).await;
        let BackendMiddlewareOutput::Forward(BackendMessage::ErrorResponse(response)) = output
        else {
            panic!("expected an ErrorResponse, got {output:?}");
        };
        let field = |code: u8| {
            response
                .fields
                .iter()
                .find(|field| field.code == code)
                .unwrap()
                .value
                .clone()
        };
        (field(b'C'), field(b'M'))
    }

    /// The message of the error Proxy sends the client in place of PostgreSQL's
    async fn refusal_message(connection: &mut Connection, operation: OperationId) -> Bytes {
        refusal(connection, operation).await.1
    }

    /// PostgreSQL's SQLSTATE for a missing prepared statement, which drivers re-prepare on
    const INVALID_SQL_STATEMENT_NAME: &[u8] = b"26000";
    /// PostgreSQL's SQLSTATE for a missing portal
    const INVALID_CURSOR_NAME: &[u8] = b"34000";

    /// Sends a batch that fails before PostgreSQL reaches its Close and re-Parse of a1, so
    /// PostgreSQL keeps the original a1. Returns the failing operation and the batch's Sync.
    async fn replace_a1_in_a_failing_batch(
        connection: &mut Connection,
    ) -> (OperationId, OperationId) {
        let failing = connection.parse_named("x".to_owned()).await;
        close_statement(connection, b"a1").await;
        connection.parse_sql(b"a1", "SELECT 2".to_owned()).await;
        let sync = connection.client(FrontendMessage::Sync).await;
        (failing, sync)
    }

    /// Opens a transaction and binds statement a1 to portal p1 in it, with PostgreSQL's
    /// responses, so p1 outlives the batch that bound it
    async fn bind_p1_in_a_transaction(connection: &mut Connection) {
        prepare(connection, &["a1", "a2"]).await;
        let begin = connection.query("BEGIN").await;
        connection.server(begin, command_complete(b"BEGIN")).await;
        connection
            .server(begin, ready(TransactionStatus::InTransaction))
            .await;
        let bind = connection
            .bind(Bytes::from_static(b"a1"), Bytes::from_static(b"p1"))
            .await;
        let sync = connection.client(FrontendMessage::Sync).await;
        connection.server(bind, BackendMessage::BindComplete).await;
        connection
            .server(sync, ready(TransactionStatus::InTransaction))
            .await;
    }

    /// Sends a batch that fails before PostgreSQL reaches its Close and re-Bind of p1, so
    /// PostgreSQL keeps the original p1 (for example, after a later `ROLLBACK TO SAVEPOINT`)
    async fn rebind_p1_in_a_failing_batch(
        connection: &mut Connection,
    ) -> (OperationId, OperationId) {
        let failing = connection.parse_named("x".to_owned()).await;
        connection
            .client(FrontendMessage::Close(Close {
                target: DescribeTarget::Portal,
                name: Bytes::from_static(b"p1"),
            }))
            .await;
        connection
            .bind(Bytes::from_static(b"a2"), Bytes::from_static(b"p1"))
            .await;
        let sync = connection.client(FrontendMessage::Sync).await;
        (failing, sync)
    }

    both_configs! {
        async fn describe_after_an_unanswered_batch_replaced_its_statement_fails_closed(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            let (failing, sync) = replace_a1_in_a_failing_batch(&mut connection).await;

            let (describe, output) = connection
                .client_output(describe_message(DescribeTarget::Statement, b"a1"))
                .await;

            assert_ne!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"a1"),
                "Proxy cannot tell which a1 PostgreSQL will describe, so it must not rewrite the answer"
            );
            connection.server(failing, error()).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            let expected = crate::error::MappingError::UnconfirmedPreparedStatement {
                name: "a1".to_owned(),
            };
            let (code, message) = refusal(&mut connection, describe).await;
            assert_eq!(
                code,
                Bytes::from_static(INVALID_SQL_STATEMENT_NAME),
                "a refused statement gets PostgreSQL's code for a missing statement"
            );
            assert_eq!(
                message,
                Bytes::from(expected.to_string()),
                "the client sees why Proxy refused the Describe"
            );
        }
    }

    both_configs! {
        async fn describe_after_an_unanswered_batch_prepared_a_new_statement_is_forwarded(connect) {
            let mut connection = connect();
            connection.parse_named("a1".to_owned()).await;
            connection.client(FrontendMessage::Sync).await;

            let (_, output) = connection
                .client_output(describe_message(DescribeTarget::Statement, b"a1"))
                .await;

            assert_eq!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"a1"),
                "if the Parse fails PostgreSQL has no a1 to describe, so there is nothing to confuse"
            );
        }
    }

    both_configs! {
        async fn execute_after_an_unanswered_batch_bound_its_portal_again_fails_closed(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;
            let (failing, sync) = rebind_p1_in_a_failing_batch(&mut connection).await;

            let (execute, output) = connection
                .client_output(FrontendMessage::Execute(Execute {
                    portal: Bytes::from_static(b"p1"),
                    max_rows: 0,
                }))
                .await;

            assert_ne!(
                forwarded_execute_portal(&output),
                Bytes::from_static(b"p1"),
                "Proxy cannot tell which p1 PostgreSQL will run, so it must not handle its rows"
            );
            connection.server(failing, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;
            let expected = crate::error::MappingError::UnconfirmedPortal {
                name: "p1".to_owned(),
            };
            let (code, message) = refusal(&mut connection, execute).await;
            assert_eq!(
                code,
                Bytes::from_static(INVALID_CURSOR_NAME),
                "a refused portal gets PostgreSQL's code for a missing portal"
            );
            assert_eq!(
                message,
                Bytes::from(expected.to_string()),
                "the client sees why Proxy refused the Execute"
            );
        }
    }

    both_configs! {
        async fn describe_after_an_unanswered_batch_bound_its_portal_again_fails_closed(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;
            rebind_p1_in_a_failing_batch(&mut connection).await;

            let (_, output) = connection
                .client_output(describe_message(DescribeTarget::Portal, b"p1"))
                .await;

            assert_ne!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"p1"),
                "Proxy cannot tell which p1 PostgreSQL will describe, so it must not rewrite the answer"
            );
        }
    }

    both_configs! {
        async fn execute_after_an_unanswered_batch_bound_a_new_portal_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            let begin = connection.query("BEGIN").await;
            connection.server(begin, command_complete(b"BEGIN")).await;
            connection
                .server(begin, ready(TransactionStatus::InTransaction))
                .await;
            connection
                .bind(Bytes::from_static(b"a1"), Bytes::from_static(b"p1"))
                .await;
            connection.client(FrontendMessage::Sync).await;

            let (_, output) = connection
                .client_output(FrontendMessage::Execute(Execute {
                    portal: Bytes::from_static(b"p1"),
                    max_rows: 0,
                }))
                .await;

            assert_eq!(
                forwarded_execute_portal(&output),
                Bytes::from_static(b"p1"),
                "if the Bind fails PostgreSQL has no p1 to run, so there is nothing to confuse"
            );
        }
    }

    both_configs! {
        async fn bind_after_an_unanswered_batch_closed_and_prepared_its_statement_again_fails_closed(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;

            // A batch that fails before PostgreSQL reaches its Close and Parse, so PostgreSQL
            // skips both and keeps the original a1
            let failing = connection.parse_named("x".to_owned()).await;
            close_statement(&mut connection, b"a1").await;
            connection.parse_sql(b"a1", "SELECT 2".to_owned()).await;
            let first_sync = connection.client(FrontendMessage::Sync).await;

            // A pipelined Bind, read before PostgreSQL answers the batch above
            let (bind, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;
            connection.execute(Bytes::new()).await;
            let second_sync = connection.client(FrontendMessage::Sync).await;

            assert_ne!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "Proxy cannot tell which a1 PostgreSQL will bind, so the values must not reach it"
            );

            connection.server(failing, error()).await;
            connection
                .server(first_sync, ready(TransactionStatus::Idle))
                .await;
            let output = connection.server(bind, error()).await;
            let BackendMiddlewareOutput::Forward(BackendMessage::ErrorResponse(response)) = output
            else {
                panic!("expected an ErrorResponse, got {output:?}");
            };
            let code = response.fields.iter().find(|field| field.code == b'C').unwrap();
            assert_eq!(
                code.value,
                Bytes::from_static(b"26000"),
                "the refusal uses PostgreSQL's code for a missing prepared statement"
            );
            let message = response.fields.iter().find(|field| field.code == b'M').unwrap();
            let expected = crate::error::MappingError::UnconfirmedPreparedStatement {
                name: "a1".to_owned(),
            };
            assert_eq!(
                message.value,
                Bytes::from(expected.to_string()),
                "the client sees why Proxy refused the Bind"
            );
            connection
                .server(second_sync, ready(TransactionStatus::Idle))
                .await;

            // Once PostgreSQL has answered, Proxy knows a1 again and binds it
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;
            assert_eq!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "a Bind after the batch is answered is forwarded"
            );
        }
    }

    both_configs! {
        async fn bind_after_an_unanswered_batch_prepared_its_statement_again_fails_closed(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;

            // PostgreSQL rejects this Parse because a1 exists, and keeps the original a1
            connection.parse_sql(b"a1", "SELECT 2".to_owned()).await;
            connection.client(FrontendMessage::Sync).await;
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;

            assert_ne!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "Proxy cannot tell which a1 PostgreSQL will bind, so the values must not reach it"
            );
        }
    }

    both_configs! {
        async fn bind_after_an_unanswered_batch_prepared_its_statement_again_fails_closed_while_mapping_is_disabled(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            let query = connection
                .query("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true")
                .await;
            connection.server(query, command_complete(b"SET")).await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;
            assert!(
                connection.context.unsafe_disable_mapping().unwrap(),
                "mapping is disabled on the connection"
            );

            // If a1 runs a SET that enables mapping again, Proxy must know whether it ran
            connection.parse_sql(b"a1", "SELECT 2".to_owned()).await;
            connection.client(FrontendMessage::Sync).await;
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;

            assert_ne!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "Proxy cannot tell which a1 PostgreSQL will bind, so the Bind must not reach it"
            );
        }
    }

    both_configs! {
        async fn bind_after_an_unanswered_batch_prepared_a_new_statement_is_forwarded(connect) {
            let mut connection = connect();

            // A common pipeline: prepare in one batch, bind in the next without waiting
            connection.parse_named("a1".to_owned()).await;
            connection.client(FrontendMessage::Sync).await;
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;

            assert_eq!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "if the Parse fails PostgreSQL has no a1 to bind, so there is nothing to confuse"
            );
        }
    }

    both_configs! {
        async fn bind_in_the_batch_that_prepared_its_statement_again_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;

            close_statement(&mut connection, b"a1").await;
            connection.parse_named("a1".to_owned()).await;
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;

            assert_eq!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "if the Close or Parse fails PostgreSQL skips this Bind too"
            );
        }
    }

    both_configs! {
        async fn bind_after_the_batch_that_replaced_its_statement_is_answered_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;

            let close = close_statement(&mut connection, b"a1").await;
            let parse = connection.parse_named("a1".to_owned()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(close, BackendMessage::CloseComplete).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;

            assert_eq!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"a1"),
                "PostgreSQL confirmed the new a1, so the Bind is forwarded"
            );
        }
    }

    /// A Bind of `statement` to the unnamed portal that carries one value
    fn bind_message_with_a_value(statement: &'static [u8]) -> FrontendMessage {
        FrontendMessage::Bind(Bind {
            portal: Bytes::new(),
            statement: Bytes::from_static(statement),
            parameter_formats: vec![0],
            parameters: vec![Some(Bytes::from_static(b"plaintext"))],
            result_formats: vec![],
        })
    }

    /// The Bind Proxy forwarded
    fn forwarded_bind(output: &FrontendMiddlewareOutput) -> &Bind {
        let FrontendMiddlewareOutput::Forward(FrontendMessage::Bind(forwarded)) = output else {
            panic!("expected a Bind, got {output:?}");
        };
        forwarded
    }

    both_configs! {
        async fn bind_refused_for_an_unconfirmed_statement_forwards_none_of_its_values(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            replace_a1_in_a_failing_batch(&mut connection).await;

            let (_, output) = connection
                .client_output(bind_message_with_a_value(b"a1"))
                .await;

            let forwarded = forwarded_bind(&output);
            assert_ne!(forwarded.statement, Bytes::from_static(b"a1"));
            assert_eq!(
                forwarded.parameters,
                Vec::<Option<Bytes>>::new(),
                "Proxy cannot tell whether the values need encrypting, so none may reach PostgreSQL"
            );
            assert_eq!(forwarded.parameter_formats, Vec::<i16>::new());
        }
    }

    both_configs! {
        async fn bind_refused_for_an_unknown_statement_forwards_none_of_its_values(connect) {
            let mut connection = connect();

            let (_, output) = connection
                .client_output(bind_message_with_a_value(b"missing"))
                .await;

            let forwarded = forwarded_bind(&output);
            assert_ne!(forwarded.statement, Bytes::from_static(b"missing"));
            assert_eq!(
                forwarded.parameters,
                Vec::<Option<Bytes>>::new(),
                "Proxy cannot tell whether the values need encrypting, so none may reach PostgreSQL"
            );
            assert_eq!(forwarded.parameter_formats, Vec::<i16>::new());
        }
    }

    /// Opens a transaction and binds statement a1 to the unnamed portal in it, with
    /// PostgreSQL's responses. Returns the portal Proxy holds for it.
    async fn bind_the_unnamed_portal_in_a_transaction(
        connection: &mut Connection,
    ) -> Arc<crate::postgresql::context::Portal> {
        prepare(connection, &["a1", "a2"]).await;
        let begin = connection.query("BEGIN").await;
        connection.server(begin, command_complete(b"BEGIN")).await;
        connection
            .server(begin, ready(TransactionStatus::InTransaction))
            .await;
        let bind = connection
            .bind(Bytes::from_static(b"a1"), Bytes::new())
            .await;
        let sync = connection.client(FrontendMessage::Sync).await;
        connection.server(bind, BackendMessage::BindComplete).await;
        connection
            .server(sync, ready(TransactionStatus::InTransaction))
            .await;
        connection
            .context
            .get_portal(&Bytes::new())
            .unwrap()
            .unwrap()
    }

    /// Whether Proxy still holds `portal` as the unnamed portal
    fn holds_unnamed_portal(
        connection: &Connection,
        portal: &Arc<crate::postgresql::context::Portal>,
    ) -> bool {
        connection
            .context
            .get_portal(&Bytes::new())
            .unwrap()
            .is_some_and(|held| Arc::ptr_eq(&held, portal))
    }

    both_configs! {
        async fn refused_bind_to_the_unnamed_portal_keeps_the_portal_it_would_have_replaced(connect) {
            let mut connection = connect();
            let portal = bind_the_unnamed_portal_in_a_transaction(&mut connection).await;

            // Proxy refuses this Bind, so PostgreSQL receives a Bind of a statement that does
            // not exist. PostgreSQL looks the statement up before it replaces the unnamed
            // portal, so it keeps the portal, and runs it after a `ROLLBACK TO SAVEPOINT`.
            let (bind, output) = connection.client_output(bind_message(Bytes::from_static(b"missing"), Bytes::new())).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            assert_ne!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"missing")
            );
            connection.server(bind, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;

            assert!(
                holds_unnamed_portal(&connection, &portal),
                "PostgreSQL keeps the unnamed portal, so Proxy must still know how to handle its rows"
            );
        }
    }

    both_configs! {
        async fn refused_bind_to_the_unnamed_portal_keeps_its_suspended_execution(connect) {
            let mut connection = connect();
            let portal = bind_the_unnamed_portal_in_a_transaction(&mut connection).await;
            let execute = connection
                .client(FrontendMessage::Execute(Execute {
                    portal: Bytes::new(),
                    max_rows: 1,
                }))
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(execute, BackendMessage::PortalSuspended)
                .await;
            connection
                .server(sync, ready(TransactionStatus::InTransaction))
                .await;
            assert_eq!(connection.sizes().suspended_executions, 1);

            let (bind, _) = connection.client_output(bind_message(Bytes::from_static(b"missing"), Bytes::new())).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(bind, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;

            assert!(
                holds_unnamed_portal(&connection, &portal),
                "PostgreSQL keeps the suspended unnamed portal, so Proxy must still know how to handle its rows"
            );
            assert_eq!(
                connection.sizes().suspended_executions,
                1,
                "PostgreSQL can still resume the unnamed portal"
            );
        }
    }

    both_configs! {
        async fn refused_execute_of_a_named_portal_keeps_the_unnamed_portal(connect) {
            let mut connection = connect();
            let portal = bind_the_unnamed_portal_in_a_transaction(&mut connection).await;
            let bind = connection
                .bind(Bytes::from_static(b"a1"), Bytes::from_static(b"p1"))
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection
                .server(sync, ready(TransactionStatus::InTransaction))
                .await;
            assert!(holds_unnamed_portal(&connection, &portal));
            let (failing, first_sync) = rebind_p1_in_a_failing_batch(&mut connection).await;

            // Proxy refuses this Execute, so PostgreSQL receives an Execute of a portal that
            // does not exist, which leaves the unnamed portal as it was
            let (execute, output) = connection
                .client_output(FrontendMessage::Execute(Execute {
                    portal: Bytes::from_static(b"p1"),
                    max_rows: 0,
                }))
                .await;
            let second_sync = connection.client(FrontendMessage::Sync).await;
            assert_ne!(forwarded_execute_portal(&output), Bytes::from_static(b"p1"));
            connection.server(failing, error()).await;
            connection
                .server(first_sync, ready(TransactionStatus::FailedTransaction))
                .await;
            connection.server(execute, error()).await;
            connection
                .server(second_sync, ready(TransactionStatus::FailedTransaction))
                .await;

            assert!(
                holds_unnamed_portal(&connection, &portal),
                "PostgreSQL keeps the unnamed portal, so Proxy must still know how to handle its rows"
            );
        }
    }

    /// The portal Proxy holds under `name`
    fn held_portal(
        connection: &Connection,
        name: &'static [u8],
    ) -> Option<Arc<crate::postgresql::context::Portal>> {
        connection
            .context
            .get_portal(&Bytes::from_static(name))
            .unwrap()
    }

    fn execute_message(portal: &'static [u8]) -> FrontendMessage {
        FrontendMessage::Execute(Execute {
            portal: Bytes::from_static(portal),
            max_rows: 0,
        })
    }

    fn close_portal_message(portal: &'static [u8]) -> FrontendMessage {
        FrontendMessage::Close(Close {
            target: DescribeTarget::Portal,
            name: Bytes::from_static(portal),
        })
    }

    /// `SAVEPOINT s` in the open transaction, with PostgreSQL's responses
    async fn savepoint(connection: &mut Connection) {
        let savepoint = connection.query("SAVEPOINT s").await;
        connection
            .server(savepoint, command_complete(b"SAVEPOINT"))
            .await;
        connection
            .server(savepoint, ready(TransactionStatus::InTransaction))
            .await;
    }

    /// Sends `ROLLBACK TO SAVEPOINT s` as a batch of its own. Returns its operations, for
    /// [`answer_rollback_to_savepoint`].
    async fn rollback_to_savepoint(connection: &mut Connection) -> [OperationId; 4] {
        let parse = connection
            .parse_sql(b"", "ROLLBACK TO SAVEPOINT s".to_owned())
            .await;
        let bind = connection.bind(Bytes::new(), Bytes::new()).await;
        let execute = connection.execute(Bytes::new()).await;
        let sync = connection.client(FrontendMessage::Sync).await;
        [parse, bind, execute, sync]
    }

    /// PostgreSQL's responses to [`rollback_to_savepoint`], which make the transaction usable
    /// again
    async fn answer_rollback_to_savepoint(
        connection: &mut Connection,
        [parse, bind, execute, sync]: [OperationId; 4],
    ) {
        connection
            .server(parse, BackendMessage::ParseComplete)
            .await;
        connection.server(bind, BackendMessage::BindComplete).await;
        connection
            .server(execute, command_complete(b"ROLLBACK"))
            .await;
        connection
            .server(sync, ready(TransactionStatus::InTransaction))
            .await;
    }

    /// Binds p1 in a transaction with a savepoint, then pipelines a batch that fails before
    /// PostgreSQL reaches its Close and re-Bind of p1, and a `ROLLBACK TO SAVEPOINT` batch.
    /// PostgreSQL keeps the original p1, and after the rollback it runs a message that names
    /// p1. Returns the failing operation, its batch's Sync, and the rollback's operations.
    async fn rebind_p1_in_a_failing_batch_then_roll_back(
        connection: &mut Connection,
    ) -> (OperationId, OperationId, [OperationId; 4]) {
        bind_p1_in_a_transaction(connection).await;
        savepoint(connection).await;
        let (failing, sync) = rebind_p1_in_a_failing_batch(connection).await;
        let rollback = rollback_to_savepoint(connection).await;
        (failing, sync, rollback)
    }

    both_configs! {
        async fn execute_after_an_unanswered_failing_batch_and_rollback_to_savepoint_fails_closed(connect) {
            let mut connection = connect();
            let (failing, sync, rollback) =
                rebind_p1_in_a_failing_batch_then_roll_back(&mut connection).await;

            let (execute, output) = connection.client_output(execute_message(b"p1")).await;

            assert_ne!(
                forwarded_execute_portal(&output),
                Bytes::from_static(b"p1"),
                "PostgreSQL runs the original p1 after the rollback, so Proxy must not handle its rows as the new p1's"
            );
            connection.server(failing, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;
            answer_rollback_to_savepoint(&mut connection, rollback).await;
            let expected = crate::error::MappingError::UnconfirmedPortal {
                name: "p1".to_owned(),
            };
            let (code, message) = refusal(&mut connection, execute).await;
            assert_eq!(
                code,
                Bytes::from_static(INVALID_CURSOR_NAME),
                "a refused portal gets PostgreSQL's code for a missing portal"
            );
            assert_eq!(
                message,
                Bytes::from(expected.to_string()),
                "the client sees why Proxy refused the Execute"
            );
        }
    }

    both_configs! {
        async fn describe_after_an_unanswered_failing_batch_and_rollback_to_savepoint_fails_closed(connect) {
            let mut connection = connect();
            let (failing, sync, rollback) =
                rebind_p1_in_a_failing_batch_then_roll_back(&mut connection).await;

            let (describe, output) = connection
                .client_output(describe_message(DescribeTarget::Portal, b"p1"))
                .await;

            assert_ne!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"p1"),
                "PostgreSQL describes the original p1 after the rollback, so Proxy must not rewrite the answer as the new p1's"
            );
            connection.server(failing, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;
            answer_rollback_to_savepoint(&mut connection, rollback).await;
            let expected = crate::error::MappingError::UnconfirmedPortal {
                name: "p1".to_owned(),
            };
            let (code, message) = refusal(&mut connection, describe).await;
            assert_eq!(
                code,
                Bytes::from_static(INVALID_CURSOR_NAME),
                "a refused portal gets PostgreSQL's code for a missing portal"
            );
            assert_eq!(
                message,
                Bytes::from(expected.to_string()),
                "the client sees why Proxy refused the Describe"
            );
        }
    }

    both_configs! {
        async fn execute_after_the_failing_batch_that_bound_its_portal_again_is_answered_is_forwarded(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;
            let original = held_portal(&connection, b"p1").unwrap();
            assert_eq!(
                matches!(*original, crate::postgresql::context::Portal::Encrypted { .. }),
                connection.encrypted
            );
            savepoint(&mut connection).await;
            let (failing, sync) = rebind_p1_in_a_failing_batch(&mut connection).await;
            let rollback = rollback_to_savepoint(&mut connection).await;
            connection.server(failing, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;
            answer_rollback_to_savepoint(&mut connection, rollback).await;

            let (_, output) = connection.client_output(execute_message(b"p1")).await;

            assert_eq!(
                forwarded_execute_portal(&output),
                Bytes::from_static(b"p1"),
                "PostgreSQL confirmed that it kept the original p1, so the Execute is forwarded"
            );
            assert!(
                held_portal(&connection, b"p1").is_some_and(|held| Arc::ptr_eq(&held, &original)),
                "PostgreSQL runs the original p1, so Proxy must handle its rows as that portal's"
            );
        }
    }

    both_configs! {
        async fn describe_and_execute_in_the_batch_that_bound_their_portal_again_are_forwarded(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;

            connection.client(close_portal_message(b"p1")).await;
            connection
                .bind(Bytes::from_static(b"a2"), Bytes::from_static(b"p1"))
                .await;
            let (_, described) = connection
                .client_output(describe_message(DescribeTarget::Portal, b"p1"))
                .await;
            let (_, executed) = connection.client_output(execute_message(b"p1")).await;

            assert_eq!(
                forwarded_describe_name(&described),
                Bytes::from_static(b"p1"),
                "if the Close or Bind fails PostgreSQL skips this Describe too"
            );
            assert_eq!(
                forwarded_execute_portal(&executed),
                Bytes::from_static(b"p1"),
                "if the Close or Bind fails PostgreSQL skips this Execute too"
            );
        }
    }

    both_configs! {
        async fn describe_and_execute_after_the_batch_that_bound_their_portal_again_is_answered_are_forwarded(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;

            let close = connection.client(close_portal_message(b"p1")).await;
            let bind = connection
                .bind(Bytes::from_static(b"a2"), Bytes::from_static(b"p1"))
                .await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(close, BackendMessage::CloseComplete).await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection
                .server(sync, ready(TransactionStatus::InTransaction))
                .await;
            let (_, described) = connection
                .client_output(describe_message(DescribeTarget::Portal, b"p1"))
                .await;
            let (_, executed) = connection.client_output(execute_message(b"p1")).await;

            assert_eq!(
                forwarded_describe_name(&described),
                Bytes::from_static(b"p1"),
                "PostgreSQL confirmed the new p1, so the Describe is forwarded"
            );
            assert_eq!(
                forwarded_execute_portal(&executed),
                Bytes::from_static(b"p1"),
                "PostgreSQL confirmed the new p1, so the Execute is forwarded"
            );
        }
    }

    both_configs! {
        async fn describe_after_an_unanswered_batch_bound_a_new_portal_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;
            let begin = connection.query("BEGIN").await;
            connection.server(begin, command_complete(b"BEGIN")).await;
            connection
                .server(begin, ready(TransactionStatus::InTransaction))
                .await;
            connection
                .bind(Bytes::from_static(b"a1"), Bytes::from_static(b"p1"))
                .await;
            connection.client(FrontendMessage::Sync).await;

            let (_, output) = connection
                .client_output(describe_message(DescribeTarget::Portal, b"p1"))
                .await;

            assert_eq!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"p1"),
                "if the Bind fails PostgreSQL has no p1 to describe, so there is nothing to confuse"
            );
        }
    }

    both_configs! {
        async fn execute_after_an_unanswered_batch_closed_its_portal_fails_closed(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;

            // If this batch fails before its Close, PostgreSQL keeps p1
            connection.client(close_portal_message(b"p1")).await;
            connection.client(FrontendMessage::Sync).await;
            let (_, output) = connection.client_output(execute_message(b"p1")).await;

            assert_ne!(
                forwarded_execute_portal(&output),
                Bytes::from_static(b"p1"),
                "Proxy no longer holds p1, so it must not let PostgreSQL run it"
            );
        }
    }

    both_configs! {
        async fn describe_after_an_unanswered_batch_closed_its_portal_fails_closed(connect) {
            let mut connection = connect();
            bind_p1_in_a_transaction(&mut connection).await;

            // If this batch fails before its Close, PostgreSQL keeps p1
            connection.client(close_portal_message(b"p1")).await;
            connection.client(FrontendMessage::Sync).await;
            let (_, output) = connection
                .client_output(describe_message(DescribeTarget::Portal, b"p1"))
                .await;

            assert_ne!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"p1"),
                "Proxy no longer holds p1, so it must not let PostgreSQL describe it"
            );
        }
    }

    both_configs! {
        async fn execute_after_an_unanswered_batch_bound_the_unnamed_portal_again_fails_closed(connect) {
            let mut connection = connect();
            bind_the_unnamed_portal_in_a_transaction(&mut connection).await;

            // If PostgreSQL fails to find a2, it keeps the unnamed portal bound to a1
            connection
                .bind(Bytes::from_static(b"a2"), Bytes::new())
                .await;
            connection.client(FrontendMessage::Sync).await;
            let (execute, output) = connection.client_output(execute_message(b"")).await;

            assert!(
                !forwarded_execute_portal(&output).is_empty(),
                "Proxy cannot tell which unnamed portal PostgreSQL will run, so it must not handle its rows"
            );
            let expected = crate::error::MappingError::UnconfirmedPortal {
                name: String::new(),
            };
            let (code, message) = refusal(&mut connection, execute).await;
            assert_eq!(
                code,
                Bytes::from_static(INVALID_CURSOR_NAME),
                "a refused portal gets PostgreSQL's code for a missing portal"
            );
            assert_eq!(
                message,
                Bytes::from(expected.to_string()),
                "the client sees why Proxy refused the Execute"
            );
        }
    }

    both_configs! {
        async fn bind_of_a_statement_named_like_a_portal_an_unanswered_batch_bound_again_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["p1"]).await;
            bind_p1_in_a_transaction(&mut connection).await;
            rebind_p1_in_a_failing_batch(&mut connection).await;

            let (_, output) = connection
                .client_output(bind_message(Bytes::from_static(b"p1"), Bytes::new()))
                .await;

            assert_eq!(
                forwarded_bind_statement(&output),
                Bytes::from_static(b"p1"),
                "the unanswered batch changed portal p1, which does not change statement p1"
            );
        }
    }

    both_configs! {
        async fn execute_of_a_portal_named_like_a_statement_an_unanswered_batch_prepared_again_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["p1"]).await;
            bind_p1_in_a_transaction(&mut connection).await;

            // If this batch fails before its Close and re-Parse, PostgreSQL keeps statement p1
            connection.parse_named("x".to_owned()).await;
            close_statement(&mut connection, b"p1").await;
            connection.parse_sql(b"p1", "SELECT 2".to_owned()).await;
            connection.client(FrontendMessage::Sync).await;
            let (_, output) = connection.client_output(execute_message(b"p1")).await;

            assert_eq!(
                forwarded_execute_portal(&output),
                Bytes::from_static(b"p1"),
                "the unanswered batch changed statement p1, which does not change portal p1"
            );
        }
    }

    both_configs! {
        async fn describe_in_the_batch_that_prepared_its_statement_again_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;

            close_statement(&mut connection, b"a1").await;
            connection.parse_named("a1".to_owned()).await;
            let (_, output) = connection
                .client_output(describe_message(DescribeTarget::Statement, b"a1"))
                .await;

            assert_eq!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"a1"),
                "if the Close or Parse fails PostgreSQL skips this Describe too"
            );
        }
    }

    both_configs! {
        async fn describe_after_the_batch_that_replaced_its_statement_is_answered_is_forwarded(connect) {
            let mut connection = connect();
            prepare(&mut connection, &["a1"]).await;

            let close = close_statement(&mut connection, b"a1").await;
            let parse = connection.parse_named("a1".to_owned()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(close, BackendMessage::CloseComplete).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            let (_, output) = connection
                .client_output(describe_message(DescribeTarget::Statement, b"a1"))
                .await;

            assert_eq!(
                forwarded_describe_name(&output),
                Bytes::from_static(b"a1"),
                "PostgreSQL confirmed the new a1, so the Describe is forwarded"
            );
        }
    }

    both_configs! {
        async fn statements_prepared_while_mapping_is_disabled_stay_prepared_after_it_is_enabled(connect) {
            let mut connection = connect();
            for (sql, prepared) in [
                ("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true", Some("a1")),
                ("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = false", None),
            ] {
                let query = connection.query(sql).await;
                connection.server(query, command_complete(b"SET")).await;
                connection
                    .server(query, ready(TransactionStatus::Idle))
                    .await;
                if let Some(name) = prepared {
                    prepare(&mut connection, &[name]).await;
                }
            }

            // Every Parse records its name, also while mapping is disabled
            assert!(connection
                .context
                .is_prepared(&Bytes::from_static(b"a1"))
                .unwrap());

            // The Bind is still refused, because the statement was prepared under different
            // effective settings
            let (_, output) = connection.client_output(bind_message(Bytes::from_static(b"a1"), Bytes::new())).await;
            let FrontendMiddlewareOutput::Forward(FrontendMessage::Bind(forwarded)) = output else {
                panic!("expected a Bind, got {output:?}");
            };
            assert_ne!(forwarded.statement, Bytes::from_static(b"a1"));
        }
    }

    #[test]
    fn deallocation_command_tags() {
        use super::backend::is_deallocation;
        assert!(is_deallocation(b"DEALLOCATE"));
        assert!(is_deallocation(b"DEALLOCATE ALL"));
        assert!(is_deallocation(b"DISCARD ALL"));
        assert!(!is_deallocation(b"DISCARD PLANS"));
        assert!(!is_deallocation(b"SELECT 1"));
    }

    /// `DISCARD ALL` and `RESET` return the connection's Proxy settings to their startup
    /// values once PostgreSQL confirms them, so a pooled connection does not carry one
    /// client's keyset or disabled mapping over to the next client.
    mod settings_reset {
        use super::*;
        use cipherstash_client::IdentifiedBy;

        const KEYSET_ID: &str =
            "SET CIPHERSTASH.KEYSET_ID = '7e5ea5a6-4e1c-4f4d-8a9c-9f0b4f6a0c11'";

        /// A connection to a Proxy with no default keyset, so a keyset can be set per connection
        fn connection() -> Connection {
            let mut config = TandemConfig::for_testing();
            config.encrypt.default_keyset_id = None;
            Connection::with_config(config)
        }

        impl Connection {
            /// Send a simple Query and reply with PostgreSQL's `CommandComplete` for it
            async fn simple(&mut self, sql: &str, tag: &'static [u8]) {
                let query = self.query(sql).await;
                self.server(query, command_complete(tag)).await;
                self.server(query, ready(TransactionStatus::Idle)).await;
            }

            /// Select a keyset, then disable mapping
            async fn set_keyset_and_disable_mapping(&mut self) {
                self.simple(KEYSET_ID, b"SET").await;
                self.simple("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true", b"SET")
                    .await;
                assert!(self.context.keyset_identifier().unwrap().is_some());
                assert!(self.context.unsafe_disable_mapping().unwrap());
            }

            /// Bind and execute the named statement `name` through the unnamed portal
            async fn execute_prepared(&mut self, name: &'static [u8], tag: &'static [u8]) {
                let bind = self.bind(Bytes::from_static(name), Bytes::new()).await;
                let execute = self.execute(Bytes::new()).await;
                let sync = self.client(FrontendMessage::Sync).await;
                self.server(bind, BackendMessage::BindComplete).await;
                self.server(execute, command_complete(tag)).await;
                self.server(sync, ready(TransactionStatus::Idle)).await;
            }

            /// Prepare `sql` as the named statement `name`
            async fn prepare(&mut self, name: &'static [u8], sql: &str) {
                let parse = self.parse_sql(name, sql.to_owned()).await;
                let sync = self.client(FrontendMessage::Sync).await;
                self.server(parse, BackendMessage::ParseComplete).await;
                self.server(sync, ready(TransactionStatus::Idle)).await;
            }

            fn assert_startup_settings(&self) {
                assert_eq!(self.context.keyset_identifier().unwrap(), None);
                assert!(!self.context.unsafe_disable_mapping().unwrap());
            }
        }

        #[tokio::test]
        async fn a_prepared_keyset_set_applies_again_when_executed_after_a_reset() {
            let mut connection = connection();
            connection.prepare(b"set_keyset", KEYSET_ID).await;
            connection.execute_prepared(b"set_keyset", b"SET").await;
            connection.simple("RESET ALL", b"RESET").await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);

            connection.execute_prepared(b"set_keyset", b"SET").await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
        }

        #[tokio::test]
        async fn a_prepared_mapping_set_applies_again_when_executed_after_a_reset() {
            let mut connection = connection();
            connection
                .prepare(b"disable", "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true")
                .await;
            connection.execute_prepared(b"disable", b"SET").await;
            connection.simple("DISCARD ALL", b"DISCARD ALL").await;
            assert!(!connection.context.unsafe_disable_mapping().unwrap());
            assert_eq!(connection.sizes().prepared_statements, 0);

            connection
                .prepare(b"disable", "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true")
                .await;
            connection.simple("RESET ALL", b"RESET").await;
            connection.execute_prepared(b"disable", b"SET").await;
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn a_prepared_keyset_set_executed_after_a_pending_reset_is_kept() {
            let mut connection = connection();
            connection.simple(KEYSET_ID, b"SET").await;
            connection.prepare(b"set_keyset", KEYSET_ID).await;

            // PostgreSQL runs the reset, then the prepared SET
            let reset = connection.query("RESET ALL").await;
            let bind = connection
                .bind(Bytes::from_static(b"set_keyset"), Bytes::new())
                .await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(reset, command_complete(b"RESET")).await;
            connection
                .server(reset, ready(TransactionStatus::Idle))
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection.server(execute, command_complete(b"SET")).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.context.keyset_identifier().unwrap().is_some());
        }

        #[tokio::test]
        async fn a_prepared_set_that_is_never_executed_changes_nothing() {
            let mut connection = connection();
            connection.prepare(b"set_keyset", KEYSET_ID).await;
            connection
                .prepare(b"disable", "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true")
                .await;
            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn a_prepared_keyset_set_that_is_never_executed_changes_nothing_while_mapping_is_disabled(
        ) {
            let mut connection = connection();
            connection
                .simple("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true", b"SET")
                .await;
            connection.prepare(b"set_keyset", KEYSET_ID).await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);

            connection.execute_prepared(b"set_keyset", b"SET").await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
        }

        #[tokio::test]
        async fn sets_after_a_statement_that_fails_type_checking_still_apply() {
            let mut connection = connection();
            let query = connection
                .query(&format!(
                    "SELECT missing_column FROM missing_table; {KEYSET_ID}; \
                     SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true"
                ))
                .await;
            connection
                .server(query, command_complete(b"SELECT 0"))
                .await;
            connection.server(query, command_complete(b"SET")).await;
            connection.server(query, command_complete(b"SET")).await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn an_invalid_keyset_id_is_refused_while_mapping_is_disabled() {
            let mut connection = connection();
            connection
                .simple("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true", b"SET")
                .await;
            let message = FrontendMessage::Query(Bytes::from_static(
                b"SET CIPHERSTASH.KEYSET_ID = 'not-a-uuid'",
            ));
            let output = connection
                .middleware
                .intercept_frontend(test_operation_id(), message.clone())
                .await;
            // Refused, as with mapping enabled, rather than forwarded
            assert!(!matches!(
                output,
                Ok(pg_proto::FrontendMiddlewareOutput::Forward(forwarded)) if forwarded == message
            ));
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);
        }

        #[tokio::test]
        async fn a_keyset_set_with_a_default_keyset_is_refused_when_prepared() {
            let mut connection = Connection::new();
            let message = FrontendMessage::Parse(Parse {
                statement: Bytes::from_static(b"set_keyset"),
                query: Bytes::from_static(KEYSET_ID.as_bytes()),
                parameter_types: vec![],
            });
            let output = connection
                .middleware
                .intercept_frontend(test_operation_id(), message.clone())
                .await;
            assert!(!matches!(
                output,
                Ok(pg_proto::FrontendMiddlewareOutput::Forward(forwarded)) if forwarded == message
            ));
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);
        }

        #[tokio::test]
        async fn discard_all_in_a_simple_query() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;
            connection.simple("DISCARD ALL", b"DISCARD ALL").await;
            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn reset_all_in_a_simple_query() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;
            connection.simple("RESET ALL", b"RESET").await;
            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn discard_all_in_the_extended_protocol() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;
            connection
                .extended("DISCARD ALL".to_owned(), b"DISCARD ALL")
                .await;
            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn reset_all_in_the_extended_protocol() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;
            connection.extended("RESET ALL".to_owned(), b"RESET").await;
            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn discard_all_falls_back_to_the_default_keyset() {
            let mut connection = Connection::new();
            connection
                .simple("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true", b"SET")
                .await;
            connection.simple("DISCARD ALL", b"DISCARD ALL").await;
            connection.assert_startup_settings();
            assert!(connection.context.default_keyset_id().is_some());
        }

        #[tokio::test]
        async fn reset_of_each_setting_resets_only_that_setting() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            // A PostgreSQL setting
            connection.simple("RESET search_path", b"RESET").await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(connection.context.unsafe_disable_mapping().unwrap());

            connection
                .simple("RESET CIPHERSTASH.UNSAFE_DISABLE_MAPPING", b"RESET")
                .await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(!connection.context.unsafe_disable_mapping().unwrap());

            connection
                .simple("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true", b"SET")
                .await;
            connection
                .extended("RESET cipherstash.keyset_id".to_owned(), b"RESET")
                .await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn reset_of_either_keyset_setting_clears_the_keyset() {
            // Proxy keeps one keyset, so resetting either setting fails closed rather than
            // keeping a keyset chosen by the other one
            for reset in [
                "RESET CIPHERSTASH.KEYSET_ID",
                "RESET CIPHERSTASH.KEYSET_NAME",
            ] {
                let mut connection = connection();
                connection
                    .simple("SET CIPHERSTASH.KEYSET_NAME = 'tenant'", b"SET")
                    .await;
                connection.simple(reset, b"RESET").await;
                assert_eq!(
                    connection.context.keyset_identifier().unwrap(),
                    None,
                    "{reset}"
                );
            }
        }

        #[tokio::test]
        async fn a_quoted_name_including_the_period_names_the_setting() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            connection
                .simple(r#"RESET "cipherstash.keyset_id""#, b"RESET")
                .await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);

            connection
                .simple(
                    r#"SET "CIPHERSTASH.UNSAFE_DISABLE_MAPPING" TO DEFAULT"#,
                    b"SET",
                )
                .await;
            assert!(!connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn settings_are_kept_until_postgresql_confirms_the_reset() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            let query = connection.query("DISCARD ALL").await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(connection.context.unsafe_disable_mapping().unwrap());

            connection
                .server(query, command_complete(b"DISCARD ALL"))
                .await;
            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn a_failed_reset_keeps_the_settings() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            // Inside an aborted transaction PostgreSQL rejects each statement
            for sql in ["DISCARD ALL", "RESET ALL", "RESET ALL; RESET ALL"] {
                let query = connection.query(sql).await;
                connection.server(query, error()).await;
                connection
                    .server(query, ready(TransactionStatus::FailedTransaction))
                    .await;
            }

            let parse = connection.parse_sql(b"", "RESET ALL".to_owned()).await;
            let bind = connection.bind(Bytes::new(), Bytes::new()).await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection.server(execute, error()).await;
            connection
                .server(sync, ready(TransactionStatus::FailedTransaction))
                .await;

            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(connection.context.unsafe_disable_mapping().unwrap());
            assert_eq!(connection.sizes().operations, 0);
        }

        #[tokio::test]
        async fn a_set_sent_after_a_reset_is_kept() {
            let mut connection = connection();
            connection.simple(KEYSET_ID, b"SET").await;

            // The next client's SET is sent before PostgreSQL confirms the reset
            let reset = connection.query("DISCARD ALL").await;
            let set = connection.query(KEYSET_ID).await;
            connection
                .server(reset, command_complete(b"DISCARD ALL"))
                .await;
            connection
                .server(reset, ready(TransactionStatus::Idle))
                .await;
            connection.server(set, command_complete(b"SET")).await;
            connection.server(set, ready(TransactionStatus::Idle)).await;

            assert!(connection.context.keyset_identifier().unwrap().is_some());
        }

        #[tokio::test]
        async fn a_set_of_one_setting_after_a_reset_keeps_the_other_reset() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            let parse = connection.parse_sql(b"", "RESET ALL".to_owned()).await;
            let bind = connection.bind(Bytes::new(), Bytes::new()).await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            let set = connection
                .query("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true")
                .await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection.server(execute, command_complete(b"RESET")).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;
            connection.server(set, command_complete(b"SET")).await;
            connection.server(set, ready(TransactionStatus::Idle)).await;

            assert_eq!(connection.context.keyset_identifier().unwrap(), None);
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn a_failed_query_rolls_back_its_earlier_resets() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            // PostgreSQL runs the Query as one implicit transaction, so the second RESET's
            // error also rolls back the first
            let query = connection
                .query("RESET CIPHERSTASH.UNSAFE_DISABLE_MAPPING; RESET ALL")
                .await;
            connection.server(query, command_complete(b"RESET")).await;
            connection.server(query, error()).await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn prepared_reset_runs_each_time_it_is_executed() {
            let mut connection = connection();
            let parse = connection.parse_sql(b"reset", "RESET ALL".to_owned()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            for _ in 0..2 {
                connection.set_keyset_and_disable_mapping().await;
                let bind = connection
                    .bind(Bytes::from_static(b"reset"), Bytes::new())
                    .await;
                let execute = connection.execute(Bytes::new()).await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection.server(bind, BackendMessage::BindComplete).await;
                connection.server(execute, command_complete(b"RESET")).await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;
                connection.assert_startup_settings();
            }
        }

        #[tokio::test]
        async fn closing_a_prepared_reset_retains_nothing() {
            let mut connection = connection();
            for i in 0..ITERATIONS {
                let name = Bytes::from(format!("reset_{i}"));
                let parse = connection
                    .client(FrontendMessage::Parse(Parse {
                        statement: name.clone(),
                        query: Bytes::from_static(b"RESET ALL"),
                        parameter_types: vec![],
                    }))
                    .await;
                let close = connection
                    .client(FrontendMessage::Close(Close {
                        target: DescribeTarget::Statement,
                        name,
                    }))
                    .await;
                let sync = connection.client(FrontendMessage::Sync).await;
                connection
                    .server(parse, BackendMessage::ParseComplete)
                    .await;
                connection
                    .server(close, BackendMessage::CloseComplete)
                    .await;
                connection
                    .server(sync, ready(TransactionStatus::Idle))
                    .await;
            }
            assert_eq!(connection.sizes().prepared_statements, 0);
        }

        #[tokio::test]
        async fn set_to_default_resets_that_setting() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            connection
                .simple("SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING TO DEFAULT", b"SET")
                .await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(!connection.context.unsafe_disable_mapping().unwrap());

            connection
                .extended("SET CIPHERSTASH.KEYSET_ID = default".to_owned(), b"SET")
                .await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);
        }

        #[tokio::test]
        async fn set_keyset_name_to_default_is_not_a_keyset_named_default() {
            let mut connection = connection();
            connection
                .simple("SET CIPHERSTASH.KEYSET_NAME = 'tenant'", b"SET")
                .await;
            connection
                .simple("SET CIPHERSTASH.KEYSET_NAME TO DEFAULT", b"SET")
                .await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);

            // Not a request for a keyset, so not refused when there is a default keyset
            let mut connection = Connection::new();
            let message = FrontendMessage::Query(Bytes::from_static(
                b"SET CIPHERSTASH.KEYSET_NAME TO DEFAULT",
            ));
            let output = connection
                .middleware
                .intercept_frontend(test_operation_id(), message.clone())
                .await
                .unwrap();
            assert!(
                matches!(output, pg_proto::FrontendMiddlewareOutput::Forward(forwarded) if forwarded == message)
            );
        }

        #[tokio::test]
        async fn a_failed_query_rolls_back_its_earlier_set_to_default() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            // The last SET fails, and PostgreSQL rolls back the implicit transaction, so the
            // earlier SET TO DEFAULT is undone with it
            let query = connection
                .query("SET search_path = public; SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING TO DEFAULT; SET CIPHERSTASH.KEYSET_ID TO DEFAULT")
                .await;
            connection.server(query, command_complete(b"SET")).await;
            connection.server(query, command_complete(b"SET")).await;
            connection.server(query, error()).await;
            connection
                .server(query, ready(TransactionStatus::Idle))
                .await;

            assert!(connection.context.keyset_identifier().unwrap().is_some());
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        impl Connection {
            /// Send `sql`, a simple Query of two `SET` statements, and reply with PostgreSQL's
            /// `CommandComplete` for each
            async fn two_sets(&mut self, sql: &str) {
                let query = self.query(sql).await;
                self.server(query, command_complete(b"SET")).await;
                self.server(query, command_complete(b"SET")).await;
                self.server(query, ready(TransactionStatus::Idle)).await;
            }
        }

        #[tokio::test]
        async fn a_keyset_reset_after_a_keyset_set_in_one_query_resets_it() {
            let mut connection = connection();
            connection
                .two_sets(&format!(
                    "{KEYSET_ID}; SET CIPHERSTASH.KEYSET_ID TO DEFAULT"
                ))
                .await;
            assert_eq!(connection.context.keyset_identifier().unwrap(), None);
        }

        #[tokio::test]
        async fn a_keyset_set_after_a_keyset_reset_in_one_query_is_kept() {
            let mut connection = connection();
            connection
                .two_sets(&format!(
                    "SET CIPHERSTASH.KEYSET_ID TO DEFAULT; {KEYSET_ID}"
                ))
                .await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());
        }

        #[tokio::test]
        async fn a_mapping_reset_after_a_mapping_set_in_one_query_resets_it() {
            let mut connection = connection();
            connection
                .two_sets(
                    "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true; SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING TO DEFAULT",
                )
                .await;
            assert!(!connection.context.unsafe_disable_mapping().unwrap());
        }

        #[tokio::test]
        async fn a_mapping_set_after_a_mapping_reset_in_one_query_is_kept() {
            let mut connection = connection();
            connection
                .two_sets(
                    "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING TO DEFAULT; SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING = true",
                )
                .await;
            assert!(connection.context.unsafe_disable_mapping().unwrap());
        }

        const KEYSET_ID_2: &str =
            "SET CIPHERSTASH.KEYSET_ID = '0b1d5c3e-2f6a-4a8e-9c7d-1e2f3a4b5c6d'";

        fn keyset_2() -> Option<KeysetIdentifier> {
            Some(KeysetIdentifier(IdentifiedBy::Uuid(
                "0b1d5c3e-2f6a-4a8e-9c7d-1e2f3a4b5c6d".parse().unwrap(),
            )))
        }

        #[tokio::test]
        async fn a_keyset_set_sent_before_a_mapping_reset_is_confirmed_is_kept() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            let reset = connection
                .query("RESET CIPHERSTASH.UNSAFE_DISABLE_MAPPING")
                .await;
            let set = connection.query(KEYSET_ID_2).await;
            connection.server(reset, command_complete(b"RESET")).await;
            connection
                .server(reset, ready(TransactionStatus::Idle))
                .await;
            connection.server(set, command_complete(b"SET")).await;
            connection.server(set, ready(TransactionStatus::Idle)).await;

            assert!(!connection.context.unsafe_disable_mapping().unwrap());
            assert_eq!(connection.context.keyset_identifier().unwrap(), keyset_2());
        }

        #[tokio::test]
        async fn an_extended_keyset_set_sent_before_a_mapping_reset_is_confirmed_is_kept() {
            let mut connection = connection();
            connection.set_keyset_and_disable_mapping().await;

            let reset = connection
                .query("RESET CIPHERSTASH.UNSAFE_DISABLE_MAPPING")
                .await;
            let parse = connection.parse_sql(b"", KEYSET_ID_2.to_owned()).await;
            let bind = connection.bind(Bytes::new(), Bytes::new()).await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(reset, command_complete(b"RESET")).await;
            connection
                .server(reset, ready(TransactionStatus::Idle))
                .await;
            connection
                .server(parse, BackendMessage::ParseComplete)
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection.server(execute, command_complete(b"SET")).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            assert!(!connection.context.unsafe_disable_mapping().unwrap());
            assert_eq!(connection.context.keyset_identifier().unwrap(), keyset_2());
        }

        #[tokio::test]
        async fn a_prepared_keyset_set_executed_before_a_mapping_reset_is_confirmed_is_kept() {
            let mut connection = connection();
            connection.prepare(b"set_keyset", KEYSET_ID_2).await;
            connection.set_keyset_and_disable_mapping().await;

            let reset = connection
                .query("RESET CIPHERSTASH.UNSAFE_DISABLE_MAPPING")
                .await;
            let bind = connection
                .bind(Bytes::from_static(b"set_keyset"), Bytes::new())
                .await;
            let execute = connection.execute(Bytes::new()).await;
            let sync = connection.client(FrontendMessage::Sync).await;
            connection.server(reset, command_complete(b"RESET")).await;
            connection
                .server(reset, ready(TransactionStatus::Idle))
                .await;
            connection.server(bind, BackendMessage::BindComplete).await;
            connection.server(execute, command_complete(b"SET")).await;
            connection
                .server(sync, ready(TransactionStatus::Idle))
                .await;

            assert!(!connection.context.unsafe_disable_mapping().unwrap());
            assert_eq!(connection.context.keyset_identifier().unwrap(), keyset_2());
        }

        impl Connection {
            /// Send `SELECT 1` and Bind the unnamed portal to the prepared reset `r`, then
            /// complete the `SELECT 1` before the reset is executed
            async fn bind_reset_across_a_query_completion(&mut self) {
                let select = self.query("SELECT 1").await;
                let bind = self.bind(Bytes::from_static(b"r"), Bytes::new()).await;
                self.server(select, command_complete(b"SELECT 1")).await;
                self.server(select, ready(TransactionStatus::Idle)).await;

                let execute = self.execute(Bytes::new()).await;
                let sync = self.client(FrontendMessage::Sync).await;
                self.server(bind, BackendMessage::BindComplete).await;
                self.server(execute, command_complete(b"RESET")).await;
                self.server(sync, ready(TransactionStatus::Idle)).await;
            }
        }

        #[tokio::test]
        async fn a_reset_bound_before_an_earlier_query_completes_is_applied() {
            let mut connection = connection();
            connection.prepare(b"r", "RESET ALL").await;
            connection.simple(KEYSET_ID, b"SET").await;
            assert!(connection.context.keyset_identifier().unwrap().is_some());

            connection.bind_reset_across_a_query_completion().await;

            connection.assert_startup_settings();
        }

        #[tokio::test]
        async fn a_reset_bound_with_mapping_disabled_before_an_earlier_query_completes_is_applied()
        {
            let mut connection = connection();
            connection.prepare(b"r", "RESET ALL").await;
            connection.set_keyset_and_disable_mapping().await;

            connection.bind_reset_across_a_query_completion().await;

            connection.assert_startup_settings();
        }
    }
}

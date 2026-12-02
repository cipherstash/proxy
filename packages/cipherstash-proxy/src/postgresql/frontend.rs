use super::context::phase_timing::PhaseTimer;
use super::context::{
    ConnectionSettings, Context, Deallocation, EffectiveSettings, KeysetIdentifier, SessionId,
    SettingChange, SettingsCommand, Statement,
};
use super::error_handler::PostgreSqlErrorHandler;
use super::messages::bind::Bind;
use super::messages::describe::Describe;
use super::messages::execute::Execute;
use super::messages::parse::Parse;
use super::messages::query::Query;
use super::messages::FrontendCode as Code;
use super::parser::SqlParser;
use super::protocol::{self};
use crate::connect::Sender;
use crate::error::{EncryptError, Error, MappingError};
use crate::log::{MAPPER, PROTOCOL};
use crate::postgresql::context::column::Column;
use crate::postgresql::context::statement_metadata::{ProtocolType, StatementType};
use crate::postgresql::context::unconfirmed::{Change, Object};
use crate::postgresql::context::Portal;
use crate::postgresql::data::literal_from_sql;
use crate::postgresql::messages::close::Close;
use crate::postgresql::messages::terminate::Terminate;
use crate::postgresql::messages::{Name, Target};
use crate::prometheus::{
    CLIENTS_BYTES_RECEIVED_TOTAL, ENCRYPTED_VALUES_TOTAL, ENCRYPTION_DURATION_SECONDS,
    ENCRYPTION_ERROR_TOTAL, ENCRYPTION_REQUESTS_TOTAL, SERVER_BYTES_SENT_TOTAL,
    STATEMENTS_ENCRYPTED_TOTAL, STATEMENTS_PASSTHROUGH_MAPPING_DISABLED_TOTAL,
    STATEMENTS_PASSTHROUGH_TOTAL, STATEMENTS_UNMAPPABLE_TOTAL,
};
use crate::proxy::EncryptionService;
use crate::EqlCiphertext;
use bytes::{BufMut, BytesMut};
use cipherstash_client::encryption::Plaintext;
use eql_mapper::{self, EqlMapperError, EqlTerm, TypeCheckedStatement};
use metrics::{counter, histogram};
use pg_escape::quote_literal;
use serde::Serialize;
use sqltk::parser::ast::{self, Value};
use sqltk::NodeKey;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tracing::{debug, error, info, warn};

/// The PostgreSQL proxy frontend that handles client-to-server message processing.
///
/// The Frontend intercepts messages from PostgreSQL clients, analyzes SQL statements for
/// encrypted columns, performs encryption transformations, and forwards modified messages
/// to the PostgreSQL server. It implements the PostgreSQL wire protocol and supports both
/// simple queries and extended query protocol (prepared statements).
///
/// # Message Flow
///
/// ```text
/// Client -> Frontend -> Server
///    |         |          |
///    |    [Intercept]     |
///    |    [Parse SQL]     |
///    |    [Encrypt]       |
///    |    [Transform]     |
///    |         |          |
///    +-----> [Forward] ---+
/// ```
///
/// # Key Responsibilities
///
/// - **SQL Analysis**: Parse and type-check SQL statements against schema
/// - **Encryption**: Encrypt literal values and bind parameters for configured columns
/// - **Query Transformation**: Rewrite SQL to use EQL functions for encrypted operations
/// - **Protocol Handling**: Manage PostgreSQL extended query protocol (Parse/Bind/Execute)
/// - **Error Management**: Convert encryption errors to PostgreSQL-compatible error responses
/// - **Context Management**: Track statements, portals, and session state
///
/// # Supported PostgreSQL Messages
///
/// - `Query`: Simple query protocol with SQL string
/// - `Parse`: Prepare statement with parameter placeholders
/// - `Bind`: Bind parameters to prepared statement
/// - `Execute`: Execute bound statement
/// - `Describe`: Describe statement or portal metadata
/// - `Sync`: Synchronization point for extended query protocol
///
/// # Error Handling
///
/// Encryption and mapping errors are converted to appropriate PostgreSQL error responses
/// and sent back to the client. The frontend maintains error state to properly handle
/// the PostgreSQL extended query error recovery protocol.
pub struct Frontend<R, W, S>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: EncryptionService,
{
    /// Reader for incoming client messages
    client_reader: R,
    /// Sender for outgoing messages to client
    client_sender: Sender,
    /// Writer for forwarding messages to server
    server_writer: W,
    /// Session context tracking statements, portals, and keyset IDs
    context: Context<S>,
    /// Error state flag for extended query protocol error handling
    error_state: Option<ErrorState>,
    /// SQL deallocations in the simple `Query` being handled, queued once it is forwarded
    deallocations: Vec<Deallocation>,
    /// Settings commands of the statements in the simple `Query` being handled, queued once it
    /// is forwarded
    settings_commands: Vec<SettingsCommand>,
}

#[derive(Debug)]
struct ErrorState;

impl<R, W, S> Frontend<R, W, S>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: EncryptionService,
{
    /// Creates a new Frontend instance.
    ///
    /// # Arguments
    ///
    /// * `client_reader` - Stream for reading messages from the PostgreSQL client
    /// * `client_sender` - Channel sender for sending messages back to client
    /// * `server_writer` - Stream for writing messages to the PostgreSQL server
    /// * `context` - Session context for tracking statements and portals with service access
    pub fn new(
        client_reader: R,
        client_sender: Sender,
        server_writer: W,
        context: Context<S>,
    ) -> Self {
        Frontend {
            client_reader,
            client_sender,
            server_writer,
            context,
            error_state: None,
            deallocations: vec![],
            settings_commands: vec![],
        }
    }

    /// Main message processing loop for handling client messages.
    ///
    /// Reads a message from the client, processes it based on the PostgreSQL message type,
    /// performs any necessary encryption/transformation, and forwards it to the server.
    ///
    /// # Message Processing Flow
    ///
    /// 1. **Read Message**: Read and parse the PostgreSQL wire protocol message
    /// 2. **Check Mapping**: Skip processing if mapping is disabled
    /// 3. **Handle by Type**: Route to appropriate handler based on message type
    /// 4. **Error Recovery**: Handle extended query protocol error states
    /// 5. **Forward**: Send processed message to PostgreSQL server
    ///
    /// # Error States
    ///
    /// When an error occurs during extended query processing, the frontend enters
    /// error state and discards messages until a Sync message is received, following
    /// the PostgreSQL protocol specification.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` on successful message processing, or an `Error` if a fatal
    /// error occurs that should terminate the connection.
    pub async fn rewrite(&mut self) -> Result<(), Error> {
        let (code, mut bytes) = protocol::read_message(
            &mut self.client_reader,
            self.context.client_id,
            self.context.connection_timeout(),
        )
        .await?;

        let sent: u64 = bytes.len() as u64;
        counter!(CLIENTS_BYTES_RECEIVED_TOTAL).increment(sent);

        let code = Code::from(code);

        if self.context.mapping_disabled() {
            self.record_forwarded(code);
            self.write_to_server(bytes).await?;
            return Ok(());
        }

        // When an error is detected while processing any extended-query message, the backend issues ErrorResponse, then reads and discards messages until a Sync is reached,
        // https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-FLOW-EXT-QUERY
        // Proxy has already forwarded a message PostgreSQL rejects, so PostgreSQL discards the
        // rest of the batch too, and the Sync is forwarded.
        if self.error_state.is_some() {
            warn!(target: PROTOCOL,
                client_id = self.context.client_id,
                error_state = ?self.error_state,
                ?code,
            );
            if code != Code::Sync {
                return Ok(());
            }
            self.error_state = None;
        }

        // A statement from a later batch than one that may change the settings is mapped once
        // PostgreSQL has answered that batch
        if matches!(code, Code::Query | Code::Parse | Code::Bind | Code::Execute) {
            self.context.settings_barrier().await;
        }

        match code {
            Code::Query => {
                let result = self.query_handler(&bytes).await;
                let deallocations = std::mem::take(&mut self.deallocations);
                let settings_commands = std::mem::take(&mut self.settings_commands);
                if result.is_ok() {
                    self.context.add_deallocations(deallocations);
                    self.context.add_settings_commands(settings_commands);
                }
                match result {
                    Ok(Some(mapped)) => bytes = mapped,
                    // No mapping needed, don't change the bytes
                    Ok(None) => (),
                    Err(err) => {
                        warn!(
                            client_id = self.context.client_id,
                            msg = "Query Handler Error",
                            error = ?err.to_string(),
                        );
                        bytes = self.refuse(err, refused_query)?;
                    }
                }
            }
            Code::Describe => {
                let describe = Describe::try_from(&bytes)?;
                let (object, target, name) = match describe.target {
                    Target::Statement => (Object::Statement, b'S', describe.name.as_str()),
                    Target::Portal => (Object::Portal, b'P', describe.name.as_str()),
                };
                // PostgreSQL may describe a different object than the one Proxy would rewrite
                // the answer for, so refuse rather than guess
                if self.context.diverges(object, &describe.name) {
                    let name = name.to_owned();
                    let err = match object {
                        Object::Statement => MappingError::UnconfirmedPreparedStatement { name },
                        Object::Portal => MappingError::UnconfirmedPortal { name },
                    };
                    warn!(target: PROTOCOL,
                        client_id = self.context.client_id,
                        msg = "Describe Error",
                        err = err.to_string()
                    );
                    bytes = self.refuse(err.into(), |refusal| refused_describe(target, refusal))?;
                    self.error_state = Some(ErrorState);
                } else {
                    self.describe_handler(&bytes).await?;
                }
            }
            Code::Execute => {
                if let Err(err) = self.execute_handler(&bytes).await {
                    warn!(
                        client_id = self.context.client_id,
                        msg = "Execute Handler Error",
                        error = ?err.to_string(),
                    );
                    bytes = self.refuse(err, refused_execute)?;
                    self.error_state = Some(ErrorState);
                }
            }
            Code::Parse => {
                let change = Parse::try_from(&bytes).ok().map(|parse| {
                    let replaced = self.context.is_prepared(&parse.name);
                    (parse.name, replaced)
                });
                match self.parse_handler(&bytes).await {
                    Ok(Some(mapped)) => bytes = mapped,
                    // No mapping needed, don't change the bytes
                    Ok(None) => (),
                    Err(err) => {
                        warn!(
                            client_id = self.context.client_id,
                            msg = "Parse Handler Error",
                            error = ?err.to_string(),
                        );
                        let name = Parse::try_from(&bytes)
                            .map(|parse| parse.name)
                            .unwrap_or_else(|_| Name::unnamed());
                        // PostgreSQL will not prepare the statement, so Proxy must not count
                        // it as prepared either, or the Bind guard would forward a later Bind
                        // to it with its values as written
                        self.context.close_statement(&name);
                        bytes = self.refuse(err, |refusal| refused_parse(&name, refusal))?;
                        self.error_state = Some(ErrorState);
                    }
                }
                if let Some((name, replaced)) = change {
                    self.context
                        .change_sent(Change::Parse, Object::Statement, name, replaced);
                }
            }
            Code::Bind => {
                let change = Bind::try_from(&bytes).ok().map(|bind| {
                    let replaced = self.context.get_portal(&bind.portal).is_some();
                    (bind.portal, replaced)
                });
                match self.bind_handler(&bytes).await {
                    Ok(Some(mapped)) => bytes = mapped,
                    // No mapping needed, don't change the bytes
                    Ok(None) => (),
                    Err(err) => {
                        match err {
                            Error::Mapping(MappingError::InvalidParameter(_)) => {
                                warn!(target: PROTOCOL,
                                    client_id = self.context.client_id,
                                    msg = "EncryptError::InvalidParameter",
                                );
                            }
                            Error::Encrypt(EncryptError::UnknownKeysetIdentifier { .. }) => {
                                warn!(target: PROTOCOL,
                                    client_id = self.context.client_id,
                                    msg = "EncryptError::UnknownKeysetIdentifier",
                                );
                            }
                            _ => {
                                warn!(target: PROTOCOL,
                                    client_id = self.context.client_id,
                                    msg = "Bind Error",
                                    err = err.to_string()
                                );
                            }
                        }
                        let portal = Bind::try_from(&bytes)
                            .map(|bind| bind.portal)
                            .unwrap_or_else(|_| Name::unnamed());
                        bytes = self.refuse(err, |refusal| refused_bind(&portal, refusal))?;
                        self.error_state = Some(ErrorState);
                    }
                }
                if let Some((portal, replaced)) = change {
                    self.context
                        .change_sent(Change::Bind, Object::Portal, portal, replaced);
                }
            }
            Code::Sync => {
                debug!(target: PROTOCOL,
                    client_id = self.context.client_id,
                    ?code,
                );

                self.context.reload_schema_if_changed().await;
            }
            Code::Close => {
                let close = Close::try_from(&bytes)?;
                let (object, replaced) = match close.target {
                    Target::Statement => (Object::Statement, self.context.is_prepared(&close.name)),
                    Target::Portal => (
                        Object::Portal,
                        self.context.get_portal(&close.name).is_some(),
                    ),
                };
                self.close_handler(&bytes).await?;
                self.context
                    .change_sent(Change::Close, object, close.name, replaced);
            }
            code => {
                debug!(target: PROTOCOL,
                    client_id = self.context.client_id,
                    msg = "Passthrough",
                    ?code,
                );
            }
        }

        self.record_forwarded(code);
        self.write_to_server(bytes).await?;
        Ok(())
    }

    /// Refuse a message with `err`, returning the `replacement` to forward in its place.
    ///
    /// PostgreSQL rejects the replacement, so it fails the batch, or the transaction, as if it
    /// had refused the message itself, and the client gets `err` in place of PostgreSQL's error.
    fn refuse(
        &mut self,
        err: Error,
        replacement: impl FnOnce(&str) -> BytesMut,
    ) -> Result<BytesMut, Error> {
        let response = BytesMut::try_from(self.error_to_response(err))?;
        let name = refusal_name();
        self.context.refuse(name.clone(), response);
        Ok(replacement(&name))
    }

    /// Track a message about to be forwarded, so each `ReadyForQuery` is matched to its batch.
    /// Must be called before the message is written.
    fn record_forwarded(&self, code: Code) {
        match code {
            Code::Unknown('d') => self.context.copy_data_sent(false),
            // CopyDone, CopyFail
            Code::Unknown('c') | Code::Unknown('f') => self.context.copy_data_sent(true),
            _ => {}
        }
        if produces_ready_for_query(code) {
            self.context.sync_sent();
        }
        if matches!(code, Code::Execute | Code::Query) {
            self.context.execution_sent();
        }
    }

    pub async fn write_to_server(&mut self, bytes: BytesMut) -> Result<(), Error> {
        debug!(target: PROTOCOL, msg = "Write to server", ?bytes);
        let sent: u64 = bytes.len() as u64;
        counter!(SERVER_BYTES_SENT_TOTAL).increment(sent);

        let start = Instant::now();
        self.server_writer.write_all(&bytes).await?;
        let duration = start.elapsed();
        if let Some(session_id) = self.context.latest_session_id() {
            self.context.add_server_write_duration(session_id, duration);
        }

        Ok(())
    }

    pub async fn terminate(&mut self) -> Result<(), Error> {
        debug!(target: PROTOCOL, msg = "Terminate server connection");
        let bytes = Terminate::message();
        self.write_to_server(bytes).await?;
        Ok(())
    }

    async fn describe_handler(&mut self, bytes: &BytesMut) -> Result<(), Error> {
        let describe = Describe::try_from(bytes)?;
        debug!(target: PROTOCOL, client_id = self.context.client_id, ?describe);
        self.context.set_describe(describe);
        Ok(())
    }

    async fn close_handler(&mut self, bytes: &BytesMut) -> Result<(), Error> {
        let close = Close::try_from(bytes)?;
        debug!(target: PROTOCOL, client_id = self.context.client_id, ?close);
        match close.target {
            Target::Portal => self.context.close_portal(&close.name),
            Target::Statement => self.context.close_statement_and_portal(&close.name),
        }
        Ok(())
    }

    async fn execute_handler(&mut self, bytes: &BytesMut) -> Result<(), Error> {
        let execute = Execute::try_from(bytes)?;
        debug!(target: PROTOCOL, client_id = self.context.client_id, ?execute);
        // If a change to this portal failed or is unanswered, PostgreSQL may run the portal it
        // replaced, whose rows need handling differently. Refuse rather than guess.
        if self.context.diverges(Object::Portal, &execute.portal) {
            return Err(MappingError::UnconfirmedPortal {
                name: execute.portal.as_str().to_owned(),
            }
            .into());
        }
        let settings = self.context.projected_settings();
        self.context
            .check_bound_settings(&execute.portal, &settings)?;
        let command = self.effective_settings_command(
            self.context.portal_settings_command(&execute.portal),
            &settings,
        )?;
        self.context
            .execute_portal(execute.portal.to_owned(), command);
        Ok(())
    }

    /// Handles PostgreSQL Query messages (simple query protocol).
    ///
    /// Processes SQL statements that may contain literal values, encrypting any literals
    /// that correspond to configured encrypted columns and transforming the SQL to use
    /// appropriate EQL functions for encrypted operations.
    ///
    /// # Simple Query Protocol
    ///
    /// The simple query protocol allows sending SQL statements as strings directly,
    /// unlike the extended query protocol which separates parsing, binding, and execution.
    /// This handler supports multiple statements separated by semicolons.
    ///
    /// # Processing Steps
    ///
    /// 1. **Parse Statements**: Split and parse multiple SQL statements
    /// 2. **Check Configuration**: Handle CipherStash-specific SET commands
    /// 3. **Type Check**: Validate statements against database schema
    /// 4. **Encrypt Literals**: Encrypt any literal values in configured columns
    /// 5. **Transform**: Apply EQL transformations to encrypted operations
    /// 6. **Rewrite**: Combine transformed statements back into single query
    ///
    /// # Configuration Commands
    ///
    /// Supports these CipherStash configuration commands:
    /// - `SET CIPHERSTASH.DISABLE_MAPPING = {true|false}` - Enable/disable encryption
    /// - `SET CIPHERSTASH.KEYSET_ID = 'uuid'` - Set encryption keyset ID
    ///
    /// # Returns
    ///
    /// - `Ok(Some(bytes))` - Transformed query that should replace the original
    /// - `Ok(None)` - No transformation needed, forward original query
    /// - `Err(error)` - Processing failed, error should be sent to client
    async fn query_handler(&mut self, bytes: &BytesMut) -> Result<Option<BytesMut>, Error> {
        let handler_start = Instant::now();
        let session_id = self.context.start_session();

        // Set protocol type for diagnostics
        self.context.update_statement_metadata(session_id, |m| {
            m.protocol = Some(ProtocolType::Simple);
        });

        let parse_timer = PhaseTimer::start();

        let mut query = Query::try_from(bytes)?;

        // Simple Query may contain many statements
        let parsed_statements = match SqlParser::parse_statements(&query.statement) {
            Ok(statements) => statements,
            // The SQL parser does not support RESET, so a Query of only RESET statements is
            // recognised separately and forwarded unchanged
            Err(err) => {
                let Some(resets) = SqlParser::parse_resets(&query.statement) else {
                    return Err(err);
                };
                self.settings_commands = resets
                    .iter()
                    .map(|reset| {
                        Ok(SettingChange::from_reset(reset)?
                            .map(SettingsCommand::Change)
                            .unwrap_or(SettingsCommand::Other))
                    })
                    .collect::<Result<_, Error>>()?;
                self.context
                    .record_parse_duration(session_id, parse_timer.elapsed());
                self.context.update_statement_metadata(session_id, |m| {
                    m.statement_type = Some(StatementType::Other);
                    m.set_multi_statement(resets.len() > 1);
                    m.set_query_fingerprint(&query.statement);
                });
                counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(resets.len() as u64);
                self.context
                    .add_portal(Name::unnamed(), Portal::passthrough(Some(session_id)));
                self.context.set_execute(Name::unnamed(), Some(session_id));
                return Ok(None);
            }
        };
        self.deallocations = parsed_statements
            .iter()
            .filter_map(to_deallocation)
            .collect();
        // The settings each statement runs with: those PostgreSQL will have once the commands
        // sent before it succeed. If one fails, PostgreSQL skips the rest of the Query.
        let mut settings = self.context.projected_settings();
        let mut statement_settings = Vec::with_capacity(parsed_statements.len());
        self.settings_commands = Vec::with_capacity(parsed_statements.len());
        for statement in &parsed_statements {
            let command =
                self.effective_settings_command(self.settings_command(statement)?, &settings)?;
            settings.project(&command);
            statement_settings.push((settings.unsafe_disable_mapping(), settings.keyset()));
            self.settings_commands.push(command);
        }
        let mut transformed_statements = vec![];

        debug!(target: MAPPER,
            client_id = self.context.client_id,
            statements = parsed_statements.len(),
        );

        let mut portal = Portal::passthrough(Some(session_id));
        let mut encrypted = false;
        // Whether a statement so far needs mapping
        let mut mapped = false;
        let mut parse_duration_recorded = false;

        for (index, (statement, (mapping_disabled, keyset))) in parsed_statements
            .iter()
            .zip(&statement_settings)
            .enumerate()
        {
            let mapping_disabled = *mapping_disabled;
            // Every statement is forwarded, so PostgreSQL answers each settings command
            if mapping_disabled {
                warn!(msg = "Encrypted statement mapping is not enabled");
                counter!(STATEMENTS_PASSTHROUGH_MAPPING_DISABLED_TOTAL).increment(1);
                counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
                transformed_statements.push(statement.clone());
                continue;
            }

            self.check_for_schema_change(statement);
            self.check_copy(statement)?;

            if !eql_mapper::requires_type_check(statement) {
                counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
                transformed_statements.push(statement.clone());
                continue;
            }

            let typed_statement = match self.type_check(statement) {
                Ok(ts) => ts,
                Err(err) => {
                    // The type-check fallback forwards the Query as the client wrote it, so it
                    // must not carry a statement that needs mapping, or a write Proxy cannot
                    // type check: their values would reach PostgreSQL as plaintext
                    if self.context.mapping_errors_enabled()
                        || mapped
                        || self.may_write_encrypted(statement)
                    {
                        return Err(err);
                    }
                    // The settings commands after this statement still run, in order. A COPY
                    // after it is still checked.
                    for (statement, (mapping_disabled, _)) in parsed_statements
                        .iter()
                        .zip(&statement_settings)
                        .skip(index + 1)
                    {
                        // A `CREATE` after the failed statement is not recorded. PostgreSQL
                        // stops at the statement if it rejects it too, but runs the `CREATE` if
                        // only Proxy failed to type check it, so a later statement may refer to
                        // a table Proxy does not know. A write to one is refused.
                        if *mapping_disabled {
                            continue;
                        }
                        self.check_copy(statement)?;
                        if !eql_mapper::requires_type_check(statement) {
                            continue;
                        }
                        match self.type_check(statement) {
                            Ok(typed_statement) => {
                                if self
                                    .to_encryptable_statement(&typed_statement, vec![])?
                                    .is_some()
                                {
                                    return Err(err);
                                }
                            }
                            Err(err) if self.may_write_encrypted(statement) => return Err(err),
                            Err(_) => (),
                        }
                    }
                    return Ok(None);
                }
            };

            match self.to_encryptable_statement(&typed_statement, vec![])? {
                Some(encryptable) => {
                    debug!(target: MAPPER,
                        client_id = self.context.client_id,
                        msg = "Encryptable Statement",
                    );

                    let mut transformed = None;
                    if typed_statement.requires_transform() {
                        // Record parse duration before encryption work starts
                        if !parse_duration_recorded {
                            self.context
                                .record_parse_duration(session_id, parse_timer.elapsed());
                            parse_duration_recorded = true;
                        }

                        let encrypted_literals = self
                            .encrypt_literals(
                                session_id,
                                keyset.clone(),
                                &typed_statement,
                                &encryptable.literal_columns,
                            )
                            .await?;

                        transformed = self
                            .transform_statement(&typed_statement, &encrypted_literals)
                            .await?;
                    }
                    match transformed {
                        Some(transformed_statement) => {
                            debug!(target: MAPPER,
                                client_id = self.context.client_id,
                                transformed_statement = ?transformed_statement,
                            );

                            transformed_statements.push(transformed_statement);
                            encrypted = true;
                        }
                        None => transformed_statements.push(statement.clone()),
                    }

                    counter!(STATEMENTS_ENCRYPTED_TOTAL).increment(1);

                    // Set Encrypted portal and mark as mapped
                    mapped = true;
                    portal = Portal::encrypted(Arc::new(encryptable), Some(session_id));
                    self.context.update_statement_metadata(session_id, |m| {
                        m.encrypted = true;
                    });
                }
                None => {
                    debug!(target: MAPPER,
                        client_id = self.context.client_id,
                        msg = "Passthrough Statement"
                    );
                    counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
                    transformed_statements.push(statement.clone());
                }
            };
        }

        // Proxy writes out each statement again when it rewrites a Query, and a `COPY` is not
        // tested in a rewritten Query, so it must be sent in a Query of its own. Refused before the
        // portal is added, so nothing is left to describe the results of a later Query.
        if encrypted
            && parsed_statements
                .iter()
                .any(|statement| matches!(statement, ast::Statement::Copy { .. }))
        {
            return Err(MappingError::CopyWithEncryptedStatement.into());
        }

        // Record parse/typecheck duration (if not already recorded before encryption)
        if !parse_duration_recorded {
            self.context
                .record_parse_duration(session_id, parse_timer.elapsed());
        }

        // Set statement type based on parsed statements
        let statement_type = if parsed_statements.len() == 1 {
            parsed_statements
                .first()
                .map(StatementType::from_statement)
                .unwrap_or(StatementType::Other)
        } else {
            StatementType::Other
        };
        self.context.update_statement_metadata(session_id, |m| {
            m.statement_type = Some(statement_type);
            m.set_multi_statement(parsed_statements.len() > 1);
        });

        // Set query fingerprint
        self.context.update_statement_metadata(session_id, |m| {
            m.set_query_fingerprint(&query.statement);
        });

        self.context.add_portal(Name::unnamed(), portal);
        self.context.set_execute(Name::unnamed(), Some(session_id));

        if encrypted {
            let transformed_statement = transformed_statements
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(";");

            query.rewrite(transformed_statement.to_string());

            let bytes = BytesMut::try_from(query)?;
            let handler_duration = handler_start.elapsed();
            debug!(
                target: MAPPER,
                client_id = self.context.client_id,
                msg = "Rewrite Query",
                transformed_statement = transformed_statement.to_string(),
                duration_ms = handler_duration.as_millis(),
                bytes = ?bytes,
            );
            if handler_duration.as_millis() > 100 {
                warn!(
                    client_id = self.context.client_id,
                    msg = "Slow query handler processing",
                    duration_ms = handler_duration.as_millis(),
                );
            }
            Ok(Some(bytes))
        } else {
            let handler_duration = handler_start.elapsed();
            if handler_duration.as_millis() > 50 {
                debug!(
                    client_id = self.context.client_id,
                    msg = "Query handler processing time",
                    duration_ms = handler_duration.as_millis(),
                );
            }
            Ok(None)
        }
    }

    /// Encrypts literal values found in SQL statements.
    ///
    /// Takes literal values extracted from SQL statements and encrypts those that
    /// correspond to configured encrypted columns using the current keyset ID.
    /// This is used for simple queries where values are embedded directly in SQL.
    ///
    /// # Arguments
    ///
    /// * `typed_statement` - Type-checked statement containing literal value metadata
    /// * `literal_columns` - Column configurations for each literal (Some if encrypted, None if not)
    ///
    /// # Process
    ///
    /// 1. Extract literal values from the typed statement
    /// 2. Convert values to appropriate plaintext types based on column config
    /// 3. Batch encrypt all values using the current keyset ID
    /// 4. Record encryption metrics and timing
    ///
    /// # Returns
    ///
    /// Vector of encrypted values corresponding to each literal, with `None` for
    /// literals that don't require encryption and `Some(EqlCiphertext)` for encrypted values.
    async fn encrypt_literals(
        &mut self,
        session_id: SessionId,
        keyset_id: Option<KeysetIdentifier>,
        typed_statement: &TypeCheckedStatement<'_>,
        literal_columns: &Vec<Option<Column>>,
    ) -> Result<Vec<Option<EqlCiphertext>>, Error> {
        let literal_values = typed_statement.literal_values();
        if literal_values.is_empty() {
            debug!(target: MAPPER,
                client_id = self.context.client_id,
                msg = "No literals to encrypt"
            );
            return Ok(vec![]);
        }

        let plaintexts = literals_to_plaintext(literal_values, literal_columns)?;

        let start = Instant::now();

        let encrypted = self
            .context
            .encrypt(keyset_id, plaintexts, literal_columns)
            .await
            .inspect_err(|_| {
                counter!(ENCRYPTION_ERROR_TOTAL).increment(1);
            })?;

        debug!(target: MAPPER,
            client_id = self.context.client_id,
            ?literal_columns,
            ?encrypted
        );

        let duration = Instant::now().duration_since(start);

        // Add to phase timing diagnostics (accumulate)
        self.context.add_encrypt_duration(session_id, duration);

        // Update metadata with encrypted values count
        let encrypted_count = encrypted.iter().filter(|e| e.is_some()).count();
        self.context.update_statement_metadata(session_id, |m| {
            m.encrypted = true;
            m.set_encrypted_values_count(encrypted_count);
        });

        counter!(ENCRYPTION_REQUESTS_TOTAL).increment(1);
        counter!(ENCRYPTED_VALUES_TOTAL).increment(encrypted_count as u64);
        histogram!(ENCRYPTION_DURATION_SECONDS).record(duration);

        Ok(encrypted)
    }

    ///
    /// Transforms a typed statement
    ///  - rewrites any encrypted literal values
    ///  - wraps any nodes in appropriate EQL function
    ///
    async fn transform_statement(
        &mut self,
        typed_statement: &TypeCheckedStatement<'_>,
        encrypted_literals: &Vec<Option<EqlCiphertext>>,
    ) -> Result<Option<ast::Statement>, Error> {
        // Convert literals to ast Expr
        let mut encrypted_expressions = vec![];
        for encrypted in encrypted_literals {
            let e = match encrypted {
                Some(en) => Some(to_json_literal_value(&en)?),
                None => None,
            };
            encrypted_expressions.push(e);
        }

        // Map encrypted literal values back to the Expression nodes.
        // Filter out the Null/None values to only include literals that have been encrypted
        let encrypted_nodes = typed_statement
            .literals
            .iter()
            .zip(encrypted_expressions)
            .filter_map(|((_, original_node), en)| en.map(|en| (NodeKey::new(*original_node), en)))
            .collect::<HashMap<_, _>>();

        debug!(target: MAPPER,
            client_id = self.context.client_id,
            literals = encrypted_nodes.len(),
        );

        if !typed_statement.requires_transform() {
            return Ok(None);
        }

        let transformed_statement = typed_statement
            .transform(encrypted_nodes)
            .map_err(|e| MappingError::StatementCouldNotBeTransformed(e.to_string()))?;

        Ok(Some(transformed_statement))
    }

    /// Handles PostgreSQL Parse messages for the extended query protocol.
    ///
    /// Parse messages contain SQL statements with parameter placeholders ($1, $2, etc.)
    /// that will be bound with actual values in subsequent Bind messages. This handler
    /// analyzes the SQL, performs any necessary transformations for encrypted columns,
    /// and stores the statement metadata for later use.
    ///
    /// # Extended Query Protocol
    ///
    /// The extended query protocol consists of:
    /// 1. **Parse** - Prepare SQL statement with parameters (this handler)
    /// 2. **Bind** - Bind parameter values to prepared statement
    /// 3. **Execute** - Execute the bound statement
    ///
    /// # Statement Naming
    ///
    /// - **Named statements**: Can be reused across multiple Bind/Execute cycles
    /// - **Unnamed statement**: Temporary statement that gets replaced by subsequent Parse messages
    ///
    /// # Processing Steps
    ///
    /// 1. **Parse SQL**: Convert SQL string to AST representation
    /// 2. **Configuration**: Handle CipherStash SET commands (keyset ID, mapping toggle)
    /// 3. **Type Checking**: Validate statement against database schema
    /// 4. **Metadata Collection**: Extract parameter and projection column information
    /// 5. **Transformation**: Apply EQL transformations for encrypted operations
    /// 6. **Storage**: Store statement metadata in context for later Bind operations
    ///
    /// # Parameter Type Handling
    ///
    /// Parameter types can be specified in the Parse message, overriding schema-derived types.
    /// This is important for proper parameter encoding/decoding during Bind operations.
    ///
    /// # Returns
    ///
    /// - `Ok(Some(bytes))` - Modified Parse message with transformed SQL/parameters
    /// - `Ok(None)` - No transformation needed, forward original message
    /// - `Err(error)` - Processing failed, error should be sent to client
    async fn parse_handler(&mut self, bytes: &BytesMut) -> Result<Option<BytesMut>, Error> {
        let session_id = self.context.start_session();

        // Set protocol type
        self.context.update_statement_metadata(session_id, |m| {
            m.protocol = Some(ProtocolType::Extended);
        });

        let parse_timer = PhaseTimer::start();

        let mut message = Parse::try_from(bytes)?;
        self.context
            .set_statement_session(message.name.to_owned(), session_id);

        debug!(
            target: PROTOCOL,
            client_id = self.context.client_id,
            parse = ?message
        );

        let statement = match SqlParser::parse_statement(&message.statement) {
            Ok(statement) => statement,
            // The SQL parser does not support RESET, so it is recognised separately and
            // forwarded unchanged
            Err(err) => {
                let resets = SqlParser::parse_resets(&message.statement);
                let Some([reset]) = resets.as_deref() else {
                    return Err(err);
                };
                let command = SettingChange::from_reset(reset)?
                    .map(SettingsCommand::Change)
                    .unwrap_or(SettingsCommand::Other);
                self.context
                    .set_statement_deallocation(message.name.to_owned(), None);
                self.context
                    .set_statement_settings(message.name.to_owned(), command);
                self.context
                    .set_prepared_settings(message.name.to_owned(), None);
                self.context.update_statement_metadata(session_id, |m| {
                    m.statement_type = Some(StatementType::Other);
                    m.set_query_fingerprint(&message.statement);
                });
                counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
                return Ok(None);
            }
        };
        self.context
            .set_statement_deallocation(message.name.to_owned(), to_deallocation(&statement));
        // A settings command takes effect each time the statement is executed and PostgreSQL
        // confirms it, as PostgreSQL only prepares it here. A SET Proxy would refuse is refused
        // now.
        let settings = self.context.projected_settings();
        // A keyset SET Proxy ignores while mapping is disabled is checked again each time it runs
        let command = self.settings_command(&statement)?;
        self.effective_settings_command(command.clone(), &settings)?;
        self.context
            .set_statement_settings(message.name.to_owned(), command);
        // A statement Proxy maps or checks against the schema, including a COPY ... FROM, runs
        // only under the settings it was prepared under
        let prepared =
            eql_mapper::requires_schema(&statement).then(|| EffectiveSettings::new(&settings));
        self.context
            .set_prepared_settings(message.name.to_owned(), prepared);

        if settings.unsafe_disable_mapping() {
            warn!(msg = "Encrypted statement mapping is not enabled");
            counter!(STATEMENTS_PASSTHROUGH_MAPPING_DISABLED_TOTAL).increment(1);
            counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
            return Ok(None);
        }

        self.check_for_schema_change(&statement);
        self.check_copy(&statement)?;

        if !eql_mapper::requires_type_check(&statement) {
            counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
            return Ok(None);
        }

        let typed_statement = match self.type_check(&statement) {
            Ok(ts) => ts,
            Err(err) => {
                if self.context.mapping_errors_enabled() || self.may_write_encrypted(&statement) {
                    return Err(err);
                }
                return Ok(None);
            }
        };

        // Capture the parse message param_types
        // These override the underlying column type
        let param_types = message.param_types.clone();

        let mut parse_duration_recorded = false;

        match self.to_encryptable_statement(&typed_statement, param_types)? {
            Some(statement) => {
                if typed_statement.requires_transform() {
                    // Record parse duration before encryption work starts
                    self.context
                        .record_parse_duration(session_id, parse_timer.elapsed());
                    parse_duration_recorded = true;

                    let encrypted_literals = self
                        .encrypt_literals(
                            session_id,
                            settings.keyset(),
                            &typed_statement,
                            &statement.literal_columns,
                        )
                        .await?;

                    if let Some(transformed_statement) = self
                        .transform_statement(&typed_statement, &encrypted_literals)
                        .await?
                    {
                        debug!(target: MAPPER,
                            client_id = self.context.client_id,
                            transformed_statement = ?transformed_statement,
                        );

                        message.rewrite_statement(transformed_statement.to_string());
                    }
                }

                counter!(STATEMENTS_ENCRYPTED_TOTAL).increment(1);

                message.rewrite_param_types(&statement.param_columns);
                if statement.literal_columns.iter().any(Option::is_some) {
                    self.context.set_prepared_encrypted_literals(&message.name);
                }
                self.context
                    .add_statement(message.name.to_owned(), statement);
            }
            _ => {
                debug!(target: MAPPER,
                    client_id = self.context.client_id,
                    msg = "Passthrough Parse"
                );
                counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
            }
        }

        // Record parse duration (if not already recorded before encryption)
        if !parse_duration_recorded {
            self.context
                .record_parse_duration(session_id, parse_timer.elapsed());
        }

        // Set statement type and fingerprint
        self.context.update_statement_metadata(session_id, |m| {
            m.statement_type = Some(StatementType::from_statement(&statement));
            m.set_query_fingerprint(&message.statement);
        });

        if message.requires_rewrite() {
            let bytes = BytesMut::try_from(message)?;

            debug!(target: MAPPER,
                client_id = self.context.client_id,
                msg = "Rewrite Parse",
                bytes = ?bytes);

            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    /// Whether `statement` writes rows while encrypted columns are configured, to a table Proxy
    /// does not know has no encrypted columns. Such a write is refused when it fails type checking,
    /// whatever the mapping errors setting, as it may put plaintext in an encrypted column.
    fn may_write_encrypted(&self, statement: &ast::Statement) -> bool {
        if self.context.is_passthrough() || !eql_mapper::writes_data(statement) {
            return false;
        }
        let Some(targets) = eql_mapper::write_targets(statement) else {
            return true;
        };
        targets.iter().any(|target| {
            let Some(tables) = self.known_tables(target) else {
                return true;
            };
            tables.iter().any(|table| {
                // A table with no columns Proxy knows, such as one created with `AS`
                table.columns.is_empty()
                    || table
                        .columns
                        .iter()
                        .any(|column| !matches!(column.kind, eql_mapper::ColumnKind::Native))
            })
        })
    }

    ///
    /// Check the Statement AST for DDL
    /// Sets a schema changed flag in the Context
    ///
    ///
    fn check_for_schema_change(&self, statement: &ast::Statement) {
        let schema_changed = eql_mapper::collect_ddl(self.context.get_table_resolver(), statement);

        if schema_changed {
            self.context.set_schema_changed();
        }
    }

    /// Refuse a `COPY` that would send plaintext to an encrypted column, as Proxy does not
    /// encrypt copy data: a `COPY ... FROM` into an encrypted column, and a `COPY` of a query
    /// that writes, as Proxy does not type check the query of a `COPY ... TO`. Without a column
    /// list, a `COPY ... FROM` fills every column.
    ///
    /// A `COPY ... FROM` into a table or column Proxy does not know, or into a table name that
    /// more than one schema has, is refused, as Proxy cannot tell whether it is encrypted. With no
    /// encrypted columns configured, every `COPY` is forwarded.
    fn check_copy(&self, statement: &ast::Statement) -> Result<(), Error> {
        let ast::Statement::Copy { source, to, .. } = statement else {
            return Ok(());
        };
        if self.context.is_passthrough() {
            return Ok(());
        }
        match source {
            ast::CopySource::Query(query) if writes(query) => {
                Err(MappingError::CopyOfQueryThatWrites.into())
            }
            ast::CopySource::Table {
                table_name,
                columns,
            } if !to => self.check_copy_into(table_name, columns),
            _ => Ok(()),
        }
    }

    /// The tables Proxy knows that `table_name` may name, or `None` if it knows none, or does not
    /// know their columns.
    ///
    /// The schema Proxy loads has the tables of every schema by name, without the schema. A table
    /// created or changed on this connection is known by the name it was given. Proxy records it
    /// before PostgreSQL runs the statement, which may then not create it, as with
    /// `CREATE TABLE IF NOT EXISTS`, or roll it back. So both the table created with that name and
    /// the loaded table of that name are returned.
    fn known_tables(&self, table_name: &ast::ObjectName) -> Option<Vec<Arc<eql_mapper::Table>>> {
        let resolver = self.context.get_table_resolver();
        let name = ast::ObjectName(table_name.0.last().cloned().into_iter().collect());
        let tables: Vec<_> = [
            resolver.resolve_table(table_name),
            resolver.resolve_loaded_table(&name),
        ]
        .into_iter()
        .flatten()
        .collect();

        // The parser reads the `LIKE` clause of `CREATE TABLE t (LIKE u)` as a column named
        // `LIKE`, so Proxy does not know the columns it copies. PostgreSQL reserves `LIKE`, so an
        // unquoted column of that name is always the clause.
        let created_like = tables.iter().any(|table| {
            table.columns.iter().any(|column| {
                column.name.quote_style.is_none() && column.name.value.eq_ignore_ascii_case("like")
            })
        });
        (!tables.is_empty() && !created_like).then_some(tables)
    }

    /// Refuse a `COPY ... FROM` into `columns` of `table_name` unless Proxy knows none of them is
    /// encrypted, in either of the [`Self::known_tables`] of that name.
    fn check_copy_into(
        &self,
        table_name: &ast::ObjectName,
        columns: &[ast::Ident],
    ) -> Result<(), Error> {
        let unknown = || MappingError::CopyIntoUnknownTable {
            table: table_name.to_string(),
        };
        let Some(tables) = self.known_tables(table_name) else {
            return Err(unknown().into());
        };

        let mut targets = vec![];
        if columns.is_empty() {
            for table in &tables {
                targets.extend(table.columns.iter().map(|column| (table, column.clone())));
            }
        } else {
            for name in columns {
                let found: Vec<_> = tables
                    .iter()
                    .filter_map(|table| Some((table, table.get_column(name).ok()?)))
                    .collect();
                if found.is_empty() {
                    return Err(unknown().into());
                }
                targets.extend(found);
            }
        }
        // A table with no columns Proxy knows, such as one created with `AS`
        if targets.is_empty() {
            return Err(unknown().into());
        }

        match targets
            .iter()
            .find(|(_, column)| matches!(column.kind, eql_mapper::ColumnKind::Eql(_)))
        {
            Some((table, column)) => Err(MappingError::CopyIntoEncryptedColumn {
                table: table.name.value.clone(),
                column: column.name.value.clone(),
            }
            .into()),
            None => Ok(()),
        }
    }

    /// The settings command `statement` runs.
    ///
    /// Refuses a `SET CIPHERSTASH.*` Proxy cannot honour: an unknown setting or a value it cannot
    /// interpret.
    fn settings_command(&self, statement: &ast::Statement) -> Result<SettingsCommand, Error> {
        let command = SettingsCommand::parse(statement)?;
        match &command {
            SettingsCommand::Change(SettingChange::Keyset(scope, keyset_identifier)) => info!(
                msg = "SET CIPHERSTASH.KEYSET",
                ?scope,
                keyset_identifier = keyset_identifier.to_string()
            ),
            SettingsCommand::Change(SettingChange::Mapping(scope, mapping_disabled)) => warn!(
                msg = "SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING",
                ?scope,
                mapping_disabled
            ),
            _ => (),
        }
        Ok(command)
    }

    /// The settings command `command` runs as when it runs under `settings`.
    ///
    /// With a `default_keyset_id` configured, a keyset `SET` is refused while mapping is enabled.
    /// While mapping is disabled it is passed through and ignored, as before.
    fn effective_settings_command(
        &self,
        command: SettingsCommand,
        settings: &ConnectionSettings,
    ) -> Result<SettingsCommand, Error> {
        match command {
            SettingsCommand::Change(SettingChange::Keyset(..))
                if self.context.default_keyset_id().is_some() =>
            {
                if settings.unsafe_disable_mapping() {
                    return Ok(SettingsCommand::Other);
                }
                debug!(target: MAPPER,
                    client_id = self.context.client_id,
                    default_keyset_id = ?self.context.default_keyset_id(),
                    ?command
                );
                Err(EncryptError::UnexpectedSetKeyset.into())
            }
            command => Ok(command),
        }
    }

    ///
    /// Creates a Statement from an EQL Mapper Typed Statement
    /// Returned Statement contains the Column configuration for any encrypted columns in params, literals and projection.
    /// Returns `None` if the Statement is not Encryptable
    ///
    fn to_encryptable_statement(
        &self,
        typed_statement: &TypeCheckedStatement<'_>,
        param_types: Vec<i32>,
    ) -> Result<Option<Statement>, Error> {
        let param_columns = self.context.get_param_columns(typed_statement)?;
        let projection_columns = self.context.get_projection_columns(typed_statement)?;
        let literal_columns = self.context.get_literal_columns(typed_statement)?;

        let no_encrypted_param_columns = param_columns.iter().all(|c| c.is_none());
        let no_encrypted_projection_columns = projection_columns.iter().all(|c| c.is_none());

        if (param_columns.is_empty() || no_encrypted_param_columns)
            && (projection_columns.is_empty() || no_encrypted_projection_columns)
            && !typed_statement.requires_transform()
        {
            return Ok(None);
        }

        debug!(target: MAPPER,
            client_id = self.context.client_id,
            msg = "Encryptable Statement",
            param_columns = ?param_columns,
            projection_columns = ?projection_columns,
            literal_columns = ?literal_columns,
        );

        let statement = Statement::new(
            param_columns.to_owned(),
            projection_columns.to_owned(),
            literal_columns.to_owned(),
            param_types,
        );

        Ok(Some(statement))
    }

    /// Handles PostgreSQL Bind messages for the extended query protocol.
    ///
    /// Bind messages contain parameter values that are bound to prepared statements
    /// created by previous Parse messages. This handler encrypts parameter values
    /// that correspond to configured encrypted columns and creates a portal for
    /// later execution.
    ///
    /// # Extended Query Protocol Flow
    ///
    /// ```text
    /// Parse    -> Bind         -> Execute
    /// SQL+$1   -> $1='value'   -> Run query
    /// ```
    ///
    /// # Processing Steps
    ///
    /// 1. **Statement Lookup**: Retrieve prepared statement metadata from context
    /// 2. **Parameter Processing**: For each parameter that maps to an encrypted column:
    ///    - Decode parameter value from PostgreSQL wire format
    ///    - Convert to appropriate plaintext type based on column configuration
    ///    - Encrypt using current keyset ID
    ///    - Re-encode in PostgreSQL wire format
    /// 3. **Portal Creation**: Create portal with encryption metadata for Execute phase
    /// 4. **Result Format**: Handle result column format codes for decryption
    ///
    /// # Portal Management
    ///
    /// Portals link Bind operations to Execute operations and carry:
    /// - Statement metadata (parameter/projection column configurations)
    /// - Result format codes (text vs binary encoding)
    /// - Encryption state (whether decryption will be needed)
    ///
    /// # Parameter Encryption
    ///
    /// Only parameters that correspond to configured encrypted columns are processed.
    /// Other parameters are forwarded unchanged to maintain compatibility with
    /// standard PostgreSQL operations.
    ///
    /// # Returns
    ///
    /// - `Ok(Some(bytes))` - Modified Bind message with encrypted parameter values
    /// - `Ok(None)` - No parameter encryption needed, forward original message
    /// - `Err(error)` - Processing failed, error should be sent to client
    async fn bind_handler(&mut self, bytes: &BytesMut) -> Result<Option<BytesMut>, Error> {
        // If a change to this statement failed or is unanswered, PostgreSQL may bind the statement
        // it replaced. Its values may need encrypting differently, and a setting it changes, such
        // as turning mapping back on, would not be tracked. Refuse rather than guess, also while
        // mapping is disabled on the connection.
        let statement = Bind::try_from(bytes)?.prepared_statement;
        if self.context.diverges(Object::Statement, &statement) {
            return Err(MappingError::UnconfirmedPreparedStatement {
                name: statement.as_str().to_owned(),
            }
            .into());
        }
        let settings = self.context.projected_settings();
        if settings.unsafe_disable_mapping() {
            if let Ok(bind) = Bind::try_from(bytes) {
                self.context.bind_prepared_settings(
                    &bind.portal,
                    &bind.prepared_statement,
                    &settings,
                    false,
                )?;
                self.context
                    .bind_portal_deallocation(&bind.portal, &bind.prepared_statement);
                self.context
                    .bind_portal_settings(&bind.portal, &bind.prepared_statement);
            }
            warn!(msg = "Encrypted statement mapping is not enabled");
            counter!(STATEMENTS_PASSTHROUGH_MAPPING_DISABLED_TOTAL).increment(1);
            counter!(STATEMENTS_PASSTHROUGH_TOTAL).increment(1);
            return Ok(None);
        }

        let mut bind = Bind::try_from(bytes)?;

        // Proxy stores a Statement only for statements that touch encrypted columns, so a name it
        // has no Parse for could be one whose values must be encrypted. Refuse it rather than
        // send the values as they are.
        if !self.context.is_prepared(&bind.prepared_statement) {
            return Err(MappingError::UnknownPreparedStatement {
                name: bind.prepared_statement.as_str().to_owned(),
            }
            .into());
        }

        let statement = self.context.get_statement(&bind.prepared_statement);
        let encrypted_values = statement
            .as_ref()
            .is_some_and(|statement| statement.param_columns.iter().any(Option::is_some));
        self.context.bind_prepared_settings(
            &bind.portal,
            &bind.prepared_statement,
            &settings,
            encrypted_values,
        )?;
        self.context
            .bind_portal_deallocation(&bind.portal, &bind.prepared_statement);
        self.context
            .bind_portal_settings(&bind.portal, &bind.prepared_statement);

        let session_id = self
            .context
            .get_statement_session_or_latest(&bind.prepared_statement);

        // Track param bytes for diagnostics
        let param_bytes: usize = bind.param_values.iter().map(|p| p.bytes.len()).sum();
        self.context
            .with_session(session_id, |m| m.metadata.set_param_bytes(param_bytes));

        debug!(target: PROTOCOL, client_id = self.context.client_id, bind = ?bind);

        let mut portal = Portal::passthrough(session_id);

        if let Some(statement) = statement {
            debug!(target:MAPPER, client_id = self.context.client_id, ?statement);

            if statement.has_params() {
                let encrypted = self
                    .encrypt_params(session_id, settings.keyset(), &bind, &statement)
                    .await?;
                bind.rewrite(encrypted)?;
            }
            if statement.has_projection() {
                portal = Portal::encrypted_with_format_codes(
                    statement,
                    bind.result_columns_format_codes.to_owned(),
                    session_id,
                );
                self.context
                    .with_session(session_id, |m| m.metadata.encrypted = true);
            }
        };

        debug!(target: MAPPER, client_id = self.context.client_id, portal = ?portal);
        self.context.add_portal(bind.portal.to_owned(), portal);

        if bind.requires_rewrite() {
            let bytes = BytesMut::try_from(bind)?;
            debug!(
                target: MAPPER,
                client_id = self.context.client_id,
                msg = "Rewrite Bind",
                bytes = ?bytes
            );

            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    ///
    /// Encrypt Bind Params
    /// Bind holds the params.
    /// Statement holds the column configuration and param types.
    ///
    /// Params are converted to plaintext using the column configuration and any `postgres_param_types` specified on Parse.
    ///
    async fn encrypt_params(
        &mut self,
        session_id: Option<SessionId>,
        keyset_id: Option<KeysetIdentifier>,
        bind: &Bind,
        statement: &Statement,
    ) -> Result<Vec<Option<crate::EqlCiphertext>>, Error> {
        let plaintexts =
            bind.to_plaintext(&statement.param_columns, &statement.postgres_param_types)?;

        debug!(target: MAPPER, client_id = self.context.client_id, plaintexts = ?plaintexts);

        let start = Instant::now();

        let encrypted = self
            .context
            .encrypt(keyset_id, plaintexts, &statement.param_columns)
            .await
            .inspect_err(|_| {
                counter!(ENCRYPTION_ERROR_TOTAL).increment(1);
            })?;

        let duration = Instant::now().duration_since(start);

        // Record timing and metadata for this encryption operation
        let encrypted_count = encrypted.iter().filter(|e| e.is_some()).count();
        self.context.with_session(session_id, |m| {
            // Add to phase timing diagnostics (accumulate)
            m.phase_timing.add_encrypt(duration);
            // Always update metadata for slow-statement logging
            m.metadata.encrypted = true;
            m.metadata.set_encrypted_values_count(encrypted_count);
        });

        // Prometheus metrics remain gated
        if self.context.prometheus_enabled() {
            counter!(ENCRYPTION_REQUESTS_TOTAL).increment(1);
            counter!(ENCRYPTED_VALUES_TOTAL).increment(encrypted_count as u64);
            histogram!(ENCRYPTION_DURATION_SECONDS).record(duration);
        }

        Ok(encrypted)
    }

    fn type_check<'a>(
        &self,
        statement: &'a ast::Statement,
    ) -> Result<TypeCheckedStatement<'a>, Error> {
        match eql_mapper::type_check(self.context.get_table_resolver(), statement) {
            Ok(typed_statement) => {
                debug!(target: MAPPER,
                    client_id = self.context.client_id,
                    typed_statement = ?typed_statement
                );

                Ok(typed_statement)
            }
            Err(EqlMapperError::InternalError(str)) => {
                warn!(
                    client_id = self.context.client_id,
                    msg = "Internal Error in EQL Mapper",
                    mapping_errors_enabled = self.context.mapping_errors_enabled(),
                    error = str,
                );
                counter!(STATEMENTS_UNMAPPABLE_TOTAL).increment(1);
                Err(MappingError::Internal(str).into())
            }
            Err(err) => {
                warn!(
                    client_id = self.context.client_id,
                    msg = "Unmappable statement",
                    mapping_errors_enabled = self.context.mapping_errors_enabled(),
                    error = err.to_string(),
                );
                counter!(STATEMENTS_UNMAPPABLE_TOTAL).increment(1);
                Err(MappingError::StatementCouldNotBeTypeChecked(err.to_string()).into())
            }
        }
    }

    /// TODO output err as structured data.
    ///      err can carry any additional context from caller
    fn to_database_exception(&self, err: Error) -> Result<BytesMut, Error> {
        error!(client_id = self.context.client_id, msg = err.to_string(), error = ?err);

        // This *should* be sufficient for escaping error messages as we're only
        // using the string literal, and not identifiers
        let quoted_error = quote_literal(format!("{err}").as_str());
        let content = format!("DO $$ BEGIN RAISE EXCEPTION {quoted_error}; END; $$;");

        debug!(
            target: MAPPER,
            client_id = self.context.client_id,
            msg = "Frontend exception",
            error = err.to_string()
        );

        let query = Query::new(content);
        let bytes = BytesMut::try_from(query)?;

        Ok(bytes)
    }
}

/// Whether `query` writes: it is, or has a `WITH` query that is, an `INSERT`, `UPDATE` or
/// `DELETE`. PostgreSQL allows a statement that writes only there.
fn writes(query: &ast::Query) -> bool {
    fn body_writes(body: &ast::SetExpr) -> bool {
        match body {
            ast::SetExpr::Insert(_) | ast::SetExpr::Update(_) | ast::SetExpr::Delete(_) => true,
            ast::SetExpr::Query(query) => writes(query),
            ast::SetExpr::SetOperation { left, right, .. } => {
                body_writes(left) || body_writes(right)
            }
            ast::SetExpr::Select(_) | ast::SetExpr::Values(_) | ast::SetExpr::Table(_) => false,
        }
    }
    query
        .with
        .iter()
        .flat_map(|with| &with.cte_tables)
        .any(|cte| writes(&cte.query))
        || body_writes(&query.body)
}

/// `Sync`, `Query` and `FunctionCall` are each answered with exactly one `ReadyForQuery`
fn produces_ready_for_query(code: Code) -> bool {
    matches!(code, Code::Sync | Code::Query | Code::Unknown('F'))
}

/// The prepared statements a `DEALLOCATE` or `DISCARD ALL` statement removes, if any
fn to_deallocation(statement: &ast::Statement) -> Option<Deallocation> {
    match statement {
        ast::Statement::Deallocate { name, .. } => {
            if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("all") {
                Some(Deallocation::AllStatements)
            } else if name.quote_style.is_none() {
                // Unquoted identifiers are folded to lower case by PostgreSQL
                Some(Deallocation::Statement(Name::from(
                    // (ASCII letters only, as `downcase_identifier` does for UTF-8)
                    name.value.to_ascii_lowercase().as_str(),
                )))
            } else {
                Some(Deallocation::Statement(Name::from(name.value.as_str())))
            }
        }
        ast::Statement::Discard {
            object_type: ast::DiscardObject::ALL,
        } => Some(Deallocation::AllStatements),
        _ => None,
    }
}

fn literals_to_plaintext(
    literals: &Vec<(EqlTerm, &ast::Value)>,
    literal_columns: &Vec<Option<Column>>,
) -> Result<Vec<Option<Plaintext>>, Error> {
    let plaintexts = literals
        .iter()
        .zip(literal_columns)
        .map(|((_, val), col)| match col {
            Some(col) => literal_from_sql(val, col.eql_term(), col.cast_type()).map_err(|err| {
                debug!(
                    target: MAPPER,
                    msg = "Could not convert literal value",
                    value = ?val,
                    cast_type = ?col.cast_type(),
                    error = err.to_string()
                );
                MappingError::InvalidParameter(Box::new(col.to_owned()))
            }),
            None => Ok(None),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(plaintexts)
}

fn to_json_literal_value<T>(literal: &T) -> Result<Value, Error>
where
    T: ?Sized + Serialize,
{
    Ok(serde_json::to_string(literal).map(Value::SingleQuotedString)?)
}

/// Implementation of PostgreSQL error handling for the Frontend component.
impl<R, W, S> PostgreSqlErrorHandler for Frontend<R, W, S>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: EncryptionService,
{
    fn client_sender(&mut self) -> &mut Sender {
        &mut self.client_sender
    }

    fn client_id(&self) -> i32 {
        self.context.client_id
    }

    fn send_error_response(&mut self, err: Error) -> Result<(), Error> {
        let error_response = self.error_to_response(err);
        let message = BytesMut::try_from(error_response)?;

        debug!(target: PROTOCOL,
            client_id = self.context.client_id,
            msg = "send_error_response",
            ?message,
        );

        self.client_sender.send(message)?;
        self.error_state = Some(ErrorState); // Frontend-specific: set error state for extended query protocol

        Ok(())
    }
}

/// A name no client can have used for a statement, portal or type, so a message that refers to
/// it always fails.
fn refusal_name() -> String {
    // PostgreSQL compares names by their first 63 bytes, so the random part is within them
    format!("__cipherstash_{}", uuid::Uuid::new_v4().simple())
}

fn message(code: u8, body: &[u8]) -> BytesMut {
    let mut bytes = BytesMut::with_capacity(body.len() + 5);
    bytes.put_u8(code);
    bytes.put_i32(body.len() as i32 + 4);
    bytes.put_slice(body);
    bytes
}

/// SQL that PostgreSQL fails to parse, as it casts to the type `refusal`, which does not exist
fn refused_sql(refusal: &str) -> String {
    format!("SELECT NULL::\"{refusal}\"")
}

/// A `Query` PostgreSQL rejects, naming `refusal` in its error
fn refused_query(refusal: &str) -> BytesMut {
    let mut body = refused_sql(refusal).into_bytes();
    body.push(0);
    message(b'Q', &body)
}

/// A `Parse` of statement `name` that PostgreSQL rejects, naming `refusal` in its error
fn refused_parse(name: &str, refusal: &str) -> BytesMut {
    let mut body = name.as_bytes().to_vec();
    body.push(0);
    body.extend_from_slice(refused_sql(refusal).as_bytes());
    body.push(0);
    // No parameter types
    body.extend_from_slice(&0i16.to_be_bytes());
    message(b'P', &body)
}

/// A `Bind` of portal `portal` that PostgreSQL rejects, as its statement `refusal` does not
/// exist
fn refused_bind(portal: &str, refusal: &str) -> BytesMut {
    let mut body = portal.as_bytes().to_vec();
    body.push(0);
    body.extend_from_slice(refusal.as_bytes());
    body.push(0);
    // No parameter formats, parameters or result formats
    body.extend_from_slice(&[0; 6]);
    message(b'B', &body)
}

/// A `Describe` of a `target` (`S` or `P`) PostgreSQL rejects, as `refusal` does not exist
fn refused_describe(target: u8, refusal: &str) -> BytesMut {
    let mut body = vec![target];
    body.extend_from_slice(refusal.as_bytes());
    body.push(0);
    message(b'D', &body)
}

/// An `Execute` PostgreSQL rejects, as its portal `refusal` does not exist
fn refused_execute(refusal: &str) -> BytesMut {
    let mut body = refusal.as_bytes().to_vec();
    body.push(0);
    body.extend_from_slice(&0i32.to_be_bytes());
    message(b'E', &body)
}

#[cfg(test)]
mod tests {
    use super::{to_deallocation, Deallocation};
    use crate::postgresql::messages::Name;
    use sqltk::parser::{dialect::PostgreSqlDialect, parser::Parser};

    fn deallocation(sql: &str) -> Option<Deallocation> {
        let statements = Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .unwrap()
            .parse_statements()
            .unwrap();
        to_deallocation(statements.first().unwrap())
    }

    #[test]
    fn sql_that_removes_prepared_statements() {
        assert_eq!(
            deallocation("DEALLOCATE _pg3_1"),
            Some(Deallocation::Statement(Name::from("_pg3_1")))
        );
        assert_eq!(
            deallocation("DEALLOCATE PREPARE a1"),
            Some(Deallocation::Statement(Name::from("a1")))
        );
        // Only ASCII letters are folded, as PostgreSQL does
        assert_eq!(
            deallocation("DEALLOCATE ÄB1"),
            Some(Deallocation::Statement(Name::from("Äb1")))
        );
        // Unquoted names are folded to lower case, quoted names are not
        assert_eq!(
            deallocation("DEALLOCATE S_1"),
            Some(Deallocation::Statement(Name::from("s_1")))
        );
        assert_eq!(
            deallocation(r#"DEALLOCATE "S_1""#),
            Some(Deallocation::Statement(Name::from("S_1")))
        );
        assert_eq!(
            deallocation("DEALLOCATE ALL"),
            Some(Deallocation::AllStatements)
        );
        assert_eq!(
            deallocation("DISCARD ALL"),
            Some(Deallocation::AllStatements)
        );
    }

    #[test]
    fn sql_that_keeps_prepared_statements() {
        assert_eq!(deallocation("DISCARD PLANS"), None);
        assert_eq!(deallocation("SELECT 1"), None);
    }
}

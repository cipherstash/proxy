use super::context::Context;
use super::data::to_sql;
use super::error_handler::PostgreSqlErrorHandler;
use super::message_buffer::MessageBuffer;
use super::messages::error_response::{ErrorResponse, ErrorResponseCode};
use super::messages::row_description::RowDescription;
use super::messages::BackendCode;
use super::Column;
use crate::connect::Sender;
use crate::error::{EncryptError, Error};
use crate::log::{CONTEXT, DEVELOPMENT, MAPPER, PROTOCOL};
use crate::postgresql::context::unconfirmed::Change;
use crate::postgresql::context::Portal;
use crate::postgresql::messages::data_row::DataRow;
use crate::postgresql::messages::param_description::ParamDescription;
use crate::postgresql::protocol::{self};
use crate::prometheus::{
    CLIENTS_BYTES_SENT_TOTAL, DECRYPTED_VALUES_TOTAL, DECRYPTION_DURATION_SECONDS,
    DECRYPTION_ERROR_TOTAL, DECRYPTION_REQUESTS_TOTAL, ROWS_ENCRYPTED_TOTAL,
    ROWS_PASSTHROUGH_TOTAL, ROWS_TOTAL, SERVER_BYTES_RECEIVED_TOTAL,
};
use crate::proxy::EncryptionService;
use bytes::BytesMut;
use cipherstash_client::eql::EqlCiphertext;
use metrics::{counter, histogram};
use std::time::Instant;
use tokio::io::AsyncRead;
use tracing::{debug, error, warn};

/// The PostgreSQL proxy backend that handles server-to-client message processing.
///
/// The Backend intercepts messages from PostgreSQL servers, identifies encrypted data
/// in query results, performs batch decryption, and forwards decrypted results back to
/// PostgreSQL clients. It implements efficient batching strategies to minimize decryption
/// overhead and maintains proper PostgreSQL wire protocol semantics.
///
/// # Message Flow
///
/// ```text
/// Server -> Backend -> Client
///    |         |         |
///    |   [Intercept]     |
///    |   [Buffer Rows]   |
///    |   [Batch Decrypt] |
///    |   [Format Data]   |
///    |         |         |
///    +----> [Forward] ---+
/// ```
///
/// # Key Responsibilities
///
/// - **Result Decryption**: Decrypt encrypted column values in query results
/// - **Batch Processing**: Buffer DataRow messages for efficient batch decryption
/// - **Format Conversion**: Convert decrypted data to appropriate PostgreSQL wire formats
/// - **Protocol Compliance**: Maintain PostgreSQL message ordering and semantics
/// - **Error Handling**: Process and log PostgreSQL error responses
/// - **Metadata Management**: Handle ParameterDescription and RowDescription messages
///
/// # Buffering Strategy
///
/// DataRow messages containing encrypted data are buffered to enable batch decryption:
/// - Buffer fills up to a configurable capacity
/// - Flush occurs on buffer full, session end, or non-DataRow message
/// - Batching reduces encryption API round-trips and improves performance
///
/// # Message Types Handled
///
/// - `DataRow`: Query result rows (buffered for batch decryption)
/// - `CommandComplete`: Indicates end of query execution (triggers flush)
/// - `ErrorResponse`: PostgreSQL error messages (logged and forwarded)
/// - `RowDescription`: Result column metadata (modified for encrypted columns)
/// - `ParameterDescription`: Parameter metadata (modified for encrypted parameters)
/// - `ReadyForQuery`: Session ready state (triggers schema reload if needed)
pub struct Backend<R, S>
where
    R: AsyncRead + Unpin,
    S: EncryptionService,
{
    /// Sender for outgoing messages to client
    client_sender: Sender,
    /// Reader for incoming messages from server
    server_reader: R,
    /// Session context with portal and statement metadata
    context: Context<S>,
    /// Buffer for batching DataRow messages before decryption
    buffer: MessageBuffer,
}

impl<R, S> Backend<R, S>
where
    R: AsyncRead + Unpin,
    S: EncryptionService,
{
    /// Creates a new Backend instance.
    ///
    /// # Arguments
    ///
    /// * `client_sender` - Channel sender for sending messages to the client
    /// * `server_reader` - Stream for reading messages from the PostgreSQL server
    /// * `encrypt` - Encryption service for handling column decryption
    /// * `context` - Session context shared with the frontend
    pub fn new(client_sender: Sender, server_reader: R, context: Context<S>) -> Self {
        let buffer = MessageBuffer::new();
        Backend {
            client_sender,
            server_reader,
            context,
            buffer,
        }
    }

    /// Main message processing loop for handling server messages.
    ///
    /// Reads messages from the PostgreSQL server, processes them based on message type,
    /// performs decryption for encrypted result data, and forwards messages to the client.
    ///
    /// # PostgreSQL Protocol Phases
    ///
    /// ## Execute Phase
    /// Execute operations produce a stream of DataRow messages followed by exactly one of:
    /// - `CommandComplete` - Successful completion
    /// - `EmptyQueryResponse` - Empty query completed
    /// - `ErrorResponse` - Error occurred
    /// - `PortalSuspended` - Portal execution suspended (LIMIT reached)
    ///
    /// ## Describe Phase
    /// Describe operations return metadata about statements or portals:
    /// - `ParameterDescription` - Parameter metadata (for statements)
    /// - `RowDescription` - Result column metadata
    /// - `NoData` - No result columns
    ///
    /// # Message Processing Flow
    ///
    /// 1. **Read Message**: Read and parse PostgreSQL wire protocol message
    /// 2. **Check Passthrough**: Skip processing if encryption is disabled
    /// 3. **Handle by Type**: Route to appropriate handler based on message code
    /// 4. **Buffer Management**: Buffer DataRows, flush on completion/errors
    /// 5. **Forward**: Send processed message to PostgreSQL client
    ///
    /// # Buffering Behavior
    ///
    /// DataRow messages are buffered for batch decryption to improve performance.
    /// The buffer is automatically flushed when:
    /// - Buffer reaches capacity
    /// - Execute phase completes (CommandComplete, ErrorResponse, etc.)
    /// - Non-DataRow message is encountered
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` on successful message processing, or an `Error` if a fatal
    /// error occurs that should terminate the connection.
    pub async fn rewrite(&mut self) -> Result<(), Error> {
        let read_start = Instant::now();
        let (code, mut bytes) = protocol::read_message(
            &mut self.server_reader,
            self.context.client_id,
            self.context.connection_timeout(),
        )
        .await?;
        let read_duration = read_start.elapsed();
        self.context.record_execute_server_timing(read_duration);

        let sent: u64 = bytes.len() as u64;
        counter!(SERVER_BYTES_RECEIVED_TOTAL).increment(sent);

        // Log slow database responses (configurable threshold, default 100ms)
        if read_duration > self.context.slow_db_response_min_duration() {
            warn!(
                client_id = self.context.client_id,
                msg = "Slow database response",
                duration_ms = read_duration.as_millis(),
                message_code = ?code,
            );
        }

        // Recorded before the client can see it, so it precedes the client's first copy message
        if code == u8::from(BackendCode::CopyInResponse) {
            self.context.copy_in_started();
        }

        // PostgreSQL applied the oldest Parse, Bind or Close it had not yet confirmed
        match BackendCode::from(code) {
            BackendCode::ParseComplete => self.context.change_confirmed(Change::Parse),
            BackendCode::BindComplete => self.context.change_confirmed(Change::Bind),
            BackendCode::CloseComplete => self.context.change_confirmed(Change::Close),
            _ => {}
        }

        if self.context.is_passthrough() {
            debug!(target: DEVELOPMENT,
                client_id = self.context.client_id,
                msg = "Passthrough enabled"
            );
            let completed = CompletedCommand::from(&bytes);
            if code == u8::from(BackendCode::ReadyForQuery) {
                self.context.ready_for_query(transaction_status(&bytes));
            }
            // PostgreSQL rejected the message Proxy forwarded in place of one it refused
            if code == u8::from(BackendCode::ErrorResponse) {
                if let Some(refusal) = self.context.take_refusal(&bytes) {
                    bytes = refusal;
                }
            }
            self.write_with_flush(bytes).await?;

            // The frontend starts a session and enqueues an execute for every
            // statement (start_session / set_execute), regardless of whether
            // the statement is mapped. Those per-connection queues are only
            // drained by complete_execution()/finish_session(), which are
            // normally called when an execute terminates (below). Because the
            // passthrough path returns early, we must drain them here too —
            // otherwise the execute and session_metrics queues grow by one
            // entry per statement and never shrink, leaking memory until the
            // process is OOM-killed. See BUG-300.
            match code.into() {
                BackendCode::CommandComplete
                | BackendCode::EmptyQueryResponse
                | BackendCode::PortalSuspended => {
                    self.context.complete_execution();
                    self.context.finish_session();
                    self.command_completed(completed);
                }
                BackendCode::ErrorResponse => {
                    self.context.complete_execution();
                    self.context.finish_session();
                    self.context.settings_failed();
                }
                _ => {}
            }

            return Ok(());
        }

        let keyset_id = self.context.keyset_identifier();
        debug!(target: CONTEXT, client_id = ?self.context.client_id, ?keyset_id);

        match code.into() {
            BackendCode::DataRow => {
                // Encrypted DataRows are added to the buffer and we return early
                // Otherwise, continue and write
                if self.data_row_handler(&bytes).await? {
                    return Ok(());
                }
            }

            // Execute phase is always terminated by the appearance of exactly one of these messages:
            //      CommandComplete, EmptyQueryResponse (if the portal was created from an empty query string), ErrorResponse, or PortalSuspended.
            BackendCode::CommandComplete
            | BackendCode::EmptyQueryResponse
            | BackendCode::PortalSuspended => {
                debug!(target: PROTOCOL, client_id = self.context.client_id, msg = "CommandComplete | EmptyQueryResponse | PortalSuspended");

                match self.flush().await {
                    Ok(_) => (),
                    Err(err) => {
                        warn!(client_id = self.client_id(), error = err.to_string());
                        self.send_error_response(err)?;
                    }
                }

                self.context.complete_execution();
                self.context.finish_session();
                self.command_completed(CompletedCommand::from(&bytes));
            }
            BackendCode::ErrorResponse => {
                if let Some(b) = self.error_response_handler(&bytes)? {
                    bytes = b
                }
                // PostgreSQL rejected the message Proxy forwarded in place of one it refused
                if let Some(refusal) = self.context.take_refusal(&bytes) {
                    bytes = refusal;
                }

                match self.flush().await {
                    Ok(_) => (),
                    Err(err) => {
                        warn!(client_id = self.client_id(), error = err.to_string());
                        self.send_error_response(err)?;
                    }
                }

                self.context.complete_execution();
                self.context.finish_session();
                self.context.settings_failed();
            }
            // Describe with Target:Statement
            // Returns a ParameterDescription followed by RowDescription
            // The Describe is complete after the RowDescription
            BackendCode::ParameterDescription => {
                if let Some(b) = self.parameter_description_handler(&bytes).await? {
                    bytes = b
                }
            }
            // Describe with Target:Statement or Target::Portal
            // Target:Statement returns a ParameterDescription before a RowDescription
            // Target::Portal returns a RowDescription
            // If no rows are returned, NoData is returned instead of a RowDescription
            // Complete the Describe
            BackendCode::RowDescription => {
                if let Some(b) = self.row_description_handler(&bytes).await? {
                    bytes = b
                }
                self.context.complete_describe();
            }
            // Describe with Target:Statement or Target::Portal
            // If the statement returns no rows, NoData is returned instead of a RowDescription
            BackendCode::NoData => {
                self.context.complete_describe();
            }
            // Reload for SompleQuery flow
            // Reload is potentially triggered by a FrontEnd Sync message.
            // However, the SimpleQuery flow does not use Sync so we check here as well
            BackendCode::ReadyForQuery => {
                debug!(target: PROTOCOL,
                    client_id = self.context.client_id,
                    msg = "ReadyForQuery"
                );
                self.context.ready_for_query(transaction_status(&bytes));
                if self.context.schema_changed() {
                    self.context.reload_schema().await;
                }
            }

            code => {
                debug!(target: PROTOCOL,
                    client_id = self.context.client_id,
                    msg = "Passthrough",
                    ?code,
                );
            }
        }

        self.write_with_flush(bytes).await?;

        Ok(())
    }

    /// Handles PostgreSQL ErrorResponse messages from the server.
    ///
    /// ErrorResponse messages indicate that an error occurred during SQL execution.
    /// This handler logs the errors for debugging and monitoring purposes, then
    /// forwards them to the client unchanged to maintain PostgreSQL compatibility.
    ///
    /// # Error Types
    ///
    /// PostgreSQL can return various types of errors:
    /// - **Syntax Errors**: Malformed SQL statements
    /// - **Permission Errors**: Access denied to tables/columns
    /// - **Constraint Violations**: Primary key, foreign key, etc.
    /// - **Data Errors**: Type mismatches, invalid values
    /// - **System Errors**: Connection issues, resource exhaustion
    ///
    /// # Proxy Error Integration
    ///
    /// Some errors may originate from proxy operations:
    /// - Encryption/decryption failures propagated as database exceptions
    /// - Schema validation errors from EQL mapping
    /// - Key retrieval errors from the encryption service
    ///
    /// These proxy-generated errors are formatted as PostgreSQL-compatible
    /// error responses by the frontend, so they appear as normal database
    /// errors to maintain client compatibility.
    ///
    /// # Logging and Monitoring
    ///
    /// A database error forwarded to the client is normal proxy operation, and
    /// the client surfaces it, so only its SQLSTATE code is logged, at DEBUG
    /// level. The message and other fields can contain values from the
    /// statement, so they are never logged.
    ///
    /// # Returns
    ///
    /// Always returns `Some(bytes)` containing the original error response
    /// to forward to the client unchanged.
    fn error_response_handler(&mut self, bytes: &BytesMut) -> Result<Option<BytesMut>, Error> {
        let error_response = ErrorResponse::try_from(bytes)?;
        let field = |code: ErrorResponseCode| {
            error_response
                .fields
                .iter()
                .find(|field| field.code == code)
                .map(|field| field.value.as_str())
                .unwrap_or_default()
        };
        debug!(
            target: PROTOCOL,
            client_id = self.context.client_id,
            msg = "Database returned an error",
            code = field(ErrorResponseCode::Code),
        );
        Ok(Some(bytes.to_owned()))
    }

    ///
    /// DataRows are buffered so that Decryption can be batched
    /// Decryption will occur
    ///  - on direct call to flush()
    ///  - when the buffer is full
    ///  - when any other message type is written
    ///
    async fn buffer(&mut self, data_row: DataRow) -> Result<(), Error> {
        self.buffer.push(data_row);
        if self.buffer.at_capacity() {
            debug!(target: DEVELOPMENT, client_id = self.context.client_id, msg = "Flush message buffer");
            self.flush().await?;
        }
        Ok(())
    }

    /// Apply the SQL deallocation or settings command that a `CommandComplete`,
    /// `EmptyQueryResponse` or `PortalSuspended` confirms
    fn command_completed(&mut self, completed: CompletedCommand) {
        if completed.deallocation {
            self.context.complete_deallocation();
        }
        self.context.settings_completed(&completed.tag);
    }

    ///
    /// Write a message to the client
    /// Flushes all messages in the buffer before writing the message
    ///
    pub async fn write_with_flush(&mut self, bytes: BytesMut) -> Result<(), Error> {
        debug!(target: DEVELOPMENT, client_id = self.context.client_id, msg = "Write");

        match self.flush().await {
            Ok(_) => (),
            Err(err) => {
                warn!(client_id = self.client_id(), error = err.to_string());
                self.send_error_response(err)?;
            }
        }

        self.write(bytes).await?;
        Ok(())
    }

    ///
    /// Write a message to the client
    ///
    pub async fn write(&mut self, bytes: BytesMut) -> Result<(), Error> {
        let sent: u64 = bytes.len() as u64;
        counter!(CLIENTS_BYTES_SENT_TOTAL).increment(sent);

        let start = Instant::now();
        self.client_sender.send(bytes)?;
        let duration = start.elapsed();
        self.context.add_client_write_duration_for_execute(duration);

        Ok(())
    }

    /// Flushes all buffered DataRow messages by performing batch decryption.
    ///
    /// This is the core decryption logic that processes buffered DataRow messages,
    /// extracts encrypted column values, performs batch decryption, and sends the
    /// decrypted results back to the client in the proper PostgreSQL wire format.
    ///
    /// # Process Overview
    ///
    /// 1. **Portal Validation**: Check if current portal requires decryption
    /// 2. **Data Extraction**: Extract encrypted values from buffered DataRows
    /// 3. **Batch Decryption**: Send all encrypted values to decryption service
    /// 4. **Format Conversion**: Convert decrypted plaintext to PostgreSQL wire format
    /// 5. **Result Assembly**: Reconstruct DataRows with decrypted values
    /// 6. **Client Delivery**: Send decrypted DataRows to client
    ///
    /// # Portal-Based Processing
    ///
    /// Decryption behavior is determined by the portal associated with the current execution:
    /// - **Encrypted Portal**: Contains column metadata for decryption
    /// - **Passthrough Portal**: No decryption needed, should not have buffered data
    ///
    /// # Batch Decryption Benefits
    ///
    /// - **Performance**: Single API call for multiple encrypted values
    /// - **Efficiency**: Reduces network round-trips to encryption service
    /// - **Consistency**: All values decrypted with same keyset ID
    ///
    /// # Format Code Handling
    ///
    /// Result columns can be formatted as text or binary based on format codes
    /// specified in the original Bind message. Decrypted values are properly
    /// encoded according to these format specifications.
    ///
    /// # Error Handling
    ///
    /// Decryption errors (including key retrieval failures) are converted to
    /// appropriate error responses and recorded in metrics. The error mapping
    /// implemented in the encryption service ensures proper keyset ID context
    /// is preserved in error messages.
    async fn flush(&mut self) -> Result<(), Error> {
        if self.buffer.is_empty() {
            debug!(target: MAPPER, client_id = self.context.client_id, msg = "Empty buffer");
        }

        let portal = self.context.get_portal_from_execute();
        let portal = match portal.as_deref() {
            Some(Portal::Encrypted { .. }) => portal.unwrap(),
            _ => {
                debug!(target: MAPPER, client_id = self.context.client_id, msg = "Passthrough portal");
                if !self.buffer.is_empty() {
                    error!(
                        client_id = self.context.client_id,
                        msg = "Buffer is not empty"
                    );
                }
                return Ok(());
            }
        };

        let mut rows: Vec<DataRow> = self.buffer.drain().into_iter().collect();
        debug!(target: DEVELOPMENT, client_id = self.context.client_id, rows = rows.len());

        let result_column_count = match rows.first() {
            Some(row) => row.column_count(),
            None => return Ok(()),
        };

        // Result Column Format Codes are passed with the Bind message
        // Bind is turned into a Portal
        // We pull the format codes from the portal
        // If no portal, assume Text for all columns
        let result_column_format_codes = portal.format_codes(result_column_count);

        let projection_columns = portal.projection_columns();

        // Each row is converted into Vec<Option<CipherText>>
        let ciphertexts: Vec<Option<EqlCiphertext>> = rows
            .iter_mut()
            .flat_map(|row| row.as_ciphertext(projection_columns))
            .collect::<Vec<_>>();

        let start = Instant::now();

        self.check_column_config(projection_columns, &ciphertexts)?;

        let keyset_id = self.context.keyset_identifier();

        debug!(target: CONTEXT,
            client_id = self.context.client_id,
            ?keyset_id,
        );

        // Decrypt CipherText -> Plaintext
        let plaintexts = self.context.decrypt(ciphertexts).await.inspect_err(|_| {
            counter!(DECRYPTION_ERROR_TOTAL).increment(1);
        })?;

        let duration = Instant::now().duration_since(start);

        // Always record for slow-statement diagnostics
        self.context.add_decrypt_duration_for_execute(duration);

        // Prometheus metrics remain gated
        if self.context.prometheus_enabled() {
            let decrypted_count =
                plaintexts
                    .iter()
                    .fold(0, |acc, o| if o.is_some() { acc + 1 } else { acc });

            counter!(DECRYPTION_REQUESTS_TOTAL).increment(1);
            counter!(DECRYPTED_VALUES_TOTAL).increment(decrypted_count);
            histogram!(DECRYPTION_DURATION_SECONDS).record(duration);
        }

        // Chunk rows into sets of columns
        let rows = plaintexts.chunks(result_column_count).zip(rows);

        // Stitch Plaintext back into Rows encoded with the appropriate Format Code
        // Each chunk is written to the client
        for (chunk, mut row) in rows {
            let data = chunk
                .iter()
                .zip(result_column_format_codes.iter())
                .map(|(plaintext, format_code)| match plaintext {
                    Some(plaintext) => to_sql(plaintext, format_code),
                    None => Ok(None),
                })
                .collect::<Result<Vec<_>, _>>()?;

            row.rewrite(&data)?;

            let bytes = BytesMut::try_from(row)?;
            self.write(bytes).await?;
        }

        Ok(())
    }

    fn check_column_config(
        &mut self,
        projection_columns: &[Option<Column>],
        ciphertexts: &[Option<EqlCiphertext>],
    ) -> Result<(), Error> {
        for (col, ct) in projection_columns.iter().zip(ciphertexts) {
            match (col, ct) {
                (Some(col), Some(ct)) => {
                    if col.identifier != ct.identifier {
                        return Err(EncryptError::ColumnConfigurationMismatch {
                            table: col.identifier.table.to_owned(),
                            column: col.identifier.column.to_owned(),
                        }
                        .into());
                    }
                }
                // configured column with NULL ciphertext
                (Some(_), None) => {}
                // unconfigured column *should* have no ciphertext,
                (None, None) => {}
                // ciphertext with no column configuration is bad
                (None, Some(ct)) => {
                    return Err(EncryptError::ColumnConfigurationMismatch {
                        table: ct.identifier.table.to_owned(),
                        column: ct.identifier.column.to_owned(),
                    }
                    .into());
                }
            }
        }
        Ok(())
    }

    async fn parameter_description_handler(
        &self,
        bytes: &BytesMut,
    ) -> Result<Option<BytesMut>, Error> {
        let mut description = ParamDescription::try_from(bytes)?;

        debug!(target: PROTOCOL, client_id = self.context.client_id, ParamDescription = ?description);

        if let Some(statement) = self.context.get_statement_from_describe() {
            let param_types = statement
                .param_columns
                .iter()
                .map(|col| {
                    col.as_ref().map(|col| {
                        debug!(target: MAPPER, client_id = self.context.client_id, ColumnConfig = ?col);
                        col.postgres_type.clone()
                    })
                })
                .collect::<Vec<_>>();

            debug!(target: MAPPER, client_id = self.context.client_id, param_types = ?param_types);

            description.map_types(&param_types);
        }

        if description.requires_rewrite() {
            let bytes = BytesMut::try_from(description)?;
            debug!(target: MAPPER, client_id = self.context.client_id, msg = "Rewrite ParamDescription", bytes = ?bytes);
            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    ///
    ///
    /// RowDescription message handler
    ///
    ///
    ///
    ///
    async fn row_description_handler(
        &mut self,
        bytes: &BytesMut,
    ) -> Result<Option<BytesMut>, Error> {
        let mut description = RowDescription::try_from(bytes)?;

        debug!(target: PROTOCOL, client_id = self.context.client_id, RowDescription = ?description);

        if let Some(statement) = self.context.get_statement_for_row_decription() {
            let projection_types = statement
                .projection_columns
                .iter()
                .map(|col| col.as_ref().map(|col| col.postgres_type.clone()))
                .collect::<Vec<_>>();

            debug!(target: MAPPER, client_id = self.context.client_id, projection_types = ?projection_types);

            description.map_types(&projection_types);
        }

        if description.requires_rewrite() {
            let bytes = BytesMut::try_from(description)?;
            debug!(target: MAPPER, client_id = self.context.client_id, msg = "Rewrite RowDescription", bytes = ?bytes);
            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    /// Handles PostgreSQL DataRow messages containing query result data.
    ///
    /// DataRow messages contain the actual row data returned by SELECT queries.
    /// This handler determines whether rows contain encrypted data that needs
    /// decryption, and either buffers them for batch processing or passes them
    /// through unchanged.
    ///
    /// # Processing Decision
    ///
    /// The handler examines the portal associated with the current execution:
    /// - **Encrypted Portal**: Rows may contain encrypted data, buffer for decryption
    /// - **Passthrough Portal**: Rows contain no encrypted data, forward immediately
    /// - **No Portal**: No execution context, forward immediately
    ///
    /// # Buffering Strategy
    ///
    /// Encrypted rows are added to an internal buffer rather than being processed
    /// immediately. This enables:
    /// - Batch decryption of multiple encrypted values
    /// - Improved performance through reduced API calls
    /// - Better error handling for decryption operations
    ///
    /// The buffer is automatically flushed when it reaches capacity or when
    /// the query execution completes.
    ///
    /// # Return Value
    ///
    /// Returns `Ok(true)` if the row was buffered (caller should not forward),
    /// or `Ok(false)` if the row should be forwarded unchanged by the caller.
    ///
    /// # Metrics
    ///
    /// Records metrics for both encrypted and passthrough row processing to
    /// track proxy performance and encryption usage patterns.
    async fn data_row_handler(&mut self, bytes: &BytesMut) -> Result<bool, Error> {
        counter!(ROWS_TOTAL).increment(1);
        match self.context.get_portal_from_execute().as_deref() {
            Some(Portal::Encrypted { .. }) => {
                debug!(target: MAPPER, client_id = self.context.client_id, msg = "Encrypted");

                let data_row = DataRow::try_from(bytes)?;
                self.buffer(data_row).await?;

                counter!(ROWS_ENCRYPTED_TOTAL).increment(1);
                Ok(true)
            }
            _ => {
                debug!(target: MAPPER, client_id = self.context.client_id, msg = "Passthrough");
                counter!(ROWS_PASSTHROUGH_TOTAL).increment(1);
                Ok(false)
            }
        }
    }
}

/// Implementation of PostgreSQL error handling for the Backend component.
impl<R, S> PostgreSqlErrorHandler for Backend<R, S>
where
    R: AsyncRead + Unpin,
    S: EncryptionService,
{
    fn client_sender(&mut self) -> &mut Sender {
        &mut self.client_sender
    }

    fn client_id(&self) -> i32 {
        self.context.client_id
    }

    /// Backend-specific error response handling.
    ///
    /// Unlike the frontend, the backend doesn't need to set an error state
    /// since errors during result processing should immediately terminate
    /// the current query execution.
    fn send_error_response(&mut self, err: Error) -> Result<(), Error> {
        let error_response = self.error_to_response(err);
        // Ensure any buffered data is cleared before sending error
        self.buffer.clear();

        let message = BytesMut::try_from(error_response)?;

        debug!(
            target: "PROTOCOL",
            client_id = self.context.client_id,
            msg = "backend_send_error_response",
            ?message,
        );

        self.client_sender.send(message)?;

        Ok(())
    }
}

/// The command tag of a `CommandComplete` message, without the trailing NUL
fn command_tag(bytes: &BytesMut) -> &[u8] {
    // code (1) + length (4) + tag + NUL
    let end = bytes.len().saturating_sub(1);
    bytes.get(5..end).unwrap_or_default()
}

/// Whether a `CommandComplete` confirms a `DEALLOCATE` or `DISCARD ALL`
fn is_deallocation(bytes: &BytesMut) -> bool {
    if bytes.first() != Some(&b'C') {
        return false;
    }
    matches!(
        command_tag(bytes),
        b"DEALLOCATE" | b"DEALLOCATE ALL" | b"DISCARD ALL"
    )
}

/// What a `CommandComplete` confirms, read before the message is forwarded
#[derive(Clone, Debug)]
struct CompletedCommand {
    deallocation: bool,
    /// The `CommandComplete` tag, empty for any other message
    tag: String,
}

impl From<&BytesMut> for CompletedCommand {
    fn from(bytes: &BytesMut) -> Self {
        let tag = if bytes.first() == Some(&b'C') {
            String::from_utf8_lossy(command_tag(bytes)).into_owned()
        } else {
            String::new()
        };
        CompletedCommand {
            deallocation: is_deallocation(bytes),
            tag,
        }
    }
}

/// The transaction status (`I`, `T` or `E`) of a `ReadyForQuery` message
fn transaction_status(bytes: &BytesMut) -> u8 {
    bytes.get(5).copied().unwrap_or(b'I')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LogConfig, TandemConfig};
    use crate::log;
    use crate::postgresql::context::KeysetIdentifier;
    use crate::postgresql::messages::Name;
    use crate::proxy::{EncryptConfig, EncryptionService};
    use eql_mapper::Schema;
    use std::io::Cursor;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct TestService {}

    #[async_trait::async_trait]
    impl EncryptionService for TestService {
        async fn encrypt(
            &self,
            _keyset_id: Option<KeysetIdentifier>,
            _plaintexts: Vec<Option<cipherstash_client::encryption::Plaintext>>,
            _columns: &[Option<Column>],
        ) -> Result<Vec<Option<crate::EqlCiphertext>>, Error> {
            Ok(vec![])
        }

        async fn decrypt(
            &self,
            _keyset_id: Option<KeysetIdentifier>,
            _ciphertexts: Vec<Option<crate::EqlCiphertext>>,
        ) -> Result<Vec<Option<cipherstash_client::encryption::Plaintext>>, Error> {
            Ok(vec![])
        }
    }

    /// Builds a Context in passthrough mode (empty encrypt config), which is the
    /// configuration that triggers BUG-300.
    fn passthrough_context() -> Context<TestService> {
        let config = Arc::new(TandemConfig::for_testing());
        let encrypt_config = Arc::new(EncryptConfig::default());
        let schema = Arc::new(Schema::new("public"));
        let (reload_sender, _reload_receiver) = mpsc::unbounded_channel();

        Context::new(
            1,
            config,
            encrypt_config,
            schema,
            TestService {},
            reload_sender,
        )
    }

    /// Encodes a backend message as wire bytes (one per execute-terminating code).
    type MessageEncoder = fn() -> BytesMut;

    /// Frame a backend message on the wire: 1-byte code + Int32 length
    /// (body length + 4) + body. Sufficient for the passthrough path, which
    /// matches on the code only and does not parse the body.
    fn backend_message(code: u8, body: &[u8]) -> BytesMut {
        let len = (body.len() + 4) as i32;

        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&[code]);
        bytes.extend_from_slice(&len.to_be_bytes());
        bytes.extend_from_slice(body);
        bytes
    }

    /// `'C'` CommandComplete, carrying a command tag.
    fn command_complete_bytes() -> BytesMut {
        backend_message(b'C', b"SELECT 1\0")
    }

    /// `'I'` EmptyQueryResponse — no body.
    fn empty_query_response_bytes() -> BytesMut {
        backend_message(b'I', b"")
    }

    /// `'s'` PortalSuspended — no body.
    fn portal_suspended_bytes() -> BytesMut {
        backend_message(b's', b"")
    }

    /// `'E'` ErrorResponse — a sequence of (field-type, C-string) pairs
    /// terminated by a zero byte. Content is irrelevant here: the passthrough
    /// path forwards the bytes and matches on the code without parsing them.
    fn error_response_bytes() -> BytesMut {
        backend_message(b'E', b"SERROR\0CXX000\0Mboom\0\0")
    }

    /// Regression test for BUG-300 (passthrough memory leak).
    ///
    /// The frontend enqueues a session + execute for *every* statement. Those
    /// per-connection `execute` / `session_metrics` queues are only drained by
    /// `complete_execution()` / `finish_session()`. Before the fix, the
    /// passthrough branch in `rewrite()` returned early without calling these,
    /// so the queues grew by one entry per statement and leaked until OOM.
    ///
    /// This drives `Backend::rewrite()` through the passthrough branch and
    /// asserts both queues stay empty across many statements — once for *each*
    /// execute-terminating message code the fix drains on, so dropping any arm
    /// of that match is caught. It fails against the pre-fix backend (which
    /// never drained in passthrough) — i.e. it actually guards the bug.
    #[tokio::test]
    async fn passthrough_drains_queues_on_execute_terminating_message() {
        log::init(LogConfig::default());

        const STATEMENTS: usize = 256;

        // Every code that terminates the execute phase must drain the queues.
        let cases: [(&str, MessageEncoder); 4] = [
            ("CommandComplete", command_complete_bytes),
            ("EmptyQueryResponse", empty_query_response_bytes),
            ("PortalSuspended", portal_suspended_bytes),
            ("ErrorResponse", error_response_bytes),
        ];

        for (label, encode) in cases {
            let mut context = passthrough_context();
            // Startup has finished
            context.ready_for_query(b'I');
            assert!(
                context.is_passthrough(),
                "test context must be in passthrough mode"
            );

            // A stream of identical terminating messages — one per statement —
            // that the backend reads from the "server".
            let message = encode();
            let mut server_bytes = BytesMut::new();
            for _ in 0..STATEMENTS {
                server_bytes.extend_from_slice(&message);
            }

            // Keep the client receiver alive so write_with_flush succeeds.
            let (client_sender, _client_receiver) = mpsc::unbounded_channel();
            let reader = Cursor::new(server_bytes.to_vec());
            let mut backend = Backend::new(client_sender, reader, context);

            for i in 0..STATEMENTS {
                // Frontend: enqueue a session + execute for the statement.
                let session_id = backend.context.start_session();
                backend
                    .context
                    .set_execute(Name::unnamed(), Some(session_id));

                // Backend: process the terminating message via the passthrough
                // path, which must drain the queues.
                backend.rewrite().await.unwrap();

                // The queues must be drained every iteration — not grow by one
                // per statement (the BUG-300 leak).
                assert_eq!(
                    backend.context.execute_queue_len(),
                    0,
                    "{label}: execute queue not drained at statement {i}"
                );
                assert_eq!(
                    backend.context.session_metrics_queue_len(),
                    0,
                    "{label}: session_metrics queue not drained at statement {i}"
                );
            }
        }
    }

    /// A statement that is prepared and described but never executed gets no
    /// execute-terminating message, so its session must be released by the
    /// `ReadyForQuery` that ends its batch.
    #[tokio::test]
    async fn ready_for_query_releases_state_for_a_prepare_only_batch() {
        log::init(LogConfig::default());

        const STATEMENTS: usize = 256;

        let ready_for_query = backend_message(b'Z', b"I");
        let mut server_bytes = BytesMut::new();
        // The first one answers the StartupMessage
        for _ in 0..=STATEMENTS {
            server_bytes.extend_from_slice(&ready_for_query);
        }

        let (client_sender, _client_receiver) = mpsc::unbounded_channel();
        let reader = Cursor::new(server_bytes.to_vec());
        let mut backend = Backend::new(client_sender, reader, passthrough_context());
        backend.rewrite().await.unwrap();

        for i in 0..STATEMENTS {
            // Frontend: Parse, Describe, Sync
            backend.context.start_session();
            backend.context.sync_sent();

            // Backend: ReadyForQuery
            backend.rewrite().await.unwrap();

            assert_eq!(
                backend.context.session_metrics_queue_len(),
                0,
                "session_metrics queue not drained at statement {i}"
            );
        }
    }

    /// A client may pipeline a batch before PostgreSQL's startup `ReadyForQuery` arrives. That
    /// `ReadyForQuery` answers the `StartupMessage`, so the batch must keep its state until its
    /// own `ReadyForQuery`.
    #[tokio::test]
    async fn startup_ready_for_query_keeps_a_batch_pipelined_before_it() {
        log::init(LogConfig::default());

        let ready_for_query = backend_message(b'Z', b"I");
        let mut server_bytes = BytesMut::new();
        server_bytes.extend_from_slice(&ready_for_query);
        server_bytes.extend_from_slice(&ready_for_query);

        let (client_sender, _client_receiver) = mpsc::unbounded_channel();
        let reader = Cursor::new(server_bytes.to_vec());
        let mut backend = Backend::new(client_sender, reader, passthrough_context());

        // Frontend: Parse, Bind, Execute, Sync before startup has finished
        let session_id = backend.context.start_session();
        backend
            .context
            .set_execute(Name::unnamed(), Some(session_id));
        backend.context.sync_sent();

        // Backend: the startup ReadyForQuery
        backend.rewrite().await.unwrap();
        assert_eq!(backend.context.execute_queue_len(), 1);
        assert_eq!(backend.context.session_metrics_queue_len(), 1);

        // Backend: the batch's ReadyForQuery
        backend.rewrite().await.unwrap();
        assert_eq!(backend.context.execute_queue_len(), 0);
        assert_eq!(backend.context.session_metrics_queue_len(), 0);
    }

    /// The `Message` field of an ErrorResponse can carry a value from the statement,
    /// such as the input in an `invalid input syntax` error.
    /// The database error log must not write it, even at `debug` level.
    #[test]
    fn error_response_log_omits_values_from_the_message() {
        use crate::test_helpers::MockMakeWriter;

        let make_writer = MockMakeWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(make_writer.clone())
            .finish();
        let _default = tracing::subscriber::set_default(subscriber);

        let (client_sender, _client_receiver) = mpsc::unbounded_channel();
        let reader = Cursor::new(Vec::new());
        let mut backend = Backend::new(client_sender, reader, passthrough_context());

        let bytes = backend_message(
            b'E',
            b"SERROR\0C22P02\0Minvalid input syntax for type integer: \"123-45-678X\"\0\0",
        );
        backend.error_response_handler(&bytes).unwrap();

        let log_contents = make_writer.get_string();
        assert!(
            log_contents.contains("Database returned an error"),
            "database error was not logged: {log_contents}"
        );
        assert!(
            log_contents.contains("22P02"),
            "SQLSTATE was not logged: {log_contents}"
        );
        assert!(
            !log_contents.contains("123-45-678X"),
            "statement value was logged: {log_contents}"
        );
    }

    #[test]
    fn deallocation_command_tags() {
        assert!(super::is_deallocation(&command_complete("DEALLOCATE")));
        assert!(super::is_deallocation(&command_complete("DEALLOCATE ALL")));
        assert!(super::is_deallocation(&command_complete("DISCARD ALL")));
        assert!(!super::is_deallocation(&command_complete("DISCARD PLANS")));
        assert!(!super::is_deallocation(&command_complete("SELECT 1")));
        assert!(!super::is_deallocation(&error_response_bytes()));
    }

    #[test]
    fn completed_command_tags() {
        assert_eq!(
            CompletedCommand::from(&command_complete("ROLLBACK")).tag,
            "ROLLBACK"
        );
        assert_eq!(CompletedCommand::from(&command_complete("SET")).tag, "SET");
        assert_eq!(CompletedCommand::from(&error_response_bytes()).tag, "");
        assert_eq!(CompletedCommand::from(&portal_suspended_bytes()).tag, "");
    }

    #[test]
    fn ready_for_query_transaction_status() {
        assert_eq!(
            super::transaction_status(&backend_message(b'Z', b"T")),
            b'T'
        );
        assert_eq!(
            super::transaction_status(&backend_message(b'Z', b"I")),
            b'I'
        );
    }

    fn command_complete(tag: &str) -> BytesMut {
        let mut body = tag.as_bytes().to_vec();
        body.push(0);
        backend_message(b'C', &body)
    }
}

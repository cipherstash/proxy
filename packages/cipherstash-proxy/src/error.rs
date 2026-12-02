use crate::{postgresql::Column, Identifier};
use cipherstash_client::{encryption, schema::ColumnType};
use eql_mapper::{EqlMapperError, EqlTermVariant};
use metrics_exporter_prometheus::BuildError;
use std::{fmt, io, time::Duration};
use thiserror::Error;

pub(crate) const ERROR_DOC_BASE_URL: &str =
    "https://github.com/cipherstash/proxy/blob/main/docs/errors.md";
const ERROR_DOC_CONFIG_URL: &str =
    "https://github.com/cipherstash/proxy/blob/main/docs/how-to/index.md#configuring-proxy";

#[derive(Error, Debug)]
pub enum Error {
    #[error("Connection closed after cancel request")]
    CancelRequest,

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Context(#[from] ContextError),

    #[error("Connection closed by client")]
    ConnectionClosed,

    #[error("Connection timed out after {} ms", duration.as_millis())]
    ConnectionTimeout { duration: Duration },

    #[error("Error creating connection")]
    DatabaseConnection,

    #[error(transparent)]
    Encrypt(#[from] EncryptError),

    #[error(transparent)]
    Io(io::Error),

    #[error(transparent)]
    Mapping(#[from] MappingError),

    #[error(transparent)]
    Prometheus(#[from] BuildError),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error(transparent)]
    Tls(#[from] rustls::Error),

    #[error(transparent)]
    ZeroKMS(#[from] ZeroKMSError),

    #[error("Unknown error")]
    Unknown,

    #[error(transparent)]
    Send(#[from] tokio::sync::mpsc::error::SendError<pg_proto::BackendMessage>),
}

impl Error {
    /// Whether this error is a mapper *coverage gap*: EQL Mapper could not type
    /// check the statement, which is not evidence that it touches anything
    /// encrypted. Only a coverage gap may fall back to forwarding the
    /// statement as written. Every other error is a refusal, so an error
    /// added later fails closed without being listed anywhere.
    pub fn is_coverage_gap(&self) -> bool {
        matches!(
            self,
            Error::Mapping(
                MappingError::StatementCouldNotBeTypeChecked(_) | MappingError::Internal(_)
            )
        )
    }
}

#[derive(Error, Debug)]
pub enum ContextError {
    #[error("Operation has no in-flight Execute state")]
    OperationWithoutExecute,

    #[error("Connection protocol state is unavailable")]
    ProtocolStateUnavailable,

    #[error("Operation could not be found in connection protocol state")]
    UnknownOperation,

    #[error("Operation has no in-flight Describe state")]
    UnknownDescribe,

    #[error("Prepared statement has no metrics template")]
    StatementMetricsUnavailable,

    #[error("Portal could not be found in context")]
    UnknownPortal,
}

#[derive(Error, Debug)]
pub enum ZeroKMSError {
    #[error("ZeroKMS authentication failed. Check the configured credentials. For help visit {}#zerokms-authentication-failed", ERROR_DOC_BASE_URL)]
    AuthenticationFailed,

    #[error(transparent)]
    Builder(#[from] cipherstash_client::zerokms::ZeroKMSBuilderError),

    #[error(transparent)]
    System(#[from] cipherstash_client::zerokms::Error),
}

#[derive(Error, Debug)]
pub enum MappingError {
    #[error("A simple-query batch cannot change CipherStash settings before a statement that needs mapping. Send the setting and dependent statement as separate queries. For help visit {}#mapping-dependent-statement-after-settings", ERROR_DOC_BASE_URL)]
    DependentStatementAfterSettings,

    #[error("The prepared statement or bound values no longer match confirmed connection state. Close the statement and prepare and bind it again before retrying. For help visit {}#mapping-prepared-settings-changed", ERROR_DOC_BASE_URL)]
    PreparedSettingsChanged,
    /// A simple-query batch would map against encryption metadata changed earlier in the batch.
    #[error("A simple-query batch cannot contain a schema-dependent statement after DDL that may change encryption metadata. Send the DDL and dependent statement as separate queries. For help visit {}#mapping-dependent-statement-after-ddl", ERROR_DOC_BASE_URL)]
    DependentStatementAfterDdl,

    /// Confirmed DDL cannot be represented safely by the transaction overlay.
    #[error("A successful schema change on this connection cannot be modelled safely. Roll back to a savepoint set before the change, or roll back the transaction. If the change created a connection-local object such as a temporary table, rollback does not clear this state; open a new connection. For help visit {}#mapping-unmodelled-ddl", ERROR_DOC_BASE_URL)]
    UnmodelledDdl,

    #[error("Invalid parameter for column '{}' of type '{}' in table '{}' (OID {}). For help visit {}#mapping-invalid-parameter",
    _0.column_name(), _0.cast_type(), _0.table_name(), _0.oid(), ERROR_DOC_BASE_URL)]
    InvalidParameter(Box<Column>),

    #[error(
        "{}. For help visit {}#mapping-invalid-sql-statement",
        _0,
        ERROR_DOC_BASE_URL
    )]
    InvalidSqlStatement(String),

    #[error("Encryption of EQL column {column_type} using strategy {eql_term} is not supported. For help visit {}#mapping-unsupported-parameter-type", ERROR_DOC_BASE_URL)]
    UnsupportedParameterType {
        eql_term: EqlTermVariant,
        column_type: ColumnType,
    },

    #[error("Statement could not be type checked: {}. For help visit {}#mapping-statement-could-not-be-type-checked", _0, ERROR_DOC_BASE_URL)]
    StatementCouldNotBeTypeChecked(String),

    #[error("Statement refers to table '{table}', which is not in the database schema Proxy has loaded, so Proxy cannot tell whether it writes to an encrypted column. For help visit {}#mapping-unresolvable-table", ERROR_DOC_BASE_URL)]
    UnresolvableTable { table: String },

    #[error("Statement refers to table '{table}', which names both a temporary table and a permanent table, so Proxy cannot tell which one it writes to. Qualify the name, as in 'pg_temp.{table}'. For help visit {}#mapping-ambiguous-table", ERROR_DOC_BASE_URL)]
    AmbiguousTable { table: String },

    #[error("COPY into encrypted column '{table}.{column}' is not supported, as Proxy does not encrypt COPY data. For help visit {}#mapping-copy-into-encrypted-column", ERROR_DOC_BASE_URL)]
    CopyIntoEncryptedColumn { table: String, column: String },

    #[error("COPY into column '{table}.{column}', which is not in the database schema Proxy has loaded, is not supported, as Proxy cannot tell whether it is encrypted. For help visit {}#mapping-copy-into-unknown-column", ERROR_DOC_BASE_URL)]
    CopyIntoUnknownColumn { table: String, column: String },

    #[error("COPY must be sent in a query of its own when the query has a statement that uses an encrypted column. For help visit {}#mapping-copy-with-encrypted-statement", ERROR_DOC_BASE_URL)]
    CopyWithEncryptedStatement,

    #[error("Statement uses an operation that an encrypted column's EQL type does not support: {}. For help visit {}#mapping-unsupported-encrypted-operation", _0, ERROR_DOC_BASE_URL)]
    UnsupportedEncryptedOperation(String),

    #[error("Column '{table}.{column}' is declared as '{column_type}', a legacy EQL v2 type that this version of CipherStash Proxy cannot encrypt or decrypt. Statements referencing '{table}' are refused so that plaintext is never written to the column. Migrate '{table}.{column}' to an EQL v3 domain type. For help visit {}#mapping-unmappable-encrypted-column", ERROR_DOC_BASE_URL)]
    UnmappableEncryptedColumn {
        table: String,
        column: String,
        column_type: String,
    },

    /// A Bind names a statement Proxy has no Parse for, so Proxy cannot tell whether its
    /// values must be encrypted.
    #[error("Prepared statement '{name}' does not exist on this connection. For help visit {}#mapping-unknown-prepared-statement", ERROR_DOC_BASE_URL)]
    UnknownPreparedStatement { name: String },

    /// A Bind or Describe names a statement that a Parse or Close in an earlier, unanswered
    /// batch replaced. If that batch fails, PostgreSQL skips the change and uses the statement
    /// it replaced, so Proxy cannot tell whether the values must be encrypted or how to rewrite
    /// the description.
    #[error("Prepared statement '{name}' was changed by an earlier pipelined batch that PostgreSQL has not finished. Wait for that batch's results before using it. For help visit {}#mapping-unconfirmed-prepared-statement", ERROR_DOC_BASE_URL)]
    UnconfirmedPreparedStatement { name: String },

    /// An Execute or Describe names a portal that a Bind or Close in an earlier, unanswered
    /// batch replaced. If that batch fails, PostgreSQL skips the change and uses the portal it
    /// replaced, so Proxy cannot tell how to handle its rows.
    #[error("Portal '{name}' was changed by an earlier pipelined batch that PostgreSQL has not finished. Wait for that batch's results before using it. For help visit {}#mapping-unconfirmed-portal", ERROR_DOC_BASE_URL)]
    UnconfirmedPortal { name: String },

    #[error("Statement could not be transformed: {0}")]
    StatementCouldNotBeTransformed(String),

    #[error("Could not parse parameter")]
    CouldNotParseParameter,

    #[error("Statement encountered an internal error. This may be a bug in the statement mapping module of CipherStash Proxy. Please visit {}#mapping-internal-error for more information.", ERROR_DOC_BASE_URL)]
    Internal(String),

    #[error(transparent)]
    EqlMapper(#[from] EqlMapperError),
}

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error(transparent)]
    Certificate(#[from] rustls_pki_types::pem::Error),

    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),

    #[error(transparent)]
    FileOrEnvironment(#[from] config::ConfigError),

    #[error("Client key is not valid. For help visit {}", ERROR_DOC_CONFIG_URL)]
    InvalidClientKey,

    #[error(
        "default_keyset_id is not a valid UUID. For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    InvalidDefaultKeysetId,

    #[error("Server host {name} is not a valid server name")]
    InvalidServerName { name: String },

    #[error("Invalid {name}: {value}")]
    InvalidParameter { name: String, value: String },

    #[error(
        "Invalid --database-url: {reason}. For help visit {}#config-invalid-database-url",
        ERROR_DOC_BASE_URL
    )]
    InvalidDatabaseUrl { reason: String },

    #[error(
        "Invalid Workspace CRN: {crn}. CRN format is `crn:{{region}}.aws:{{workspace_id}}` For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    InvalidWorkspaceCrn { crn: String },

    #[error("Missing an active Encrypt configuration")]
    MissingActiveEncryptConfig,

    #[error(
        "Missing {field} from [{key}] configuration. For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    MissingFieldForKey { field: String, key: String },

    #[error(
        "Missing {field} from configuration. For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    MissingField { field: String },

    #[error(
        "Missing [auth] configuration. Check that workspace_id and client_access_key are defined. For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    MissingAuthKey,

    #[error(
        "Missing [encrypt] configuration. Check that client_id, client_key, and default_keyset_id are defined. For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    MissingEncryptKey,

    #[error(
        "Missing [database] configuration. Check that username, password, and name are defined. For help visit {}",
        ERROR_DOC_CONFIG_URL
    )]
    MissingDatabaseKey,

    #[error("Expected an Encrypt configuration table")]
    MissingEncryptConfigTable,

    #[error("Network configuration change requires restart For help visit {}#config-network-change-requires-restart", ERROR_DOC_BASE_URL)]
    NetworkConfigurationChangeRequiresRestart,

    #[error(transparent)]
    Parse(#[from] serde_json::Error),

    #[error("Invalid encryption configuration: {0}")]
    InvalidEncryptionConfig(#[from] cipherstash_config::errors::ConfigError),

    #[error("Database schema could not be loaded")]
    SchemaCouldNotBeLoaded,

    #[error("Server requires Transport Layer Security (TLS), but no [tls] certificate and private key are configured. For help visit {}#config-missing-or-invalid-tls", ERROR_DOC_BASE_URL)]
    TlsConfigurationRequired,

    #[error(transparent)]
    TlsConfigError(#[from] TlsConfigError),
}

#[derive(Error, Debug)]
pub enum TlsConfigError {
    #[error(
        "Invalid Transport Layer Security (TLS) certificate. For help visit {}#config-missing-or-invalid-tls",
        ERROR_DOC_BASE_URL
    )]
    InvalidCertificate,

    #[error(
        "Invalid Transport Layer Security (TLS) private key. For help visit {}#config-missing-or-invalid-tls",
        ERROR_DOC_BASE_URL
    )]
    InvalidPrivateKey,

    #[error(
        "Missing Transport Layer Security (TLS) certificate at path: {path}. For help visit {}#config-missing-or-invalid-tls",
        ERROR_DOC_BASE_URL
    )]
    MissingCertificate { path: String },

    #[error(
        "Missing Transport Layer Security (TLS) private key at path: {path}. For help visit {}#config-missing-or-invalid-tls",
        ERROR_DOC_BASE_URL
    )]
    MissingPrivateKey { path: String },
}

#[derive(Error, Debug)]
pub enum EncryptError {
    /// Deliberately contains no payload or validation detail: inbound EQL
    /// payloads are attacker-controlled and detailed responses can become an
    /// oracle.
    #[error(
        "Invalid encrypted value. For help visit {}#encrypt-invalid-inbound-eql-payload",
        ERROR_DOC_BASE_URL
    )]
    InvalidInboundEqlPayload,

    #[error(transparent)]
    CiphertextCouldNotBeSerialised(#[from] serde_json::Error),

    #[error("Encrypted column could not be parsed")]
    ColumnCouldNotBeParsed,

    #[error("Encrypted column is null")]
    ColumnIsNull,

    #[error("Column '{column}' in table '{table}' could not be deserialised. For help visit {}#encrypt-column-could-not-be-deserialised", ERROR_DOC_BASE_URL)]
    ColumnCouldNotBeDeserialised { table: String, column: String },

    #[error("Column '{column}' in table '{table}' could not be encrypted. For help visit {}#encrypt-column-could-not-be-encrypted", ERROR_DOC_BASE_URL)]
    ColumnCouldNotBeEncrypted { table: String, column: String },

    #[error("Column configuration for column '{column}' in table '{table}' does not match the encrypted column. For help visit {}#encrypt-column-config-mismatch", ERROR_DOC_BASE_URL)]
    ColumnConfigurationMismatch { table: String, column: String },

    #[error(
        "Could not decrypt data using keyset '{keyset_id}'. For help visit {}#encrypt-could-not-decrypt-data-for-keyset",
        ERROR_DOC_BASE_URL
    )]
    CouldNotDecryptDataForKeyset { keyset_id: String },

    #[error("InvalidIndexTerm")]
    InvalidIndexTerm,

    /// The encryption service returned a different number of values than it was given.
    ///
    /// Bind rewrites pair encrypted values with parameters by position, so a short result
    /// would forward the remaining parameters unencrypted. The statement is refused instead.
    #[error("Expected {expected} encrypted values but received {actual}. For help visit {}#encrypt-result-count-mismatch", ERROR_DOC_BASE_URL)]
    EncryptionResultCountMismatch { expected: usize, actual: usize },

    /// `EqlTermVariant::JsonExtracted` types the RESULT of an encrypted JSON
    /// extraction, which is read back and decrypted — it is never a plaintext
    /// operand on its way to the database, so it should never reach the encrypt
    /// path.
    ///
    /// Refused rather than defaulted to `EqlOperation::Store`: storing would
    /// encrypt a value with a payload shape the query does not expect and
    /// silently return the wrong rows, which is the class of bug this term
    /// exists to eliminate.
    #[error("Internal: an extracted encrypted JSON value reached the encrypt path")]
    JsonExtractedIsNotAnOperand,

    /// EQL v3 orders encrypted jsonb entries by the CLLW-OPE (`op`) term and has
    /// no representation for CLLW-ORE (`oc`), so a column configured for
    /// Standard-mode ste_vec cannot be encrypted. The column has to be
    /// reconfigured and its data re-encrypted.
    #[error("An encrypted jsonb column is configured for ORE ordering, which EQL v3 does not support. For help visit {}#encrypt-ste-vec-ore-mode-unsupported", ERROR_DOC_BASE_URL)]
    SteVecOreModeUnsupported,

    /// `sv[0]` is the decryption root of a SteVec document, so an empty `sv`
    /// array leaves nothing to decrypt.
    #[error("Encrypted jsonb value has no root entry and cannot be decrypted. For help visit {}#encrypt-ste-vec-missing-root-entry", ERROR_DOC_BASE_URL)]
    SteVecMissingRootEntry,

    /// A SteVec entry's selector is the source of both AEAD bindings (nonce and
    /// AAD), so it must be exactly 16 hex-encoded bytes.
    #[error("Encrypted jsonb entry has an invalid selector '{selector}'. For help visit {}#encrypt-ste-vec-selector-invalid", ERROR_DOC_BASE_URL)]
    SteVecSelectorInvalid { selector: String },

    #[error(
        "KeysetId `{id}` could not be parsed using `SET CIPHERSTASH.KEYSET_ID`. KeysetId should be a valid UUID. For help visit {}#encrypt-keyset-id-could-not-be-parsed",
        ERROR_DOC_BASE_URL
    )]
    KeysetIdCouldNotBeParsed { id: String },

    #[error("Setting '{setting}' requires exactly one value. Use a quoted UUID for KEYSET_ID, a keyset name (quoted, unquoted, or numeric) for KEYSET_NAME, or DEFAULT to reset. For help visit {}#encrypt-invalid-keyset-setting-value", ERROR_DOC_BASE_URL)]
    InvalidKeysetSettingValue { setting: String },

    #[error("Setting 'CIPHERSTASH.UNSAFE_DISABLE_MAPPING' requires exactly one boolean value, such as true, false, on, off, yes, no, 1 or 0, or DEFAULT to reset. For help visit {}#encrypt-invalid-mapping-setting-value", ERROR_DOC_BASE_URL)]
    InvalidMappingSettingValue,

    #[error("Setting '{setting}' is not a CipherStash setting. Use CIPHERSTASH.KEYSET_ID, CIPHERSTASH.KEYSET_NAME or CIPHERSTASH.UNSAFE_DISABLE_MAPPING. For help visit {}#encrypt-unknown-cipherstash-setting", ERROR_DOC_BASE_URL)]
    UnknownCipherStashSetting { setting: String },

    #[error(
        "Keyset Id could not be set using `SET CIPHERSTASH.KEYSET_ID`. For help visit {}#encrypt-keyset-id-could-not-be-set",
        ERROR_DOC_BASE_URL
    )]
    KeysetIdCouldNotBeSet,

    #[error(
        "Keyset Name could not be set using `SET CIPHERSTASH.KEYSET_NAME`. For help visit {}#encrypt-keyset-name-could-not-be-set",
        ERROR_DOC_BASE_URL
    )]
    KeysetNameCouldNotBeSet,

    /// This should in practice be unreachable
    #[error("Missing encrypt configuration for column type `{plaintext_type}`. For help visit {}#encrypt-missing-encrypt-configuration", ERROR_DOC_BASE_URL)]
    MissingEncryptConfiguration { plaintext_type: &'static str },

    #[error("Decrypted column could not be encoded as the expected type. For help visit {}#encrypt-plaintext-could-not-be-encoded", ERROR_DOC_BASE_URL)]
    PlaintextCouldNotBeEncoded,

    #[error(transparent)]
    Pipeline(#[from] encryption::EncryptionError),

    #[error(transparent)]
    PlaintextCouldNotBeDecoded(#[from] cipherstash_client::encryption::TypeParseError),

    #[error("Missing keyset identifer.")]
    MissingKeysetIdentifier,

    #[error(
        "Cannot SET CIPHERSTASH.KEYSET if a default keyset has been configured. For help visit {}#encrypt-unexpected-set-keyset",
        ERROR_DOC_BASE_URL
    )]
    UnexpectedSetKeyset,

    #[error(
        "Column '{column}' in table '{table}' has no Encrypt configuration. For help visit {}#encrypt-unknown-column",
        ERROR_DOC_BASE_URL
    )]
    UnknownColumn { table: String, column: String },

    #[error(
        "Unknown keyset name or id '{keyset}'. Check the configured credentials. For help visit {}#encrypt-unknown-keyset",
        ERROR_DOC_BASE_URL
    )]
    UnknownKeysetIdentifier { keyset: String },

    #[error(
        "Table '{table}' has no Encrypt configuration. For help visit {}#encrypt-unknown-table",
        ERROR_DOC_BASE_URL
    )]
    UnknownTable { table: String },

    #[error("Unknown Index Term for column '{}' in table '{}'. For help visit {}#encrypt-unknown-index-term", _0.column(), _0.table(), ERROR_DOC_BASE_URL)]
    UnknownIndexTerm(Identifier),

    #[error("ZeroKMS error: `{}`", _0)]
    ZeroKMS(String),
}

// This impl is very boilerplatey but we can't simply re-export the `cipherstash-client` version of the error
// because Proxy currently manages the documentation links.
impl From<cipherstash_client::eql::EqlError> for EncryptError {
    fn from(value: cipherstash_client::eql::EqlError) -> Self {
        match value {
            cipherstash_client::eql::EqlError::CiphertextCouldNotBeSerialised(error) => {
                Self::CiphertextCouldNotBeSerialised(error)
            }
            cipherstash_client::eql::EqlError::ColumnCouldNotBeParsed => {
                Self::ColumnCouldNotBeParsed
            }
            cipherstash_client::eql::EqlError::ColumnIsNull => Self::ColumnIsNull,
            cipherstash_client::eql::EqlError::ColumnCouldNotBeDeserialised { table, column } => {
                Self::ColumnCouldNotBeDeserialised { table, column }
            }
            cipherstash_client::eql::EqlError::ColumnCouldNotBeEncrypted { table, column } => {
                Self::ColumnCouldNotBeEncrypted { table, column }
            }
            cipherstash_client::eql::EqlError::ColumnConfigurationMismatch { table, column } => {
                Self::ColumnConfigurationMismatch { table, column }
            }
            // cipherstash-client 0.42.0 added a `#[source]` zerokms::Error here
            // so callers can walk the chain to the underlying RetrieveKeyError.
            // Proxy's variant carries only the keyset id, so the chain stops at
            // this boundary — worth threading through if a keyset decrypt
            // failure ever needs diagnosing from Proxy's logs alone.
            cipherstash_client::eql::EqlError::CouldNotDecryptDataForKeyset {
                keyset_id, ..
            } => Self::CouldNotDecryptDataForKeyset { keyset_id },
            cipherstash_client::eql::EqlError::InvalidIndexTerm => Self::InvalidIndexTerm,

            // EQL v3 orders jsonb entries by the byte-comparable CLLW-OPE `op`
            // term and has no CLLW-ORE (`oc`) representation, so a SteVec column
            // still configured in Standard mode cannot be written at all.
            cipherstash_client::eql::EqlError::UnsupportedSteVecOreInV3 => {
                Self::SteVecOreModeUnsupported
            }

            cipherstash_client::eql::EqlError::UnsupportedV3QueryTerm => Self::InvalidIndexTerm,

            // Only reachable by asking the client for a v2 payload, which Proxy
            // never does — v3 is the only envelope it speaks.
            cipherstash_client::eql::EqlError::UnsupportedSteVecInV2 => Self::InvalidIndexTerm,
            cipherstash_client::eql::EqlError::MissingCiphertext(identifier) => {
                Self::ColumnCouldNotBeDeserialised {
                    table: identifier.table,
                    column: identifier.column,
                }
            }
            cipherstash_client::eql::EqlError::KeysetIdCouldNotBeParsed { id } => {
                Self::KeysetIdCouldNotBeParsed { id }
            }
            cipherstash_client::eql::EqlError::KeysetIdCouldNotBeSet => Self::KeysetIdCouldNotBeSet,
            cipherstash_client::eql::EqlError::KeysetNameCouldNotBeSet => {
                Self::KeysetNameCouldNotBeSet
            }
            cipherstash_client::eql::EqlError::MissingEncryptConfiguration { plaintext_type } => {
                Self::MissingEncryptConfiguration { plaintext_type }
            }
            cipherstash_client::eql::EqlError::PlaintextCouldNotBeEncoded => {
                Self::PlaintextCouldNotBeEncoded
            }
            cipherstash_client::eql::EqlError::Pipeline(encryption_error) => {
                Self::Pipeline(encryption_error)
            }
            cipherstash_client::eql::EqlError::PlaintextCouldNotBeDecoded(type_parse_error) => {
                Self::PlaintextCouldNotBeDecoded(type_parse_error)
            }
            cipherstash_client::eql::EqlError::MissingKeysetIdentifier => {
                Self::MissingKeysetIdentifier
            }
            cipherstash_client::eql::EqlError::UnexpectedSetKeyset => Self::UnexpectedSetKeyset,
            cipherstash_client::eql::EqlError::UnknownColumn { table, column } => {
                Self::UnknownColumn { table, column }
            }
            cipherstash_client::eql::EqlError::UnknownKeysetIdentifier { keyset } => {
                Self::UnknownKeysetIdentifier { keyset }
            }
            cipherstash_client::eql::EqlError::UnknownTable { table } => {
                Self::UnknownTable { table }
            }
            cipherstash_client::eql::EqlError::UnknownIndexTerm(identifier) => {
                Self::UnknownIndexTerm(identifier)
            }
            cipherstash_client::eql::EqlError::ZeroKMS(err) => Self::ZeroKMS(err.to_string()),
            cipherstash_client::eql::EqlError::RecordDecrypt(err) => Self::ZeroKMS(err.to_string()),
        }
    }
}

#[derive(Error, Debug)]
pub enum ProtocolError {
    #[error("Database authentication failed. Check username and password. For help visit {}#authentication-failed-database", ERROR_DOC_BASE_URL)]
    AuthenticationFailed,

    #[error("Client authentication failed. Check username and password. For help visit {}#authentication-failed-client", ERROR_DOC_BASE_URL)]
    ClientAuthenticationFailed,

    #[error("A buffered PostgreSQL DataRow was not associated with an operation")]
    HeldDataRowMissingOperation,

    #[error("Buffered PostgreSQL DataRows crossed Execute operation boundaries")]
    HeldDataRowOperationMismatch,

    #[error("A buffered PostgreSQL response was not a DataRow")]
    HeldBackendMessageNotDataRow,

    #[error("Buffered PostgreSQL DataRows were not associated with an encrypted portal")]
    HeldDataRowsNotEncrypted,

    #[error("Expected {expected} DataRow columns, received {received}")]
    DataRowColumnCountMismatch { expected: usize, received: usize },

    #[error("Expected {expected} parameter format codes, received {received}")]
    ParameterFormatCodesMismatch { expected: usize, received: usize },

    #[error("Expected {expected} parameter format codes, received {received}")]
    ParameterResultFormatCodesMismatch { expected: usize, received: usize },

    #[error("Rewritten statement binds parameter {param}, but only {received} were provided")]
    MissingBoundParameter { param: usize, received: usize },

    #[error("Expected a {expected} message, received message code {received}")]
    UnexpectedAuthenticationResponse { expected: String, received: i32 },

    #[error("Expected {expected} message code, received {received}")]
    UnexpectedMessageCode { expected: char, received: char },

    #[error("Unexpected message length {len} for code {code}")]
    UnexpectedMessageLength { code: u8, len: usize },

    #[error("Unexpected null in string")]
    UnexpectedNull,

    #[error("Unexpected target {_0}")]
    UnexpectedDescribeTarget(char),

    #[error("Unexpected SASL authentication method {_0}")]
    UnexpectedSaslAuthenticationMethod(String),

    #[error("Unexpected SSLRequest")]
    UnexpectedSSLRequest,

    #[error("Expected a TLS connection")]
    UnexpectedSSLResponse,

    #[error("Unexpected StartupMessage")]
    UnexpectedStartupMessage,

    #[error("Unsupported authentication method {method_code}")]
    UnsupportedAuthentication { method_code: i32 },
}

impl From<config::ConfigError> for Error {
    fn from(e: config::ConfigError) -> Self {
        Error::Config(e.into())
    }
}

impl From<cipherstash_client::zerokms::ZeroKMSBuilderError> for Error {
    fn from(e: cipherstash_client::zerokms::ZeroKMSBuilderError) -> Self {
        Error::ZeroKMS(e.into())
    }
}

impl From<cipherstash_client::encryption::TypeParseError> for Error {
    fn from(e: cipherstash_client::encryption::TypeParseError) -> Self {
        Error::Encrypt(e.into())
    }
}

impl From<encryption::EncryptionError> for Error {
    fn from(e: encryption::EncryptionError) -> Self {
        Error::Encrypt(e.into())
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::UnexpectedEof => Error::ConnectionClosed,
            _ => Error::Io(e),
        }
    }
}

impl From<rustls_pki_types::pem::Error> for Error {
    fn from(e: rustls_pki_types::pem::Error) -> Self {
        Error::Config(e.into())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Encrypt(e.into())
    }
}

impl From<sqltk::parser::parser::ParserError> for Error {
    fn from(e: sqltk::parser::parser::ParserError) -> Self {
        Error::Mapping(MappingError::InvalidSqlStatement(e.to_string()))
    }
}

impl From<std::ffi::NulError> for Error {
    fn from(_: std::ffi::NulError) -> Self {
        Error::Protocol(ProtocolError::UnexpectedNull)
    }
}

impl From<tokio_postgres::Error> for Error {
    fn from(e: tokio_postgres::Error) -> Self {
        Error::Config(e.into())
    }
}

impl From<std::num::ParseIntError> for Error {
    fn from(_e: std::num::ParseIntError) -> Self {
        MappingError::CouldNotParseParameter.into()
    }
}

impl From<std::num::ParseFloatError> for Error {
    fn from(_e: std::num::ParseFloatError) -> Self {
        MappingError::CouldNotParseParameter.into()
    }
}

impl From<rust_decimal::Error> for Error {
    fn from(_e: rust_decimal::Error) -> Self {
        MappingError::CouldNotParseParameter.into()
    }
}

impl From<chrono::ParseError> for Error {
    fn from(_e: chrono::ParseError) -> Self {
        MappingError::CouldNotParseParameter.into()
    }
}

/// Renders an error and its full `source()` chain on one line: `a: b: c`.
///
/// Use this wherever an error is logged. `Display` on its own is not enough:
/// by convention an error's `Display` describes only that error, and the cause
/// is reached through `source()`. `tokio_postgres::Error` follows that
/// convention from 0.7.18, so `err.to_string()` logs a bare `db error` and
/// drops the server's message.
///
/// Recording the error as a `dyn Error` field does not help either: the
/// `Structured` (JSON) log format renders only `Display`, and it is the default
/// whenever stdout is not a terminal.
///
/// A cause whose text the rendered message already ends with is skipped, so an
/// error that embeds its cause in `Display` (`"...: {0}"` with `#[from]`) is not
/// printed twice.
pub struct ErrorChain<'a>(pub &'a (dyn std::error::Error + 'static));

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rendered = self.0.to_string();
        let mut source = self.0.source();
        while let Some(cause) = source {
            let cause_text = cause.to_string();
            if !rendered.ends_with(&cause_text) {
                rendered.push_str(": ");
                rendered.push_str(&cause_text);
            }
            source = cause.source();
        }
        f.write_str(&rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_internal_error_message() {
        let error = MappingError::Internal("unexpected bug encounterd".to_string());
        let message = error.to_string();

        assert_eq!(format!("Statement encountered an internal error. This may be a bug in the statement mapping module of CipherStash Proxy. Please visit {ERROR_DOC_BASE_URL}#mapping-internal-error for more information."), message);
    }

    #[test]
    fn connection_timeout_message_shows_millis() {
        let error = Error::ConnectionTimeout {
            duration: Duration::from_millis(5000),
        };
        assert_eq!(error.to_string(), "Connection timed out after 5000 ms");
    }

    #[derive(Debug, Error)]
    #[error("{message}")]
    struct Leaf {
        message: &'static str,
    }

    #[derive(Debug, Error)]
    #[error("{message}")]
    struct Wrapper {
        message: &'static str,
        #[source]
        source: Leaf,
    }

    #[test]
    fn error_chain_renders_an_error_without_a_source() {
        let error = Leaf {
            message: "db error",
        };

        assert_eq!(ErrorChain(&error).to_string(), "db error");
    }

    #[test]
    fn error_chain_appends_each_cause() {
        let error = Wrapper {
            message: "db error",
            source: Leaf {
                message: "ERROR: permission denied for table encrypted",
            },
        };

        assert_eq!(
            ErrorChain(&error).to_string(),
            "db error: ERROR: permission denied for table encrypted"
        );
    }

    #[test]
    fn error_chain_skips_a_cause_already_in_the_message() {
        let error = Wrapper {
            message: "Invalid encryption configuration: bad column",
            source: Leaf {
                message: "bad column",
            },
        };

        assert_eq!(
            ErrorChain(&error).to_string(),
            "Invalid encryption configuration: bad column"
        );
    }
}

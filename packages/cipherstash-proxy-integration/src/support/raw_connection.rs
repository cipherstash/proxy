//! A minimal PostgreSQL frontend that writes protocol messages exactly as a test lists them.
//!
//! Drivers such as tokio-postgres decide which messages to send and when to wait for replies.
//! Some Proxy behaviour only shows when a client pipelines messages a driver never sends, such as a duplicate Parse of a statement name followed, before any reply arrives, by a Bind of that name.
//! `RawConnection` sends a list of messages in one write and then reads the replies, one batch per Sync.
//!
//! It supports only what those tests need: TLS when the suite uses it, cleartext, MD5 and SCRAM-SHA-256 password authentication, the extended-protocol messages in [`Frontend`], and text-format values.

use crate::common::configure_test_client;
use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use postgres_protocol::IsNull;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

const USERNAME: &str = "cipherstash";
const PASSWORD: &str = "p@ssword";
const DATABASE: &str = "cipherstash";

/// A frontend message, as a test writes it.
#[derive(Clone, Copy, Debug)]
pub enum Frontend<'a> {
    /// Parse `sql` as the prepared statement `name`, leaving every parameter type to PostgreSQL.
    Parse {
        name: &'a str,
        sql: &'a str,
    },
    /// Bind text-format `values` to `statement`, in the unnamed portal.
    Bind {
        statement: &'a str,
        values: &'a [&'a str],
    },
    /// Execute `portal` to completion.
    Execute {
        portal: &'a str,
    },
    /// Close the prepared statement `name`.
    CloseStatement {
        name: &'a str,
    },
    Sync,
}

/// A backend reply, reduced to what the tests assert on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    ParseComplete,
    BindComplete,
    CloseComplete,
    NoData,
    RowDescription,
    DataRow,
    CommandComplete(String),
    /// An ErrorResponse, with its SQLSTATE code and message.
    Error {
        code: String,
        message: String,
    },
    /// A ReadyForQuery, with its transaction status.
    ReadyForQuery(char),
}

impl Reply {
    /// The SQLSTATE code of an ErrorResponse.
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Reply::Error { code, .. } => Some(code),
            _ => None,
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One authenticated connection that sends raw protocol messages.
pub struct RawConnection {
    stream: Box<dyn Stream>,
    buffer: BytesMut,
}

impl RawConnection {
    /// Connects to `port` as the test user, with TLS unless `CS_TEST_USE_TLS` is `false`, and waits until the connection is ready for a query.
    pub async fn connect(port: u16) -> RawConnection {
        let use_tls = std::env::var("CS_TEST_USE_TLS").as_deref() != Ok("false");
        let mut tcp = TcpStream::connect(("localhost", port)).await.unwrap();

        let stream: Box<dyn Stream> = if use_tls {
            let mut request = BytesMut::new();
            frontend::ssl_request(&mut request);
            tcp.write_all(&request).await.unwrap();
            let response = tcp.read_u8().await.unwrap();
            assert_eq!(response, b'S', "the server refused TLS");

            let connector = TlsConnector::from(Arc::new(configure_test_client()));
            let server_name = ServerName::try_from("localhost").unwrap();
            Box::new(connector.connect(server_name, tcp).await.unwrap())
        } else {
            Box::new(tcp)
        };

        let mut connection = RawConnection {
            stream,
            buffer: BytesMut::new(),
        };
        connection.startup().await;
        connection
    }

    async fn startup(&mut self) {
        let mut out = BytesMut::new();
        frontend::startup_message([("user", USERNAME), ("database", DATABASE)], &mut out).unwrap();
        self.write(&out).await;

        let mut scram = None;
        loop {
            let mut out = BytesMut::new();
            match self.read_message().await {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword => {
                    frontend::password_message(PASSWORD.as_bytes(), &mut out).unwrap();
                }
                Message::AuthenticationMd5Password(body) => {
                    let hash = md5_hash(USERNAME.as_bytes(), PASSWORD.as_bytes(), body.salt());
                    frontend::password_message(hash.as_bytes(), &mut out).unwrap();
                }
                Message::AuthenticationSasl(body) => {
                    let mechanisms: Vec<String> = body
                        .mechanisms()
                        .map(|mechanism| Ok(mechanism.to_owned()))
                        .collect()
                        .unwrap();
                    assert!(
                        mechanisms.iter().any(|m| m == SCRAM_SHA_256),
                        "no supported SASL mechanism in {mechanisms:?}"
                    );
                    let client =
                        ScramSha256::new(PASSWORD.as_bytes(), ChannelBinding::unsupported());
                    frontend::sasl_initial_response(SCRAM_SHA_256, client.message(), &mut out)
                        .unwrap();
                    scram = Some(client);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let client = scram.as_mut().unwrap();
                    client.update(body.data()).unwrap();
                    frontend::sasl_response(client.message(), &mut out).unwrap();
                }
                Message::AuthenticationSaslFinal(body) => {
                    scram.as_mut().unwrap().finish(body.data()).unwrap();
                }
                Message::ErrorResponse(body) => {
                    panic!("startup failed: {:?}", error_reply(body));
                }
                Message::ReadyForQuery(_) => return,
                // ParameterStatus, BackendKeyData and notices
                _ => {}
            }
            if !out.is_empty() {
                self.write(&out).await;
            }
        }
    }

    /// Sends `messages` in one write, without reading any reply.
    pub async fn send(&mut self, messages: &[Frontend<'_>]) {
        let mut out = BytesMut::new();
        for message in messages {
            match *message {
                Frontend::Parse { name, sql } => {
                    frontend::parse(name, sql, std::iter::empty(), &mut out).unwrap()
                }
                Frontend::Bind { statement, values } => frontend::bind(
                    "",
                    statement,
                    std::iter::empty(),
                    values.iter(),
                    |value, buf| {
                        buf.extend_from_slice(value.as_bytes());
                        Ok(IsNull::No)
                    },
                    std::iter::empty(),
                    &mut out,
                )
                .unwrap_or_else(|_| panic!("could not encode a Bind of {statement}")),
                Frontend::Execute { portal } => frontend::execute(portal, 0, &mut out).unwrap(),
                Frontend::CloseStatement { name } => frontend::close(b'S', name, &mut out).unwrap(),
                Frontend::Sync => frontend::sync(&mut out),
            }
        }
        self.write(&out).await;
    }

    /// Reads the replies to one batch, up to and including its ReadyForQuery.
    pub async fn read_batch(&mut self) -> Vec<Reply> {
        let mut replies = Vec::new();
        loop {
            let reply = match self.read_message().await {
                Message::ParseComplete => Reply::ParseComplete,
                Message::BindComplete => Reply::BindComplete,
                Message::CloseComplete => Reply::CloseComplete,
                Message::NoData => Reply::NoData,
                Message::RowDescription(_) => Reply::RowDescription,
                Message::DataRow(_) => Reply::DataRow,
                Message::CommandComplete(body) => {
                    Reply::CommandComplete(body.tag().unwrap().into())
                }
                Message::ErrorResponse(body) => error_reply(body),
                Message::ReadyForQuery(body) => {
                    replies.push(Reply::ReadyForQuery(body.status() as char));
                    return replies;
                }
                // ParameterStatus and notices
                _ => continue,
            };
            replies.push(reply);
        }
    }

    async fn write(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    async fn read_message(&mut self) -> Message {
        loop {
            if let Some(message) = Message::parse(&mut self.buffer).unwrap() {
                return message;
            }
            let read = self.stream.read_buf(&mut self.buffer).await.unwrap();
            assert!(read > 0, "the server closed the connection");
        }
    }
}

fn error_reply(body: postgres_protocol::message::backend::ErrorResponseBody) -> Reply {
    let mut code = String::new();
    let mut message = String::new();
    let mut fields = body.fields();
    while let Some(field) = fields.next().unwrap() {
        match field.type_() {
            b'C' => code = String::from_utf8_lossy(field.value_bytes()).into_owned(),
            b'M' => message = String::from_utf8_lossy(field.value_bytes()).into_owned(),
            _ => {}
        }
    }
    Reply::Error { code, message }
}

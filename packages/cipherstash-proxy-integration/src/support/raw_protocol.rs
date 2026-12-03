//! A bare PostgreSQL wire-protocol client.
//!
//! `tokio-postgres` chooses its own statement names and where each Sync goes, so it cannot send
//! an exact pipeline of Parse, Bind, Close and Sync messages. Tests that need that control queue
//! messages here, send them in one write, and then read every reply up to a given number of
//! ReadyForQuery messages.

use crate::common::{configure_test_client, connection_config};
use bytes::{Buf, BufMut, BytesMut};
use postgres_protocol::message::frontend;
use postgres_protocol::IsNull;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// How long [`RawConnection::round_trip`] waits for each reply
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One message PostgreSQL, through Proxy, sent the client
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    ParseComplete,
    BindComplete,
    CloseComplete,
    NoData,
    CommandComplete(String),
    /// Each column as text, or `None` for NULL
    DataRow(Vec<Option<String>>),
    Error {
        code: String,
        message: String,
    },
    ReadyForQuery,
    /// Any other message, by its type byte
    Other(u8),
}

pub struct RawConnection {
    stream: Box<dyn Stream>,
    outgoing: BytesMut,
    incoming: BytesMut,
}

impl RawConnection {
    /// Connects and authenticates to `port` as the integration tests' user, with TLS unless
    /// `CS_TEST_USE_TLS` is `false`, and waits for the first ReadyForQuery
    pub async fn connect(port: u16) -> Self {
        let config = connection_config(port);
        let mut tcp = TcpStream::connect(("localhost", port)).await.unwrap();
        let stream: Box<dyn Stream> = if std::env::var("CS_TEST_USE_TLS").as_deref() == Ok("false")
        {
            Box::new(tcp)
        } else {
            let mut request = BytesMut::new();
            frontend::ssl_request(&mut request);
            tcp.write_all(&request).await.unwrap();
            assert_eq!(tcp.read_u8().await.unwrap(), b'S', "the server accepts TLS");
            let connector = tokio_rustls::TlsConnector::from(Arc::new(configure_test_client()));
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            Box::new(connector.connect(name, tcp).await.unwrap())
        };
        let mut connection = Self {
            stream,
            outgoing: BytesMut::new(),
            incoming: BytesMut::new(),
        };
        connection.start(&config).await;
        connection
    }

    async fn start(&mut self, config: &tokio_postgres::Config) {
        let user = config.get_user().unwrap();
        let database = config.get_dbname().unwrap();
        let password = config.get_password().unwrap();
        frontend::startup_message([("user", user), ("database", database)], &mut self.outgoing)
            .unwrap();
        self.flush().await;
        loop {
            let (tag, mut body) = self.read_message().await;
            match tag {
                b'R' => match body.get_i32() {
                    0 => {}
                    5 => {
                        let mut salt = [0; 4];
                        body.copy_to_slice(&mut salt);
                        let hash = postgres_protocol::authentication::md5_hash(
                            user.as_bytes(),
                            password,
                            salt,
                        );
                        frontend::password_message(hash.as_bytes(), &mut self.outgoing).unwrap();
                        self.flush().await;
                    }
                    method => panic!("unsupported authentication method {method}"),
                },
                b'E' => panic!("connection refused: {:?}", error_reply(body)),
                b'Z' => return,
                _ => {}
            }
        }
    }

    /// Queues a simple Query, which PostgreSQL answers up to its own ReadyForQuery
    pub fn query(&mut self, sql: &str) -> &mut Self {
        frontend::query(sql, &mut self.outgoing).unwrap();
        self
    }

    pub fn parse(&mut self, statement: &str, sql: &str) -> &mut Self {
        frontend::parse(statement, sql, [], &mut self.outgoing).unwrap();
        self
    }

    /// Binds text-format `values` to `statement` as `portal`
    pub fn bind(&mut self, portal: &str, statement: &str, values: &[&str]) -> &mut Self {
        frontend::bind(
            portal,
            statement,
            [0],
            values.iter(),
            |value, buf| {
                buf.put_slice(value.as_bytes());
                Ok(IsNull::No)
            },
            [0],
            &mut self.outgoing,
        )
        .unwrap_or_else(|_| panic!("could not encode a Bind of {statement}"));
        self
    }

    pub fn execute(&mut self, portal: &str) -> &mut Self {
        frontend::execute(portal, 0, &mut self.outgoing).unwrap();
        self
    }

    pub fn close_statement(&mut self, statement: &str) -> &mut Self {
        frontend::close(b'S', statement, &mut self.outgoing).unwrap();
        self
    }

    pub fn describe_statement(&mut self, statement: &str) -> &mut Self {
        frontend::describe(b'S', statement, &mut self.outgoing).unwrap();
        self
    }

    pub fn sync(&mut self) -> &mut Self {
        frontend::sync(&mut self.outgoing);
        self
    }

    /// Sends every queued message in one write. That fixes the order the messages are sent in
    /// and nothing else: Proxy forwards each message as it reads it, so PostgreSQL can answer an
    /// early message before Proxy reads a later one. A test that needs Proxy to read a later
    /// message first has to keep PostgreSQL busy until then.
    pub async fn flush(&mut self) {
        self.stream.write_all(&self.outgoing).await.unwrap();
        self.stream.flush().await.unwrap();
        self.outgoing.clear();
    }

    /// Sends the queued messages and reads every reply up to the `count`th ReadyForQuery.
    ///
    /// Panics with the replies read so far if any reply takes longer than [`REPLY_TIMEOUT`], so
    /// a test of a reply Proxy holds or drops fails rather than hangs.
    pub async fn round_trip(&mut self, count: usize) -> Vec<Reply> {
        self.flush().await;
        let mut replies = Vec::new();
        let mut ready = 0;
        while ready < count {
            let Ok(reply) = tokio::time::timeout(REPLY_TIMEOUT, self.read_reply()).await else {
                panic!(
                    "no reply within {REPLY_TIMEOUT:?}, after {ready} of {count} ReadyForQuery: {replies:?}"
                );
            };
            if reply == Reply::ReadyForQuery {
                ready += 1;
            }
            replies.push(reply);
        }
        replies
    }

    async fn read_reply(&mut self) -> Reply {
        let (tag, mut body) = self.read_message().await;
        match tag {
            b'1' => Reply::ParseComplete,
            b'2' => Reply::BindComplete,
            b'3' => Reply::CloseComplete,
            b'n' => Reply::NoData,
            b'C' => Reply::CommandComplete(cstring(&mut body)),
            b'D' => {
                let columns = body.get_i16();
                Reply::DataRow(
                    (0..columns)
                        .map(|_| {
                            let length = body.get_i32();
                            (length >= 0).then(|| {
                                let value = body.split_to(length as usize);
                                String::from_utf8_lossy(&value).into_owned()
                            })
                        })
                        .collect(),
                )
            }
            b'E' => error_reply(body),
            b'Z' => Reply::ReadyForQuery,
            tag => Reply::Other(tag),
        }
    }

    async fn read_message(&mut self) -> (u8, BytesMut) {
        loop {
            if self.incoming.len() >= 5 {
                let length = i32::from_be_bytes(self.incoming[1..5].try_into().unwrap()) as usize;
                if self.incoming.len() > length {
                    let tag = self.incoming.get_u8();
                    let _ = self.incoming.get_i32();
                    let body = self.incoming.split_to(length - 4);
                    return (tag, body);
                }
            }
            let read = self.stream.read_buf(&mut self.incoming).await.unwrap();
            assert_ne!(read, 0, "the server closed the connection");
        }
    }
}

fn cstring(body: &mut BytesMut) -> String {
    let end = body.iter().position(|byte| *byte == 0).unwrap();
    let value = String::from_utf8_lossy(&body.split_to(end)).into_owned();
    body.advance(1);
    value
}

fn error_reply(mut body: BytesMut) -> Reply {
    let (mut code, mut message) = (String::new(), String::new());
    while body.has_remaining() {
        match body.get_u8() {
            0 => break,
            b'C' => code = cstring(&mut body),
            b'M' => message = cstring(&mut body),
            _ => {
                let _ = cstring(&mut body);
            }
        }
    }
    Reply::Error { code, message }
}

//! The LDAP connection: the few LDAPv3 operations directory sign-in needs
//! (RFC 4511: bind, search, StartTLS, unbind), over TCP with rustls.
//!
//! Requests are written with [`super::ber`]; filters are checked and encoded
//! by `ldap3`'s RFC 4515 parser. Answers are read with
//! [`super::ber::read`], which never panics: a malformed or hostile answer
//! ends the connection with an error. Every operation has a time limit, and
//! answers are capped in size and in entries.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use super::ber::{self, Element, APPLICATION, CONTEXT};
use super::tls::{Endpoint, Security};
use super::{filter, DirectoryAccount, DirectoryClient, DirectoryConfig, DirectoryError};

/// Connecting (name lookup and TCP) may take this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A whole sign-in or look-up may take this long.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest LDAP message read.
const MAX_MESSAGE: usize = 4 << 20;
/// Most groups read for one user from a nested-group search.
const MAX_GROUPS: i64 = 1000;
/// The StartTLS extended operation (RFC 4511 §4.14).
const STARTTLS_OID: &[u8] = b"1.3.6.1.4.1.1466.20037";

/// LDAP result codes used here.
const SUCCESS: i64 = 0;
const SIZE_LIMIT_EXCEEDED: i64 = 4;
const NO_SUCH_OBJECT: i64 = 32;
const INVALID_CREDENTIALS: i64 = 49;
const UNWILLING_TO_PERFORM: i64 = 53;

/// Speaks to a real directory server.
#[derive(Debug, Default, Clone)]
pub struct LdapDirectory;

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// The outcome of an operation (`LDAPResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    code: i64,
    message: String,
}

/// A search result entry: its DN and attributes (names in lower case).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Entry {
    dn: String,
    attributes: HashMap<String, Vec<String>>,
}

impl Entry {
    fn first(&self, name: &str) -> Option<&str> {
        self.attributes
            .get(&name.to_ascii_lowercase())
            .and_then(|values| values.first())
            .map(String::as_str)
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.attributes
            .get(&name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    }
}

fn protocol(text: &str) -> DirectoryError {
    DirectoryError::Protocol(text.to_owned())
}

/// Server text kept short and printable (it is logged and shown to admins).
fn short(text: &str) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    clean.trim().to_owned()
}

fn io_error(error: &std::io::Error) -> DirectoryError {
    if let Some(text) = super::tls::describe(error) {
        return DirectoryError::Tls(text);
    }
    if error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some())
    {
        return DirectoryError::Tls(format!("TLS failed: {}", short(&error.to_string())));
    }
    DirectoryError::Unreachable(short(&error.to_string()))
}

struct Connection<S> {
    io: S,
    next_id: i64,
    buffer: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    fn new(io: S) -> Self {
        Self {
            io,
            next_id: 1,
            buffer: Vec::new(),
        }
    }

    async fn send(&mut self, operation: Vec<u8>) -> Result<i64, DirectoryError> {
        let id = self.next_id;
        self.next_id += 1;
        let message = ber::sequence(&[ber::integer(id), operation]);
        self.io
            .write_all(&message)
            .await
            .map_err(|e| io_error(&e))?;
        self.io.flush().await.map_err(|e| io_error(&e))?;
        Ok(id)
    }

    /// The next message: its id and operation.
    async fn receive(&mut self) -> Result<(i64, Element), DirectoryError> {
        loop {
            match ber::frame_len(&self.buffer, MAX_MESSAGE) {
                Ok(len) if self.buffer.len() >= len => {
                    let frame: Vec<u8> = self.buffer.drain(..len).collect();
                    let (message, _) =
                        ber::read(&frame).map_err(|_| protocol("a malformed message"))?;
                    return split_message(message);
                }
                Ok(_) | Err(ber::Error::Incomplete) => {}
                Err(ber::Error::Invalid) => {
                    return Err(protocol("a malformed or oversized message"))
                }
            }
            let mut chunk = [0_u8; 16 * 1024];
            let read = self.io.read(&mut chunk).await.map_err(|e| io_error(&e))?;
            if read == 0 {
                return Err(DirectoryError::Unreachable(
                    "the server closed the connection".into(),
                ));
            }
            self.buffer
                .extend_from_slice(chunk.get(..read).unwrap_or_default());
        }
    }

    /// The operation answering request `id` (unsolicited notices end the
    /// connection).
    async fn answer(&mut self, id: i64) -> Result<Element, DirectoryError> {
        loop {
            let (got, operation) = self.receive().await?;
            if got == id {
                return Ok(operation);
            }
            if got == 0 {
                return Err(DirectoryError::Unreachable(
                    "the server ended the connection".into(),
                ));
            }
        }
    }

    async fn start_tls(&mut self) -> Result<(), DirectoryError> {
        let request = ber::tlv(
            APPLICATION,
            true,
            23,
            &ber::tlv(CONTEXT, false, 0, STARTTLS_OID),
        );
        let id = self.send(request).await?;
        let answer = self.answer(id).await?;
        if !answer.is(APPLICATION, 24) {
            return Err(protocol("no StartTLS answer"));
        }
        let outcome = outcome_of(&answer)?;
        if outcome.code != SUCCESS {
            return Err(DirectoryError::Tls(format!(
                "The directory server refused StartTLS ({})",
                short(&outcome.message)
            )));
        }
        // Anything sent before the handshake would be read as if protected.
        if !self.buffer.is_empty() {
            return Err(protocol("data before the TLS handshake"));
        }
        Ok(())
    }

    async fn bind(&mut self, dn: &str, password: &str) -> Result<Outcome, DirectoryError> {
        let request = ber::tlv(
            APPLICATION,
            true,
            0,
            &[
                ber::integer(3),
                ber::octets(dn.as_bytes()),
                ber::tlv(CONTEXT, false, 0, password.as_bytes()),
            ]
            .concat(),
        );
        let request = Zeroizing::new(request);
        let id = self.send(request.to_vec()).await?;
        let answer = self.answer(id).await?;
        if !answer.is(APPLICATION, 1) {
            return Err(protocol("no bind answer"));
        }
        outcome_of(&answer)
    }

    /// Entries under `base` (whole subtree) matching `search_filter`, with
    /// `attributes`; at most `limit`.
    async fn search(
        &mut self,
        base: &str,
        search_filter: &str,
        attributes: &[&str],
        limit: i64,
    ) -> Result<Vec<Entry>, DirectoryError> {
        let parsed = ldap3::parse_filter(search_filter)
            .map_err(|_| DirectoryError::Settings("The search filter is not valid".into()))?;
        let filter_bytes = ber::from_structure(&ldap3::asn1::ASNTag::into_structure(parsed))
            .ok_or_else(|| DirectoryError::Settings("The search filter is not valid".into()))?;
        let attribute_list: Vec<Vec<u8>> = attributes
            .iter()
            .map(|a| ber::octets(a.as_bytes()))
            .collect();
        let request = ber::tlv(
            APPLICATION,
            true,
            3,
            &[
                ber::octets(base.as_bytes()),
                ber::enumerated(2), // whole subtree
                ber::enumerated(0), // never dereference aliases
                ber::integer(limit),
                ber::integer(OPERATION_TIMEOUT.as_secs() as i64),
                ber::boolean(false),
                filter_bytes,
                ber::sequence(&attribute_list),
            ]
            .concat(),
        );
        let id = self.send(request).await?;
        let mut entries = Vec::new();
        loop {
            let answer = self.answer(id).await?;
            if answer.is(APPLICATION, 4) {
                entries.push(entry_of(&answer)?);
                if entries.len() as i64 > limit {
                    return Err(protocol("more entries than asked for"));
                }
            } else if answer.is(APPLICATION, 19) {
                // A continuation reference (another server): not followed.
            } else if answer.is(APPLICATION, 5) {
                let outcome = outcome_of(&answer)?;
                return match outcome.code {
                    SUCCESS | SIZE_LIMIT_EXCEEDED => Ok(entries),
                    NO_SUCH_OBJECT => Err(DirectoryError::Settings(
                        "The base DN was not found in the directory".into(),
                    )),
                    code => Err(DirectoryError::Protocol(format!(
                        "search refused ({code}: {})",
                        short(&outcome.message)
                    ))),
                };
            } else {
                return Err(protocol("an unexpected answer to a search"));
            }
        }
    }

    async fn close(mut self) {
        // Unbind (no answer), then let go; failures do not matter here.
        if let Ok(id) = self.send(ber::tlv(APPLICATION, false, 2, &[])).await {
            tracing::trace!(id, "LDAP unbind sent");
        }
        let _ = self.io.shutdown().await;
    }
}

/// (message id, operation) of an LDAPMessage.
fn split_message(message: Element) -> Result<(i64, Element), DirectoryError> {
    if !message.is(ber::UNIVERSAL, u32::from(ber::SEQUENCE)) {
        return Err(protocol("a message that is not a sequence"));
    }
    let mut parts = match message.value {
        ber::Value::Constructed(parts) => parts.into_iter(),
        ber::Value::Primitive(_) => return Err(protocol("a message that is not a sequence")),
    };
    let id = parts
        .next()
        .filter(|p| p.is(ber::UNIVERSAL, u32::from(ber::INTEGER)))
        .and_then(|p| p.integer())
        .ok_or_else(|| protocol("a message without an id"))?;
    let operation = parts
        .next()
        .filter(|p| p.class == APPLICATION)
        .ok_or_else(|| protocol("a message without an operation"))?;
    Ok((id, operation))
}

/// The LDAPResult at the start of a response.
fn outcome_of(answer: &Element) -> Result<Outcome, DirectoryError> {
    let parts = answer
        .children()
        .ok_or_else(|| protocol("a result without parts"))?;
    let code = parts
        .first()
        .filter(|p| p.is(ber::UNIVERSAL, u32::from(ber::ENUMERATED)))
        .and_then(Element::integer)
        .ok_or_else(|| protocol("a result without a code"))?;
    let message = parts.get(2).and_then(Element::text).unwrap_or_default();
    Ok(Outcome { code, message })
}

fn entry_of(answer: &Element) -> Result<Entry, DirectoryError> {
    let parts = answer
        .children()
        .ok_or_else(|| protocol("an entry without parts"))?;
    let dn = parts
        .first()
        .and_then(Element::text)
        .ok_or_else(|| protocol("an entry without a DN"))?;
    let mut attributes: HashMap<String, Vec<String>> = HashMap::new();
    let list = parts.get(1).and_then(Element::children).unwrap_or_default();
    for attribute in list {
        let Some([kind, values]) = attribute.children() else {
            return Err(protocol("a malformed attribute"));
        };
        let name = kind
            .text()
            .ok_or_else(|| protocol("a malformed attribute"))?
            .to_ascii_lowercase();
        let values = values
            .children()
            .ok_or_else(|| protocol("a malformed attribute"))?
            .iter()
            .filter_map(Element::text);
        attributes.entry(name).or_default().extend(values);
    }
    Ok(Entry { dn, attributes })
}

/// A connection to `config`'s server, protected as it asks.
async fn open(config: &DirectoryConfig) -> Result<Connection<Box<dyn Io>>, DirectoryError> {
    let endpoint = Endpoint::of(config).map_err(DirectoryError::Settings)?;
    let tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
    )
    .await
    .map_err(|_| DirectoryError::Unreachable("no answer in time".into()))?
    .map_err(|e| DirectoryError::Unreachable(short(&e.to_string())))?;
    let _ = tcp.set_nodelay(true);
    match endpoint.security {
        Security::Plain => Ok(Connection::new(Box::new(tcp))),
        Security::Tls => Ok(Connection::new(Box::new(
            handshake(config, &endpoint, tcp).await?,
        ))),
        Security::StartTls => {
            let mut plain = Connection::new(tcp);
            plain.start_tls().await?;
            let next_id = plain.next_id;
            let tls = handshake(config, &endpoint, plain.io).await?;
            let mut connection: Connection<Box<dyn Io>> = Connection::new(Box::new(tls));
            connection.next_id = next_id;
            Ok(connection)
        }
    }
}

async fn handshake(
    config: &DirectoryConfig,
    endpoint: &Endpoint,
    tcp: tokio::net::TcpStream,
) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, DirectoryError> {
    let for_tls = config.clone();
    // The CA file is read here: off the async workers.
    let client_config = tokio::task::spawn_blocking(move || super::tls::client_config(&for_tls))
        .await
        .map_err(|_| DirectoryError::Tls("TLS could not be set up".into()))?
        .map_err(DirectoryError::Tls)?;
    let name = rustls::pki_types::ServerName::try_from(endpoint.host.clone())
        .map_err(|_| DirectoryError::Settings("The directory server's name is not valid".into()))?;
    tokio_rustls::TlsConnector::from(Arc::new(client_config))
        .connect(name, tcp)
        .await
        .map_err(|e| io_error(&e))
}

async fn service_bind<S: AsyncRead + AsyncWrite + Unpin>(
    connection: &mut Connection<S>,
    config: &DirectoryConfig,
    bind_password: &str,
) -> Result<(), DirectoryError> {
    if config.bind_dn.trim().is_empty() || bind_password.is_empty() {
        return Err(DirectoryError::Settings(
            "Enter the service account (bind DN and password)".into(),
        ));
    }
    let outcome = connection
        .bind(config.bind_dn.trim(), bind_password)
        .await?;
    match outcome.code {
        SUCCESS => Ok(()),
        INVALID_CREDENTIALS => Err(DirectoryError::ServiceBind(
            "wrong bind DN or password".into(),
        )),
        code => Err(DirectoryError::ServiceBind(format!(
            "{code}: {}",
            short(&outcome.message)
        ))),
    }
}

/// The one user entry `typed` names, with their groups.
async fn find<S: AsyncRead + AsyncWrite + Unpin>(
    connection: &mut Connection<S>,
    config: &DirectoryConfig,
    typed: &str,
) -> Result<DirectoryAccount, DirectoryError> {
    let search_filter =
        filter::user_search(&config.user_filter, &config.username_attributes, typed);
    let mut attributes: Vec<&str> = config
        .username_attributes
        .iter()
        .map(String::as_str)
        .collect();
    attributes.push(config.group_attribute.as_str());
    attributes.push("userAccountControl");
    let mut entries = connection
        .search(config.base_dn.trim(), &search_filter, &attributes, 2)
        .await?;
    let entry = match entries.len() {
        0 => return Err(DirectoryError::NotFound),
        1 => entries.remove(0),
        _ => return Err(DirectoryError::Ambiguous),
    };
    if entry.dn.trim().is_empty() {
        // Binding with an empty DN would be anonymous.
        return Err(protocol("a user entry without a DN"));
    }
    let mut groups = entry.all(&config.group_attribute);
    if config.nested_groups {
        let nested = connection
            .search(
                config.base_dn.trim(),
                &filter::nested_groups(&entry.dn),
                &["1.1"],
                MAX_GROUPS,
            )
            .await?;
        for group in nested {
            if !groups
                .iter()
                .any(|g| filter::normalize_dn(g) == filter::normalize_dn(&group.dn))
            {
                groups.push(group.dn);
            }
        }
    }
    Ok(DirectoryAccount {
        login: entry
            .first(config.name_attribute())
            .map_or_else(|| typed.trim().to_owned(), str::to_owned),
        disabled: super::disabled_by(entry.first("userAccountControl")),
        dn: entry.dn,
        groups,
    })
}

async fn within<T>(
    work: impl std::future::Future<Output = Result<T, DirectoryError>>,
) -> Result<T, DirectoryError> {
    tokio::time::timeout(OPERATION_TIMEOUT, work)
        .await
        .map_err(|_| {
            DirectoryError::Unreachable("the directory server did not answer in time".into())
        })?
}

#[async_trait::async_trait]
impl DirectoryClient for LdapDirectory {
    async fn authenticate(
        &self,
        config: &DirectoryConfig,
        bind_password: &str,
        username: &str,
        password: &str,
    ) -> Result<DirectoryAccount, DirectoryError> {
        // An empty password is an anonymous bind, which servers accept.
        if password.is_empty() {
            return Err(DirectoryError::InvalidCredentials);
        }
        within(async {
            let mut connection = open(config).await?;
            service_bind(&mut connection, config, bind_password).await?;
            let account = find(&mut connection, config, username).await?;
            if account.disabled {
                connection.close().await;
                return Err(DirectoryError::Disabled);
            }
            let outcome = connection.bind(&account.dn, password).await?;
            connection.close().await;
            match outcome.code {
                SUCCESS => Ok(account),
                // Active Directory names a turned-off account "data 533".
                INVALID_CREDENTIALS if outcome.message.contains("data 533") => {
                    Err(DirectoryError::Disabled)
                }
                INVALID_CREDENTIALS | UNWILLING_TO_PERFORM => {
                    Err(DirectoryError::InvalidCredentials)
                }
                code => Err(DirectoryError::Protocol(format!(
                    "sign-in refused ({code}: {})",
                    short(&outcome.message)
                ))),
            }
        })
        .await
    }

    async fn lookup(
        &self,
        config: &DirectoryConfig,
        bind_password: &str,
        username: &str,
    ) -> Result<DirectoryAccount, DirectoryError> {
        within(async {
            let mut connection = open(config).await?;
            service_bind(&mut connection, config, bind_password).await?;
            let account = find(&mut connection, config, username).await;
            connection.close().await;
            account
        })
        .await
    }

    async fn probe(
        &self,
        config: &DirectoryConfig,
        bind_password: &str,
    ) -> Result<(), DirectoryError> {
        within(async {
            let mut connection = open(config).await?;
            service_bind(&mut connection, config, bind_password).await?;
            connection.close().await;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
#[path = "ldap_tests.rs"]
mod tests;

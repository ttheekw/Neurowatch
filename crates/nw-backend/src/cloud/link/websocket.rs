//! One authenticated, bounded, outbound control connection per node identity.
//! Failed operations are returned to their existing scheduler; writes are never
//! silently replayed on reconnect. Media continues through LiveKit.
//!
//! The control connection asks for portal events (`?events=1`). When the portal
//! agrees, it sends `{"event": <topic>}` whenever something this node pulls for
//! changes; the event only wakes the matching loop, which then makes its usual
//! signed request (see [`CloudSignals`]).
use super::*;
use futures_util::{SinkExt, StreamExt};
use nw_core::json::ValueExt;
use std::collections::{HashMap, HashSet};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_tungstenite::{client_async_tls_with_config, MaybeTlsStream, WebSocketStream};

const CONNECT_OPERATION: &str = "websocket_connect";
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_INFLIGHT: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) fn socket_url(endpoint: &CloudEndpoint, node_id: &str) -> Result<reqwest::Url> {
    let mut url = endpoint.join(&format!("v1/nodes/{node_id}/ws"))?;
    let scheme = if endpoint.0.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    url.set_scheme(scheme)
        .map_err(|_| CloudError::Invalid("invalid WebSocket URL".into()))?;
    Ok(url)
}

pub(super) fn retry_delay(failures: u32, entropy: u16) -> Duration {
    let base = (1u64 << failures.min(5)).min(30) * 1000;
    let factor = 800 + u64::from(entropy % 1001) * 400 / 1000;
    Duration::from_millis(base * factor / 1000)
}

#[derive(Clone, PartialEq, Eq)]
struct Binding {
    endpoint: String,
    tenant: String,
    node: String,
    epoch: u64,
}

impl Binding {
    fn from_body(endpoint: &CloudEndpoint, body: &Value) -> Result<Self> {
        let tenant = body["tenant_id"].as_str().ok_or(CloudError::State)?;
        let node = body["node_id"].as_str().ok_or(CloudError::State)?;
        uuid::Uuid::parse_str(tenant).map_err(|_| CloudError::State)?;
        uuid::Uuid::parse_str(node).map_err(|_| CloudError::State)?;
        Ok(Self {
            endpoint: endpoint.0.as_str().into(),
            tenant: tenant.into(),
            node: node.into(),
            epoch: body["auth_epoch"].as_u64().ok_or(CloudError::State)?,
        })
    }

    fn matches_endpoint(&self, raw: &str, policy: EndpointPolicy) -> bool {
        // Enrollment retains the operator's URL spelling. Compare the validated
        // parsed URL so a missing root slash does not retire a valid session.
        parse_persisted_endpoint(raw, policy)
            .is_ok_and(|endpoint| endpoint.0.as_str() == self.endpoint)
    }

    fn is_current(&self, inner: &Inner) -> bool {
        let status = &inner.persisted.status;
        status.phase == LinkPhase::Linked
            && status.node_id.as_deref() == Some(&self.node)
            && status.tenant_id.as_deref() == Some(&self.tenant)
            && status.auth_epoch == Some(self.epoch)
            && status
                .endpoint
                .as_deref()
                .is_some_and(|raw| self.matches_endpoint(raw, inner.policy))
    }

    fn still_linked(&self, inner: &Inner) -> bool {
        self.is_current(inner)
            || inner
                .persisted
                .pending_unlink
                .as_ref()
                .is_some_and(|pending| {
                    pending.node_id == self.node
                        && pending.tenant_id == self.tenant
                        && pending.auth_epoch == self.epoch
                        && self.matches_endpoint(&pending.endpoint, inner.policy)
                })
    }
}

struct Command {
    id: String,
    method: String,
    text: String,
    deadline: Instant,
    reply: oneshot::Sender<Result<Value>>,
}

struct Inflight {
    method: String,
    deadline: Instant,
    reply: Option<oneshot::Sender<Result<Value>>>,
    /// When it was written ([`CloudClock::system_now`]), to learn the cloud's
    /// clock from the answer's `server_time`.
    sent: OffsetDateTime,
}

struct Client {
    binding: Binding,
    commands: mpsc::Sender<Command>,
    /// The operations the portal said it accepts when this connection opened;
    /// `None` from portals that do not say.
    offered: Option<Arc<HashSet<String>>>,
    stop: watch::Sender<bool>,
    started: Instant,
    ended: Arc<Mutex<Option<Instant>>>,
}

#[derive(Default)]
struct State {
    client: Option<Client>,
    failures: u32,
    retry_at: Option<Instant>,
    binding: Option<Binding>,
}

#[derive(Default)]
pub(super) struct WsTransport {
    state: AsyncMutex<State>,
    /// Ask the portal for events. Only the node's own control connection does;
    /// a temporary socket for an earlier identity must not take them over.
    events: bool,
}

pub(super) struct RequestOptions<'a> {
    pub wait: f64,
    pub known: Option<&'a str>,
    pub events: bool,
    pub events_only: bool,
}

impl WsTransport {
    pub(super) fn with_events() -> Self {
        Self {
            events: true,
            ..Self::default()
        }
    }

    pub(super) async fn close(&self) {
        let mut state = self.state.lock().await;
        if let Some(client) = state.client.take() {
            let _ = client.stop.send(true);
        }
        state.retry_at = None;
    }

    pub(super) async fn request(
        &self,
        node: &CloudNode,
        endpoint: &CloudEndpoint,
        method: &str,
        body: &Value,
        options: RequestOptions<'_>,
    ) -> Result<Value> {
        let binding = Binding::from_body(endpoint, body)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let (sender, offered) =
            tokio::time::timeout_at(deadline, self.client(node, endpoint, binding))
                .await
                .map_err(|_| CloudError::Network("WebSocket connection timed out".into()))??;
        // Ask only for what this portal accepts: a newer recorder must not
        // be refused by an older portal for an operation it doesn't know yet.
        if method == "challenge" {
            if let (Some(offered), Some(operation)) = (&offered, body["operation"].as_str()) {
                if !offered.contains(operation) {
                    return Err(CloudError::NotOffered(operation.into()));
                }
            }
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut message = json!({"id": id, "method": method, "body": body,
            "wait": options.wait, "known": options.known});
        // Event relay capabilities belong to the pull, not the signed proof.
        // Keep other messages compatible with portals that forbid extra fields.
        if method == CONFIG_PULL_OPERATION {
            message.set("events", json!(options.events));
            message.set("events_only", json!(options.events_only));
        }
        let text = message.to_string();
        if text.len() > MAX_BYTES {
            return Err(CloudError::Invalid("WebSocket message too large".into()));
        }
        let (tx, rx) = oneshot::channel();
        tokio::time::timeout_at(
            deadline,
            sender.send(Command {
                id,
                method: method.into(),
                text,
                deadline,
                reply: tx,
            }),
        )
        .await
        .map_err(|_| CloudError::Network("WebSocket queue timed out".into()))?
        .map_err(|_| CloudError::Network("WebSocket disconnected".into()))?;
        tokio::time::timeout_at(deadline, rx)
            .await
            .map_err(|_| CloudError::Network("WebSocket request timed out".into()))?
            .map_err(|_| CloudError::Network("WebSocket disconnected".into()))?
    }

    async fn client(
        &self,
        node: &CloudNode,
        endpoint: &CloudEndpoint,
        binding: Binding,
    ) -> Result<(mpsc::Sender<Command>, Option<Arc<HashSet<String>>>)> {
        let mut state = self.state.lock().await;
        if let Some(client) = &state.client {
            if client.binding == binding && !client.commands.is_closed() {
                return Ok((client.commands.clone(), client.offered.clone()));
            }
        }
        if state.binding.as_ref() != Some(&binding) {
            state.failures = 0;
            state.retry_at = None;
            state.binding = Some(binding.clone());
        }
        if let Some(client) = state.client.take() {
            let _ = client.stop.send(true);
            if client.binding == binding {
                if client.started.elapsed() > Duration::from_secs(30) {
                    state.failures = 0;
                }
                let ended = client
                    .ended
                    .lock()
                    .ok()
                    .and_then(|end| *end)
                    .unwrap_or_else(Instant::now);
                state.retry_at = Some(ended + retry_delay(state.failures, entropy()));
                state.failures = state.failures.saturating_add(1);
            }
        }
        if state.retry_at.is_some_and(|at| Instant::now() < at) {
            return Err(CloudError::Network("WebSocket reconnect backoff".into()));
        }
        // Persist the retry gate before awaiting: a scheduler cancelling this
        // future must not turn parallel reporting loops into a reconnect storm.
        state.retry_at =
            Some(Instant::now() + Duration::from_secs(10) + retry_delay(state.failures, entropy()));
        tracing::info!(target: "cloud_ws::connection", node_id = %binding.node,
            cloud_endpoint = %binding.endpoint, "[ws.connection] connecting");
        let connected = tokio::time::timeout(
            Duration::from_secs(10),
            connect(node, endpoint, &binding, self.events),
        )
        .await
        .unwrap_or_else(|_| Err(CloudError::Network("WebSocket connection timed out".into())));
        let (socket, events, offered) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                let pause = if matches!(error, CloudError::Refused(_)) {
                    Duration::from_secs(30)
                } else {
                    retry_delay(state.failures, entropy())
                };
                state.retry_at = Some(Instant::now() + pause);
                state.failures = state.failures.saturating_add(1);
                // Log only fixed diagnostic codes, never driver/server text.
                let failure = match &error {
                    CloudError::Refused(_) => "authentication_refused",
                    CloudError::Network(message) => match message.as_str() {
                        "WebSocket DNS failed" => "dns_failed",
                        "WebSocket TCP connection failed" => "tcp_connection_failed",
                        "WebSocket TCP setup failed" => "tcp_setup_failed",
                        "WebSocket upgrade or TLS failed" => "upgrade_or_tls_failed",
                        "WebSocket TLS configuration failed" => "tls_configuration_failed",
                        "WebSocket connection timed out" => "connection_timeout",
                        "WebSocket handshake disconnected" => "handshake_disconnected",
                        _ => "protocol_failed",
                    },
                    CloudError::Invalid(_) => "endpoint_rejected",
                    _ => "local_state_unavailable",
                };
                tracing::warn!(target: "cloud_ws::connection", node_id = %binding.node,
                    failure, retry_ms = pause.as_millis() as u64,
                    "[ws.connection] connect failed; reconnect scheduled");
                return Err(error);
            }
        };
        let (commands, receiver) = mpsc::channel(MAX_INFLIGHT);
        let (stop, stopping) = watch::channel(false);
        let inner = Arc::clone(&node.inner);
        let running_binding = binding.clone();
        let ended = Arc::new(Mutex::new(None));
        let running_ended = Arc::clone(&ended);
        let signals = Arc::clone(&node.signals);
        let clock = node.clock();
        let connection = if events { signals.connected() } else { 0 };
        tokio::spawn(async move {
            run(
                socket,
                receiver,
                stopping,
                inner,
                running_binding,
                running_ended,
                (signals, connection, clock),
            )
            .await;
        });
        let offered = offered.map(Arc::new);
        state.client = Some(Client {
            binding: binding.clone(),
            commands: commands.clone(),
            offered: offered.clone(),
            stop,
            started: Instant::now(),
            ended,
        });
        state.retry_at = None;
        if node.lock().is_ok_and(|inner| binding.is_current(&inner)) {
            node.mark_contact();
        }
        tracing::info!(target: "cloud_ws::connection", events, "[ws.connection] connected and authenticated");
        Ok((commands, offered))
    }
}

fn entropy() -> u16 {
    let [a, b, ..] = *uuid::Uuid::new_v4().as_bytes();
    u16::from_le_bytes([a, b])
}

/// Choose the crypto provider for this client explicitly, independently of
/// build dependencies or other libraries' process-wide TLS configuration.
pub(super) fn tls_connector() -> Result<tokio_tungstenite::Connector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| CloudError::Network("WebSocket TLS configuration failed".into()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}

/// Connect and authenticate; also whether the portal will send events.
async fn connect(
    node: &CloudNode,
    endpoint: &CloudEndpoint,
    binding: &Binding,
    events: bool,
) -> Result<(Socket, bool, Option<HashSet<String>>)> {
    let host = endpoint.0.host_str().ok_or(CloudError::State)?;
    let port = endpoint
        .0
        .port_or_known_default()
        .ok_or(CloudError::State)?;
    let addresses = if endpoint.0.scheme() == "http" && host == "127.0.0.1" {
        vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)]
    } else {
        let resolved: Vec<_> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| CloudError::Network("WebSocket DNS failed".into()))?
            .collect();
        validate_resolved_ips(&resolved.iter().map(SocketAddr::ip).collect::<Vec<_>>())?;
        resolved
    };
    // Connect only to checked addresses; retain the original host for TLS/SNI.
    let stream = TcpStream::connect(addresses.as_slice())
        .await
        .map_err(|_| CloudError::Network("WebSocket TCP connection failed".into()))?;
    stream
        .set_nodelay(true)
        .map_err(|_| CloudError::Network("WebSocket TCP setup failed".into()))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_BYTES))
        .max_frame_size(Some(MAX_BYTES));
    let mut url = socket_url(endpoint, &binding.node)?;
    if events {
        url.set_query(Some("events=1"));
    }
    let clock = node.clock();
    let upgrade_sent = clock.system_now();
    let (mut socket, upgrade) = client_async_tls_with_config(
        url.as_str(),
        stream,
        Some(config),
        if endpoint.0.scheme() == "https" {
            Some(tls_connector()?)
        } else {
            None
        },
    )
    .await
    .map_err(|_| CloudError::Network("WebSocket upgrade or TLS failed".into()))?;
    // Learn the cloud's clock before signing: a computer whose clock is off
    // would otherwise be refused here and on every request after.
    if let Some(date) = upgrade
        .headers()
        .get("date")
        .and_then(|value| value.to_str().ok())
    {
        clock.observe_http_date(date, upgrade_sent, clock.system_now());
    }
    let key = node.lock()?.key.clone();
    let now = clock.now();
    let mut request = json!({"protocol_version":1,"tenant_id":binding.tenant,"node_id":binding.node,
        "audience":NODE_CHALLENGE_AUDIENCE,"operation":CONNECT_OPERATION,"auth_epoch":binding.epoch,
        "issued_at":fmt_time(now)?,"expires_at":fmt_time(now+TimeDuration::seconds(60))?,
        "nonce":URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v4().as_bytes()),"signature":""});
    request.set(
        "signature",
        Value::String(sign_value(&key, &without_signature(&request))?),
    );
    let issued = exchange(&mut socket, &clock, "challenge", request).await?;
    let challenge = parse_challenge_response(issued, CONNECT_OPERATION, clock.now())?;
    let now = clock.now();
    let mut proof = json!({"protocol_version":1,"tenant_id":binding.tenant,"node_id":binding.node,
        "audience":NODE_AUDIENCE,"auth_epoch":binding.epoch,"issued_at":fmt_time(now)?,
        "expires_at":fmt_time(now+TimeDuration::seconds(60))?,"challenge":challenge.challenge,"signature":""});
    proof.set(
        "signature",
        Value::String(sign_value(&key, &without_signature(&proof))?),
    );
    let result = exchange(&mut socket, &clock, "authenticate", proof).await?;
    if *result.at("protocol_version") != 1
        || *result.at("node_id") != binding.node
        || *result.at("auth_epoch") != binding.epoch
    {
        return Err(CloudError::Network(
            "invalid WebSocket authentication response".into(),
        ));
    }
    // A portal without events ignores the request and leaves the field out.
    let offered = events && result.get("events") == Some(&Value::Bool(true));
    Ok((socket, offered, offered_operations(&result)))
}

async fn exchange(
    socket: &mut Socket,
    clock: &CloudClock,
    method: &str,
    body: Value,
) -> Result<Value> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let text = json!({"id":id,"method":method,"body":body}).to_string();
    tracing::debug!(target: "cloud_ws::message", method, bytes = text.len(), "[ws.message] sent");
    let sent = clock.system_now();
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| CloudError::Network("WebSocket send failed".into()))?;
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                let raw: Value = serde_json::from_str(text.as_str())
                    .map_err(|_| CloudError::Network("invalid WebSocket response".into()))?;
                // Events follow authentication; connecting wakes every loop anyway.
                if raw.get("id").is_none() && raw.get("event").is_some() {
                    continue;
                }
                if raw.at("id").as_str() != Some(&id) {
                    return Err(CloudError::Network("unexpected WebSocket response".into()));
                }
                tracing::debug!(target: "cloud_ws::message", method, bytes = text.len(), "[ws.message] received");
                observe_server_time(clock, &raw, sent);
                return response_body(&raw);
            }
            Some(Ok(Message::Ping(data))) => {
                socket
                    .send(Message::Pong(data))
                    .await
                    .map_err(|_| CloudError::Network("WebSocket pong failed".into()))?;
            }
            _ => {
                return Err(CloudError::Network(
                    "WebSocket handshake disconnected".into(),
                ))
            }
        }
    }
}

/// The operations an `authenticate` answer lists (newer portals), if any.
fn offered_operations(result: &Value) -> Option<HashSet<String>> {
    let list = result.get("operations")?.as_array()?;
    Some(
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

/// Portals stamp each answer's envelope with their clock (`server_time`);
/// older ones do not, and the upgrade's `Date` header has to do.
fn observe_server_time(clock: &CloudClock, raw: &Value, sent: OffsetDateTime) {
    if let Some(server_time) = raw.get("server_time").and_then(Value::as_str) {
        clock.observe_server_time(server_time, sent, clock.system_now());
    }
}

fn response_body(raw: &Value) -> Result<Value> {
    let status = raw["status"]
        .as_u64()
        .filter(|s| (100..600).contains(s))
        .ok_or_else(|| CloudError::Network("invalid WebSocket status".into()))?
        as u16;
    if matches!(status, 404 | 409)
        && raw
            .at("body")
            .at("code")
            .as_str()
            .is_some_and(|code| DECLINED_CODES.contains(&code))
    {
        return Err(CloudError::Declined(status));
    }
    if (200..300).contains(&status) {
        if raw.get("body").is_none() {
            return Err(CloudError::Network(
                "missing WebSocket response body".into(),
            ));
        }
        Ok(raw["body"].clone())
    } else {
        Err(http_error(reqwest::StatusCode::from_u16(status).map_err(
            |_| CloudError::Network("invalid WebSocket status".into()),
        )?))
    }
}

async fn run(
    socket: Socket,
    mut commands: mpsc::Receiver<Command>,
    mut stop: watch::Receiver<bool>,
    inner: Arc<Mutex<Inner>>,
    binding: Binding,
    ended: Arc<Mutex<Option<Instant>>>,
    (signals, connection, clock): (Arc<CloudSignals>, u64, Arc<CloudClock>),
) {
    let (mut writer, mut reader) = socket.split();
    let mut pending: HashMap<String, Inflight> = HashMap::new();
    let mut check = tokio::time::interval(Duration::from_secs(1));
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;
    let mut refusal = None;
    // Why the connection ended, for the log.
    let mut reason = String::from("stopped");
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { break; }
            }
            command = commands.recv() => {
                let Some(command) = command else { break; };
                if command.reply.is_closed() || command.deadline <= Instant::now() { continue; }
                if pending.len() >= MAX_INFLIGHT {
                    let _ = command.reply.send(Err(CloudError::Network("WebSocket channel is busy".into())));
                    continue;
                }
                tracing::debug!(target: "cloud_ws::message", node_id = %binding.node,
                    method = %command.method, bytes = command.text.len(), "[ws.message] sent");
                let sent = clock.system_now();
                if !matches!(tokio::time::timeout(Duration::from_secs(5), writer.send(Message::Text(command.text.into()))).await, Ok(Ok(()))) { reason = "send failed".into(); break; }
                pending.insert(command.id, Inflight { method: command.method, deadline: command.deadline, reply: Some(command.reply), sent });
            }
            frame = reader.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(raw) = serde_json::from_str::<Value>(text.as_str()) else { reason = "invalid message".into(); break; };
                        if raw.get("id").is_none() {
                            // An event carries no data, so an unknown topic is only skipped.
                            let Some(topic) = raw.at("event").as_str() else { reason = "invalid message".into(); break; };
                            if let Some(topic) = signals.wake(topic) {
                                tracing::info!(target: "cloud_ws::message", node_id = %binding.node,
                                    event = topic, "[ws.event] received");
                            }
                            continue;
                        }
                        let Some(id) = raw.at("id").as_str() else { reason = "invalid message".into(); break; };
                        let Some(request) = pending.remove(id) else { continue; };
                        observe_server_time(&clock, &raw, request.sent);
                        tracing::debug!(target: "cloud_ws::message", node_id = %binding.node,
                            method = %request.method, status = raw.at("status").as_u64().unwrap_or(0),
                            bytes = text.len(), "[ws.message] received");
                        // A refusal of one request on this authenticated
                        // connection costs that request, never the link: a
                        // portal that no longer accepts the node closes the
                        // connection (4401), and that is handled below.
                        let result = match response_body(&raw) {
                            Err(CloudError::Refused(code)) => {
                                tracing::warn!(target: "cloud_ws::message", node_id = %binding.node,
                                    method = %request.method, status = code,
                                    "[ws.message] request declined; the connection stays");
                                Err(CloudError::Declined(code))
                            }
                            other => other,
                        };
                        if result.is_ok() {
                            if let Ok(mut state) = inner.lock() {
                                if binding.is_current(&state) { state.last_contact = Some(std::time::Instant::now()); state.refused = false; }
                            }
                        }
                        if let Some(reply) = request.reply { let _ = reply.send(result); }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if !matches!(tokio::time::timeout(Duration::from_secs(5), writer.send(Message::Pong(data))).await, Ok(Ok(()))) { reason = "send failed".into(); break; }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(close))) => {
                        reason = match &close {
                            Some(frame) => format!("closed by the cloud ({})", u16::from(frame.code)),
                            None => "closed by the cloud".into(),
                        };
                        if close.is_some_and(|c| u16::from(c.code) == 4401) { refusal = Some(401); }
                        break;
                    }
                    Some(Err(error)) => { reason = format!("read failed: {error}"); break; }
                    None => { reason = "connection ended".into(); break; }
                    _ => { reason = "unexpected frame".into(); break; }
                }
            }
            _ = check.tick() => {
                if !inner.lock().is_ok_and(|state| binding.still_linked(&state)) { reason = "unlinked".into(); break; }
                let now = Instant::now();
                if pending.values().any(|p| p.reply.is_none() && p.deadline <= now) { reason = "heartbeat not answered in time".into(); break; }
                pending.retain(|_, p| p.deadline > now && p.reply.as_ref().is_none_or(|r| !r.is_closed()));
                if now >= next_heartbeat {
                    let id = uuid::Uuid::new_v4().simple().to_string();
                    let text = json!({"id":id,"method":"heartbeat","body":{}}).to_string();
                    tracing::debug!(target: "cloud_ws::message", node_id = %binding.node, method = "heartbeat", "[ws.message] sent");
                    let sent = clock.system_now();
                    if !matches!(tokio::time::timeout(Duration::from_secs(5), writer.send(Message::Text(text.into()))).await, Ok(Ok(()))) { reason = "send failed".into(); break; }
                    pending.insert(id, Inflight { method: "heartbeat".into(), deadline: now + HEARTBEAT_TIMEOUT, reply: None, sent });
                    next_heartbeat = now + HEARTBEAT_INTERVAL;
                }
            }
        }
    }
    // Close the queue before waking callers so the next operation sees a dead session.
    commands.close();
    signals.disconnected(connection);
    if let Ok(mut ended) = ended.lock() {
        *ended = Some(Instant::now());
    }
    if let Ok(mut state) = inner.lock() {
        if binding.is_current(&state) {
            state.last_contact = None;
            if refusal.is_some() {
                state.refused = true;
            }
        }
    }
    for (_, request) in pending.drain() {
        if let Some(reply) = request.reply {
            let error = refusal
                .map(CloudError::Refused)
                .unwrap_or_else(|| CloudError::Network("WebSocket disconnected".into()));
            let _ = reply.send(Err(error));
        }
    }
    while let Ok(command) = commands.try_recv() {
        let _ = command
            .reply
            .send(Err(CloudError::Network("WebSocket disconnected".into())));
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), writer.close()).await;
    tracing::info!(target: "cloud_ws::connection", node_id = %binding.node, %reason, "[ws.connection] disconnected");
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    fn saved_link(raw: &str) -> (CloudNode, PathBuf, Binding) {
        let dir = std::env::temp_dir().join(format!("nw-ws-url-{}", uuid::Uuid::new_v4()));
        let policy = EndpointPolicy {
            allow_loopback_http: true,
            pinned: None,
        };
        let node = CloudNode::open_with_options(
            dir.clone(),
            CloudOptions {
                endpoint: None,
                policy,
            },
        )
        .unwrap();
        let endpoint = CloudEndpoint::parse_with(raw, policy).unwrap();
        let body = json!({"tenant_id":"6ba7b811-9dad-11d1-80b4-00c04fd430c8",
            "node_id":"6ba7b812-9dad-11d1-80b4-00c04fd430c8", "auth_epoch":1});
        let binding = Binding::from_body(&endpoint, &body).unwrap();
        {
            let mut inner = node.lock().unwrap();
            inner.endpoint = Some(endpoint);
            inner.persisted.status = CloudStatus {
                phase: LinkPhase::Linked,
                endpoint: Some(raw.into()),
                tenant_id: body["tenant_id"].as_str().map(str::to_owned),
                node_id: body["node_id"].as_str().map(str::to_owned),
                auth_epoch: Some(1),
                last_check_in: None,
            };
        }
        (node, dir, binding)
    }

    #[test]
    fn legacy_link_urls_bind_to_the_validated_canonical_endpoint() {
        for raw in ["http://127.0.0.1:8000", "https://CLOUD.EXAMPLE.COM:443"] {
            let (node, dir, binding) = saved_link(raw);
            {
                let inner = node.lock().unwrap();
                assert_ne!(
                    inner.persisted.status.endpoint.as_deref(),
                    Some(binding.endpoint.as_str())
                );
                assert!(
                    binding.is_current(&inner),
                    "the saved URL and its parsed form identify the same cloud: {raw}"
                );
                assert!(binding.still_linked(&inner));
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn legacy_pending_unlink_urls_keep_the_retired_identity_bound() {
        let (mut node, dir, binding) = saved_link("http://127.0.0.1:8000");
        node.unlink_local().unwrap();
        {
            let inner = node.lock().unwrap();
            assert!(!binding.is_current(&inner));
            assert!(
                binding.still_linked(&inner),
                "a pending unlink must match the parsed form of its saved URL"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binding_rejects_different_cloud_paths_and_identities() {
        let (node, dir, binding) = saved_link("https://cloud.example.com/portal/");
        {
            let mut inner = node.lock().unwrap();
            assert!(binding.is_current(&inner));
            for raw in [
                "https://other.example.com/portal/",
                "https://cloud.example.com:444/portal/",
                "https://cloud.example.com/portal",
                "https://cloud.example.com/other/",
                "https://cloud.example.com/portal/?query=1",
                "https://cloud.example.com/portal/#fragment",
            ] {
                inner.persisted.status.endpoint = Some(raw.into());
                assert!(
                    !binding.is_current(&inner),
                    "different cloud URL must invalidate the socket: {raw}"
                );
                assert!(!binding.still_linked(&inner));
            }
            inner.persisted.status.endpoint = Some(binding.endpoint.clone());
            inner.persisted.status.auth_epoch = Some(2);
            assert!(!binding.still_linked(&inner));
            inner.persisted.status.auth_epoch = Some(1);
            inner.persisted.status.tenant_id = Some(uuid::Uuid::new_v4().to_string());
            assert!(!binding.still_linked(&inner));
            inner.persisted.status.tenant_id = Some(binding.tenant.clone());
            inner.persisted.status.node_id = Some(uuid::Uuid::new_v4().to_string());
            assert!(!binding.still_linked(&inner));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod response_tests {
    use super::*;

    #[test]
    fn a_success_answer_yields_its_body() {
        let raw = json!({"status": 200, "body": {"ok": true}});
        assert_eq!(response_body(&raw).unwrap(), json!({"ok": true}));
        // A body may be null, but it must be there.
        assert_eq!(
            response_body(&json!({"status": 204, "body": null})).unwrap(),
            Value::Null
        );
        assert!(matches!(
            response_body(&json!({"status": 200})),
            Err(CloudError::Network(message)) if message == "missing WebSocket response body"
        ));
    }

    #[test]
    fn a_status_outside_http_is_invalid() {
        for raw in [
            json!({}),
            json!({"status": "200"}),
            json!({"status": 99}),
            json!({"status": 600}),
            json!({"status": -1}),
        ] {
            assert!(
                matches!(
                    response_body(&raw),
                    Err(CloudError::Network(message)) if message == "invalid WebSocket status"
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn error_statuses_map_like_http_ones() {
        assert!(matches!(
            response_body(&json!({"status": 401, "body": {}})),
            Err(CloudError::Refused(401))
        ));
        assert!(matches!(
            response_body(&json!({"status": 403})),
            Err(CloudError::Refused(403))
        ));
        assert!(matches!(
            response_body(&json!({"status": 503})),
            Err(CloudError::Network(message)) if message.contains("503")
        ));
        // 1xx and 3xx are not successes either.
        assert!(response_body(&json!({"status": 101, "body": {}})).is_err());
        assert!(response_body(&json!({"status": 302, "body": {}})).is_err());
    }

    #[test]
    fn a_declined_request_is_told_apart_from_a_refused_node() {
        for (status, code) in [
            (409, "clock_skew"),
            (409, "operation_refused"),
            (404, "unknown_operation"),
        ] {
            assert!(matches!(
                response_body(&json!({"status": status, "body": {"code": code}})),
                Err(CloudError::Declined(s)) if s == status
            ));
        }
        // Other 404/409 answers stay what they were.
        assert!(matches!(
            response_body(&json!({"status": 409, "body": {"code": "conflict"}})),
            Err(CloudError::Network(_))
        ));
        assert_eq!(
            offered_operations(&json!({"operations": ["inventory_snapshot", 7]})),
            Some(HashSet::from(["inventory_snapshot".to_owned()]))
        );
        assert_eq!(offered_operations(&json!({"events": true})), None);
    }

    #[test]
    fn the_envelope_clock_is_learnt_only_when_the_portal_sends_one() {
        let clock = CloudClock::new();
        let sent = clock.system_now();
        observe_server_time(&clock, &json!({"status": 200}), sent);
        assert!(clock.measured_offset().is_none());
        observe_server_time(&clock, &json!({"server_time": 5}), sent);
        assert!(clock.measured_offset().is_none(), "not a string");
        let ahead = clock.system_now() + TimeDuration::hours(3);
        observe_server_time(
            &clock,
            &json!({"server_time": fmt_time(ahead).unwrap()}),
            sent,
        );
        assert!(clock.measured_offset().is_some());
    }

    #[test]
    fn retry_delay_grows_and_is_capped_with_jitter() {
        let low = retry_delay(0, 0);
        let high = retry_delay(0, 1000);
        assert!(low < high);
        assert!(low >= Duration::from_millis(800) && high <= Duration::from_millis(1200));
        assert!(retry_delay(3, 500) > retry_delay(1, 500));
        // Capped at 30 s (plus jitter), however many failures there were.
        assert_eq!(retry_delay(30, 0), retry_delay(5, 0));
        assert!(retry_delay(30, 1000) <= Duration::from_millis(36_000));
    }

    #[test]
    fn the_socket_url_swaps_the_scheme_and_names_the_node() {
        let policy = EndpointPolicy {
            allow_loopback_http: true,
            pinned: None,
        };
        let secure =
            CloudEndpoint::parse_with("https://cloud.example.com/portal/", policy).unwrap();
        assert_eq!(
            socket_url(&secure, "n-1").unwrap().as_str(),
            "wss://cloud.example.com/portal/v1/nodes/n-1/ws"
        );
        let local = CloudEndpoint::parse_with("http://127.0.0.1:8000", policy).unwrap();
        assert_eq!(
            socket_url(&local, "n-1").unwrap().as_str(),
            "ws://127.0.0.1:8000/v1/nodes/n-1/ws"
        );
    }
}

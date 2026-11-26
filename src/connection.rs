//! Core RPC connection handling and message processing.
//!
//! Defines structures and traits for managing RPC connections,
//! handling incoming and outgoing messages, and implementing
//! RPC services.
use std::{
    collections::HashMap,
    future::Future,
    io::{Cursor, ErrorKind},
    pin::Pin,
    result,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::{Buf, BytesMut};
#[cfg(feature = "serde")]
use rmp_serde::decode::Error as RmpSerdeDecodeError;
use rmpv::{Value, decode};
#[cfg(feature = "serde")]
use rmpv::{decode::read_value, encode::write_value};
#[cfg(feature = "serde")]
use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, WriteHalf, split},
    sync::{Mutex, mpsc, oneshot},
    task::{JoinError, JoinHandle, JoinSet},
};
use tracing::{error, trace, warn};

#[cfg(feature = "serde")]
use crate::error::UsageError;
use crate::{
    error::{ProtocolError, Result, RpcError, ServiceError},
    message::*,
    shutdown::{self, ShutdownHandle, ShutdownSignal},
};

/// Internal message type for communication between the client API and the
/// connection handler.
#[derive(Debug)]
enum ClientMessage {
    /// An RPC request with a response channel.
    Request {
        /// Msgpack-RPC `msgid` assigned by [`RpcSender`] before enqueue.
        id: u32,
        /// Method name.
        method: String,
        /// Method parameters.
        params: Vec<Value>,
        /// Channel for sending the response back.
        response_sender: oneshot::Sender<Result<Value>>,
    },
    /// An RPC notification (no response expected).
    Notification {
        /// Method name.
        method: String,
        /// Method parameters.
        params: Vec<Value>,
    },
}

/// The interface for sending RPC requests and notifications.
#[derive(Debug, Clone)]
pub struct RpcSender {
    /// Channel sender for client messages.
    sender: mpsc::Sender<ClientMessage>,
    /// Shared counter producing the msgpack-RPC `msgid` for each outbound
    /// request. Lives behind [`Arc`] so every clone of an [`RpcSender`]
    /// draws from the same id space.
    next_id: Arc<AtomicU32>,
}

impl RpcSender {
    /// Constructs a sender over `channel`. Ids are minted from 1 upward.
    fn new(channel: mpsc::Sender<ClientMessage>) -> Self {
        Self {
            sender: channel,
            next_id: Arc::new(AtomicU32::new(1)),
        }
    }

    /// Queues an RPC request and returns a [`RequestHandle`] that carries
    /// the assigned `msgid` and yields the response when awaited. The
    /// method returns as soon as the request is accepted by the channel,
    /// so callers see the id before the response arrives.
    ///
    /// `params` can be an owned `Vec` or array, which moves its values, or a
    /// slice or array reference, which clones them.
    pub async fn start_request(
        &self,
        method: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<RequestHandle> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (response_sender, response_receiver) = oneshot::channel();
        self.sender
            .send(ClientMessage::Request {
                id,
                method: method.to_string(),
                params: params.into(),
                response_sender,
            })
            .await
            .map_err(|_| RpcError::Disconnect { source: None })?;
        Ok(RequestHandle {
            id,
            response: response_receiver,
        })
    }

    /// Sends an RPC request and waits for the response. Equivalent to
    /// [`start_request`](Self::start_request) followed by awaiting the
    /// returned handle; the id is not exposed.
    pub async fn send_request(&self, method: &str, params: impl Into<Vec<Value>>) -> Result<Value> {
        self.start_request(method, params).await?.response().await
    }

    /// Sends an RPC notification without waiting for a response.
    ///
    /// Returns once the connection accepts the notification for sending. A
    /// later write failure goes to the log, not to the caller.
    pub async fn send_notification(
        &self,
        method: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<()> {
        self.sender
            .send(ClientMessage::Notification {
                method: method.to_string(),
                params: params.into(),
            })
            .await
            .map_err(|_| RpcError::Disconnect { source: None })
    }

    /// Sends a typed request and deserializes the response.
    #[cfg(feature = "serde")]
    pub async fn call<Req, Resp>(&self, method: &str, req: &Req) -> Result<Resp>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let params = serialize_params(req)?;
        let value = self.send_request(method, params).await?;
        deserialize_value(&value)
    }

    /// Sends a typed notification.
    #[cfg(feature = "serde")]
    pub async fn notify<Req>(&self, method: &str, req: &Req) -> Result<()>
    where
        Req: Serialize,
    {
        let params = serialize_params(req)?;
        self.send_notification(method, params).await
    }

    /// Sends a typed request under its declared method.
    #[cfg(feature = "serde")]
    pub async fn call_service<C: ServiceCall>(&self, req: &C) -> Result<C::Response> {
        self.call(C::METHOD, req).await
    }
}

/// Handle to an in-flight RPC request.
///
/// Exposes the msgpack-RPC [`msgid`](Self::id) assigned to the request as
/// soon as it is queued, so callers can reference it in out-of-band
/// protocol messages (such as application-level cancellation) before the
/// response arrives. The response is retrieved via
/// [`response`](Self::response).
#[derive(Debug)]
pub struct RequestHandle {
    /// Msgpack-RPC `msgid` of the request.
    id: u32,
    /// Oneshot receiver for the eventual response or error.
    response: oneshot::Receiver<Result<Value>>,
}

impl RequestHandle {
    /// Returns the msgpack-RPC `msgid` of the request.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Awaits the response. Consumes the handle.
    pub async fn response(self) -> Result<Value> {
        self.response
            .await
            .map_err(|_| RpcError::Disconnect { source: None })?
    }
}

/// Wraps a [`JoinHandle`] and aborts it on drop.
///
/// This keeps spawned tasks from leaking if an async function is cancelled
/// while the task is still running.
struct AbortOnDrop<T> {
    /// The wrapped task handle.
    handle: JoinHandle<T>,
}

impl<T> AbortOnDrop<T> {
    /// Wrap a task handle that should be aborted when dropped.
    fn new(handle: JoinHandle<T>) -> Self {
        Self { handle }
    }

    /// Abort the wrapped task.
    fn abort(&self) {
        self.handle.abort();
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

impl<T> Future for AbortOnDrop<T> {
    type Output = result::Result<T, JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        Pin::new(&mut this.handle).poll(cx)
    }
}

#[cfg(feature = "serde")]
/// Serializes a typed value into a MessagePack value.
pub fn serialize_value<T>(value: &T) -> Result<Value>
where
    T: Serialize,
{
    let buf = rmp_serde::to_vec_named(value)?;
    Ok(read_value(&mut Cursor::new(buf))?)
}

#[cfg(feature = "serde")]
/// Serializes a typed request into a MessagePack-RPC params array.
///
/// If the encoded value is an array, its elements become the params array.
/// Otherwise, the encoded value is sent as a single parameter.
pub fn serialize_params<Req>(req: &Req) -> Result<Vec<Value>>
where
    Req: Serialize,
{
    Ok(into_params(serialize_value(req)?))
}

#[cfg(feature = "serde")]
/// Spreads an array payload into a params list, and wraps any other payload
/// as one parameter.
fn into_params(payload: Value) -> Vec<Value> {
    match payload {
        Value::Array(values) => values,
        value => vec![value],
    }
}

#[cfg(feature = "serde")]
/// Deserializes a typed value from a MessagePack value.
pub fn deserialize_value<T>(value: &Value) -> Result<T>
where
    T: DeserializeOwned,
{
    let mut buf = Vec::new();
    write_value(&mut buf, value)?;
    Ok(rmp_serde::from_slice(&buf)?)
}

#[cfg(feature = "serde")]
/// Deserializes a typed request from a MessagePack-RPC params list.
///
/// This is intended for servers implementing [`Connection::handle_request`] or
/// [`Connection::handle_notification`], where incoming parameters are provided
/// as a `Vec<Value>`.
pub fn deserialize_params<Req>(params: Vec<Value>) -> Result<Req>
where
    Req: DeserializeOwned,
{
    let value = Value::Array(params);
    deserialize_value(&value)
}

#[cfg(feature = "serde")]
/// Deserializes a typed request from a single MessagePack-RPC parameter.
///
/// This is intended for servers implementing [`Connection::handle_request`] or
/// [`Connection::handle_notification`], where incoming parameters are provided
/// as a `Vec<Value>`.
pub fn deserialize_param<Req>(params: Vec<Value>) -> Result<Req>
where
    Req: DeserializeOwned,
{
    let Ok([value]) = <[Value; 1]>::try_from(params) else {
        return Err(RpcError::ValueDeserialization(
            RmpSerdeDecodeError::LengthMismatch(1),
        ));
    };
    deserialize_value(&value)
}

#[cfg(feature = "serde")]
/// One typed request with a fixed wire method and response type.
///
/// Implement this for each request type of a typed service, then send the
/// request with `call_service` on a client or an [`RpcSender`]. Pair it with
/// a serde-tagged request enum and [`decode_request`] on the server side, so
/// the method-to-type mapping lives once.
pub trait ServiceCall: Serialize {
    /// Wire method name.
    const METHOD: &'static str;
    /// Response payload type.
    type Response: DeserializeOwned;
}

#[cfg(feature = "serde")]
/// Decodes one wire request into a serde-tagged service enum.
///
/// The method name selects the enum variant and the request parameters
/// become the variant payload: no parameter decodes a unit variant, one
/// parameter decodes a newtype or struct variant, and several parameters
/// decode a tuple variant. An unknown method maps to a `MethodNotFound`
/// service error.
pub fn decode_request<E>(method: &str, mut params: Vec<Value>) -> Result<E>
where
    E: DeserializeOwned,
{
    let tag = Value::String(method.into());
    let tagged = match params.len() {
        0 => tag,
        1 => Value::Map(vec![(tag, params.remove(0))]),
        _ => Value::Map(vec![(tag, Value::Array(params))]),
    };
    match deserialize_value(&tagged) {
        Err(RpcError::ValueDeserialization(error)) if is_unknown_variant(&error) => {
            Err(RpcError::Service(ServiceError::method_not_found(method)))
        }
        other => other,
    }
}

#[cfg(feature = "serde")]
/// Encodes one serde-tagged service request into a wire method and params.
///
/// This is the inverse of [`decode_request`]: the variant name becomes the
/// method, a unit variant carries no parameter, an array payload becomes the
/// params array, and any other payload becomes one parameter.
pub fn encode_request<E>(request: &E) -> Result<(String, Vec<Value>)>
where
    E: Serialize,
{
    match serialize_value(request)? {
        Value::String(method) => {
            let method = method
                .into_str()
                .ok_or_else(|| RpcError::Usage(UsageError::InvalidServiceEnum))?;
            Ok((method, Vec::new()))
        }
        Value::Map(mut entries) if entries.len() == 1 => {
            let (tag, payload) = entries.remove(0);
            let Value::String(method) = tag else {
                return Err(RpcError::Usage(UsageError::InvalidServiceEnum));
            };
            let method = method
                .into_str()
                .ok_or_else(|| RpcError::Usage(UsageError::InvalidServiceEnum))?;
            Ok((method, into_params(payload)))
        }
        _ => Err(RpcError::Usage(UsageError::InvalidServiceEnum)),
    }
}

#[cfg(feature = "serde")]
/// Encodes one serde-tagged service response into its untagged payload.
///
/// The client decodes the payload against the response type it expects, so
/// only the variant payload crosses the wire. A unit variant encodes as nil.
pub fn encode_response<E>(response: &E) -> Result<Value>
where
    E: Serialize,
{
    match serialize_value(response)? {
        Value::String(_) => Ok(Value::Nil),
        Value::Map(mut entries) if entries.len() == 1 => Ok(entries.remove(0).1),
        _ => Err(RpcError::Usage(UsageError::InvalidServiceEnum)),
    }
}

#[cfg(feature = "serde")]
/// Returns whether a decode failure reports an unknown enum variant.
///
/// Serde reports an unrecognized externally-tagged variant through this
/// message shape, and the typed-service tests pin it.
fn is_unknown_variant(error: &RmpSerdeDecodeError) -> bool {
    matches!(error, RmpSerdeDecodeError::Syntax(message) if message.starts_with("unknown variant"))
}

/// Serves one incoming request and writes its response.
async fn serve_request<S, T>(
    connection: Arc<Mutex<RpcConnection<S>>>,
    service: Arc<T>,
    rpc_sender: RpcSender,
    request: Request,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: Connection,
{
    let result = service
        .handle_request(rpc_sender, &request.method, request.params)
        .await;
    let response = response_from_request_result(request.id, result);
    let mut conn = connection.lock().await;
    if let Err(e) = conn.write_message(Message::Response(response)).await {
        error!("Error writing response: {}", e);
    }
}

/// Delivers one incoming notification to the service.
async fn serve_notification<T: Connection>(
    service: Arc<T>,
    rpc_sender: RpcSender,
    notification: Notification,
) {
    if let Err(e) = service
        .handle_notification(rpc_sender, &notification.method, notification.params)
        .await
    {
        error!("Error handling notification: {}", e);
    }
}

/// Processes outgoing client messages from the channel.
async fn handle_client_messages<S>(
    connection: Arc<Mutex<RpcConnection<S>>>,
    mut client_receiver: mpsc::Receiver<ClientMessage>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    while let Some(message) = client_receiver.recv().await {
        let mut conn = connection.lock().await;
        match message {
            ClientMessage::Request {
                id,
                method,
                params,
                response_sender,
            } => conn.send_request(id, method, params, response_sender).await,
            ClientMessage::Notification { method, params } => {
                if let Err(e) = conn.send_notification(method, params).await {
                    error!("Error sending notification: {}", e);
                }
            }
        }
    }
}

/// Builds the wire response for a completed service request.
fn response_from_request_result(id: u32, result: Result<Value>) -> Response {
    Response {
        id,
        result: result.map_err(response_error_value),
    }
}

/// Converts a service-side request error into the wire error payload.
fn response_error_value(error: RpcError) -> Value {
    match error {
        RpcError::Service(service_error) => {
            warn!("Service error: {}", service_error);
            service_error.into()
        }
        other => {
            warn!("RPC error: {}", other);
            Value::String(format!("Internal error: {}", other).into())
        }
    }
}

/// The message loop of one live connection, and the state that it owns.
///
/// [`Client`](crate::Client) and [`Server`](crate::Server) run one runtime for
/// each connection. Use a runtime directly to run a connection on a task that
/// you own and to see how it ends;
/// [`Client::from_stream`](crate::Client::from_stream) spawns one and manages
/// it for you. Take a [`sender`](Self::sender) or a
/// [`shutdown_handle`](Self::shutdown_handle) before [`run`](Self::run)
/// consumes the runtime.
pub struct ConnectionRuntime<S, T: Connection>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    /// The underlying RPC connection.
    connection: Arc<Mutex<RpcConnection<S>>>,
    /// The service implementation.
    service: Arc<T>,
    /// Sender for outgoing RPC messages. The service and callers get clones,
    /// so all of them share one `msgid` counter.
    rpc_sender: RpcSender,
    /// Messages decoded from the stream by the background reader.
    message_receiver: mpsc::Receiver<Result<Message>>,
    /// Requests and notifications that senders queue for the wire.
    client_receiver: mpsc::Receiver<ClientMessage>,
    /// Requests shutdown of the background reader loop.
    shutdown: ShutdownHandle,
}

impl<S, T> ConnectionRuntime<S, T>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: Connection,
{
    /// Creates a runtime from a bidirectional stream and connection service,
    /// and spawns its stream reader. Panics outside a tokio runtime.
    pub fn new(stream: S, service: T) -> Self {
        let (shutdown, signal) = shutdown::channel();
        let (connection, message_receiver) = RpcConnection::new(stream, signal);
        let (sender, client_receiver) = mpsc::channel(100);

        Self {
            connection: Arc::new(Mutex::new(connection)),
            service: Arc::new(service),
            rpc_sender: RpcSender::new(sender),
            message_receiver,
            client_receiver,
            shutdown,
        }
    }

    /// Returns a sender for issuing RPC requests and notifications.
    pub fn sender(&self) -> RpcSender {
        self.rpc_sender.clone()
    }

    /// Returns a handle that requests shutdown of this connection.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Runs the connection handler until the stream closes or shutdown is
    /// requested.
    pub async fn run(self) -> Result<()> {
        let Self {
            connection,
            service,
            rpc_sender,
            mut message_receiver,
            client_receiver,
            ..
        } = self;

        // Run the connected handler concurrently so it can send messages
        // immediately.
        let connected_service = Arc::clone(&service);
        let connected_sender = rpc_sender.clone();
        let mut connected_task = AbortOnDrop::new(tokio::spawn(async move {
            connected_service.connected(connected_sender).await
        }));
        let mut connected_done = false;

        let client_handler = AbortOnDrop::new(tokio::spawn(handle_client_messages(
            Arc::clone(&connection),
            client_receiver,
        )));

        let mut incoming_handlers: JoinSet<()> = JoinSet::new();

        loop {
            tokio::select! {
                message_result = message_receiver.recv() => {
                    match message_result {
                        Some(Ok(Message::Response(response))) => {
                            let mut conn = connection.lock().await;
                            if let Err(error) = conn.handle_response(response) {
                                warn!(%error, "error handling response");
                            }
                        }
                        Some(Ok(Message::Request(request))) => {
                            incoming_handlers.spawn(serve_request(
                                Arc::clone(&connection),
                                Arc::clone(&service),
                                rpc_sender.clone(),
                                request,
                            ));
                        }
                        Some(Ok(Message::Notification(notification))) => {
                            incoming_handlers.spawn(serve_notification(
                                Arc::clone(&service),
                                rpc_sender.clone(),
                                notification,
                            ));
                        }
                        Some(Err(e)) => return Err(e),
                        None => break,
                    }
                }
                connected_result = &mut connected_task, if !connected_done => {
                    connected_done = true;
                    match connected_result {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return Err(e),
                        Err(source) => {
                            return Err(RpcError::TaskFailed {
                                task: "connected callback",
                                source,
                            });
                        }
                    }
                }
                Some(joined) = incoming_handlers.join_next(), if !incoming_handlers.is_empty() => {
                    if let Err(e) = joined
                        && !e.is_cancelled() {
                            error!("Error joining incoming message handler: {}", e);
                        }
                }
                else => {
                    break;
                }
            }
        }

        connected_task.abort();
        client_handler.abort();
        incoming_handlers.abort_all();

        while let Some(joined) = incoming_handlers.join_next().await {
            if let Err(e) = joined
                && !e.is_cancelled()
            {
                error!("Error joining incoming message handler: {}", e);
            }
        }

        Ok(())
    }
}

/// A trait for creating connections.
///
/// `ConnectionMaker` provides a generic way to create objects that implement
/// the `Connection` trait. It is automatically implemented for any type that
/// implements both `Connection` and `Default`.
///
/// The ConnectionMaker is used to create a new Connection object for each
/// incoming connection.
pub trait ConnectionMaker<T>: Send + Sync
where
    T: Connection,
{
    /// Creates a new connection instance.
    fn make_connection(&self) -> T;
}

/// A [`ConnectionMaker`] implementation used by
/// [`Server::from_fn`](crate::Server::from_fn).
pub struct ConnectionMakerFn<F> {
    /// The closure that creates connections.
    make_fn: F,
}

impl<F> ConnectionMakerFn<F> {
    /// Creates a new `ConnectionMakerFn` from a closure.
    pub fn new(make_fn: F) -> Self {
        Self { make_fn }
    }
}

impl<F, T> ConnectionMaker<T> for ConnectionMakerFn<F>
where
    F: Fn() -> T + Send + Sync,
    T: Connection,
{
    fn make_connection(&self) -> T {
        (self.make_fn)()
    }
}

impl<T> ConnectionMaker<T> for T
where
    T: Connection + Default,
{
    fn make_connection(&self) -> T {
        Self::default()
    }
}

/// A single Connection in an RPC server or client. For server connections, a
/// new instance of the Connection is created for each incoming connection. For
/// clients, a single instance is used for the lifetime of the connection.
///
/// As a convenience for clients that don't need to handle requests or
/// responses, the `Connection` trait is implemented for `()`, and the `Client`
/// type exposes `send_request` and `send_notification` directly.
///
/// Each incoming request and notification runs in its own task, and nothing
/// limits how many run at once. A service that a peer could flood must bound
/// its own work.
///
/// Use the `#[async_trait]` attribute from the `async_trait` crate when
/// implementing this trait to support async methods.
#[async_trait]
pub trait Connection: Send + Sync + 'static {
    /// Called after a connection is initiated, either by a `Client` connecting
    /// outbound, or an incoming connection on a listening `Server`.
    async fn connected(&self, _client: RpcSender) -> Result<()> {
        Ok(())
    }

    /// Handles an incoming RPC request.
    ///
    /// By default, returns a `MethodNotFound` service error.
    async fn handle_request(
        &self,
        _client: RpcSender,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Value> {
        tracing::warn!("Unhandled request: method={}, params={:?}", method, params);
        Err(RpcError::Service(ServiceError::method_not_found(method)))
    }

    /// Handles an incoming RPC notification.
    ///
    /// By default, logs a warning about the unhandled notification.
    async fn handle_notification(
        &self,
        _client: RpcSender,
        method: &str,
        params: Vec<Value>,
    ) -> Result<()> {
        tracing::warn!(
            "Unhandled notification: method={}, params={:?}",
            method,
            params
        );
        Ok(())
    }
}

impl Connection for () {}

/// Low-level RPC connection handler for reading and writing messages over a
/// stream.
#[derive(Debug)]
struct RpcConnection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Write half of the stream.
    write_half: WriteHalf<S>,
    /// Pending requests awaiting responses.
    pending_requests: HashMap<u32, oneshot::Sender<Result<Value>>>,
    /// Background task reading and decoding incoming RPC messages.
    read_task: JoinHandle<()>,
}

impl<S> RpcConnection<S>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    /// Creates a connection over `stream`, and returns it with the receiver of
    /// the messages that its background reader decodes. The reader stops when
    /// `shutdown` is requested.
    fn new(stream: S, shutdown: ShutdownSignal) -> (Self, mpsc::Receiver<Result<Message>>) {
        let (read_half, write_half) = split(stream);
        let (message_sender, message_receiver) = mpsc::channel(1000);
        let read_task = tokio::spawn(read_messages(read_half, message_sender, shutdown));

        let connection = Self {
            write_half,
            pending_requests: HashMap::new(),
            read_task,
        };
        (connection, message_receiver)
    }

    /// Handles an incoming response message, routing it to the appropriate
    /// pending request.
    fn handle_response(&mut self, response: Response) -> Result<()> {
        if let Some(sender) = self.pending_requests.remove(&response.id) {
            // Receiver may be dropped if caller gave up waiting; ignore send
            // errors.
            drop(sender.send(response.result.map_err(RpcError::from_remote_error_value)));
            Ok(())
        } else {
            Err(RpcError::Protocol(ProtocolError::UnexpectedResponse {
                id: response.id,
            }))
        }
    }

    /// Encodes and writes a message to the stream.
    async fn write_message(&mut self, message: Message) -> Result<()> {
        trace!("sending message: {:?}", message);
        let mut buffer = Vec::new();
        message.encode(&mut buffer)?;
        self.write_half.write_all(&buffer).await?;
        self.write_half.flush().await?;
        Ok(())
    }

    /// Sends an RPC request with the supplied `msgid` and registers the
    /// response channel. The id is minted by [`RpcSender`] before the
    /// message reaches this layer. A failed write resolves the request with
    /// the write error.
    async fn send_request(
        &mut self,
        id: u32,
        method: String,
        params: Vec<Value>,
        response_sender: oneshot::Sender<Result<Value>>,
    ) {
        self.pending_requests.insert(id, response_sender);
        let request = Request { id, method, params };
        if let Err(error) = self.write_message(Message::Request(request)).await
            && let Some(sender) = self.pending_requests.remove(&id)
        {
            // Receiver may be dropped if caller gave up waiting; ignore send
            // errors.
            drop(sender.send(Err(error)));
        }
    }

    /// Sends an RPC notification (no response expected).
    async fn send_notification(&mut self, method: String, params: Vec<Value>) -> Result<()> {
        let notification = Notification { method, params };
        self.write_message(Message::Notification(notification))
            .await
    }
}

impl<S> Drop for RpcConnection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn drop(&mut self) {
        self.read_task.abort();
    }
}

/// Decodes messages from `read_half` into `message_sender` until shutdown is
/// requested, the receiver closes, or the stream ends or fails. An end or a
/// failure is sent as the last item.
async fn read_messages<R>(
    mut read_half: R,
    message_sender: mpsc::Sender<Result<Message>>,
    mut shutdown: ShutdownSignal,
) where
    R: AsyncRead + Unpin,
{
    let mut buffer = BytesMut::with_capacity(8192);
    let error = loop {
        if shutdown.is_requested() {
            return;
        }
        match try_decode_message(&buffer) {
            Ok(Some((message, consumed))) => {
                buffer.advance(consumed);
                if message_sender.send(Ok(message)).await.is_err() {
                    return;
                }
            }
            Ok(None) => {
                tokio::select! {
                    () = shutdown.requested() => return,
                    read_result = read_half.read_buf(&mut buffer) => match read_result {
                        Ok(0) => break RpcError::Disconnect { source: None },
                        Ok(_) => {}
                        Err(e) => break RpcError::from(e),
                    },
                }
            }
            Err(e) => break e,
        }
    };
    // The receiver closes when the runtime exits, and then nothing needs the
    // error.
    drop(message_sender.send(Err(error)).await);
}

/// Attempts to decode a single message from the beginning of `buffer`.
///
/// Returns `Ok(None)` when `buffer` doesn't contain a full MessagePack value
/// yet.
fn try_decode_message(buffer: &[u8]) -> Result<Option<(Message, usize)>> {
    let mut cursor = Cursor::new(buffer);

    match decode::read_value(&mut cursor) {
        Ok(value) => {
            let consumed = cursor.position() as usize;
            let message = Message::from_value(value)?;
            Ok(Some((message, consumed)))
        }
        Err(decode::Error::InvalidMarkerRead(e) | decode::Error::InvalidDataRead(e))
            if e.kind() == ErrorKind::UnexpectedEof =>
        {
            Ok(None)
        }
        Err(decode::Error::DepthLimitExceeded) => {
            Err(RpcError::Protocol(ProtocolError::DepthLimitExceeded))
        }
        Err(e) => Err(RpcError::Deserialization(e)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rmpv::encode::write_value;
    use tokio::{
        io::{duplex, join},
        time::timeout,
    };

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn request_write_failure_reaches_the_caller() {
        // Reads stay pending while `_read_peer` is open, and writes fail
        // because the peer of the write stream is gone.
        let (read_stream, _read_peer) = duplex(64);
        let (write_stream, write_peer) = duplex(64);
        drop(write_peer);
        let runtime = ConnectionRuntime::new(join(read_stream, write_stream), ());
        let sender = runtime.sender();
        let _runtime_task = tokio::spawn(runtime.run());

        let result = timeout(Duration::from_secs(1), sender.send_request("answer", &[]))
            .await
            .expect("request resolves while the connection stays open");
        assert!(
            matches!(result, Err(RpcError::Disconnect { source: Some(_) })),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_runtime_cleanly() {
        let (stream, _peer) = duplex(64);
        let runtime = ConnectionRuntime::new(stream, ());
        let shutdown = runtime.shutdown_handle();
        let runtime_task = tokio::spawn(runtime.run());

        shutdown.shutdown();
        let result = timeout(Duration::from_secs(1), runtime_task)
            .await
            .expect("runtime ends after shutdown")
            .expect("runtime task");
        assert!(result.is_ok(), "unexpected result: {result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_message_ends_the_runtime_with_its_error() {
        let (stream, mut peer) = duplex(64);
        let mut bytes = Vec::new();
        write_value(&mut bytes, &Value::Array(vec![Value::from(5)])).expect("encode");
        peer.write_all(&bytes).await.expect("write");

        let result = timeout(
            Duration::from_secs(1),
            ConnectionRuntime::new(stream, ()).run(),
        )
        .await
        .expect("runtime ends after an invalid message");
        assert!(
            matches!(
                result,
                Err(RpcError::Protocol(ProtocolError::InvalidMessageType(5)))
            ),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_end_inside_a_message_is_a_disconnect() {
        let (stream, mut peer) = duplex(64);
        let mut bytes = Vec::new();
        Message::Notification(Notification {
            method: "cut".into(),
            params: Vec::new(),
        })
        .encode(&mut bytes)
        .expect("encode");
        bytes.pop();
        peer.write_all(&bytes).await.expect("write");
        drop(peer);

        let result = timeout(
            Duration::from_secs(1),
            ConnectionRuntime::new(stream, ()).run(),
        )
        .await
        .expect("runtime ends at the end of the stream");
        assert!(
            matches!(result, Err(RpcError::Disconnect { source: None })),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test]
    async fn response_is_resolved_before_following_eof() {
        let (client_stream, server_stream) = duplex(1024);
        let runtime = ConnectionRuntime::new(client_stream, ());
        let sender = runtime.sender();
        let runtime_task = tokio::spawn(runtime.run());
        let server_task = tokio::spawn(async move {
            let (mut server, mut receiver) =
                RpcConnection::new(server_stream, shutdown::channel().1);
            let Some(Ok(Message::Request(request))) = receiver.recv().await else {
                panic!("expected client request");
            };
            server
                .write_message(Message::Response(Response {
                    id: request.id,
                    result: Ok(Value::from(42)),
                }))
                .await
                .expect("write response");
        });

        let response = sender
            .send_request("answer", &[])
            .await
            .expect("response before disconnect");
        assert_eq!(response, Value::from(42));
        server_task.await.expect("server task");
        assert!(matches!(
            runtime_task.await.expect("runtime task"),
            Err(RpcError::Disconnect { .. })
        ));
    }

    #[test]
    fn test_response_from_request_result_preserves_service_errors() {
        let response = response_from_request_result(
            7,
            Err(RpcError::Service(ServiceError::method_not_found("missing"))),
        );

        assert_eq!(response.id, 7);
        assert_eq!(
            response.result,
            Err(Value::Map(vec![
                (
                    Value::String("name".into()),
                    Value::String("MethodNotFound".into())
                ),
                (
                    Value::String("value".into()),
                    Value::String("Method 'missing' not found".into()),
                ),
            ])),
        );
    }

    #[test]
    fn test_response_from_request_result_wraps_internal_errors() {
        let response = response_from_request_result(
            11,
            Err(RpcError::Protocol(ProtocolError::DepthLimitExceeded)),
        );

        assert_eq!(response.id, 11);
        assert_eq!(
            response.result,
            Err(Value::String("Internal error: Depth limit exceeded".into())),
        );
    }
}

//! Networking components for RPC server and client communication.
//!
//! Provides implementations for TCP and Unix domain socket transports,
//! as well as abstractions for RPC servers and clients.

use std::{
    fs,
    io::ErrorKind,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
#[cfg(feature = "serde")]
use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{
        TcpListener as TokioTcpListener, TcpStream, UnixListener as TokioUnixListener, UnixStream,
    },
    task::{JoinHandle, JoinSet},
    time::sleep,
};
use tracing::{debug, error, trace, warn};

#[cfg(feature = "serde")]
use crate::connection::ServiceCall;
use crate::{
    Connection, ConnectionMaker, RequestHandle, RpcSender, Value,
    connection::{ConnectionMakerFn, ConnectionRuntime},
    error::*,
    shutdown::{self, ShutdownHandle, ShutdownSignal},
};

/// The first wait before the accept loop retries a failed accept.
const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(5);
/// The longest wait between retries of a failed accept.
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(1);

/// A listener that yields bidirectional streams.
///
/// The server never stops on an accept error. It retries at once after an
/// I/O error that concerns only one connection: a refused, aborted, or reset
/// connection. It retries after a delay that grows from 5 ms to 1 s after any
/// other error. A listener with no
/// more connections should wait forever, and
/// [`ServerHandle::shutdown`] stops the server.
#[async_trait]
pub trait Listener: Send + Sync + 'static {
    /// The stream type produced by accepting a connection.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Accept the next connection.
    async fn accept(&self) -> Result<Self::Stream>;
}

/// A bidirectional stream usable by the server accept loop.
trait AsyncStream: AsyncRead + AsyncWrite {}

impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite {}

/// A boxed bidirectional stream used to erase concrete stream types.
type BoxedStream = Box<dyn AsyncStream + Unpin + Send>;

/// Adapter that type-erases a [`Listener`] by boxing accepted streams.
struct ErasedListener<L> {
    /// The wrapped listener.
    inner: L,
}

#[async_trait]
impl<L> Listener for ErasedListener<L>
where
    L: Listener,
{
    type Stream = BoxedStream;

    async fn accept(&self) -> Result<Self::Stream> {
        Ok(Box::new(self.inner.accept().await?))
    }
}

/// A listener that has been configured on a [`Server`].
struct ConfiguredListener {
    /// The erased listener used by the accept loop.
    listener: Box<dyn Listener<Stream = BoxedStream>>,
    /// The bound TCP address, when the listener exposes one.
    local_addr: Option<SocketAddr>,
}

impl ConfiguredListener {
    /// Returns the bound TCP address when this listener has one.
    fn local_addr(&self) -> Result<SocketAddr> {
        self.local_addr
            .ok_or_else(|| RpcError::Usage(UsageError::MissingSocketAddr))
    }
}

/// TCP listener for accepting RPC connections.
struct TcpListener {
    /// The underlying tokio TCP listener.
    inner: TokioTcpListener,
}

impl TcpListener {
    /// Binds a TCP listener to the given address.
    async fn bind(addr: &str) -> Result<Self> {
        trace!("Binding TCP listener to address: {}", addr);
        let listener = TokioTcpListener::bind(addr).await?;
        Ok(Self { inner: listener })
    }
}

#[async_trait]
impl Listener for TcpListener {
    type Stream = TcpStream;

    async fn accept(&self) -> Result<Self::Stream> {
        let (stream, addr) = self.inner.accept().await?;
        trace!("Accepted TCP connection from: {}", addr);
        Ok(stream)
    }
}

/// Unix domain socket listener for accepting RPC connections.
struct UnixListener {
    /// The underlying tokio Unix listener.
    inner: TokioUnixListener,
    /// The path that was bound.
    path: PathBuf,
}

impl UnixListener {
    /// Binds a Unix listener to the given path.
    fn bind<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        trace!("Binding Unix listener to path: {}", path.display());
        let listener = TokioUnixListener::bind(path)?;
        Ok(Self {
            inner: listener,
            path: path.to_path_buf(),
        })
    }
}

#[async_trait]
impl Listener for UnixListener {
    type Stream = UnixStream;

    async fn accept(&self) -> Result<Self::Stream> {
        let (stream, _) = self.inner.accept().await?;
        trace!("Accepted Unix connection");
        Ok(stream)
    }
}

impl Drop for UnixListener {
    fn drop(&mut self) {
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                warn!("Failed to remove unix socket at {:?}: {}", self.path, e);
            }
        }
    }
}

/// RPC server that can listen on TCP or Unix domain sockets.
///
/// The connection type must implement [`Connection`]. A new connection instance
/// is created for each accepted stream.
pub struct Server<T>
where
    T: Connection,
{
    /// Creates the service of each accepted connection.
    connection_maker: Box<dyn ConnectionMaker<T>>,
    /// The configured listener.
    listener: Option<ConfiguredListener>,
}

impl<T> Server<T>
where
    T: Connection,
{
    /// Creates a new Server with the given ConnectionMaker.
    pub fn from_maker<M>(maker: M) -> Self
    where
        M: ConnectionMaker<T> + 'static,
    {
        Self {
            connection_maker: Box::new(maker),
            listener: None,
        }
    }

    /// Helper method to create a Server from a closure
    pub fn from_fn<F>(f: F) -> Self
    where
        F: Fn() -> T + Send + Sync + 'static,
    {
        Self::from_maker(ConnectionMakerFn::new(f))
    }

    /// Returns the bound address of the server. Only valid for TCP listeners
    /// that have already been bound, otherwise returns an error.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener
            .as_ref()
            .ok_or_else(|| RpcError::Usage(UsageError::ListenerNotConfigured))?
            .local_addr()
    }

    /// Configures the server to listen on a TCP address.
    pub async fn tcp(mut self, addr: &str) -> Result<Self> {
        let tcp_listener = TcpListener::bind(addr).await?;
        let local_addr = tcp_listener.inner.local_addr()?;
        self.configure_listener(tcp_listener, Some(local_addr));
        Ok(self)
    }

    /// Configures the server to listen on a Unix domain socket.
    ///
    /// Binds the socket at once, so it panics outside a tokio runtime.
    pub fn unix<P: AsRef<Path>>(mut self, path: P) -> Result<Self> {
        self.configure_listener(UnixListener::bind(path)?, None);
        Ok(self)
    }

    /// Configures the server to accept connections from a custom listener.
    pub fn with_listener<L>(mut self, listener: L) -> Self
    where
        L: Listener,
    {
        self.configure_listener(listener, None);
        self
    }

    /// Spawns the accept loop on the current tokio runtime, and returns a
    /// handle for lifecycle control. Panics outside a tokio runtime. The
    /// runtime needs time enabled, for the delay before an accept retry.
    pub fn spawn(self) -> Result<ServerHandle> {
        let Self {
            connection_maker,
            listener,
        } = self;

        let ConfiguredListener {
            listener,
            local_addr,
        } = listener.ok_or_else(|| RpcError::Usage(UsageError::ListenerNotConfigured))?;
        let (shutdown, signal) = shutdown::channel();
        let task = tokio::spawn(run_listener(listener, connection_maker, signal));

        Ok(ServerHandle {
            shutdown,
            task,
            local_addr,
        })
    }

    /// Starts the server and runs it until its accept loop fails. It has no
    /// shutdown handle, so use [`spawn`](Self::spawn) for a server that must
    /// stop.
    pub async fn run(self) -> Result<()> {
        self.spawn()?.join().await
    }

    /// Stores a listener, with its stream type erased, and any address
    /// metadata it exposes.
    fn configure_listener<L: Listener>(&mut self, listener: L, local_addr: Option<SocketAddr>) {
        self.listener = Some(ConfiguredListener {
            listener: Box::new(ErasedListener { inner: listener }),
            local_addr,
        });
    }
}

impl<T> Server<T>
where
    T: Connection + Default,
{
    /// Creates a new server from a listener using `T::default` for each
    /// connection.
    pub fn from_listener<L>(listener: L) -> Self
    where
        L: Listener,
    {
        Self::from_maker(T::default()).with_listener(listener)
    }
}

/// A handle for controlling a running server.
///
/// Dropping the handle detaches the server: it keeps running, and nothing can
/// stop it. Call [`shutdown`](Self::shutdown) first to stop it.
#[derive(Debug)]
pub struct ServerHandle {
    /// Requests shutdown of the accept loop.
    shutdown: ShutdownHandle,
    /// Background task running the accept loop.
    task: JoinHandle<()>,
    /// The bound TCP address, when using a TCP listener.
    local_addr: Option<SocketAddr>,
}

impl ServerHandle {
    /// Signals the server to stop accepting connections and to close its
    /// active connections at once. Requests that are still running get no
    /// response.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// Waits for the server to stop. Accept errors do not stop it, so the
    /// only error is a failed accept loop task.
    pub async fn join(self) -> Result<()> {
        self.task.await.map_err(|source| RpcError::TaskFailed {
            task: "server accept loop",
            source,
        })
    }

    /// Returns the bound TCP address of the server.
    ///
    /// This is only valid for TCP listeners; Unix listeners do not have a
    /// `SocketAddr`.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.local_addr
            .ok_or_else(|| RpcError::Usage(UsageError::MissingSocketAddr))
    }
}

/// Runs an accept loop until shutdown is signalled, retrying failed accepts,
/// and cancels active connection tasks on exit.
async fn run_listener<T>(
    listener: Box<dyn Listener<Stream = BoxedStream>>,
    connection_maker: Box<dyn ConnectionMaker<T>>,
    mut shutdown: ShutdownSignal,
) where
    T: Connection,
{
    let mut connections = JoinSet::new();
    let mut retry_delay = ACCEPT_RETRY_MIN;

    loop {
        tokio::select! {
            () = shutdown.requested() => break,
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    retry_delay = ACCEPT_RETRY_MIN;
                    let connection = connection_maker.make_connection();
                    connections.spawn(serve_connection(ConnectionRuntime::new(stream, connection)));
                }
                Err(e) if is_connection_error(&e) => {
                    debug!("Skipping a connection that failed during accept: {}", e);
                }
                Err(e) => {
                    error!("Accept failed, retrying in {:?}: {}", retry_delay, e);
                    tokio::select! {
                        () = shutdown.requested() => break,
                        () = sleep(retry_delay) => {}
                    }
                    retry_delay = (retry_delay * 2).min(ACCEPT_RETRY_MAX);
                }
            },
            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(e) = joined
                    && !e.is_cancelled()
                {
                    warn!("Error joining connection task: {}", e);
                }
            }
        }
    }

    connections.abort_all();
    while let Some(joined) = connections.join_next().await {
        if let Err(e) = joined
            && !e.is_cancelled()
        {
            warn!("Error joining connection task: {}", e);
        }
    }
}

/// Returns whether an accept error concerns only the connection that was
/// being accepted, so that the listener can accept again at once.
fn is_connection_error(error: &RpcError) -> bool {
    let source = match error {
        RpcError::Disconnect {
            source: Some(source),
        }
        | RpcError::Io(source) => source,
        _ => return false,
    };
    matches!(
        source.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    )
}

/// Runs a client or accepted server connection until it ends, and logs how
/// it ended.
async fn serve_connection<S, T>(runtime: ConnectionRuntime<S, T>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: Connection,
{
    match runtime.run().await {
        Ok(()) => {
            trace!("Connection handler finished successfully");
        }
        Err(RpcError::Disconnect { .. }) => {
            trace!("Peer disconnected");
        }
        Err(e) => {
            warn!("Connection error: {}", e);
        }
    }
}

/// RPC client for connecting to a server over TCP or Unix domain sockets.
///
/// Dropping the client closes its connection.
#[derive(Debug)]
pub struct Client {
    /// Sender for sending RPC requests and notifications.
    sender: RpcSender,
    /// Handle to the background connection handler task.
    handle: Option<JoinHandle<()>>,
    /// Requests shutdown of the background connection handler.
    shutdown: ShutdownHandle,
}

impl Client {
    /// Returns a sender for issuing RPC requests and notifications.
    pub fn sender(&self) -> RpcSender {
        self.sender.clone()
    }

    /// Creates a new client from any bidirectional stream, and spawns its
    /// connection runtime on the current tokio runtime. Panics outside a
    /// tokio runtime.
    pub fn from_stream<S, T>(stream: S, service: T) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        T: Connection,
    {
        let runtime = ConnectionRuntime::new(stream, service);
        let shutdown = runtime.shutdown_handle();
        let rpc_sender = runtime.sender();
        let handler_task = tokio::spawn(serve_connection(runtime));

        Self {
            sender: rpc_sender,
            handle: Some(handler_task),
            shutdown,
        }
    }

    /// Creates a new client connected to a Unix domain socket.
    pub async fn connect_unix<P, T>(path: P, service: T) -> Result<Self>
    where
        P: AsRef<Path>,
        T: Connection,
    {
        let path = path.as_ref();
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| RpcError::Connect { source })?;
        trace!("Unix connection established to: {}", path.display());
        Ok(Self::from_stream(stream, service))
    }

    /// Creates a new client connected to a TCP address.
    pub async fn connect_tcp<T>(addr: &str, service: T) -> Result<Self>
    where
        T: Connection,
    {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| RpcError::Connect { source })?;
        trace!("TCP connection established to: {}", addr);
        Ok(Self::from_stream(stream, service))
    }

    /// Sends an RPC request to the server. Convenience method for
    /// `RpcSender::send_request`.
    pub async fn send_request(&self, method: &str, params: impl Into<Vec<Value>>) -> Result<Value> {
        self.sender.send_request(method, params).await
    }

    /// Queues an RPC request and returns a handle with the assigned msgid.
    pub async fn start_request(
        &self,
        method: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<RequestHandle> {
        self.sender.start_request(method, params).await
    }

    /// Sends an RPC notification to the server. Convenience method for
    /// `RpcSender::send_notification`.
    pub async fn send_notification(
        &self,
        method: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<()> {
        self.sender.send_notification(method, params).await
    }

    /// Sends a typed request and deserializes the response.
    #[cfg(feature = "serde")]
    pub async fn call<Req, Resp>(&self, method: &str, req: &Req) -> Result<Resp>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        self.sender.call(method, req).await
    }

    /// Sends a typed notification.
    #[cfg(feature = "serde")]
    pub async fn notify<Req>(&self, method: &str, req: &Req) -> Result<()>
    where
        Req: Serialize,
    {
        self.sender.notify(method, req).await
    }

    /// Sends a typed request under its declared method.
    #[cfg(feature = "serde")]
    pub async fn call_service<C: ServiceCall>(&self, req: &C) -> Result<C::Response> {
        self.sender.call_service(req).await
    }

    /// Waits for the client handler task to complete.
    pub async fn join(mut self) -> Result<()> {
        let handle = self
            .handle
            .take()
            .expect("only join takes the handler task, and join consumes the client");
        handle.await.map_err(|source| RpcError::TaskFailed {
            task: "client handler",
            source,
        })?;
        Ok(())
    }

    /// Signals the client to stop processing messages and close the connection.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// Shuts down the client and waits for the handler task to complete.
    pub async fn close(self) -> Result<()> {
        self.shutdown();
        self.join().await
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

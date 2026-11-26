//! Basic integration tests for mrpc.

#![allow(clippy::tests_outside_test_module)]

use std::{
    collections::VecDeque,
    future::pending,
    io::{self, ErrorKind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use mrpc::{
    Client, Connection, Listener, Result, RpcError, RpcSender, Server, ServerHandle, ServiceError,
    Value,
};
use tokio::{
    io::{AsyncReadExt, DuplexStream, duplex},
    sync::{Mutex, oneshot},
    task,
    time::{Instant, sleep, timeout},
};

/// A listener that returns scripted accept results in order, then waits
/// forever.
struct ScriptedListener {
    results: Mutex<VecDeque<Result<DuplexStream>>>,
}

impl ScriptedListener {
    fn new(results: impl IntoIterator<Item = Result<DuplexStream>>) -> Self {
        Self {
            results: Mutex::new(results.into_iter().collect()),
        }
    }
}

#[async_trait]
impl Listener for ScriptedListener {
    type Stream = DuplexStream;

    async fn accept(&self) -> Result<Self::Stream> {
        let next = self.results.lock().await.pop_front();
        match next {
            Some(result) => result,
            None => pending().await,
        }
    }
}

/// A listener that never yields a stream and counts its accept calls.
struct CountingListener {
    accepts: Arc<AtomicUsize>,
}

#[async_trait]
impl Listener for CountingListener {
    type Stream = DuplexStream;

    async fn accept(&self) -> Result<Self::Stream> {
        self.accepts.fetch_add(1, Ordering::SeqCst);
        pending().await
    }
}

#[derive(Clone)]
struct TestServer;

#[async_trait]
impl Connection for TestServer {
    async fn handle_request(
        &self,
        _: RpcSender,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Value> {
        match method {
            "add" => {
                if let [a, b] = params.as_slice() {
                    let a = a
                        .as_i64()
                        .ok_or_else(|| invalid_params("First parameter must be an integer"))?;
                    let b = b
                        .as_i64()
                        .ok_or_else(|| invalid_params("Second parameter must be an integer"))?;
                    Ok(Value::from(a + b))
                } else {
                    Err(invalid_params("Expected two parameters"))
                }
            }
            _ => Err(RpcError::Service(ServiceError::method_not_found(method))),
        }
    }
}

/// Builds the service error that the test server returns for bad params.
fn invalid_params(message: &str) -> RpcError {
    RpcError::Service(ServiceError {
        name: "InvalidParams".to_owned(),
        value: Value::from(message),
    })
}

#[derive(Clone)]
struct TestClientConnect {
    connected_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl TestClientConnect {
    fn new() -> (Self, oneshot::Receiver<()>) {
        let (connected_tx, connected_rx) = oneshot::channel();
        (
            Self {
                connected_tx: Arc::new(Mutex::new(Some(connected_tx))),
            },
            connected_rx,
        )
    }
}

#[async_trait]
impl Connection for TestClientConnect {
    async fn connected(&self, client: RpcSender) -> Result<()> {
        // Send a message during connection
        let result = client
            .send_request("add", &[Value::from(10), Value::from(20)])
            .await?;
        assert_eq!(result, Value::from(30), "Connected method request failed");

        let connected_tx = self.connected_tx.lock().await.take();
        if let Some(connected_tx) = connected_tx {
            let _send_result = connected_tx.send(());
        }

        Ok(())
    }
}

async fn setup_server_and_client<T: Connection>(service: T) -> Result<(Client, ServerHandle)> {
    let server = Server::from_fn(|| TestServer).tcp("127.0.0.1:0").await?;
    let server_handle = server.spawn()?;
    let addr = server_handle.local_addr()?;

    let client = Client::connect_tcp(&addr.to_string(), service).await?;

    Ok((client, server_handle))
}

#[tokio::test]
async fn test_basic_request_response() -> Result<()> {
    let (client, server_handle) = setup_server_and_client(()).await?;

    let result = client
        .send_request("add", &[Value::from(5), Value::from(3)])
        .await?;
    assert_eq!(result, Value::from(8));

    server_handle.shutdown();
    server_handle.join().await?;

    Ok(())
}

#[cfg(feature = "serde")]
#[tokio::test]
async fn test_typed_call() -> Result<()> {
    let (client, server_handle) = setup_server_and_client(()).await?;

    let result: i64 = client.call("add", &(5_i64, 3_i64)).await?;
    assert_eq!(result, 8);

    server_handle.shutdown();
    server_handle.join().await?;

    Ok(())
}

#[tokio::test]
async fn test_method_not_found() -> Result<()> {
    let (client, server_handle) = setup_server_and_client(()).await?;

    let result = client
        .send_request("non_existent_method", &[Value::from(1)])
        .await;

    match result {
        Err(RpcError::Service(ServiceError { name, value })) => {
            assert_eq!(name, "MethodNotFound");
            assert_eq!(
                value,
                Value::String("Method 'non_existent_method' not found".into())
            );
        }
        _ => panic!("Expected Service error, got {:?}", result),
    }

    server_handle.shutdown();
    server_handle.join().await?;

    Ok(())
}

#[tokio::test]
async fn test_default_connection_returns_method_not_found() -> Result<()> {
    let server = Server::from_fn(|| ()).tcp("127.0.0.1:0").await?;
    let server_handle = server.spawn()?;
    let addr = server_handle.local_addr()?;

    let client = Client::connect_tcp(&addr.to_string(), ()).await?;
    let result = client.send_request("missing", &[Value::from(1)]).await;

    match result {
        Err(RpcError::Service(ServiceError { name, value })) => {
            assert_eq!(name, "MethodNotFound");
            assert_eq!(value, Value::String("Method 'missing' not found".into()));
        }
        other => panic!("Expected MethodNotFound service error, got {other:?}"),
    }

    server_handle.shutdown();
    server_handle.join().await?;

    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_concurrent_requests() -> Result<()> {
    let (client, server_handle) = setup_server_and_client(()).await?;
    let client = Arc::new(client);

    let num_requests = 100;
    let mut handles = vec![];

    for i in 0..num_requests {
        let client_clone = client.clone();
        let handle = task::spawn(async move {
            sleep(Duration::from_millis(i % 10)).await;
            let result = client_clone
                .send_request("add", &[Value::from(i), Value::from(i)])
                .await?;
            assert_eq!(result, Value::from(i * 2));
            Ok::<_, RpcError>(())
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.await.unwrap()?;
    }

    server_handle.shutdown();
    server_handle.join().await?;

    Ok(())
}

#[tokio::test]
async fn test_duplex_transport() -> Result<()> {
    let (client_stream, server_stream) = duplex(1024);
    let server =
        Server::from_fn(|| TestServer).with_listener(ScriptedListener::new([Ok(server_stream)]));
    let server_handle = server.spawn()?;

    let client = Client::from_stream(client_stream, ());
    let result = client
        .send_request("add", &[Value::from(2), Value::from(4)])
        .await?;
    assert_eq!(result, Value::from(6));

    drop(client);
    server_handle.shutdown();
    server_handle.join().await?;
    Ok(())
}

/// Asserts that the other end of `peer` closes without sending anything.
async fn assert_stream_ends(peer: &mut DuplexStream) {
    let mut buffer = [0_u8; 1];
    let read = timeout(Duration::from_secs(1), peer.read(&mut buffer))
        .await
        .expect("the stream ends in time")
        .expect("read from the peer");
    assert_eq!(read, 0, "peer received data instead of the stream end");
}

#[tokio::test(start_paused = true)]
async fn test_client_close_ends_the_stream() -> Result<()> {
    let (client_stream, mut peer) = duplex(1024);
    let client = Client::from_stream(client_stream, ());

    timeout(Duration::from_secs(1), client.close())
        .await
        .expect("the client closes in time")?;
    assert_stream_ends(&mut peer).await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_dropped_client_ends_the_stream() {
    let (client_stream, mut peer) = duplex(1024);
    drop(Client::from_stream(client_stream, ()));

    assert_stream_ends(&mut peer).await;
}

#[tokio::test]
async fn test_server_local_addr_reports_configuration_state() -> Result<()> {
    let unconfigured = Server::from_fn(|| TestServer);
    assert!(unconfigured.local_addr().is_err());

    let (_client_stream, server_stream) = duplex(1024);
    let custom_listener =
        Server::from_fn(|| TestServer).with_listener(ScriptedListener::new([Ok(server_stream)]));
    assert!(custom_listener.local_addr().is_err());

    Ok(())
}

#[tokio::test]
async fn test_client_request_from_connected() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let (test_client, connected_rx) = TestClientConnect::new();
        let (_client, server_handle) = setup_server_and_client(test_client).await?;

        connected_rx.await.expect("connected callback signals");

        server_handle.shutdown();
        server_handle.join().await
    })
    .await
    .expect("test finishes in time")
}

#[tokio::test]
async fn test_start_request_exposes_monotonic_ids() -> Result<()> {
    let (client, server_handle) = setup_server_and_client(()).await?;

    let first = client
        .start_request("add", &[Value::from(1), Value::from(2)])
        .await?;
    let second = client
        .start_request("add", &[Value::from(3), Value::from(4)])
        .await?;

    let first_id = first.id();
    let second_id = second.id();
    assert!(first_id > 0, "msgid must be non-zero");
    assert_eq!(second_id, first_id + 1, "msgid must be monotonic");

    assert_eq!(first.response().await?, Value::from(3));
    assert_eq!(second.response().await?, Value::from(7));

    server_handle.shutdown();
    server_handle.join().await?;
    Ok(())
}

#[tokio::test]
async fn test_dropped_server_handle_leaves_accept_loop_idle() -> Result<()> {
    let accepts = Arc::new(AtomicUsize::new(0));
    let server = Server::from_fn(|| TestServer).with_listener(CountingListener {
        accepts: Arc::clone(&accepts),
    });
    drop(server.spawn()?);

    // On this current-thread runtime, each yield lets the accept loop run
    // until it waits.
    for _ in 0..10 {
        task::yield_now().await;
    }

    // The loop calls accept on each pass. The dropped handle never ends the
    // wait for shutdown, so an idle loop calls accept once and waits on it. A
    // loop that spins on the closed channel calls it many times.
    let accepts = accepts.load(Ordering::SeqCst);
    assert_eq!(accepts, 1, "accept loop called accept {accepts} times");
    Ok(())
}

/// The error that a listener returns when the process runs out of file
/// descriptors.
fn descriptor_exhaustion() -> RpcError {
    RpcError::Io(io::Error::other("too many open files"))
}

/// Serves one request through a listener that fails with `errors` before it
/// yields a stream, and returns the virtual time until the response.
async fn serve_after_accept_errors(errors: Vec<RpcError>) -> Result<Duration> {
    let (client_stream, server_stream) = duplex(1024);
    let results = errors.into_iter().map(Err).chain([Ok(server_stream)]);
    let server_handle = Server::from_fn(|| TestServer)
        .with_listener(ScriptedListener::new(results))
        .spawn()?;
    let start = Instant::now();

    let client = Client::from_stream(client_stream, ());
    let request = client.send_request("add", [Value::from(2), Value::from(4)]);
    let result = timeout(Duration::from_secs(10), request)
        .await
        .expect("the server accepts after its errors")?;
    assert_eq!(result, Value::from(6));
    let elapsed = start.elapsed();

    server_handle.shutdown();
    server_handle.join().await?;
    Ok(elapsed)
}

#[tokio::test(start_paused = true)]
async fn test_accept_retries_after_a_listener_error() -> Result<()> {
    let elapsed =
        serve_after_accept_errors(vec![descriptor_exhaustion(), descriptor_exhaustion()]).await?;

    // The loop waits 5 ms after the first error and 10 ms after the second.
    assert_eq!(elapsed, Duration::from_millis(15));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_accept_retry_delay_stops_growing_at_one_second() -> Result<()> {
    let elapsed =
        serve_after_accept_errors((0..9).map(|_| descriptor_exhaustion()).collect()).await?;

    // The delays double from 5 ms to 640 ms, and the ninth is capped at 1 s.
    assert_eq!(elapsed, Duration::from_millis(1275 + 1000));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_accept_retry_delay_resets_after_a_success() -> Result<()> {
    let (first_client, first_server) = duplex(1024);
    let (second_client, second_server) = duplex(1024);
    let results = [
        Err(descriptor_exhaustion()),
        Ok(first_server),
        Err(descriptor_exhaustion()),
        Ok(second_server),
    ];
    let server_handle = Server::from_fn(|| TestServer)
        .with_listener(ScriptedListener::new(results))
        .spawn()?;
    let start = Instant::now();

    for stream in [first_client, second_client] {
        let client = Client::from_stream(stream, ());
        timeout(
            Duration::from_secs(10),
            client.send_request("add", [Value::from(1), Value::from(1)]),
        )
        .await
        .expect("the server accepts after its errors")?;
    }

    // Each error follows a success or the start, so each waits 5 ms.
    assert_eq!(start.elapsed(), Duration::from_millis(10));
    server_handle.shutdown();
    server_handle.join().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_accept_retries_a_disconnect_without_a_source_after_a_delay() -> Result<()> {
    let elapsed = serve_after_accept_errors(vec![RpcError::Disconnect { source: None }]).await?;

    assert_eq!(elapsed, Duration::from_millis(5));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_accept_skips_a_failed_connection_at_once() -> Result<()> {
    let elapsed = serve_after_accept_errors(vec![
        RpcError::from(io::Error::from(ErrorKind::ConnectionAborted)),
        RpcError::from(io::Error::from(ErrorKind::ConnectionReset)),
        RpcError::from(io::Error::from(ErrorKind::ConnectionRefused)),
    ])
    .await?;

    assert_eq!(elapsed, Duration::ZERO);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn test_shutdown_interrupts_an_accept_retry_wait() -> Result<()> {
    let errors = (0..10).map(|_| Err(descriptor_exhaustion()));
    let server_handle = Server::from_fn(|| TestServer)
        .with_listener(ScriptedListener::new(errors))
        .spawn()?;
    let start = Instant::now();

    // The first retry waits 5 ms, so a request after 1 ms lands in the wait.
    sleep(Duration::from_millis(1)).await;
    server_handle.shutdown();
    timeout(Duration::from_secs(10), server_handle.join())
        .await
        .expect("the server stops during its retry wait")?;

    assert_eq!(start.elapsed(), Duration::from_millis(1));
    Ok(())
}

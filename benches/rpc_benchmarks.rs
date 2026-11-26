//! Benchmarks for RPC operations.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use mrpc::{
    Client, Connection, ConnectionRuntime, Result, RpcError, RpcSender, Server, ServiceError,
};
use rmpv::Value;
use tempfile::tempdir;
use tokio::{io::duplex, runtime::Runtime};

/// A simple service for benchmarking RPC operations.
#[derive(Clone, Default)]
struct BenchService;

#[async_trait::async_trait]
impl Connection for BenchService {
    async fn handle_request(
        &self,
        _: RpcSender,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Value> {
        match method {
            "echo" => Ok(params[0].clone()),
            "add" => {
                let a = params[0].as_i64().unwrap();
                let b = params[1].as_i64().unwrap();
                Ok(Value::Integer((a + b).into()))
            }
            _ => Err(RpcError::Service(ServiceError::method_not_found(method))),
        }
    }
}

/// Benchmarks requests from `client` to `method`, one request per iteration.
fn bench_requests(
    c: &mut Criterion,
    name: &str,
    runtime: &Runtime,
    client: &Client,
    method: &str,
    params: &[Value],
) {
    c.bench_function(name, |b| {
        b.iter(|| {
            black_box(
                runtime
                    .block_on(client.send_request(method, params))
                    .unwrap(),
            )
        });
    });
}

/// Benchmarks requests over a Unix socket, with one server and one client.
fn bench_unix_socket(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    let temp_dir = tempdir().unwrap();
    let socket_path = temp_dir.path().join("benchmark.sock");
    let (server, client) = runtime.block_on(async {
        let server = Server::from_fn(BenchService::default)
            .unix(&socket_path)
            .unwrap()
            .spawn()
            .unwrap();
        let client = Client::connect_unix(&socket_path, ()).await.unwrap();
        (server, client)
    });

    let hello = [Value::String("hello".into())];
    bench_requests(c, "echo", &runtime, &client, "echo", &hello);
    let numbers = [Value::Integer(40.into()), Value::Integer(2.into())];
    bench_requests(c, "add", &runtime, &client, "add", &numbers);

    server.shutdown();
}

/// Benchmarks requests over an in-memory stream, which leaves out socket
/// costs and measures the codec and the connection runtime.
fn bench_in_memory(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    let client = runtime.block_on(async {
        let (client_stream, server_stream) = duplex(64 * 1024);
        tokio::spawn(ConnectionRuntime::new(server_stream, BenchService).run());
        Client::from_stream(client_stream, ())
    });

    let hello = [Value::String("hello".into())];
    bench_requests(c, "echo_in_memory", &runtime, &client, "echo", &hello);
}

criterion_group!(benches, bench_unix_socket, bench_in_memory);
criterion_main!(benches);

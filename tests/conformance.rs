//! Conformance tests for mrpc interoperability with the msgpack-rpc crate.

#![allow(clippy::tests_outside_test_module)]

use std::{error::Error, sync::Arc};

use async_trait::async_trait;
use mrpc::{Connection, Result as MrpcResult, RpcError, RpcSender, Server, ServiceError, Value};
use tempfile::tempdir;
use tokio::{net::UnixStream, sync::Mutex};
use tokio_util::compat::TokioAsyncReadCompatExt;

const PINGS: u32 = 3;

#[derive(Clone, Default)]
struct PingPongService {
    pong_counter: Arc<Mutex<u32>>,
}

#[async_trait]
impl Connection for PingPongService {
    async fn handle_request(
        &self,
        _client: RpcSender,
        method: &str,
        params: Vec<Value>,
    ) -> MrpcResult<Value> {
        match method {
            "ping" => {
                let _ = params.first().and_then(|v| v.as_i64()).ok_or_else(|| {
                    RpcError::Service(ServiceError {
                        name: "InvalidParams".to_owned(),
                        value: Value::from("Expected integer parameter for ping"),
                    })
                })?;
                let mut count = self.pong_counter.lock().await;
                *count += 1;
                Ok(Value::Boolean(true))
            }
            _ => Err(RpcError::Service(ServiceError::method_not_found(method))),
        }
    }
}

#[tokio::test]
async fn test_mrpc_compatibility_with_msgpack_rpc() -> Result<(), Box<dyn Error>> {
    let temp_dir = tempdir()?;
    let socket_path = temp_dir.path().join("pingpong.sock");

    // Set up the mrpc server
    let pong_counter = Arc::new(Mutex::new(0_u32));
    let pong_counter_clone = pong_counter.clone();

    let server: Server<PingPongService> = Server::from_fn(move || PingPongService {
        pong_counter: pong_counter_clone.clone(),
    })
    .unix(&socket_path)?;
    let server_handle = server.spawn()?;

    // Create a msgpack-rpc client
    let socket = UnixStream::connect(&socket_path).await?;
    let client = msgpack_rpc::Client::new(socket.compat());

    for i in 0..PINGS {
        client
            .request("ping", &[msgpack_rpc::Value::Integer(i.into())])
            .await
            .unwrap();
    }

    // Check that the server received every ping
    let final_count = *pong_counter.lock().await;
    assert_eq!(
        final_count, PINGS,
        "Expected {} pongs, but got {}",
        PINGS, final_count
    );

    drop(client);
    server_handle.shutdown();
    server_handle.join().await?;
    Ok(())
}

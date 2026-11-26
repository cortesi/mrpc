//! Defines the MessagePack-RPC message types and their
//! serialization/deserialization.
//!
//! Includes structures for requests, responses, and notifications, as well as
//! utilities for encoding and decoding these messages.
use std::{
    convert::TryFrom,
    io::{Read, Write},
    result,
};

use rmpv::{
    Value,
    decode::{self, read_value},
    encode::write_value,
};

use crate::error::*;

/// Message type identifier for requests.
const REQUEST_MESSAGE: u64 = 0;
/// Message type identifier for responses.
const RESPONSE_MESSAGE: u64 = 1;
/// Message type identifier for notifications.
const NOTIFICATION_MESSAGE: u64 = 2;

/// Represents the different types of RPC messages: requests, responses, and
/// notifications.
#[derive(PartialEq, Clone, Debug)]
pub enum Message {
    /// An RPC request.
    Request(Request),
    /// An RPC response.
    Response(Response),
    /// An RPC notification.
    Notification(Notification),
}

/// An RPC request message containing an ID, method name, and parameters.
#[derive(PartialEq, Clone, Debug)]
pub struct Request {
    /// Unique identifier for matching responses.
    pub id: u32,
    /// The method name to invoke.
    pub method: String,
    /// Arguments to pass to the method.
    pub params: Vec<Value>,
}

/// An RPC response message containing an ID and either a result or an error.
#[derive(PartialEq, Clone, Debug)]
pub struct Response {
    /// Matches the request ID this is responding to.
    pub id: u32,
    /// The result value or error value.
    pub result: result::Result<Value, Value>,
}

/// An RPC notification message containing a method name and parameters.
#[derive(PartialEq, Clone, Debug)]
pub struct Notification {
    /// The method name to invoke.
    pub method: String,
    /// Arguments to pass to the method.
    pub params: Vec<Value>,
}

impl Message {
    /// Converts the message to a MessagePack-RPC compatible Value.
    pub fn to_value(&self) -> Value {
        self.clone().into_value()
    }

    /// Converts the message to a MessagePack-RPC compatible Value, and moves
    /// its fields instead of copying them.
    pub(crate) fn into_value(self) -> Value {
        match self {
            Self::Request(req) => Value::Array(vec![
                Value::Integer(REQUEST_MESSAGE.into()),
                Value::Integer(req.id.into()),
                Value::String(req.method.into()),
                Value::Array(req.params),
            ]),
            Self::Response(resp) => {
                let (error, result) = match resp.result {
                    Ok(value) => (Value::Nil, value),
                    Err(error) => (error, Value::Nil),
                };
                Value::Array(vec![
                    Value::Integer(RESPONSE_MESSAGE.into()),
                    Value::Integer(resp.id.into()),
                    error,
                    result,
                ])
            }
            Self::Notification(notif) => Value::Array(vec![
                Value::Integer(NOTIFICATION_MESSAGE.into()),
                Value::String(notif.method.into()),
                Value::Array(notif.params),
            ]),
        }
    }

    /// Creates a Message from a MessagePack-RPC compatible Value.
    pub fn from_value(value: Value) -> Result<Self> {
        let Value::Array(mut fields) = value else {
            return Err(RpcError::Protocol(ProtocolError::InvalidMessageFormat));
        };
        if fields.is_empty() {
            return Err(RpcError::Protocol(ProtocolError::EmptyMessageArray));
        }

        match parse_message_type(&fields.remove(0))? {
            REQUEST_MESSAGE => parse_request(fields),
            RESPONSE_MESSAGE => parse_response(fields),
            NOTIFICATION_MESSAGE => parse_notification(fields),
            other => Err(RpcError::Protocol(ProtocolError::InvalidMessageType(other))),
        }
    }

    /// Encodes the message to MessagePack format and writes it to the given
    /// writer.
    pub fn encode<W: Write>(&self, writer: &mut W) -> Result<()> {
        let value = self.to_value();
        write_value(writer, &value)?;
        Ok(())
    }

    /// Reads and decodes a message from MessagePack format using the given
    /// reader.
    pub fn decode<R: Read>(reader: &mut R) -> Result<Self> {
        match read_value(reader) {
            Ok(value) => Self::from_value(value),
            Err(decode::Error::InvalidMarkerRead(e) | decode::Error::InvalidDataRead(e)) => {
                Err(RpcError::from(e))
            }
            Err(decode::Error::DepthLimitExceeded) => {
                Err(RpcError::Protocol(ProtocolError::DepthLimitExceeded))
            }
        }
    }
}

/// Parses the leading message type tag from a MessagePack-RPC array.
fn parse_message_type(value: &Value) -> Result<u64> {
    value.as_u64().ok_or_else(|| {
        RpcError::Protocol(ProtocolError::InvalidMessageField {
            kind: "message",
            field: "type",
        })
    })
}

/// Parses a MessagePack-RPC request body.
fn parse_request(fields: Vec<Value>) -> Result<Message> {
    let Ok([id, method, params]) = <[Value; 3]>::try_from(fields) else {
        return Err(RpcError::Protocol(ProtocolError::InvalidMessageLength {
            kind: "request",
        }));
    };

    Ok(Message::Request(Request {
        id: parse_message_id(&id, "request")?,
        method: parse_method_name(method, "request")?,
        params: parse_params(params, "request")?,
    }))
}

/// Parses a MessagePack-RPC response body.
fn parse_response(fields: Vec<Value>) -> Result<Message> {
    let Ok([id, error, result]) = <[Value; 3]>::try_from(fields) else {
        return Err(RpcError::Protocol(ProtocolError::InvalidMessageLength {
            kind: "response",
        }));
    };

    Ok(Message::Response(Response {
        id: parse_message_id(&id, "response")?,
        result: if error.is_nil() {
            Ok(result)
        } else {
            Err(error)
        },
    }))
}

/// Parses a MessagePack-RPC notification body.
fn parse_notification(fields: Vec<Value>) -> Result<Message> {
    let Ok([method, params]) = <[Value; 2]>::try_from(fields) else {
        return Err(RpcError::Protocol(ProtocolError::InvalidMessageLength {
            kind: "notification",
        }));
    };

    Ok(Message::Notification(Notification {
        method: parse_method_name(method, "notification")?,
        params: parse_params(params, "notification")?,
    }))
}

/// Parses a method name field from a request or notification.
fn parse_method_name(value: Value, context: &'static str) -> Result<String> {
    let method = match value {
        Value::String(method) => method.into_str(),
        _ => None,
    };
    method.ok_or_else(|| {
        RpcError::Protocol(ProtocolError::InvalidMessageField {
            kind: context,
            field: "method",
        })
    })
}

/// Parses a parameter list field from a request or notification.
fn parse_params(value: Value, context: &'static str) -> Result<Vec<Value>> {
    match value {
        Value::Array(params) => Ok(params),
        _ => Err(RpcError::Protocol(ProtocolError::InvalidMessageField {
            kind: context,
            field: "params",
        })),
    }
}

/// Parses a wire message id and rejects values that exceed the public `u32`
/// range.
fn parse_message_id(value: &Value, context: &'static str) -> Result<u32> {
    let raw_id = value.as_u64().ok_or_else(|| {
        RpcError::Protocol(ProtocolError::InvalidMessageField {
            kind: context,
            field: "id",
        })
    })?;

    u32::try_from(raw_id).map_err(|_| {
        RpcError::Protocol(ProtocolError::InvalidMessageField {
            kind: context,
            field: "id",
        })
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// Messages of each kind that the round-trip tests encode and decode.
    fn test_cases() -> Vec<Message> {
        vec![
            Message::Request(Request {
                id: 1,
                method: "test_method".to_string(),
                params: vec![Value::String("param1".into()), Value::Integer(42.into())],
            }),
            Message::Response(Response {
                id: 2,
                result: Ok(Value::String("success".into())),
            }),
            Message::Response(Response {
                id: 3,
                result: Err(Value::String("error".into())),
            }),
            Message::Notification(Notification {
                method: "test_notification".to_string(),
                params: vec![Value::Boolean(true), Value::F64(2.14)],
            }),
            Message::Request(Request {
                id: 4,
                method: "complex_method".to_string(),
                params: vec![
                    Value::Array(vec![
                        Value::String("nested".into()),
                        Value::Integer(1.into()),
                    ]),
                    Value::Map(vec![
                        (Value::String("key".into()), Value::Boolean(true)),
                        (Value::String("value".into()), Value::F64(1.718)),
                    ]),
                ],
            }),
        ]
    }

    #[test]
    fn test_message_idempotence_and_invalid_inputs() {
        // Helper function to test idempotence
        fn assert_idempotence(message: &Message) {
            let value = message.to_value();
            let roundtrip_message = Message::from_value(value).unwrap();
            assert_eq!(message, &roundtrip_message);
        }

        // Test idempotence for all cases
        for message in &test_cases() {
            assert_idempotence(message);
        }

        // Test invalid inputs
        let invalid_values = vec![
            Value::Nil,
            Value::Boolean(true),
            Value::Integer(42.into()),
            Value::String("not an array".into()),
            Value::Array(vec![]),
            Value::Array(vec![Value::Integer(999.into())]), // Invalid message type
            Value::Array(vec![Value::Integer(REQUEST_MESSAGE.into())]), // Incomplete request
        ];

        for invalid_value in invalid_values {
            assert!(Message::from_value(invalid_value).is_err());
        }
    }

    #[test]
    fn test_message_round_trip_with_buffer() {
        for original_message in &test_cases() {
            // Serialize the message to a buffer
            let mut write_buffer = Vec::new();
            original_message.encode(&mut write_buffer).unwrap();

            // Deserialize the message from the buffer
            let mut read_buffer = Cursor::new(write_buffer);
            let deserialized_message = Message::decode(&mut read_buffer).unwrap();

            // Assert that the deserialized message matches the original
            assert_eq!(original_message, &deserialized_message);

            // Ensure the entire buffer was consumed
            assert_eq!(read_buffer.position() as usize, read_buffer.get_ref().len());
        }
    }

    #[test]
    fn test_rejects_message_ids_outside_u32_range() {
        let request = Value::Array(vec![
            Value::Integer(REQUEST_MESSAGE.into()),
            Value::Integer((u64::from(u32::MAX) + 1).into()),
            Value::String("overflow".into()),
            Value::Array(vec![]),
        ]);
        assert!(Message::from_value(request).is_err());

        let response = Value::Array(vec![
            Value::Integer(RESPONSE_MESSAGE.into()),
            Value::Integer((u64::from(u32::MAX) + 1).into()),
            Value::Nil,
            Value::Nil,
        ]);
        assert!(Message::from_value(response).is_err());
    }

    #[test]
    fn test_message_decoder_uses_typed_protocol_errors() {
        let invalid_format = Message::from_value(Value::Nil).unwrap_err();
        match invalid_format {
            RpcError::Protocol(ProtocolError::InvalidMessageFormat) => {}
            other => panic!("expected invalid format error, got {other:?}"),
        }

        let empty_array = Message::from_value(Value::Array(vec![])).unwrap_err();
        match empty_array {
            RpcError::Protocol(ProtocolError::EmptyMessageArray) => {}
            other => panic!("expected empty-array error, got {other:?}"),
        }

        let short_request =
            Message::from_value(Value::Array(vec![Value::Integer(REQUEST_MESSAGE.into())]))
                .unwrap_err();
        match short_request {
            RpcError::Protocol(ProtocolError::InvalidMessageLength { kind }) => {
                assert_eq!(kind, "request");
            }
            other => panic!("expected invalid request length, got {other:?}"),
        }

        let invalid_request_method = Message::from_value(Value::Array(vec![
            Value::Integer(REQUEST_MESSAGE.into()),
            Value::Integer(1.into()),
            Value::Integer(2.into()),
            Value::Array(vec![]),
        ]))
        .unwrap_err();
        match invalid_request_method {
            RpcError::Protocol(ProtocolError::InvalidMessageField { kind, field }) => {
                assert_eq!(kind, "request");
                assert_eq!(field, "method");
            }
            other => panic!("expected invalid request method, got {other:?}"),
        }
    }
}

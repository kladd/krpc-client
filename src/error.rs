use std::io;

use thiserror::Error;

/// The `RpcError` error indicates a failure originating
/// from the server or from the client internally.
#[derive(Error, Debug)]
pub enum RpcError {
    /// `Connection` indicates the client was unable to
    /// connect to the server.
    #[error("Connection failed")]
    Connection(#[from] io::Error),

    #[error("Connection rejected ({status:?}): {message}")]
    ConnectionRejected {
        status: ConnectionStatus,
        message: String,
    },

    #[error(
        "Connection handshake failed: {0}. This client requires kRPC \
         v0.8.0 or later"
    )]
    Handshake(String),

    #[error(
        "Server protocol version {0} is not supported; this client \
         requires protocol version 2 (kRPC v0.8.0 or later)"
    )]
    UnsupportedProtocolVersion(u32),

    #[error("Connection closed")]
    ConnectionClosed,

    #[error("The server ended the connection ({reason:?}): {message}")]
    Disconnected {
        reason: DisconnectReason,
        message: String,
    },

    #[error("Connection lost: {0}")]
    ConnectionLost(String),

    #[error("{service}.{name}: {description}")]
    Server {
        service: String,
        name: String,
        description: String,
    },

    #[error("Stream removed")]
    StreamRemoved,

    /// `Client` errors capture runtime errors from within
    /// the client.
    #[error("Unexpected client error")]
    Client,

    /// `Encoding` errors arise from failures to encode
    /// messages for transmission to the server.
    #[error("Encoding error: {0}")]
    Encoding(String),

    /// `ProtobufError` indicates an error parsing server
    /// messages.
    #[error(transparent)]
    ProtobufError(#[from] protobuf::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    MalformedMessage,
    Timeout,
    WrongProtocolVersion,
    Denied,
    Unknown(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    Closed,
    ServerStopped,
    Removed,
    MalformedMessage,
    ProtocolError,
    Timeout,
    Unknown(i32),
}

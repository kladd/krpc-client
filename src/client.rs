use std::{
    collections::HashMap,
    ops::ControlFlow,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use protobuf::Message as _;

use crate::{
    error::{ConnectionStatus, DisconnectReason, RpcError},
    schema::{
        self, connection_response::Status, disconnect::Reason,
        message::Content, ConnectionResponse, DecodeUntagged,
    },
    stream::StreamWrangler,
};

const PROTOCOL_VERSION: u32 = 2;

/// The base kRPC client type.
///
/// ## Connecting to the kRPC server
///
/// Call [`new`][new] to establish a connection with the
/// kRPC server.
///
/// ```
/// use krpc_client::Client;
/// let client = Client::new("Test KRPC", "127.0.0.1", 50000);
/// ```
///
/// ## Using RPC services
///
/// Pass or clone the client instance returned by
/// [`Client::new`][new] to any RPC service in
/// [`krpc_client::services::*`][services].
///
/// ```
/// use krpc_client::{services::space_center::SpaceCenter, Client};
/// let space_center = SpaceCenter::new(client);
/// // Then call procedures with the created service.
/// println!("Hello, {}!", space_center.get_active_vessel()?.get_name()?);
/// ```
///
/// [new]: Client::new
/// [services]: crate::services
pub struct Client {
    shared: Arc<Shared>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(not(feature = "tokio"))]
type ResponseSender = std::sync::mpsc::Sender<schema::Response>;
#[cfg(not(feature = "tokio"))]
type ResponseReceiver = std::sync::mpsc::Receiver<schema::Response>;
#[cfg(feature = "tokio")]
type ResponseSender = tokio::sync::oneshot::Sender<schema::Response>;
#[cfg(feature = "tokio")]
type ResponseReceiver = tokio::sync::oneshot::Receiver<schema::Response>;

#[cfg(not(feature = "tokio"))]
type Writer = Mutex<std::net::TcpStream>;
// The frames to write, in order. An empty frame closes the
// connection.
#[cfg(feature = "tokio")]
type Writer = tokio::sync::mpsc::UnboundedSender<Vec<u8>>;

struct Slot {
    sender: ResponseSender,
    adds_stream: bool,
}

#[derive(Clone)]
enum Closed {
    ByClient,
    ByServer,
    Disconnected {
        reason: DisconnectReason,
        message: String,
    },
    Lost(String),
}

impl Closed {
    fn error(&self) -> RpcError {
        match self {
            Closed::ByClient | Closed::ByServer => RpcError::ConnectionClosed,
            Closed::Disconnected { reason, message } => {
                RpcError::Disconnected {
                    reason: *reason,
                    message: message.clone(),
                }
            }
            Closed::Lost(message) => RpcError::ConnectionLost(message.clone()),
        }
    }
}

struct State {
    next_id: u64,
    pending: HashMap<u64, Slot>,
    closed: Option<Closed>,
}

struct Shared {
    state: Mutex<State>,
    streams: StreamWrangler,
    writer: Writer,
}

impl Shared {
    fn new(writer: Writer) -> Self {
        Self {
            state: Mutex::new(State {
                next_id: 1,
                pending: HashMap::new(),
                closed: None,
            }),
            streams: StreamWrangler::default(),
            writer,
        }
    }

    fn expect_response(
        &self,
        adds_stream: bool,
    ) -> Result<(u64, ResponseReceiver), RpcError> {
        #[cfg(not(feature = "tokio"))]
        let (sender, receiver) = std::sync::mpsc::channel();
        #[cfg(feature = "tokio")]
        let (sender, receiver) = tokio::sync::oneshot::channel();

        let mut state = lock(&self.state);
        if let Some(closed) = &state.closed {
            return Err(closed.error());
        }
        let id = state.next_id;
        state.next_id += 1;
        state.pending.insert(
            id,
            Slot {
                sender,
                adds_stream,
            },
        );
        Ok((id, receiver))
    }

    fn abandon(&self, id: u64) {
        lock(&self.state).pending.remove(&id);
    }

    fn closed_error(&self) -> RpcError {
        match &lock(&self.state).closed {
            Some(closed) => closed.error(),
            None => RpcError::ConnectionClosed,
        }
    }

    fn close(&self, cause: Closed) {
        {
            let mut state = lock(&self.state);
            if state.closed.is_none() {
                state.closed = Some(cause);
            }
            state.pending.clear();
        }
        self.streams.close();
    }

    fn fail(&self, reason: Reason, message: String) {
        let closed = lock(&self.state).closed.is_some();
        self.close(Closed::Lost(message.clone()));
        if !closed {
            self.send_disconnect(reason, message);
        }
    }

    fn handle(&self, message: schema::Message) -> ControlFlow<()> {
        match message.content {
            Some(Content::Response(response)) => self.handle_response(response),
            Some(Content::StreamUpdate(update)) => {
                self.streams.update(update.results);
                ControlFlow::Continue(())
            }
            Some(Content::Disconnect(disconnect)) => {
                self.close(Closed::Disconnected {
                    reason: disconnect_reason(&disconnect),
                    message: disconnect.message,
                });
                ControlFlow::Break(())
            }
            _ => {
                self.fail(
                    Reason::PROTOCOL_ERROR,
                    "Unexpected message from the server".into(),
                );
                ControlFlow::Break(())
            }
        }
    }

    fn handle_response(&self, response: schema::Response) -> ControlFlow<()> {
        let slot = {
            let mut state = lock(&self.state);
            match state.pending.remove(&response.id) {
                Some(slot) => slot,
                None if state.closed.is_some() => {
                    return ControlFlow::Continue(())
                }
                None => {
                    drop(state);
                    self.fail(
                        Reason::PROTOCOL_ERROR,
                        format!(
                            "Response with an unknown id {} from the server",
                            response.id
                        ),
                    );
                    return ControlFlow::Break(());
                }
            }
        };
        // Registered before the next message is read, which
        // the stream's first update follows
        if slot.adds_stream {
            if let Some(id) = added_stream_id(&response) {
                self.streams.register(id);
            }
        }
        slot.sender.send(response).ok();
        ControlFlow::Continue(())
    }
}

fn added_stream_id(response: &schema::Response) -> Option<u64> {
    if response.error.is_some() {
        return None;
    }
    let result = response.results.first()?;
    if result.error.is_some() || result.is_null {
        return None;
    }
    protobuf::CodedInputStream::from_bytes(&result.value)
        .read_uint64()
        .ok()
}

fn disconnect_reason(disconnect: &schema::Disconnect) -> DisconnectReason {
    match disconnect.reason.enum_value() {
        Ok(Reason::CLOSED) => DisconnectReason::Closed,
        Ok(Reason::SERVER_STOPPED) => DisconnectReason::ServerStopped,
        Ok(Reason::REMOVED) => DisconnectReason::Removed,
        Ok(Reason::MALFORMED_MESSAGE) => DisconnectReason::MalformedMessage,
        Ok(Reason::PROTOCOL_ERROR) => DisconnectReason::ProtocolError,
        Ok(Reason::TIMEOUT) => DisconnectReason::Timeout,
        Err(code) => DisconnectReason::Unknown(code),
    }
}

fn message(content: Content) -> schema::Message {
    schema::Message {
        content: Some(content),
        ..Default::default()
    }
}

fn frame(content: Content) -> Result<Vec<u8>, RpcError> {
    message(content)
        .write_length_delimited_to_bytes()
        .map_err(Into::into)
}

fn connection_request(name: &str) -> Result<Vec<u8>, RpcError> {
    frame(Content::ConnectionRequest(schema::ConnectionRequest {
        client_name: name.into(),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    }))
}

fn disconnect(reason: Reason, text: String) -> Option<Vec<u8>> {
    frame(Content::Disconnect(schema::Disconnect {
        reason: reason.into(),
        message: text,
        ..Default::default()
    }))
    .ok()
}

fn check_handshake(data: Option<Vec<u8>>) -> Result<(), RpcError> {
    let data = data.ok_or_else(|| {
        RpcError::Handshake("the server closed the connection".into())
    })?;
    let reply = schema::Message::parse_from_bytes(&data).map_err(|e| {
        RpcError::Handshake(format!("the server's reply did not parse: {e}"))
    })?;
    match reply.content {
        Some(Content::ConnectionResponse(response)) => {
            check_connection_response(&response)
        }
        _ => Err(RpcError::Handshake(
            "the server's reply was not a connection response".into(),
        )),
    }
}

fn check_connection_response(
    response: &ConnectionResponse,
) -> Result<(), RpcError> {
    let status = match response.status.enum_value() {
        Ok(Status::OK) => None,
        Ok(Status::MALFORMED_MESSAGE) => {
            Some(ConnectionStatus::MalformedMessage)
        }
        Ok(Status::TIMEOUT) => Some(ConnectionStatus::Timeout),
        Ok(Status::WRONG_PROTOCOL_VERSION) => {
            Some(ConnectionStatus::WrongProtocolVersion)
        }
        Ok(Status::DENIED) => Some(ConnectionStatus::Denied),
        Err(code) => Some(ConnectionStatus::Unknown(code)),
    };
    if let Some(status) = status {
        return Err(RpcError::ConnectionRejected {
            status,
            message: response.message.clone(),
        });
    }

    if response.protocol_version != PROTOCOL_VERSION {
        return Err(RpcError::UnsupportedProtocolVersion(
            response.protocol_version,
        ));
    }

    Ok(())
}

#[derive(Default)]
struct SizePrefix {
    size: u64,
    shift: u32,
}

impl SizePrefix {
    fn push(&mut self, byte: u8) -> std::io::Result<Option<usize>> {
        let malformed = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed message size",
            )
        };
        if self.shift >= 64 {
            return Err(malformed());
        }
        self.size |= u64::from(byte & 0x7f) << self.shift;
        self.shift += 7;
        if byte & 0x80 != 0 {
            return Ok(None);
        }
        usize::try_from(self.size)
            .map(Some)
            .map_err(|_| malformed())
    }
}

impl Client {
    pub(crate) fn proc_call(
        service: &str,
        procedure: &str,
        args: Vec<schema::Argument>,
    ) -> schema::ProcedureCall {
        schema::ProcedureCall {
            service: service.into(),
            procedure: procedure.into(),
            arguments: args,
            ..Default::default()
        }
    }

    pub(crate) fn streams(&self) -> &StreamWrangler {
        &self.shared.streams
    }

    pub(crate) fn read_stream<T: DecodeUntagged>(
        self: &Arc<Self>,
        id: u64,
    ) -> Result<T, RpcError> {
        self.shared.streams.get(self.clone(), id)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let closed = lock(&self.shared.state).closed.is_some();
        self.shared.close(Closed::ByClient);
        if !closed {
            self.shared.send_disconnect(Reason::CLOSED, String::new());
        }
    }
}

#[cfg(not(feature = "tokio"))]
mod blocking {
    use std::{
        io::{BufReader, ErrorKind, Read, Write},
        net::{Shutdown, TcpStream},
        thread,
    };

    use super::*;

    impl Client {
        /// Constructs a new `Client`.
        ///
        /// # Examples
        ///
        /// ```
        /// use krpc_client::Client;
        /// let client = Client::new("Test KRPC", "127.0.0.1", 50000);
        /// ```
        pub fn new(
            name: &str,
            ip_addr: &str,
            port: u16,
        ) -> Result<Arc<Self>, RpcError> {
            let mut stream = TcpStream::connect(format!("{ip_addr}:{port}"))
                .map_err(RpcError::Connection)?;
            stream.set_nodelay(true).ok();
            let mut reader = BufReader::new(stream.try_clone()?);

            stream.write_all(&connection_request(name)?)?;
            check_handshake(read_frame(&mut reader)?)?;

            let shared = Arc::new(Shared::new(Mutex::new(stream)));

            let bg_shared = shared.clone();
            thread::Builder::new()
                .name("krpc-reader".into())
                .spawn(move || read_messages(reader, &bg_shared))?;

            Ok(Arc::new(Self { shared }))
        }

        pub(crate) fn call(
            &self,
            request: schema::Request,
        ) -> Result<schema::Response, RpcError> {
            self.send(request, false)
        }

        pub(crate) fn call_adding_stream(
            &self,
            request: schema::Request,
        ) -> Result<schema::Response, RpcError> {
            self.send(request, true)
        }

        fn send(
            &self,
            mut request: schema::Request,
            adds_stream: bool,
        ) -> Result<schema::Response, RpcError> {
            let shared = &self.shared;
            let (id, receiver) = shared.expect_response(adds_stream)?;
            request.id = id;
            let data = frame(Content::Request(request))
                .inspect_err(|_| shared.abandon(id))?;
            if let Err(e) = lock(&shared.writer).write_all(&data) {
                shared.close(Closed::Lost(e.to_string()));
                return Err(shared.closed_error());
            }
            receiver.recv().map_err(|_| shared.closed_error())
        }
    }

    impl Shared {
        pub(super) fn send_disconnect(&self, reason: Reason, text: String) {
            let Ok(mut writer) = self.writer.try_lock() else {
                return;
            };
            if let Some(data) = disconnect(reason, text) {
                writer.write_all(&data).ok();
            }
            writer.shutdown(Shutdown::Write).ok();
        }
    }

    fn read_frame(reader: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
        let mut prefix = SizePrefix::default();
        let mut byte = [0u8];
        let mut started = false;
        let size = loop {
            match reader.read(&mut byte) {
                Ok(0) if !started => return Ok(None),
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            started = true;
            if let Some(size) = prefix.push(byte[0])? {
                break size;
            }
        };
        let mut data = vec![0; size];
        reader.read_exact(&mut data)?;
        Ok(Some(data))
    }

    fn read_messages(mut reader: BufReader<TcpStream>, shared: &Shared) {
        loop {
            let data = match read_frame(&mut reader) {
                Ok(Some(data)) => data,
                Ok(None) => break shared.close(Closed::ByServer),
                Err(e) => break shared.close(Closed::Lost(e.to_string())),
            };
            match schema::Message::parse_from_bytes(&data) {
                Ok(message) => {
                    if shared.handle(message).is_break() {
                        break;
                    }
                }
                Err(e) => {
                    break shared.fail(
                        Reason::MALFORMED_MESSAGE,
                        format!(
                            "Failed to parse a message from the server: {e}"
                        ),
                    )
                }
            }
        }
    }
}

#[cfg(feature = "tokio")]
mod nonblocking {
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{
            tcp::{OwnedReadHalf, OwnedWriteHalf},
            TcpStream,
        },
        sync::mpsc::{self, UnboundedReceiver},
    };

    use super::*;

    impl Client {
        /// Constructs a new `Client`.
        ///
        /// # Examples
        ///
        /// ```
        /// use krpc_client::Client;
        /// let client = Client::new("Test KRPC", "127.0.0.1", 50000).await;
        /// ```
        pub async fn new(
            name: &str,
            ip_addr: &str,
            port: u16,
        ) -> Result<Arc<Self>, RpcError> {
            let stream = TcpStream::connect(format!("{ip_addr}:{port}"))
                .await
                .map_err(RpcError::Connection)?;
            stream.set_nodelay(true).ok();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);

            writer.write_all(&connection_request(name)?).await?;
            check_handshake(read_frame(&mut reader).await?)?;

            let (sender, receiver) = mpsc::unbounded_channel();
            let shared = Arc::new(Shared::new(sender));

            tokio::spawn(write_frames(writer, receiver));
            let bg_shared = shared.clone();
            tokio::spawn(async move {
                read_messages(reader, &bg_shared).await;
                bg_shared.writer.send(Vec::new()).ok();
            });

            Ok(Arc::new(Self { shared }))
        }

        pub(crate) async fn call(
            &self,
            request: schema::Request,
        ) -> Result<schema::Response, RpcError> {
            self.send(request, false).await
        }

        pub(crate) async fn call_adding_stream(
            &self,
            request: schema::Request,
        ) -> Result<schema::Response, RpcError> {
            self.send(request, true).await
        }

        async fn send(
            &self,
            mut request: schema::Request,
            adds_stream: bool,
        ) -> Result<schema::Response, RpcError> {
            let shared = &self.shared;
            let (id, receiver) = shared.expect_response(adds_stream)?;
            request.id = id;
            let data = frame(Content::Request(request))
                .inspect_err(|_| shared.abandon(id))?;
            if shared.writer.send(data).is_err() {
                shared.abandon(id);
                return Err(shared.closed_error());
            }
            receiver.await.map_err(|_| shared.closed_error())
        }
    }

    impl Shared {
        pub(super) fn send_disconnect(&self, reason: Reason, text: String) {
            if let Some(data) = disconnect(reason, text) {
                self.writer.send(data).ok();
            }
            self.writer.send(Vec::new()).ok();
        }
    }

    async fn write_frames(
        mut writer: OwnedWriteHalf,
        mut frames: UnboundedReceiver<Vec<u8>>,
    ) {
        while let Some(data) = frames.recv().await {
            if data.is_empty() || writer.write_all(&data).await.is_err() {
                break;
            }
        }
        writer.shutdown().await.ok();
    }

    async fn read_frame(
        reader: &mut (impl AsyncRead + Unpin),
    ) -> std::io::Result<Option<Vec<u8>>> {
        let mut prefix = SizePrefix::default();
        let mut byte = [0u8];
        let mut started = false;
        let size = loop {
            match reader.read(&mut byte).await? {
                0 if !started => return Ok(None),
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                _ => {}
            }
            started = true;
            if let Some(size) = prefix.push(byte[0])? {
                break size;
            }
        };
        let mut data = vec![0; size];
        reader.read_exact(&mut data).await?;
        Ok(Some(data))
    }

    async fn read_messages(
        mut reader: BufReader<OwnedReadHalf>,
        shared: &Shared,
    ) {
        loop {
            let data = match read_frame(&mut reader).await {
                Ok(Some(data)) => data,
                Ok(None) => break shared.close(Closed::ByServer),
                Err(e) => break shared.close(Closed::Lost(e.to_string())),
            };
            match schema::Message::parse_from_bytes(&data) {
                Ok(message) => {
                    if shared.handle(message).is_break() {
                        break;
                    }
                }
                Err(e) => {
                    break shared.fail(
                        Reason::MALFORMED_MESSAGE,
                        format!(
                            "Failed to parse a message from the server: {e}"
                        ),
                    )
                }
            }
        }
    }
}

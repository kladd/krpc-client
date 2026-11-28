use std::{
    collections::HashMap,
    marker::PhantomData,
    sync::{Arc, Mutex},
};
#[cfg(not(feature = "tokio"))]
use std::{sync::Condvar, time::Duration};

#[cfg(feature = "tokio")]
use tokio::sync::Notify;

use crate::{
    client::{lock, Client},
    error::RpcError,
    schema::{DecodeUntagged, ProcedureCall, ProcedureResult, StreamResult},
    services::krpc::KRPC,
    RpcType,
};

/// A streaming procedure call.
///
/// `Stream<T>` is created by calling any procedure with the
/// `_stream()` suffix. This will start the stream
/// automatically.
///
/// This type provides access to the procedure's
/// results of type `T` via [`get`][get]. Results are pushed
/// by the server at the rate selected by
/// [`set_rate`][set_rate]. And consumers may block until a
/// stream's value has changed with [`wait`][wait].
///
/// The stream will attempt to remove itself when dropped.
/// Otherwise, the server will remove remaining streams when
/// the client disconnects.
///
/// [wait]: Stream::wait
/// [set_rate]: Stream::set_rate
/// [get]: Stream::get
pub struct Stream<T: RpcType + Send> {
    pub(crate) id: u64,
    krpc: KRPC,
    client: Arc<Client>,
    phantom: PhantomData<T>,
}

#[derive(Default)]
struct Entry {
    result: Option<ProcedureResult>,
    updates: u64,
}

#[derive(Default)]
struct Streams {
    entries: HashMap<u64, Entry>,
    closed: bool,
}

impl Streams {
    fn newer(&self, id: u64, seen: u64) -> Option<Result<u64, RpcError>> {
        match self.entries.get(&id) {
            None => Some(Err(RpcError::StreamRemoved)),
            Some(entry) if entry.updates > seen => Some(Ok(entry.updates)),
            Some(_) if self.closed => Some(Err(RpcError::ConnectionClosed)),
            Some(_) => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct StreamWrangler {
    streams: Mutex<Streams>,
    #[cfg(not(feature = "tokio"))]
    changed: Condvar,
    #[cfg(feature = "tokio")]
    changed: Notify,
}

impl StreamWrangler {
    fn notify(&self) {
        #[cfg(not(feature = "tokio"))]
        self.changed.notify_all();
        #[cfg(feature = "tokio")]
        self.changed.notify_waiters();
    }

    pub fn register(&self, id: u64) {
        lock(&self.streams).entries.insert(id, Entry::default());
    }

    pub fn update(&self, results: Vec<StreamResult>) {
        {
            let mut streams = lock(&self.streams);
            for result in results {
                let Some(entry) = streams.entries.get_mut(&result.id) else {
                    continue;
                };
                if let Some(result) = result.result.into_option() {
                    entry.result = Some(result);
                    entry.updates += 1;
                }
            }
        }
        self.notify();
    }

    pub fn remove(&self, id: u64) {
        lock(&self.streams).entries.remove(&id);
        self.notify();
    }

    pub fn close(&self) {
        lock(&self.streams).closed = true;
        self.notify();
    }

    pub fn updates(&self, id: u64) -> Result<u64, RpcError> {
        lock(&self.streams)
            .entries
            .get(&id)
            .map(|entry| entry.updates)
            .ok_or(RpcError::StreamRemoved)
    }

    pub fn get<T: DecodeUntagged>(
        &self,
        client: Arc<Client>,
        id: u64,
    ) -> Result<T, RpcError> {
        let result = lock(&self.streams)
            .entries
            .get(&id)
            .ok_or(RpcError::StreamRemoved)?
            .result
            .clone()
            .ok_or(RpcError::Client)?;
        result.decode(client)
    }

    #[cfg(not(feature = "tokio"))]
    pub fn wait(
        &self,
        id: u64,
        seen: u64,
        timeout: Option<Duration>,
    ) -> Result<Option<u64>, RpcError> {
        let deadline =
            timeout.map(|timeout| std::time::Instant::now() + timeout);
        let mut streams = lock(&self.streams);
        loop {
            if let Some(updates) = streams.newer(id, seen) {
                return updates.map(Some);
            }
            streams = match deadline {
                None => self
                    .changed
                    .wait(streams)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Some(deadline) => {
                    let remaining = deadline
                        .saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Ok(None);
                    }
                    self.changed
                        .wait_timeout(streams, remaining)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    #[cfg(feature = "tokio")]
    pub async fn wait(&self, id: u64, seen: u64) -> Result<u64, RpcError> {
        loop {
            // Enabled before the check, so a change between
            // the check and the await still wakes this task
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(updates) = lock(&self.streams).newer(id, seen) {
                return updates;
            }
            changed.await;
        }
    }
}

impl<T: RpcType + Send> Stream<T> {
    #[cfg(not(feature = "tokio"))]
    pub(crate) fn new(
        client: Arc<Client>,
        call: ProcedureCall,
    ) -> Result<Self, RpcError> {
        let krpc = KRPC::new(client.clone());
        let id = krpc.add_stream(call)?;
        let stream = Self {
            id,
            krpc,
            client,
            phantom: PhantomData,
        };
        stream.client.streams().wait(id, 0, None)?;
        Ok(stream)
    }

    #[cfg(feature = "tokio")]
    pub(crate) async fn new(
        client: Arc<Client>,
        call: ProcedureCall,
    ) -> Result<Self, RpcError> {
        let krpc = KRPC::new(client.clone());
        let id = krpc.add_stream(call).await?;
        let stream = Self {
            id,
            krpc,
            client,
            phantom: PhantomData,
        };
        stream.client.streams().wait(id, 0).await?;
        Ok(stream)
    }

    /// Set the update rate for this streaming procedure.
    #[cfg(not(feature = "tokio"))]
    pub fn set_rate(&self, hz: f32) -> Result<(), RpcError> {
        self.krpc.set_stream_rate(self.id, hz)
    }

    /// Set the update rate for this streaming procedure.
    #[cfg(feature = "tokio")]
    pub async fn set_rate(&self, hz: f32) -> Result<(), RpcError> {
        self.krpc.set_stream_rate(self.id, hz).await
    }

    /// Retrieve the current result received for this
    /// procedure. This value is not guaranteed to have
    /// changed since the last call to [`get`][get]. Use
    /// [`wait`][wait] to block until the value has changed.
    ///
    /// [wait]: Stream::wait
    /// [get]: Stream::get
    #[cfg(not(feature = "tokio"))]
    pub fn get(&self) -> Result<T, RpcError> {
        self.client.read_stream(self.id)
    }

    /// Retrieve the current result received for this
    /// procedure. This value is not guaranteed to have
    /// changed since the last call to [`get`][get]. Use
    /// [`wait`][wait] to block until the value has changed.
    ///
    /// [wait]: Stream::wait
    /// [get]: Stream::get
    #[cfg(feature = "tokio")]
    pub async fn get(&self) -> Result<T, RpcError> {
        self.client.read_stream(self.id)
    }

    /// Block the current thread of execution until this
    /// stream receives an update from the server.
    #[cfg(not(feature = "tokio"))]
    pub fn wait(&self) {
        let streams = self.client.streams();
        if let Ok(seen) = streams.updates(self.id) {
            streams.wait(self.id, seen, None).ok();
        }
    }

    /// Block the current thread of execution until this
    /// stream receives an update from the server or the
    /// timeout is reached.
    #[cfg(not(feature = "tokio"))]
    pub fn wait_timeout(&self, dur: Duration) {
        let streams = self.client.streams();
        if let Ok(seen) = streams.updates(self.id) {
            streams.wait(self.id, seen, Some(dur)).ok();
        }
    }

    /// Block the current thread of execution until this
    /// stream receives an update from the server.
    #[cfg(feature = "tokio")]
    pub async fn wait(&self) {
        let streams = self.client.streams();
        if let Ok(seen) = streams.updates(self.id) {
            streams.wait(self.id, seen).await.ok();
        }
    }
}

impl<T: RpcType + Send> Drop for Stream<T> {
    // Try to remove the stream if it's dropped, but don't
    // panic if unable.
    #[cfg(not(feature = "tokio"))]
    fn drop(&mut self) {
        self.client.streams().remove(self.id);
        self.krpc.remove_stream(self.id).ok();
    }

    #[cfg(feature = "tokio")]
    fn drop(&mut self) {
        self.client.streams().remove(self.id);
        let krpc = self.krpc.clone();
        let id = self.id;
        tokio::task::spawn(async move {
            krpc.remove_stream(id).await.ok();
        });
    }
}

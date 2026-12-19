//! The [`DataSource`] abstraction: something that answers protocol
//! [`Request`]s and pushes [`Event`]s. Implemented by [`crate::DaemonSource`]
//! (a real `mlcd` over `mlc-client`) and [`crate::MockSource`] (in memory).
//!
//! Futures returned by [`DataSource::call`] are executor agnostic: they can be
//! awaited from the GPUI foreground executor, a Tokio runtime or
//! `futures::executor::block_on`.

use futures::channel::mpsc;
use mlc_protocol::{BuildInfo, Event, Request, Response};
use parking_lot::Mutex;

/// Boxed `Send + 'static` future.
pub type BoxFuture<T> = futures::future::BoxFuture<'static, T>;

/// Connection status of a data source, shown in the UI.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ConnectionState {
    /// Initial state / first connection attempt in progress (may be auto-starting `mlcd`).
    #[default]
    Connecting,
    /// Connected and subscribed to all events.
    Connected,
    /// Lost (or could not establish) the connection; the source keeps retrying.
    Disconnected { error: String },
}

impl ConnectionState {
    pub fn is_connected(&self) -> bool { matches!(self, ConnectionState::Connected) }
}

/// Item delivered on the [`DataSource::events`] channel.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum SourceEvent {
    /// The connection state changed. Every new receiver first gets the current state.
    /// A transition to `Connected` means "(re)subscribed: refetch everything".
    Connection(ConnectionState),
    /// A protocol event pushed by the daemon / mock.
    Event(Event),
}

/// A source of protocol data for the UI.
pub trait DataSource: Send + Sync + 'static {
    /// Send a request. Errors are human readable strings.
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>>;
    /// New receiver of source events. Each call creates an independent
    /// subscriber; the first item is always the current [`ConnectionState`].
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent>;
    /// Current connection state.
    fn connection_state(&self) -> ConnectionState;
    /// Short label ("daemon" / "mock") for the UI.
    fn name(&self) -> &'static str;
    /// The identity the connected daemon reported in its handshake (`None`: not connected, or a daemon that
    /// predates `BuildInfo`). The store reads it on every transition into `Connected`.
    fn daemon_build(&self) -> Option<BuildInfo> { None }
}

/// Fan-out helper for event subscribers (closed receivers are pruned).
#[derive(Default)]
pub(crate) struct Subscribers {
    senders: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
}

impl Subscribers {
    pub(crate) fn subscribe(&self, initial: ConnectionState) -> mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(initial));
        self.senders.lock().push(tx);
        rx
    }

    pub(crate) fn send(&self, ev: SourceEvent) {
        let mut senders = self.senders.lock();
        senders.retain(|tx| tx.unbounded_send(ev.clone()).is_ok());
    }

    pub(crate) fn event(&self, ev: Event) { self.send(SourceEvent::Event(ev)); }
}

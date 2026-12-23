//! The session's thread. Not written yet.
use tokio::sync::{mpsc, watch};

use crate::{Command, Frame, State};

pub(crate) fn spawn(_commands: mpsc::UnboundedReceiver<Command>, _state: watch::Sender<State>, _frames: watch::Sender<Option<Frame>>) {}

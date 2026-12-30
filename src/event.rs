//! Events delivered to the server's central event loop.

use std::os::unix::net::UnixStream;

use crate::protocol::Frame;

pub type PaneId = u64;
pub type ClientId = u64;

pub enum Event {
    NewConnection(UnixStream),
    ClientFrame { client_id: ClientId, frame: Frame },
    ClientDisconnected { client_id: ClientId },
    PtyOutput { pane_id: PaneId, data: Vec<u8> },
    PtyClosed { pane_id: PaneId },
    ChildExited { pane_id: PaneId },
}

//! A connection in memory, for what a test must decide and an operating system would: after how
//! many bytes a write stalls, and that the provider always has something more to say.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{ready, Context, Poll};

use tokio::io::{duplex, AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::task::coop;

/// What a provider that never stops talking says whenever it has nothing else to say.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Chatter {
    /// The next message is always there, however many the client has read.
    Text,
    /// The same, with the revisions of Scribe v3 Live.
    Revision,
    /// The next ping is there as soon as the client has sent anything since the last one.
    Ping,
}

const TEXT: &[u8] = b"\x81\x20{\"message_type\":\"fixture_noise\"}";
const REVISION: &[u8] = b"\x81\x30{\"message_type\":\"partial_transcript\",\"text\":\"y\"}";
const PING: &[u8] = b"\x89\x00";

#[derive(Default)]
struct State {
    stalled: AtomicBool,
    refuses: AtomicBool,
    chatter: OnceLock<Chatter>,
}

/// What the test sees and decides while the session holds the client's end.
pub(crate) struct Wire(Arc<State>);

pub(crate) struct ClientEnd {
    pipe: DuplexStream,
    state: Arc<State>,
    /// The part of the last chatter that the client has not read yet.
    unread: &'static [u8],
    may_ping: bool,
    /// Whether the last read may have left the rest of a frame in the pipe.
    inside_frame: bool,
}

/// Each direction holds `room` bytes. A write that finds no room waits.
pub(crate) fn wire(room: usize) -> (Wire, ClientEnd, DuplexStream) {
    let (pipe, server) = duplex(room);
    let state = Arc::<State>::default();
    let client = ClientEnd {
        pipe,
        state: Arc::clone(&state),
        unread: &[],
        may_ping: true,
        inside_frame: false,
    };
    (Wire(state), client, server)
}

impl Wire {
    /// Whether the client's last write is waiting because the pipe is full.
    pub(crate) fn is_stalled(&self) -> bool {
        self.0.stalled.load(Ordering::Relaxed)
    }

    /// Makes the client's next write wait although there may be room, and wakes it at once. So the
    /// output becomes writable right after the session has found that it is not.
    pub(crate) fn refuse_one_write(&self) {
        self.0.refuses.store(true, Ordering::Relaxed);
    }

    /// Whether the session has dropped its end.
    pub(crate) fn is_closed(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    /// Call it once the connection is open. The client notices with its next read.
    pub(crate) fn never_stop(&self, chatter: Chatter) {
        assert!(self.0.chatter.set(chatter).is_ok());
    }
}

impl AsyncRead for ClientEnd {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.unread.is_empty() {
            let read = Pin::new(&mut self.pipe).poll_read(context, buffer);
            if read.is_ready() {
                self.inside_frame = buffer.remaining() == 0;
                return read;
            }
            // The peer writes whole frames, so chatter fits wherever the pipe is empty. A task
            // that has done enough for one turn waits too, perhaps with half a frame in the pipe.
            if self.inside_frame && !coop::has_budget_remaining() {
                return Poll::Pending;
            }
            self.inside_frame = false;
            self.unread = match self.state.chatter.get().copied() {
                Some(chatter @ (Chatter::Text | Chatter::Revision)) => {
                    // Like a Tokio socket this lets other tasks run now and then. Without it a
                    // session that reads until nothing is left would never return.
                    ready!(coop::poll_proceed(context)).made_progress();
                    match chatter {
                        Chatter::Revision => REVISION,
                        _ => TEXT,
                    }
                }
                Some(Chatter::Ping) if std::mem::take(&mut self.may_ping) => PING,
                _ => return Poll::Pending,
            };
        }
        let fits = self.unread.len().min(buffer.remaining());
        let (now, later) = self.unread.split_at(fits);
        buffer.put_slice(now);
        self.unread = later;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ClientEnd {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.state.refuses.swap(false, Ordering::Relaxed) {
            context.waker().wake_by_ref();
            return Poll::Pending;
        }
        let wrote = Pin::new(&mut self.pipe).poll_write(context, bytes);
        // Tokio also makes a task wait that has done enough for one turn. That is no stall.
        let stalled = wrote.is_pending() && coop::has_budget_remaining();
        self.state.stalled.store(stalled, Ordering::Relaxed);
        self.may_ping |= wrote.is_ready();
        wrote
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(context)
    }
}

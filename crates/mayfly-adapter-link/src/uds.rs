//! The Unix-socket transport (plan §3.3, LNK-01): the wire between `mayflyd --role control` and
//! `mayflyd --role data` on one host.
//!
//! **Framing.** Each frame is a four-byte big-endian length and that many bytes, the same
//! encoded frame the in-process wire carries (JSON, ADR 0010); the endpoints above decode it, so
//! bytes that are not a frame are discarded and counted there and the link stays open. A length
//! over [`MAX_FRAME`] closes the wire: nothing after it can be framed again. It is judged before
//! the frame is read, and what is read is held in a buffer that grows with what arrived, never
//! with what a prefix announced. A peer that leaves in the middle of a frame leaves no frame:
//! the part is dropped and the wire reads as closed. Pinned by `tests/uds.rs`
//! (`should_close_the_wire_when_a_prefix_announces_more_than_the_limit`,
//! `should_hand_up_no_frame_when_the_peer_leaves_in_the_middle_of_one`,
//! `should_hand_up_whole_frames_when_the_bytes_arrive_one_at_a_time`).
//!
//! **Bounded.** The kernel's socket buffers are the queue: a sender waits once they are full. The
//! bound is in bytes, not frames.
//!
//! **Secrets.** A launch's frame may carry a JIT config (protocol 1.6). It is written to the
//! socket and nowhere else: no type here shows a byte of a frame, and no error names one. Who may
//! open the socket is its owner's to decide (`mayfly-composition::link_socket`).
//!
//! Pinned by: `tests/uds.rs::should_pass_the_link_contract_when_the_transport_is_a_unix_socket`
//! (every link contract case).

use std::net::Shutdown;
use std::os::fd::AsFd as _;
use std::sync::Arc;

use mayfly_protocol::LinkError;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::Mutex;

use crate::wire::{Wire, WireRx, WireTx};

/// The longest frame, in bytes, the prefix not counted. The largest frame there is, an inventory,
/// takes a few hundred bytes per VM and image, so this is orders of magnitude above a host's; it
/// bounds what a broken peer can make this end hold.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;

/// The length prefix's bytes.
const PREFIX: usize = 4;

/// Bytes read from the socket at once.
const CHUNK: usize = 16 * 1024;

/// Reads of a close before it shuts the direction, so a peer that keeps writing cannot hold it.
const CLOSE_READS: usize = 64;

/// One end of a connected Unix socket.
pub struct UdsWire(UnixStream);

impl UdsWire {
    /// The wire over a connected `stream`, whose peer the caller has checked.
    #[must_use]
    pub const fn new(stream: UnixStream) -> Self {
        Self(stream)
    }
}

impl Wire for UdsWire {
    type Tx = UdsTx;
    type Rx = UdsRx;

    fn split(self) -> (UdsTx, UdsRx) {
        let (read, write) = self.0.into_split();
        (
            UdsTx(Arc::new(Mutex::new(Writer {
                half: write,
                pending: Vec::new(),
                written: 0,
            }))),
            UdsRx {
                half: read,
                buffer: Vec::new(),
                chunk: vec![0; CHUNK],
                ended: false,
            },
        )
    }
}

/// The writing half and the frame being written, which outlives a send that was cancelled.
struct Writer {
    half: OwnedWriteHalf,
    pending: Vec<u8>,
    written: usize,
}

impl Writer {
    /// Writes what is left of the pending frame.
    async fn flush(&mut self) -> Result<(), LinkError> {
        while let Some(rest) = self.pending.get(self.written..).filter(|r| !r.is_empty()) {
            match self.half.write(rest).await {
                Ok(0) | Err(_) => return Err(LinkError::Closed),
                Ok(n) => self.written += n,
            }
        }
        self.pending = Vec::new();
        self.written = 0;
        Ok(())
    }
}

/// The sending half of a [`UdsWire`]; the socket's write side is shut when the last clone is
/// dropped.
///
/// A send cancelled in the middle of a frame leaves the rest to the next send, which writes it
/// first, so frames never interleave. Pinned by
/// `tests/uds.rs::should_keep_the_frames_whole_when_a_send_is_cancelled_half_way`.
#[derive(Clone)]
pub struct UdsTx(Arc<Mutex<Writer>>);

impl WireTx for UdsTx {
    /// Pinned by `tests/uds.rs::should_refuse_a_frame_when_it_is_longer_than_the_limit`: such a
    /// frame is refused as [`LinkError::Transport`], nothing of it is written and the wire stays
    /// open.
    async fn send(&self, frame: Vec<u8>) -> Result<(), LinkError> {
        let length = u32::try_from(frame.len())
            .ok()
            .filter(|_| frame.len() <= MAX_FRAME)
            .ok_or_else(|| LinkError::Transport("a frame is longer than the limit".to_owned()))?;
        let mut writer = self.0.lock().await;
        writer.flush().await?;
        let mut framed = Vec::with_capacity(PREFIX + frame.len());
        framed.extend_from_slice(&length.to_be_bytes());
        framed.extend_from_slice(&frame);
        writer.pending = framed;
        writer.flush().await
    }
}

/// What the bytes read so far start with.
enum Head {
    Frame(Vec<u8>),
    Partial,
    TooLong,
}

/// The first frame of `buffer`, taken out of it.
fn take(buffer: &mut Vec<u8>) -> Head {
    let Some(prefix) = buffer.first_chunk::<PREFIX>() else {
        return Head::Partial;
    };
    let length = match usize::try_from(u32::from_be_bytes(*prefix)) {
        Ok(length) if length <= MAX_FRAME => length,
        _ => return Head::TooLong,
    };
    match buffer.get(PREFIX..PREFIX + length) {
        Some(frame) => {
            let frame = frame.to_vec();
            buffer.drain(..PREFIX + length);
            Head::Frame(frame)
        }
        None => Head::Partial,
    }
}

/// The receiving half of a [`UdsWire`]. Dropping it shuts the socket's read side, so the peer's
/// sends fail from then on.
pub struct UdsRx {
    half: OwnedReadHalf,
    buffer: Vec<u8>,
    chunk: Vec<u8>,
    ended: bool,
}

impl UdsRx {
    /// The socket as the standard library's, for what Tokio's half does not offer (shutting the
    /// read side, a read that does not wait on the reactor). It shares the descriptor's
    /// non-blocking mode.
    fn socket(&self) -> std::io::Result<std::os::unix::net::UnixStream> {
        let fd = self.half.as_ref().as_fd().try_clone_to_owned()?;
        Ok(fd.into())
    }

    fn shut(&self) {
        // a socket the peer already left cannot be shut, and needs no shutting
        let _ = self.socket().and_then(|s| s.shutdown(Shutdown::Read));
    }

    /// Nothing more is read, whatever the peer sends.
    fn end(&mut self) {
        self.ended = true;
        self.buffer = Vec::new();
        self.shut();
    }

    /// Reads what has arrived without waiting, at most `reads` times, and counts its frames.
    fn discard(&mut self, socket: &mut impl std::io::Read, reads: usize) -> usize {
        let mut discarded = 0;
        for _ in 0..reads {
            loop {
                match take(&mut self.buffer) {
                    Head::Frame(_) => discarded += 1,
                    Head::Partial => break,
                    Head::TooLong => return discarded,
                }
            }
            match socket.read(&mut self.chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => self
                    .buffer
                    .extend_from_slice(self.chunk.get(..n).unwrap_or_default()),
            }
        }
        discarded
    }
}

impl WireRx for UdsRx {
    /// Cancel-safe: the bytes read stay in the buffer until a whole frame is handed up.
    async fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.ended {
                return None;
            }
            match take(&mut self.buffer) {
                Head::Frame(frame) => return Some(frame),
                Head::Partial => {}
                Head::TooLong => {
                    self.end();
                    return None;
                }
            }
            match self.half.read(&mut self.chunk).await {
                Ok(0) | Err(_) => {
                    self.end();
                    return None;
                }
                Ok(n) => self
                    .buffer
                    .extend_from_slice(self.chunk.get(..n).unwrap_or_default()),
            }
        }
    }

    /// Counts what had arrived, shuts the direction, then counts what arrived meanwhile. What was
    /// read in part counts as one.
    async fn close(mut self) -> usize {
        let Ok(mut socket) = self.socket() else {
            return 0;
        };
        // before the shutdown too: a system may drop what is queued when the read side is shut
        let before = self.discard(&mut socket, CLOSE_READS);
        self.shut();
        let after = self.discard(&mut socket, usize::MAX);
        before + after + usize::from(!self.buffer.is_empty())
    }
}

impl Drop for UdsRx {
    fn drop(&mut self) {
        self.shut();
    }
}

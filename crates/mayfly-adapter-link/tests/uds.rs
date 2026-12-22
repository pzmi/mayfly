//! The Unix-socket transport (LNK-01): the whole link contract (ver §5, the JIT config cases
//! LK-17 to LK-19 included) over connected socket pairs, then what is this wire's own: how it
//! frames, and what it does with bytes that cannot be framed. The peer of those tests is a plain
//! socket they write bytes to, so the wire is never checked against its own encoder.

use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_link::uds::{MAX_FRAME, UdsRx, UdsTx, UdsWire};
use mayfly_adapter_link::wire::{Wire as _, WireRx as _, WireTx as _};
use mayfly_adapter_link::{
    ControlPlaneLink, DataPlaneLink, DirectiveReceiver, DirectiveSender, Discards,
    ObservationReceiver, ObservationSender,
};
use mayfly_protocol::{LaunchConfigSink, LaunchConfigSource, LinkError, ProtocolVersion};
use mayfly_testkit_shared::link_contract::{
    DiscardCounts, LinkFactory, RawWire, run_link_contract,
};
use mayfly_testkit_shared::poll::within;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// How long one step of a test may take.
const BOUND: Duration = Duration::from_secs(10);

/// The bytes of one frame on this wire, written here by hand.
fn framed(frame: &[u8]) -> Vec<u8> {
    let length = u32::try_from(frame.len()).expect("a short frame");
    [&length.to_be_bytes()[..], frame].concat()
}

/// The raw peer: a socket the test frames by hand.
struct SocketRaw {
    tx: Option<OwnedWriteHalf>,
    rx: OwnedReadHalf,
}

impl RawWire for SocketRaw {
    async fn send(&mut self, frame: Vec<u8>) -> Result<(), LinkError> {
        let tx = self.tx.as_mut().ok_or(LinkError::Closed)?;
        tx.write_all(&framed(&frame))
            .await
            .map_err(|_| LinkError::Closed)
    }

    async fn recv(&mut self) -> Option<Vec<u8>> {
        let length = self.rx.read_u32().await.ok()?;
        let mut frame = vec![0; usize::try_from(length).ok()?];
        self.rx.read_exact(&mut frame).await.ok()?;
        Some(frame)
    }

    async fn finish(&mut self) {
        self.tx = None;
    }
}

const fn counts(d: Discards) -> DiscardCounts {
    DiscardCounts {
        version: d.version,
        malformed: d.malformed,
        unexpected: d.unexpected,
        configs: d.configs,
    }
}

fn wires() -> (UdsWire, UdsWire) {
    let (a, b) = UnixStream::pair().expect("a socket pair");
    (UdsWire::new(a), UdsWire::new(b))
}

fn raw() -> (UdsWire, SocketRaw) {
    let (ours, theirs) = UnixStream::pair().expect("a socket pair");
    let (rx, tx) = theirs.into_split();
    (UdsWire::new(ours), SocketRaw { tx: Some(tx), rx })
}

struct UdsFactory;

impl LinkFactory for UdsFactory {
    type DpLink = DataPlaneLink<UdsWire>;
    type CpLink = ControlPlaneLink<UdsWire>;
    type DpDirectives = DirectiveReceiver<UdsRx>;
    type DpObservations = ObservationSender<UdsTx>;
    type CpDirectives = DirectiveSender<UdsTx>;
    type CpObservations = ObservationReceiver<UdsRx>;
    type Raw = SocketRaw;

    /// The kernel's buffers count bytes, each write at least a few hundred of them whatever its
    /// length: under Linux's default of 208 KiB a direction holds fewer than 300 small frames.
    fn capacity(&self) -> usize {
        2048
    }

    fn paused_clock(&self) -> bool {
        false
    }

    fn waiting_bound(&self) -> Duration {
        Duration::from_millis(500)
    }

    async fn connect(
        &self,
        dp: &[ProtocolVersion],
        cp: &[ProtocolVersion],
    ) -> (Self::DpLink, Self::CpLink) {
        let (a, b) = wires();
        (
            DataPlaneLink::new(a, dp.to_vec()),
            ControlPlaneLink::new(b, cp.to_vec()),
        )
    }

    async fn connect_with_configs(
        &self,
        dp: &[ProtocolVersion],
        cp: &[ProtocolVersion],
        broker: Arc<dyn LaunchConfigSource>,
        store: Arc<dyn LaunchConfigSink>,
    ) -> (Self::DpLink, Self::CpLink) {
        let (dp_link, cp_link) = self.connect(dp, cp).await;
        (
            dp_link.with_launch_configs(store),
            cp_link.with_launch_configs(broker),
        )
    }

    async fn data_plane_facing_raw_with_configs(
        &self,
        dp: &[ProtocolVersion],
        store: Arc<dyn LaunchConfigSink>,
    ) -> (Self::DpLink, SocketRaw) {
        let (link, raw) = self.data_plane_facing_raw(dp).await;
        (link.with_launch_configs(store), raw)
    }

    async fn control_plane_facing_raw_with_configs(
        &self,
        cp: &[ProtocolVersion],
        broker: Arc<dyn LaunchConfigSource>,
    ) -> (Self::CpLink, SocketRaw) {
        let (link, raw) = self.control_plane_facing_raw(cp).await;
        (link.with_launch_configs(broker), raw)
    }

    async fn data_plane_facing_raw(&self, dp: &[ProtocolVersion]) -> (Self::DpLink, SocketRaw) {
        let (ours, theirs) = raw();
        (DataPlaneLink::new(ours, dp.to_vec()), theirs)
    }

    async fn control_plane_facing_raw(&self, cp: &[ProtocolVersion]) -> (Self::CpLink, SocketRaw) {
        let (ours, theirs) = raw();
        (ControlPlaneLink::new(ours, cp.to_vec()), theirs)
    }

    fn data_plane_session(
        &self,
        link: Self::DpLink,
    ) -> Result<(Self::DpDirectives, Self::DpObservations), LinkError> {
        link.split()
    }

    fn control_plane_session(
        &self,
        link: Self::CpLink,
    ) -> Result<(Self::CpDirectives, Self::CpObservations), LinkError> {
        link.split()
    }

    async fn close_data_plane(
        &self,
        directives: Self::DpDirectives,
        observations: Self::DpObservations,
    ) -> usize {
        drop(observations);
        directives.close().await
    }

    async fn close_control_plane(
        &self,
        directives: Self::CpDirectives,
        observations: Self::CpObservations,
    ) -> usize {
        drop(directives);
        observations.close().await
    }

    fn data_plane_discards(&self, link: &Self::DpLink) -> DiscardCounts {
        counts(link.discarded())
    }

    fn data_plane_session_discards(&self, directives: &Self::DpDirectives) -> DiscardCounts {
        counts(directives.discarded())
    }

    fn control_plane_discards(&self, link: &Self::CpLink) -> DiscardCounts {
        counts(link.discarded())
    }

    fn control_plane_session_discards(&self, observations: &Self::CpObservations) -> DiscardCounts {
        counts(observations.discarded())
    }
}

/// Runs `test` on a runtime of its own, bounded.
fn run<T>(test: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(within(BOUND, "the test's steps", test))
        .unwrap_or_else(|late| panic!("{late}"))
}

#[test]
fn should_pass_the_link_contract_when_the_transport_is_a_unix_socket() {
    // given
    let factory = UdsFactory;

    // when
    let run = || run_link_contract(&factory);

    // then
    run();
}

#[test]
fn should_hand_up_whole_frames_when_the_bytes_arrive_one_at_a_time() {
    run(async {
        // given: two frames, the first empty, and a receive cancelled between any two bytes
        let (ours, mut peer) = raw();
        let (_tx, mut rx) = ours.split();
        let bytes = [framed(b""), framed(b"second")].concat();

        // when
        let mut got = Vec::new();
        for byte in bytes {
            let tx = peer.tx.as_mut().expect("open");
            tx.write_all(&[byte]).await.expect("written");
            if let Ok(frame) = within(Duration::from_millis(20), "a frame", rx.recv()).await {
                got.push(frame);
            }
        }
        while got.len() < 2 {
            got.push(rx.recv().await);
        }

        // then
        assert_eq!(got, [Some(Vec::new()), Some(b"second".to_vec())]);
    });
}

#[test]
fn should_hand_up_no_frame_when_the_peer_leaves_in_the_middle_of_one() {
    run(async {
        // given: a whole frame, then one cut short by the peer's end
        let (ours, mut peer) = raw();
        let (_tx, mut rx) = ours.split();
        let mut bytes = framed(b"whole");
        bytes.extend_from_slice(&framed(b"cut short")[..7]);
        let tx = peer.tx.as_mut().expect("open");
        tx.write_all(&bytes).await.expect("written");
        peer.finish().await;

        // when
        let got = [rx.recv().await, rx.recv().await, rx.recv().await];

        // then
        assert_eq!(got, [Some(b"whole".to_vec()), None, None]);
    });
}

#[test]
fn should_close_the_wire_when_a_prefix_announces_more_than_the_limit() {
    run(async {
        // given: a frame of the limit's length is one; a prefix of one byte more, then a frame
        // that would read well
        let (ours, mut peer) = raw();
        let (_tx, mut rx) = ours.split();
        let longest = vec![7; MAX_FRAME];
        let over = u32::try_from(MAX_FRAME + 1).expect("a length");

        // when
        let (sent, first) = tokio::join!(peer.send(longest.clone()), rx.recv());
        sent.expect("the longest frame");
        let tx = peer.tx.as_mut().expect("open");
        tx.write_all(&over.to_be_bytes()).await.expect("a prefix");
        tx.write_all(&framed(b"after")).await.expect("a frame");
        let then = [rx.recv().await, rx.recv().await];
        let later = peer.send(b"more".to_vec()).await;

        // then: nothing more is handed up, and the peer's sends fail
        assert_eq!(first.map(|f| f == longest), Some(true));
        assert_eq!(then, [None, None]);
        assert_eq!(later, Err(LinkError::Closed));
    });
}

#[test]
fn should_refuse_a_frame_when_it_is_longer_than_the_limit() {
    run(async {
        // given
        let (ours, mut peer) = raw();
        let (tx, _rx) = ours.split();

        // when
        let refused = tx.send(vec![7; MAX_FRAME + 1]).await;
        let next = tx.send(b"next".to_vec()).await;

        // then: refused by its length alone, the wire still whole
        assert_eq!(
            refused,
            Err(LinkError::Transport(
                "a frame is longer than the limit".to_owned()
            ))
        );
        assert_eq!(next, Ok(()));
        assert_eq!(peer.recv().await, Some(b"next".to_vec()));
    });
}

#[test]
fn should_keep_the_frames_whole_when_a_send_is_cancelled_half_way() {
    run(async {
        // given: a frame larger than the socket's buffers, whose send waits half written
        let (ours, mut peer) = raw();
        let (tx, _rx) = ours.split();
        let long = vec![7; MAX_FRAME];
        let cut = within(
            Duration::from_millis(200),
            "the send",
            tx.send(long.clone()),
        )
        .await;
        assert!(cut.is_err(), "the send waited for its reader");

        // when: another clone sends while the peer reads
        let other = tx.clone();
        let (sent, first) = tokio::join!(other.send(b"next".to_vec()), peer.recv());
        let second = peer.recv().await;

        // then
        assert_eq!(sent, Ok(()));
        assert_eq!(first.map(|f| f == long), Some(true));
        assert_eq!(second, Some(b"next".to_vec()));
    });
}

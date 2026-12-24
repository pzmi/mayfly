//! The link socket (LNK-01, ADR 0094): who may connect to it, whom a data plane talks to, and
//! what a control plane does with a peer it cannot serve. Real sockets in private tempdirs; the
//! uid checks name a uid that is not this process's, since a test cannot run as another user.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_link::DataPlaneLink;
use mayfly_adapter_link::uds::UdsWire;
use mayfly_adapter_link::wire::{Wire as _, WireRx as _, WireTx as _};
use mayfly_composition::link_socket::{LinkListener, connect};
use mayfly_composition::operator::server::Operators;
use mayfly_control::registration::JitBroker;
use mayfly_domain::{Epoch, HostId};
use mayfly_protocol::{
    HandshakeInitiator as _, HandshakeRefused, HandshakeResponder as _, Hello, LinkError,
    ProtocolVersion, SUPPORTED,
};
use mayfly_testkit_shared::poll::within;

const BOUND: Duration = Duration::from_secs(10);

struct Kit {
    dir: tempfile::TempDir,
}

impl Kit {
    fn new() -> Self {
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|e| panic!("{e}"));
        Self { dir }
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("link.sock")
    }
}

fn run<T>(test: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("{e}"))
        .block_on(within(BOUND, "the test's steps", test))
        .unwrap_or_else(|late| panic!("{late}"))
}

fn another_user() -> Operators {
    Operators::only(rustix::process::geteuid().as_raw().wrapping_add(1))
}

fn host(name: &str) -> HostId {
    HostId::new(name).unwrap_or_else(|e| panic!("{e}"))
}

fn hello(host_id: HostId, boot_id: &str, supported: &[ProtocolVersion]) -> Hello {
    Hello {
        host_id,
        boot_id: boot_id.to_owned(),
        dp_version: "0.1.0".to_owned(),
        supported: supported.to_vec(),
        capabilities: std::collections::BTreeSet::new(),
        epoch_floor: Epoch::new(0),
    }
}

async fn joined(kit: &Kit) -> UdsWire {
    connect(&kit.socket(), Operators::this_user())
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn should_let_a_connection_go_unread_when_its_peer_is_another_user() {
    let kit = Kit::new();
    run(async {
        // given: a control plane that takes another uid's data planes than this process's
        let listener =
            LinkListener::bind_for(&kit.socket(), another_user()).unwrap_or_else(|e| panic!("{e}"));
        let mode = std::fs::metadata(kit.socket())
            .unwrap_or_else(|e| panic!("{e}"))
            .permissions()
            .mode();
        let (tx, mut rx) = joined(&kit).await.split();
        let said = tx.send(b"a hello".to_vec()).await;

        // when: it accepts until the peer sees its end
        let answered = tokio::select! {
            _ = listener.accept() => panic!("the peer was admitted"),
            answered = rx.recv() => answered,
        };

        // then
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(said, Ok(()));
        assert_eq!(answered, None, "nothing was answered");
    });
}

#[test]
fn should_not_connect_when_the_socket_or_its_directory_is_not_this_users_alone() {
    let kit = Kit::new();
    run(async {
        // given
        let listener = LinkListener::bind(&kit.socket()).unwrap_or_else(|e| panic!("{e}"));

        // when: the process answering is not the user's the data plane expects; then the
        // directory is open to others; then nothing listens
        let anothers = connect(&kit.socket(), another_user()).await;
        std::fs::set_permissions(kit.dir.path(), std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e}"));
        let open = connect(&kit.socket(), Operators::this_user()).await;
        std::fs::set_permissions(kit.dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|e| panic!("{e}"));
        drop(listener);
        let gone = connect(&kit.socket(), Operators::this_user()).await;

        // then
        let kinds = [anothers, open, gone].map(|r| r.err().map(|e| e.kind()));
        assert_eq!(
            kinds,
            [
                Some(std::io::ErrorKind::PermissionDenied),
                Some(std::io::ErrorKind::PermissionDenied),
                Some(std::io::ErrorKind::NotFound)
            ]
        );
    });
}

#[test]
fn should_pass_over_a_data_plane_when_no_epoch_is_above_its_floor() {
    let kit = Kit::new();
    run(async {
        // given: a data plane that reports the highest epoch there is, then a sound one
        let listener = LinkListener::bind(&kit.socket()).unwrap_or_else(|e| panic!("{e}"));
        let mut exhausted = DataPlaneLink::new(joined(&kit).await, SUPPORTED.to_vec());
        let mut ours = DataPlaneLink::new(joined(&kit).await, SUPPORTED.to_vec());
        let host_id = host("h1");

        // when: the first is answered, or the bound of the test passes
        let (of_exhausted, mut greeted, ()) = tokio::join!(
            exhausted.hello(Hello {
                epoch_floor: Epoch::new(u64::MAX),
                ..hello(host("h1"), "b1", SUPPORTED)
            }),
            listener.greet(&host_id, Arc::new(JitBroker::new())),
            async {
                // never answered here: only its hello matters
                let _ = within(
                    Duration::from_millis(200),
                    "a welcome",
                    ours.hello(hello(host("h1"), "b2", SUPPORTED)),
                )
                .await;
            }
        );
        let first = greeted.next_hello().await;

        // then
        assert_eq!(of_exhausted, Err(LinkError::Closed));
        assert_eq!(first, Ok(hello(host("h1"), "b2", SUPPORTED)));
    });
}

#[test]
fn should_greet_the_first_data_plane_it_can_serve_when_others_came_before() {
    let kit = Kit::new();
    run(async {
        // given: in the queue, a peer that left at once, one of another host, one that speaks no
        // common major, then this host's data plane
        let listener = LinkListener::bind(&kit.socket()).unwrap_or_else(|e| panic!("{e}"));
        drop(joined(&kit).await);
        let mut others = DataPlaneLink::new(joined(&kit).await, SUPPORTED.to_vec());
        let host_id = host("h1");
        let newer = [ProtocolVersion { major: 9, minor: 0 }];
        // it reads what this build speaks, as every build reads a refusal
        let mut unspoken = DataPlaneLink::new(joined(&kit).await, SUPPORTED.to_vec());
        let mut ours = DataPlaneLink::new(joined(&kit).await, SUPPORTED.to_vec());

        // when
        let (of_others, refused, mut greeted, ()) = tokio::join!(
            others.hello(hello(host("other"), "b1", SUPPORTED)),
            unspoken.hello(hello(host("h1"), "b2", &newer)),
            listener.greet(&host_id, Arc::new(JitBroker::new())),
            async {
                // never answered here: only its hello matters
                let _ = within(
                    Duration::from_millis(200),
                    "a welcome",
                    ours.hello(hello(host("h1"), "b3", SUPPORTED)),
                )
                .await;
            }
        );
        let first = greeted.next_hello().await;

        // then
        assert_eq!(of_others, Err(LinkError::Closed));
        assert!(
            matches!(refused, Err(LinkError::Refused(HandshakeRefused { .. }))),
            "{refused:?}"
        );
        assert_eq!(first, Ok(hello(host("h1"), "b3", SUPPORTED)));
    });
}

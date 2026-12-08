//! The in-memory service state a `DaemonService` (track B2) wraps in
//! watch channels. `ServiceState::from_storage` is the real
//! load-or-bootstrap step a production `flow-daemon` process uses: a
//! fresh (empty) database gets only this machine's own real device
//! record, never fake remote devices or candidates — after the first
//! run, whatever was actually persisted comes back instead.
//! `ServiceState::seeded_for_test` is the mock-parity fixture
//! (`docs/archive/tasks/daemon-todos.json` `sharedContractConstants.mockParitySeedData`)
//! tests opt into explicitly instead.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use flow_core::channel::ScreenRect;
use flow_core::channel::{Channel, ChannelAddress, ChannelError};
use flow_core::control::layout::{Placement, ScreenLayout};
use flow_core::control::{ActiveScreen, ControlState, Diagnostics, Role};
use flow_core::device::{Device, DeviceId, DeviceState, HostOs, ScreenSize};
use flow_core::error::FlowError;
use flow_core::keymap::remap::{RemapError, RemapRule};
use flow_core::link::{link_error, DaemonLinkState};
use flow_core::pairing::{
    IncomingPairingRequest, PairingCandidate, PairingDecision, PairingRequest, PairingSession,
    PairingStage,
};
use flow_core::permission::PermissionStatus;
use flow_core::protocol::InputEvent;
use flow_core::settings::{FlowSettings, SettingsPatch};
use flow_core::switch_key::{BindingProblem, SwitchKeyBinding};
use tokio::sync::{oneshot, watch, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio::time::Duration;

#[cfg(test)]
use crate::channel::noise::NoiseChannel;
use crate::channel::{handshake, negotiate};
use crate::discovery::DiscoveredPeer;
use crate::identity::DeviceIdentity;
use crate::logging::LoggingHandle;
use crate::pairing_fingerprint::pairing_code;
use crate::platform_backend::PlatformBackend;
use crate::router::{InputRouter, LinkOut, PeerSlot};
use crate::security::Security;
use crate::storage::device_repo::{DeviceRecord, DeviceRepo};
use crate::storage::layout_repo::LayoutRepo;
use crate::storage::settings_repo::SettingsRepo;
use crate::storage::{Storage, StorageError};
use crate::trust::TrustGate;

/// Outcome of [`DaemonService::accept_incoming_peer_channel`]: either the
/// connection was a pairing attempt from a peer this daemon didn't yet
/// trust (handled and recorded in place — nothing further for the
/// caller to do), or it's a live, Noise-authenticated connection to an
/// already-paired device, handed back so `main.rs` can run the
/// input-streaming pipeline over it.
pub enum IncomingPeerConnection {
    HandledAsPairing,
    TrustedPeer(Box<dyn Channel>, DeviceId, ConnectionPrecedence),
}

/// Whether a connection should win against a competing one to the same
/// peer — see [`DaemonService::connection_precedence`] for the rule and
/// why one is needed at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPrecedence {
    /// Keep this connection, dropping any competing one.
    Preferred,
    /// Drop this connection; the peer's competing one is the keeper.
    Redundant,
}

pub use flow_core::device::LOCAL_DEVICE_ID;

/// `sharedContractConstants.mockParityTimings.pairingSearchToFoundMs`.
const PAIRING_SEARCH_TO_FOUND: Duration = Duration::from_millis(1200);
/// `sharedContractConstants.mockParityTimings.pairingRequestToPairedMs`.
const PAIRING_REQUEST_TO_PAIRED: Duration = Duration::from_millis(1500);
/// `sharedContractConstants.mockParityTimings.pairingTerminalToIdleMs`.
const PAIRING_TERMINAL_TO_IDLE: Duration = Duration::from_millis(1600);

/// How long an incoming pairing request waits for the local user's
/// Accept/Reject before the daemon rejects it on their behalf.
/// How long a discovered computer stays a pairing candidate after its last
/// announce: three announce intervals, so one lost packet does not drop it.
pub const CANDIDATE_TTL: Duration = Duration::from_secs(15);

const PAIRING_DECISION_TIMEOUT: Duration = Duration::from_secs(30);

mod export;
mod health;
mod permissions;
mod reconnect;

/// How long [`DaemonService::dial_if_trusted`] will spend connecting to
/// and handshaking with a discovered peer before giving up. Generous
/// enough for a slow LAN and a Noise `XX` round trip, short enough that
/// a peer which never answers doesn't hold a caller indefinitely.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Pairing: how long the TCP connect may take before the other computer
/// counts as not answering (a firewall that drops packets never refuses).
const PAIRING_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// Pairing: how long, from the first attempt, a refused connection is
/// retried (the other computer's Flow may still be starting).
const PAIRING_REFUSED_RETRY_WINDOW: Duration = Duration::from_secs(6);
/// Pairing: how long, from the first attempt, "no route to host" is
/// retried. On macOS that is Local Network privacy: the first outgoing
/// local connection of a new build raises the system prompt and fails, as
/// does every one until the person answers. Long enough to read and answer
/// the prompt; pairing goes ahead the moment they allow it.
const PAIRING_NO_ROUTE_RETRY_WINDOW: Duration = Duration::from_secs(30);
/// Pairing: the pause between connect attempts.
const PAIRING_CONNECT_RETRY_PAUSE: Duration = Duration::from_millis(500);
/// Pairing: how long the secure (Noise) handshake may take.
const PAIRING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an *inbound* peer connection may take to prove who it is
/// (WebSocket upgrade, Noise handshake) and, when it is not trusted yet,
/// to send its pairing request. Anything on the LAN can connect to the
/// peer port, so nothing unauthenticated may hold a connection open
/// longer than this. The wait for the local user's decision is separate
/// ([`PAIRING_DECISION_TIMEOUT`]).
pub const INBOUND_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `step` of an unauthenticated inbound connection under
/// [`INBOUND_HANDSHAKE_TIMEOUT`]; a stall ends it like a dropped socket.
async fn inbound_step<T>(
    step: impl std::future::Future<Output = Result<T, ChannelError>>,
) -> Result<T, ChannelError> {
    tokio::time::timeout(INBOUND_HANDSHAKE_TIMEOUT, step)
        .await
        .unwrap_or_else(|_| {
            tracing::debug!("an inbound peer connection timed out before authenticating");
            Err(ChannelError::ConnectionLost)
        })
}

/// What a service needs to know about the machine it runs on, beyond the
/// database. Defaults describe the real host; the engine overrides them
/// from its config (and a virtual platform pretends to be another OS).
#[derive(Clone)]
pub struct ServiceOptions {
    pub security: Security,
    /// Overrides the hostname as the local device's display name.
    pub device_name: Option<String>,
    pub host_os: HostOs,
    /// The local screen, announced to peers.
    pub screen: ScreenSize,
    /// Where the user's keymap and remap files live; `None` = defaults only.
    pub keymap_dir: Option<PathBuf>,
    /// The platform whose permissions are probed. `None` (tests) means no
    /// OS is attached: permission state is a plain fixture.
    pub backend: Option<Arc<dyn PlatformBackend>>,
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            security: Security::secure(),
            device_name: None,
            host_os: current_host_os(),
            screen: ScreenSize {
                width: 1920,
                height: 1080,
            },
            keymap_dir: None,
            backend: None,
        }
    }
}

pub struct ServiceState {
    pub devices: HashMap<DeviceId, Device>,
    pub link_state: DaemonLinkState,
    pub pairing_session: PairingSession,
    pub settings: FlowSettings,
    pub permission: PermissionStatus,
    /// The full pool of discoverable pairing candidates; `start_pairing`
    /// (track B4) offers whichever of these aren't already a known
    /// device name, mirroring `MockDaemonRepository._candidateSeeds`.
    pub candidates_pool: Vec<PairingCandidate>,
    /// Live peers discovered over a real `Channel` medium
    /// (`note_discovered_peer`, track G7), keyed by `PairingCandidate.id`
    /// alongside where to reach them. Kept separate from
    /// `candidates_pool`: whenever this is non-empty for a given
    /// candidate, `pair_with_candidate` performs a real handshake for it
    /// instead of the timer-only mock flow — and since nothing in this
    /// codebase populates it outside of `note_discovered_peer` being
    /// called explicitly, `B7`'s mock-parity tests (which never call it)
    /// keep exercising the pure mock flow unchanged, with no separate
    /// feature flag needed.
    pub discovered_candidates: HashMap<String, (PairingCandidate, ChannelAddress)>,
    /// When each discovered candidate was last heard. A candidate not
    /// heard for [`CANDIDATE_TTL`] is gone (it quit, slept or left).
    pub candidate_seen: HashMap<String, std::time::Instant>,
    /// The single incoming pairing request currently awaiting a
    /// decision, if any. `None` whenever nothing is pending.
    pub incoming_request: Option<PendingPairingRequest>,
    /// Some OS permission was missing at some point in this run (decides
    /// whether a later grant needs a restart on macOS).
    pub permission_missing_seen: bool,
}

/// An incoming pairing request the daemon has surfaced to the UI and is
/// blocking a handshake on. `respond_to_pairing_request` fires
/// `responder`; `accept_pairing_over` owns clearing this slot.
pub struct PendingPairingRequest {
    pub info: IncomingPairingRequest,
    responder: oneshot::Sender<PairingDecision>,
}

impl ServiceState {
    /// Production entry point (`DaemonService::new`'s only caller,
    /// `main.rs`): loads devices and settings from `storage`, seeding
    /// only this machine's own real device record when the database is
    /// empty (first run) — never fake remote devices, never fake pairing
    /// candidates. `link_state` starts `Disconnected`: nothing here has
    /// proven a real peer connection yet, so nothing should claim one.
    /// `main.rs`'s `run_peer_pipeline` is the only place that later calls
    /// `DaemonService::set_link_state(Connected)`, once a real handshake
    /// actually completes.
    pub async fn from_storage(
        storage: &Storage,
        options: &ServiceOptions,
    ) -> Result<Self, StorageError> {
        let settings_repo = SettingsRepo::new(storage.clone());
        let device_repo = DeviceRepo::new(storage.clone());

        let settings = settings_repo.load().await?;

        let existing = device_repo.list().await?;
        let mut devices: HashMap<DeviceId, Device> = if existing.is_empty() {
            let local = real_local_device_record(options);
            device_repo.upsert(local.clone()).await?;
            HashMap::from([(local.device.id.clone(), local.device)])
        } else {
            existing
                .into_iter()
                .map(|record| (record.device.id.clone(), record.device))
                .collect()
        };
        if let Some(local) = devices.get_mut(&DeviceId(LOCAL_DEVICE_ID.to_string())) {
            let name = options
                .device_name
                .clone()
                .unwrap_or_else(|| local.name.clone());
            if local.os != options.host_os || local.name != name {
                local.os = options.host_os;
                local.name = name;
                device_repo
                    .upsert(DeviceRecord {
                        device: local.clone(),
                        public_key: None,
                        removable: false,
                    })
                    .await?;
            }
        }
        restore_local_device_active(&mut devices);

        Ok(Self {
            devices,
            link_state: DaemonLinkState::Disconnected,
            pairing_session: PairingSession::idle(),
            settings,
            permission: permissions::initial_permission(options),
            candidates_pool: Vec::new(),
            discovered_candidates: HashMap::new(),
            candidate_seen: HashMap::new(),
            incoming_request: None,
            permission_missing_seen: false,
        })
    }

    /// Test-only fixture: the exact mock-parity 3-device/2-candidate seed
    /// data `MockDaemonRepository` also ships, plus a `Connected` initial
    /// link state — every daemon test predating this split was written
    /// against exactly this fixture and asserts on its specific device
    /// ids/candidates/local device name, so tests opt into it explicitly
    /// here rather than a real `flow-daemon` process ever seeding it
    /// implicitly. [`Self::from_storage`] above is what production
    /// actually uses.
    ///
    /// Deliberately plain `pub`, not `#[cfg(test)]`: `daemon/tests/*.rs`
    /// integration tests link this crate as a normal dependency, without
    /// `cfg(test)`, so a `cfg(test)`-gated item would be invisible to
    /// them. The name and doc comment are the guardrail instead — no
    /// production code calls this, and
    /// `production_init_never_seeds_mock_parity_data` (below) fails loudly
    /// if that ever changes.
    #[doc(hidden)]
    pub async fn seeded_for_test(storage: &Storage) -> Self {
        let settings_repo = SettingsRepo::new(storage.clone());
        let device_repo = DeviceRepo::new(storage.clone());

        let settings = settings_repo.load().await.expect("seed test settings");

        let existing = device_repo.list().await.expect("list test devices");
        let mut devices: HashMap<DeviceId, Device> = if existing.is_empty() {
            let seed = mock_parity_device_records();
            for record in &seed {
                device_repo
                    .upsert(record.clone())
                    .await
                    .expect("seed test device");
            }
            seed.into_iter()
                .map(|record| (record.device.id.clone(), record.device))
                .collect()
        } else {
            existing
                .into_iter()
                .map(|record| (record.device.id.clone(), record.device))
                .collect()
        };
        restore_local_device_active(&mut devices);

        Self {
            devices,
            link_state: DaemonLinkState::Connected,
            pairing_session: PairingSession::idle(),
            settings,
            permission: PermissionStatus {
                name: "Accessibility access".to_string(),
                granted: false,
                items: Vec::new(),
                one_click_setup: false,
                restart_required: false,
            },
            candidates_pool: mock_parity_candidates(),
            discovered_candidates: HashMap::new(),
            candidate_seen: HashMap::new(),
            incoming_request: None,
            permission_missing_seen: false,
        }
    }
}

/// Puts this machine back in [`DeviceState::Active`] after a reload.
///
/// `DeviceRepo` deliberately never persists [`DeviceState`] — a device
/// loaded from disk always comes back `Disconnected` until a live
/// connection re-establishes it, so a stale row can't resurrect a peer as
/// `Active`. That rule is right for *peers* and wrong for this machine:
/// nothing ever re-establishes a connection to the computer the daemon is
/// already running on, so without this every boot after the first left
/// `LOCAL_DEVICE_ID` `Disconnected` too — with no device in any
/// switchable state, `switch_active_device` rejected every target with
/// `device_not_switchable`, the switch key became a permanent no-op, and
/// the old UI's "Controlling" card had nothing to show, since it
/// reads straight off `watch_devices`/`watch_link_state` with no
/// fallback of its own.
///
/// `data-model.md`'s `active` row is the contract this restores: "this
/// machine, 'This device', is `active` by default when nothing else is."
fn restore_local_device_active(devices: &mut HashMap<DeviceId, Device>) {
    if devices.values().any(|d| d.state == DeviceState::Active) {
        return;
    }
    if let Some(local) = devices.get_mut(&DeviceId(LOCAL_DEVICE_ID.to_string())) {
        local.state = DeviceState::Active;
    }
}

/// Devices as an ordered list (`data-model.md`'s `Device` wire type is a
/// list, `ServiceState.devices` is a map for O(1) lookup by id) — sorted
/// by id for a deterministic watch value.
fn devices_list(state: &ServiceState) -> Vec<Device> {
    let mut list: Vec<Device> = state.devices.values().cloned().collect();
    list.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    list
}

/// Wraps [`ServiceState`] in a `tokio::sync::watch` channel per slice.
/// `watch::Sender`/`Receiver` natively replay the latest value to a newly
/// subscribing receiver, which is exactly the "connecting... is the
/// initial fetch" semantics `docs/contracts/daemon-ipc.md` requires —
/// the same semantics `MockDaemonRepository`'s `_StateChannel` needed a
/// `Stream.multi` rewrite in the old UI to get right (an `async*`
/// generator can silently drop an emission racing its first microtask).
#[derive(Clone)]
pub struct DaemonService {
    state: Arc<RwLock<ServiceState>>,
    storage: Storage,
    /// This daemon's own persisted `H1` identity — used to authenticate
    /// and encrypt real pairing handshakes (`NoiseChannel`, `H3`) rather
    /// than trusting a peer's self-reported name outright. See
    /// `request_real_pairing`/`accept_pairing_request`.
    identity: DeviceIdentity,
    /// The peer-connection security profile (`crate::security`). Always
    /// [`Security::secure`] in production; `main.rs` swaps in the
    /// insecure dev profile only when `FLOW_SECURITY=insecure` +
    /// `FLOW_DEV=1` are both set.
    security: Security,
    devices_tx: watch::Sender<Vec<Device>>,
    link_state_tx: watch::Sender<DaemonLinkState>,
    pairing_session_tx: watch::Sender<PairingSession>,
    settings_tx: watch::Sender<FlowSettings>,
    permission_tx: watch::Sender<PermissionStatus>,
    /// The single in-flight pairing timer (search->found,
    /// requesting->paired, or paired->idle), if any. `cancel_pairing`
    /// aborts whatever is here; each timer clears its own slot once it
    /// fires so a later cancel never aborts an already-finished task.
    pairing_timer: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Number of UI clients (the app, or WebSocket clients) currently connected. Zero
    /// means an incoming pairing request has no one to prompt and is
    /// rejected outright — see `accept_pairing_over`.
    connected_clients: Arc<AtomicUsize>,
    /// Broadcasts the single in-flight incoming pairing request (or
    /// `None` when nothing is pending) to subscribed UIs.
    incoming_request_tx: watch::Sender<Option<IncomingPairingRequest>>,
    /// `FLOW_TEST_HOOKS` — enables the `debug_inject_input` IPC command.
    test_hooks: bool,
    /// The controller's single capture sink and screen state machine.
    router: Arc<InputRouter>,
    control_tx: watch::Sender<ControlState>,
    remap_rules_tx: watch::Sender<Vec<RemapRule>>,
    layout_tx: watch::Sender<ScreenLayout>,
    diagnostics_tx: watch::Sender<Diagnostics>,
    started: std::time::Instant,
    /// Input dropped on the controlled side (outside `Enter`..`Leave`,
    /// replays), added to the router's own count.
    dropped_remote: Arc<AtomicU64>,
    /// Live peer links, keyed by the peer's proven identity.
    links: Arc<std::sync::Mutex<HashMap<DeviceId, LinkEntry>>>,
    local_screen: ScreenSize,
    /// Where user keymap/remap files live, if anywhere.
    keymap_dir: Option<PathBuf>,
    /// The platform whose permissions are probed, if one is attached.
    backend: Option<Arc<dyn PlatformBackend>>,
    /// Set by `cancel_reconnect`: stop redialling paired computers until
    /// the user retries (or a computer connects to us).
    redial_paused: Arc<AtomicBool>,
    /// Wakes the discovery loop to announce right away (pairing opened,
    /// Retry pressed) instead of waiting for the next interval.
    announce_now: Arc<tokio::sync::Notify>,
    /// Where each paired computer was last reached (`reconnect.rs`).
    peer_addresses: reconnect::PeerAddresses,
    /// Wakes the reconnect supervisor to dial every paired computer now.
    redial_now: Arc<tokio::sync::Notify>,
    /// Consecutive announce ticks on which every send failed.
    announce_failures: Arc<std::sync::atomic::AtomicU32>,
    /// The peer listener's port (0 until the engine binds it).
    peer_port: Arc<std::sync::atomic::AtomicU16>,
    /// Peers whose link was refused (`role_conflict`, `protocol_mismatch`):
    /// not redialled, since that cannot help until a role changes. Cleared
    /// when this device's role changes; the peer, when its role changes,
    /// dials us and the link comes up.
    refused_peers: Arc<std::sync::Mutex<HashSet<DeviceId>>>,
    /// The last reason a redial of each address failed, so a peer that
    /// stays unreachable is logged once per reason, not every announce.
    dial_failures: Arc<std::sync::Mutex<HashMap<String, &'static str>>>,
    /// When each peer's `last_seen` was last published, so the heartbeat
    /// does not flood `devices_changed`.
    heard_published: Arc<std::sync::Mutex<HashMap<DeviceId, std::time::Instant>>>,
    /// Where diagnostics bundles are written.
    export_dir: Option<PathBuf>,
    /// The recent log tail, for diagnostics bundles.
    log_tail: Option<LoggingHandle>,
    /// The virtual platform under this engine, when it runs on one (test
    /// hooks read and feed it through `debug_virtual_io`).
    virtual_io: Arc<std::sync::Mutex<Option<Arc<crate::virtual_backend::VirtualBackend>>>>,
}

/// What this daemon knows about one live link.
struct LinkEntry {
    outbox: tokio::sync::mpsc::UnboundedSender<LinkOut>,
    /// Set once the peer's `Hello` was accepted.
    peer_role: Option<Role>,
}

/// What a peer announced in its `Hello`.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub role: Role,
    pub os: HostOs,
    pub screen: ScreenSize,
    /// The name the peer gave in its Hello. Empty when unknown.
    pub device_name: String,
}

impl DaemonService {
    /// Production entry point — `main.rs`'s only constructor call. Real
    /// device/settings state via [`ServiceState::from_storage`]; no
    /// seeded mock data.
    pub async fn new(storage: Storage) -> Result<Self, StorageError> {
        Self::new_with_options(storage, ServiceOptions::default()).await
    }

    /// Production entry point with an explicit security profile — the
    /// insecure dev profile, selected by `FLOW_SECURITY`.
    pub async fn new_with_security(
        storage: Storage,
        security: Security,
    ) -> Result<Self, StorageError> {
        Self::new_with_options(
            storage,
            ServiceOptions {
                security,
                ..ServiceOptions::default()
            },
        )
        .await
    }

    /// The engine's constructor: real state, host described by `options`.
    pub async fn new_with_options(
        storage: Storage,
        options: ServiceOptions,
    ) -> Result<Self, StorageError> {
        let state = ServiceState::from_storage(&storage, &options).await?;
        Self::from_state(storage, state, options).await
    }

    /// Test-only entry point — the mock-parity fixture every daemon test
    /// predating this split was written against. See
    /// [`ServiceState::seeded_for_test`] for why this is a separate,
    /// explicitly-named constructor rather than something `new` falls
    /// into implicitly.
    #[doc(hidden)]
    pub async fn new_seeded_for_test(storage: Storage) -> Self {
        let state = ServiceState::seeded_for_test(&storage).await;
        Self::from_state(storage, state, ServiceOptions::default())
            .await
            .expect("test fixture identity")
    }

    /// Shared tail of the constructors above: wraps an already-loaded
    /// [`ServiceState`] in its watch channels.
    async fn from_state(
        storage: Storage,
        mut state: ServiceState,
        options: ServiceOptions,
    ) -> Result<Self, StorageError> {
        let identity = DeviceIdentity::load_or_generate(storage.clone()).await?;
        state.settings.keymap_overrides_path = options
            .keymap_dir
            .as_ref()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();

        let remap_rules =
            flow_platform::keymap::load(options.host_os, options.keymap_dir.as_deref()).remap_rules;
        let router = Arc::new(InputRouter::new(&state.settings, remap_rules.clone()));
        let (remap_rules_tx, _) = watch::channel(remap_rules);
        let stored_layout = LayoutRepo::new(storage.clone())
            .load()
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not load the saved screen layout; using the default");
                None
            });
        let layout = match stored_layout {
            Some(layout) if layout.validate().is_ok() => layout,
            _ => ScreenLayout::local_only(options.screen),
        };
        router.set_local_screen(options.screen);
        router.set_layout(layout.clone());
        let (layout_tx, _) = watch::channel(layout);
        let (diagnostics_tx, _) = watch::channel(Diagnostics::from_samples(vec![], 0, 0, 0));

        let (devices_tx, _) = watch::channel(devices_list(&state));
        let (link_state_tx, _) = watch::channel(state.link_state);
        let (pairing_session_tx, _) = watch::channel(state.pairing_session.clone());
        let (settings_tx, _) = watch::channel(state.settings.clone());
        let (permission_tx, _) = watch::channel(state.permission.clone());
        let (incoming_request_tx, _) = watch::channel(None);
        let (control_tx, _) = watch::channel(ControlState::idle(state.settings.role));

        let service = Self {
            state: Arc::new(RwLock::new(state)),
            storage,
            identity,
            security: options.security,
            devices_tx,
            link_state_tx,
            pairing_session_tx,
            settings_tx,
            permission_tx,
            pairing_timer: Arc::new(Mutex::new(None)),
            connected_clients: Arc::new(AtomicUsize::new(0)),
            incoming_request_tx,
            test_hooks: false,
            router,
            control_tx,
            remap_rules_tx,
            layout_tx,
            diagnostics_tx,
            started: std::time::Instant::now(),
            dropped_remote: Arc::new(AtomicU64::new(0)),
            links: Arc::new(std::sync::Mutex::new(HashMap::new())),
            local_screen: options.screen,
            keymap_dir: options.keymap_dir,
            backend: options.backend,
            redial_paused: Arc::new(AtomicBool::new(false)),
            announce_now: Arc::new(tokio::sync::Notify::new()),
            peer_addresses: Arc::default(),
            redial_now: Arc::new(tokio::sync::Notify::new()),
            announce_failures: Arc::default(),
            peer_port: Arc::default(),
            refused_peers: Arc::default(),
            dial_failures: Arc::default(),
            heard_published: Arc::new(std::sync::Mutex::new(HashMap::new())),
            export_dir: None,
            log_tail: None,
            virtual_io: Arc::default(),
        };
        service.load_peer_addresses().await;
        service.spawn_active_screen_follower();
        service.spawn_diagnostics_ticker();
        Ok(service)
    }

    /// Enables the `debug_inject_input` IPC command on this service.
    /// Consuming builder used when test hooks are on; off otherwise.
    pub fn with_test_hooks(mut self, enabled: bool) -> Self {
        self.test_hooks = enabled;
        self
    }

    /// Where `export_diagnostics` writes, and the log tail it includes.
    pub fn with_diagnostics_export(
        mut self,
        dir: Option<PathBuf>,
        log_tail: Option<LoggingHandle>,
    ) -> Self {
        self.export_dir = dir;
        self.log_tail = log_tail;
        self
    }

    /// Whether the `debug_inject_input` IPC command is accepted.
    pub fn test_hooks_enabled(&self) -> bool {
        self.test_hooks
    }

    /// The controller's router: the capture sink the engine attaches to
    /// the platform while this device is a controller.
    pub fn router(&self) -> &Arc<InputRouter> {
        &self.router
    }

    /// Feeds one synthetic event into the router exactly as a physical
    /// one would be (test hooks only; the dispatcher gates the command).
    pub fn debug_inject(&self, event: InputEvent) {
        use flow_core::input::CaptureSink;
        let backend = self.virtual_backend();
        crate::hop_note!(
            stage = "debug_inject",
            role = "owner",
            kind = crate::router::event_kind(&event),
            "debug_inject_input fed a synthetic event to the router"
        );
        match backend {
            // Through the virtual OS, so what the engine lets through is
            // recorded as delivered to local applications.
            Some(backend) => {
                backend.feed(event);
            }
            None => {
                self.router.on_event(&event);
            }
        }
    }

    /// Attaches the virtual platform this engine runs on (harness only).
    pub fn attach_virtual_backend(&self, backend: Arc<crate::virtual_backend::VirtualBackend>) {
        *self.virtual_io.lock().unwrap_or_else(|e| e.into_inner()) = Some(backend);
    }

    fn virtual_backend(&self) -> Option<Arc<crate::virtual_backend::VirtualBackend>> {
        self.virtual_io
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Test hooks: what the virtual OS under this engine saw, as JSON
    /// (`null` when the engine runs on a real platform). `clear` forgets
    /// the recorded logs afterwards.
    pub fn debug_virtual_io(&self, clear: bool) -> Option<serde_json::Value> {
        let backend = self.virtual_backend()?;
        let out = serde_json::json!({
            "capturing": backend.is_capturing(),
            "suppressed": backend.is_suppressed(),
            "delivered_locally": backend.delivered_locally(),
            "injected": backend.injected(),
            "warps": backend.warps(),
        });
        if clear {
            backend.clear_logs();
        }
        Some(out)
    }

    /// How many IPC clients are connected right now.
    pub fn connected_client_count(&self) -> usize {
        self.connected_clients.load(Ordering::Relaxed)
    }

    /// Registers one live IPC client for the lifetime of the returned
    /// guard. `ipc::server::handle_connection` holds it for the duration
    /// of a connection; tests hold it to simulate a connected UI.
    pub fn register_ipc_client(&self) -> IpcClientGuard {
        self.connected_clients.fetch_add(1, Ordering::Relaxed);
        IpcClientGuard {
            counter: Arc::clone(&self.connected_clients),
        }
    }

    pub fn watch_devices(&self) -> watch::Receiver<Vec<Device>> {
        self.devices_tx.subscribe()
    }

    pub fn watch_link_state(&self) -> watch::Receiver<DaemonLinkState> {
        self.link_state_tx.subscribe()
    }

    /// Updates the daemon's real link-health state — `main.rs`'s peer
    /// connection lifecycle (`run_peer_pipeline`) is the only real
    /// caller, since that's the one place that knows whether a paired
    /// device is actually streaming input right now. Before any
    /// daemon-to-daemon wiring existed, `link_state` was only ever the
    /// static `Connected` value `ServiceState::load_or_seed` (now
    /// `from_storage`/`seeded_for_test`) set once at startup; this is
    /// what makes it reflect
    /// `docs/contracts/daemon-ipc.md`'s transition table for real
    /// connections instead.
    pub fn set_link_state(&self, state: DaemonLinkState) {
        self.link_state_tx.send_replace(state);
    }

    pub fn watch_pairing_session(&self) -> watch::Receiver<PairingSession> {
        self.pairing_session_tx.subscribe()
    }

    pub fn watch_settings(&self) -> watch::Receiver<FlowSettings> {
        self.settings_tx.subscribe()
    }

    pub fn watch_permission(&self) -> watch::Receiver<PermissionStatus> {
        self.permission_tx.subscribe()
    }

    /// Subscribes to the single in-flight incoming pairing request. The
    /// value is `Some` between the daemon surfacing a request and it
    /// being resolved (by `respond_to_pairing_request` or the decision
    /// timeout), `None` otherwise.
    pub fn watch_incoming_request(&self) -> watch::Receiver<Option<IncomingPairingRequest>> {
        self.incoming_request_tx.subscribe()
    }

    /// Makes `target` (`"local"` or a device id) the active screen.
    /// Controller only; a peer must have a live link.
    #[tracing::instrument(skip(self))]
    pub async fn switch_to(&self, target: &str) -> Result<(), FlowError> {
        if self.settings_tx.borrow().role != Role::Controller {
            return Err(FlowError::NotController);
        }
        let screen = if target == "local" || target == LOCAL_DEVICE_ID {
            ActiveScreen::Local
        } else {
            let id = DeviceId(target.to_string());
            if !self.state.read().await.devices.contains_key(&id) {
                return Err(FlowError::DeviceNotFound(id));
            }
            ActiveScreen::Remote(id)
        };
        self.router.switch_to(screen).map_err(|err| match err {
            crate::router::SwitchError::NotConnected(id) => FlowError::DeviceNotSwitchable(id),
        })
    }

    /// Compatibility alias of [`Self::switch_to`] for the 0.1 command.
    pub async fn switch_active_device(&self, device_id: &str) -> Result<(), FlowError> {
        self.switch_to(device_id).await
    }

    /// Controlled side: asks the linked controller to take control back.
    /// The controller decides; it answers by returning to its own screen.
    #[tracing::instrument(skip(self))]
    pub async fn release_control(&self) -> Result<(), FlowError> {
        if self.settings_tx.borrow().role != Role::Controlled {
            return Err(FlowError::NotControlled);
        }
        let links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        let controller = links
            .values()
            .find(|link| link.peer_role == Some(Role::Controller))
            .ok_or(FlowError::NoController)?;
        controller
            .outbox
            .send(LinkOut::ReleaseRequest)
            .map_err(|_| FlowError::NoController)
    }

    /// Changes this device's role. Live links are closed so every peer
    /// renegotiates with the new role (a stale pairing of roles would be a
    /// `role_conflict`), and a controller that becomes controlled returns
    /// to its own screen first.
    #[tracing::instrument(skip(self))]
    pub async fn set_role(&self, role: Role) -> Result<(), FlowError> {
        if self.settings_tx.borrow().role == role {
            return Ok(());
        }
        let _ = self.router.switch_to(ActiveScreen::Local);
        // A new role may resolve every refusal: dial those peers again.
        self.refused_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.apply_settings_patch(SettingsPatch {
            role: Some(role),
            ..Default::default()
        })
        .await?;
        self.control_tx.send_modify(|control| {
            *control = ControlState::idle(role);
        });
        for link in self
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            let _ = link.outbox.send(LinkOut::Close {
                reason: "role_changed".to_string(),
            });
        }
        Ok(())
    }

    pub fn watch_remap_rules(&self) -> watch::Receiver<Vec<RemapRule>> {
        self.remap_rules_tx.subscribe()
    }

    /// The effective keymap for `os` (embedded defaults merged with the
    /// user's override file), in its serialisable file form.
    pub fn keymap_for(&self, os: HostOs) -> serde_json::Value {
        let loaded = flow_platform::keymap::load(os, self.keymap_dir.as_deref());
        serde_json::to_value(loaded.keymap.file()).expect("a keymap file serializes")
    }

    /// Replaces the remap rules: validated, persisted to `remap.toml` in
    /// the keymap directory (when there is one) and applied to forwarding
    /// immediately.
    #[tracing::instrument(skip(self))]
    pub async fn set_remap_rules(&self, rules: Vec<RemapRule>) -> Result<(), FlowError> {
        flow_core::keymap::remap::validate_rules(&rules).map_err(|err| match err {
            RemapError::Duplicate { .. } => FlowError::DuplicateRemapRule(err.to_string()),
            _ => FlowError::InvalidRemapRule(err.to_string()),
        })?;
        if let Some(dir) = &self.keymap_dir {
            let text = flow_core::keymap::remap::rules_to_toml(&rules);
            let path = dir.join("remap.toml");
            let write = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, text));
            write.map_err(|err| FlowError::Internal(format!("{}: {err}", path.display())))?;
        }
        self.router.set_remap_rules(rules.clone());
        self.remap_rules_tx.send_replace(rules);
        Ok(())
    }

    pub fn watch_diagnostics(&self) -> watch::Receiver<Diagnostics> {
        self.diagnostics_tx.subscribe()
    }

    /// Counts input the controlled side refused to inject.
    pub fn note_dropped(&self, count: u64) {
        self.dropped_remote.fetch_add(count, Ordering::Relaxed);
    }

    /// Current diagnostics, computed now.
    pub fn diagnostics(&self) -> Diagnostics {
        diagnostics_of(
            &self.router,
            &self.dropped_remote,
            self.started,
            self.peer_port.load(Ordering::Relaxed),
        )
    }

    /// The engine reports the port its peer listener is bound to, so the
    /// addresses shown for "connect by address" carry it when it is not the
    /// default.
    pub fn set_peer_port(&self, port: u16) {
        self.peer_port.store(port, Ordering::Relaxed);
    }

    /// Publishes fresh diagnostics every couple of seconds while the
    /// service lives.
    fn spawn_diagnostics_ticker(&self) {
        let router = Arc::downgrade(&self.router);
        let dropped = Arc::clone(&self.dropped_remote);
        let started = self.started;
        let peer_port = Arc::clone(&self.peer_port);
        let tx = self.diagnostics_tx.clone();
        tokio::spawn(async move {
            let period = Duration::from_secs(2);
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                tick.tick().await;
                let Some(router) = router.upgrade() else {
                    return;
                };
                tx.send_replace(diagnostics_of(
                    &router,
                    &dropped,
                    started,
                    peer_port.load(Ordering::Relaxed),
                ));
            }
        });
    }

    pub fn watch_screen_layout(&self) -> watch::Receiver<ScreenLayout> {
        self.layout_tx.subscribe()
    }

    /// Replaces the screen arrangement (controller only). Every screen
    /// but this computer must be a known device.
    #[tracing::instrument(skip(self, layout))]
    pub async fn set_screen_layout(&self, layout: ScreenLayout) -> Result<(), FlowError> {
        if self.local_role() != Role::Controller {
            return Err(FlowError::NotController);
        }
        layout
            .validate()
            .map_err(|err| FlowError::InvalidLayout(err.to_string()))?;
        {
            let state = self.state.read().await;
            if let Some(unknown) = layout
                .screens
                .iter()
                .find(|s| !state.devices.contains_key(&s.device_id))
            {
                return Err(FlowError::InvalidLayout(format!(
                    "unknown device {:?}",
                    unknown.device_id.0
                )));
            }
        }
        self.mutate_layout(|current| *current = layout).await;
        Ok(())
    }

    /// Runtime paths keep going on a storage failure: the live state is
    /// authoritative, so a full disk or locked database only costs
    /// durability, and is logged.
    async fn persist_device(&self, record: DeviceRecord) {
        if let Err(err) = DeviceRepo::new(self.storage.clone()).upsert(record).await {
            tracing::warn!(%err, "could not persist the paired device");
        }
    }

    async fn persist_settings(&self, settings: FlowSettings) {
        if let Err(err) = SettingsRepo::new(self.storage.clone()).save(settings).await {
            tracing::warn!(%err, "could not persist settings");
        }
    }

    /// Applies `change` to the layout and, if it changed anything,
    /// persists it, hands it to the router and announces it.
    async fn mutate_layout(&self, change: impl FnOnce(&mut ScreenLayout)) {
        let mut layout = self.layout_tx.borrow().clone();
        change(&mut layout);
        if layout == *self.layout_tx.borrow() {
            return;
        }
        if let Err(err) = LayoutRepo::new(self.storage.clone()).save(&layout).await {
            tracing::warn!(%err, "could not persist the screen layout");
        }
        self.router.set_layout(layout.clone());
        self.layout_tx.send_replace(layout);
        self.send_arrangements(None);
    }

    /// Controller side: tells the controlled peers (only `only`, when set)
    /// where their screen and this one sit in the current arrangement.
    fn send_arrangements(&self, only: Option<&DeviceId>) {
        if self.local_role() != Role::Controller {
            return;
        }
        let layout = self.layout_tx.borrow().clone();
        let rect = |p: &flow_core::control::layout::Placement| ScreenRect {
            x: p.x,
            y: p.y,
            width: p.width,
            height: p.height,
        };
        let Some(controller) = layout
            .placement(&DeviceId(LOCAL_DEVICE_ID.to_string()))
            .map(rect)
        else {
            return;
        };
        let links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        for (id, link) in links.iter() {
            if link.peer_role != Some(Role::Controlled) || only.is_some_and(|o| o != id) {
                continue;
            }
            if let Some(controlled) = layout.placement(id).map(rect) {
                let _ = link.outbox.send(LinkOut::Arrangement {
                    controller,
                    controlled,
                });
            }
        }
    }

    /// Controlled side: the controller reported where the two screens sit.
    /// Kept in memory only (the arrangement belongs to the controller) and
    /// announced as `screen_layout_changed`. An unusable report is ignored.
    pub fn controller_arrangement_changed(
        &self,
        controller_id: &DeviceId,
        controller: ScreenRect,
        controlled: ScreenRect,
    ) {
        let placement = |device_id: DeviceId, r: ScreenRect| Placement {
            device_id,
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        };
        let layout = ScreenLayout {
            screens: vec![
                placement(DeviceId(LOCAL_DEVICE_ID.to_string()), controlled),
                placement(controller_id.clone(), controller),
            ],
        };
        if layout.validate().is_ok() {
            self.layout_tx.send_replace(layout);
        }
    }

    /// The layout this device owns: the saved one, else just its own screen.
    async fn own_layout(&self) -> ScreenLayout {
        match LayoutRepo::new(self.storage.clone()).load().await {
            Ok(Some(layout)) if layout.validate().is_ok() => layout,
            Ok(_) => ScreenLayout::local_only(self.local_screen),
            Err(err) => {
                tracing::warn!("could not load the screen layout: {err}");
                ScreenLayout::local_only(self.local_screen)
            }
        }
    }

    pub fn watch_control_state(&self) -> watch::Receiver<ControlState> {
        self.control_tx.subscribe()
    }

    /// This device's current role.
    pub fn local_role(&self) -> Role {
        self.settings_tx.borrow().role
    }

    /// What this device announces in its `Hello`.
    pub async fn local_hello(&self) -> (String, HostOs, ScreenSize, Role) {
        let (name, os) = self.local_device_identity().await;
        (name, os, self.local_screen, self.local_role())
    }

    // ---- live links ----------------------------------------------------

    /// Claims the link slot for `device_id`. `None` when a link to that
    /// peer already exists, so a peer is never connected twice. The slot
    /// is released when the returned registration is dropped.
    pub fn register_link(&self, device_id: &DeviceId) -> Option<LinkRegistration> {
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        if links.contains_key(device_id) {
            return None;
        }
        let (outbox, inbox) = tokio::sync::mpsc::unbounded_channel();
        links.insert(
            device_id.clone(),
            LinkEntry {
                outbox: outbox.clone(),
                peer_role: None,
            },
        );
        Some(LinkRegistration {
            outbox,
            inbox,
            device_id: device_id.clone(),
            links: Arc::clone(&self.links),
        })
    }

    /// Whether a link (live or still handshaking) exists to `device_id`.
    pub fn has_link(&self, device_id: &DeviceId) -> bool {
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(device_id)
    }

    /// Whether a link (live or still handshaking) exists to the peer whose
    /// identity public key is `instance_id` (hex), as discovery announces it.
    pub fn has_link_to_instance(&self, instance_id: &str) -> bool {
        let id = DeviceId(format!("pk:{instance_id}"));
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
    }

    /// Whether the peer announcing `instance_id` refused (or was refused)
    /// a link and no role has changed here since: dialling it again would
    /// only be refused again.
    pub fn refused_instance(&self, instance_id: &str) -> bool {
        let id = DeviceId(format!("pk:{instance_id}"));
        self.refused_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    /// Test fixture: a live controlled-peer link to an already-listed
    /// device, without any network. Keep the registration alive for as
    /// long as the link should be.
    #[doc(hidden)]
    pub async fn connect_peer_for_test(&self, id: &str) -> LinkRegistration {
        let id = DeviceId(id.to_string());
        let registration = self.register_link(&id).expect("link slot is free");
        let peer = PeerInfo {
            role: Role::Controlled,
            os: HostOs::Windows,
            screen: ScreenSize {
                width: 1920,
                height: 1080,
            },
            device_name: String::new(),
        };
        self.link_up(&id, &peer, registration.outbox.clone()).await;
        registration
    }

    /// Whether `peer` may link with this device. A reason on refusal is the
    /// `Goodbye` reason and the device's `link_error`.
    pub fn check_peer(&self, device_id: &DeviceId, peer: &PeerInfo) -> Result<(), &'static str> {
        let local = self.local_role();
        if peer.role == local {
            return Err(link_error::ROLE_CONFLICT);
        }
        if local == Role::Controlled {
            // A controlled device accepts exactly one controller.
            let links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            let other_controller = links
                .iter()
                .any(|(id, link)| id != device_id && link.peer_role == Some(Role::Controller));
            if other_controller {
                return Err(link_error::ROLE_CONFLICT);
            }
        }
        Ok(())
    }

    /// A link completed its `Hello` exchange and is carrying input.
    pub async fn link_up(
        &self,
        device_id: &DeviceId,
        peer: &PeerInfo,
        outbox: tokio::sync::mpsc::UnboundedSender<LinkOut>,
    ) {
        if let Some(link) = self
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(device_id)
        {
            link.peer_role = Some(peer.role);
        }
        if self.local_role() == Role::Controller {
            self.mutate_layout(|layout| layout.add_to_the_right(device_id, peer.screen))
                .await;
            self.router.peer_connected(PeerSlot {
                id: device_id.clone(),
                os: peer.os,
                screen: peer.screen,
                outbox,
            });
            self.send_arrangements(Some(device_id));
        } else {
            self.control_tx.send_modify(|control| {
                control.controller_device_id = Some(device_id.clone());
            });
        }
        let mut renamed = false;
        self.update_device(device_id, |device| {
            device.state = DeviceState::Inactive;
            device.os = peer.os;
            device.role = Some(peer.role);
            device.screen = Some(peer.screen);
            device.link_error = None;
            device.last_seen = Utc::now();
            // The name it calls itself: replaces the address a computer
            // paired by address was listed under, and follows renames.
            let name = peer.device_name.trim();
            if !name.is_empty() && device.name != name {
                device.name = name.to_string();
                renamed = true;
            }
        })
        .await;
        if renamed && !peer.device_name.trim().is_empty() {
            if let Err(err) = DeviceRepo::new(self.storage.clone())
                .set_name(device_id.clone(), peer.device_name.trim().to_string())
                .await
            {
                tracing::warn!(%err, "could not persist a paired computer's name");
            }
        }
        self.redial_paused.store(false, Ordering::Relaxed);
        self.refused_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(device_id);
        self.set_link_state(DaemonLinkState::Connected);
    }

    /// A peer's `Hello` was refused (`check_peer`): record the role and OS
    /// it announced, so the device row explains the conflict with current facts.
    pub async fn note_refused_peer(&self, device_id: &DeviceId, peer: &PeerInfo) {
        self.update_device(device_id, |device| {
            device.os = peer.os;
            device.role = Some(peer.role);
            device.last_seen = Utc::now();
        })
        .await;
    }

    /// A link ended. `error` is why, when it ended abnormally.
    pub async fn link_down(&self, device_id: &DeviceId, error: Option<&str>) {
        self.router.peer_disconnected(device_id);
        let was_controller = self.control_tx.send_if_modified(|control| {
            if control.controller_device_id.as_ref() == Some(device_id) {
                control.controller_device_id = None;
                control.entered = false;
                true
            } else {
                false
            }
        });
        if was_controller {
            // The controller's arrangement is only valid while it is linked.
            let own = self.own_layout().await;
            self.layout_tx.send_replace(own);
        }
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(device_id);
        let refused = matches!(
            error,
            Some(link_error::ROLE_CONFLICT | link_error::PROTOCOL_MISMATCH)
        );
        // Only a peer with this device's own role stays refused until a role
        // changes; a controlled device that already has another controller
        // may accept this one once that controller leaves, so keep dialling.
        let peer_role = self
            .state
            .read()
            .await
            .devices
            .get(device_id)
            .and_then(|d| d.role);
        let same_role = peer_role == Some(self.local_role());
        // A redial that drops before its Hello (lost, timed out, or closed as a
        // duplicate connection) says nothing about the peer: while the roles
        // still conflict, keep the refusal the device is already showing.
        let standing_refusal = !refused
            && same_role
            && self
                .state
                .read()
                .await
                .devices
                .get(device_id)
                .and_then(|d| d.link_error.as_deref())
                == Some(link_error::ROLE_CONFLICT);
        let refused = refused || standing_refusal;
        let error = if standing_refusal {
            Some(link_error::ROLE_CONFLICT)
        } else {
            error
        };
        if (refused && same_role) || error == Some(link_error::PROTOCOL_MISMATCH) {
            self.refused_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(device_id.clone());
        }
        self.update_device(device_id, |device| {
            device.state = if error.is_some() {
                DeviceState::Error
            } else {
                DeviceState::Disconnected
            };
            device.link_error = error.map(str::to_string);
            device.last_seen = Utc::now();
        })
        .await;
        let any_live = self
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|link| link.peer_role.is_some());
        if !any_live {
            // Discovery keeps announcing and will redial on its own, so
            // `Reconnecting` while auto-reconnect is on. A refusal (two
            // controllers, an incompatible version) is not a lost link:
            // redialling cannot fix it until someone changes something, so
            // it is `Error`, explained by the device's `link_error`.
            let auto_reconnect = self.settings_tx.borrow().auto_reconnect
                && !self.redial_paused.load(Ordering::Relaxed);
            self.set_link_state(if refused {
                DaemonLinkState::Error
            } else if auto_reconnect {
                DaemonLinkState::Reconnecting
            } else {
                DaemonLinkState::Disconnected
            });
        }
    }

    /// Controlled side: the controller entered or left this machine.
    pub fn set_entered(&self, entered: bool) {
        self.control_tx
            .send_modify(|control| control.entered = entered);
    }

    /// Controlled side: the controller reported a new screen size; keeps
    /// the router's picture of the peer current.
    pub async fn peer_screen_changed(&self, device_id: &DeviceId, screen: ScreenSize) {
        self.router.peer_screen_changed(device_id, screen);
        self.mutate_layout(|layout| layout.resize(device_id, screen))
            .await;
        self.update_device(device_id, |device| device.screen = Some(screen))
            .await;
    }

    async fn update_device(&self, device_id: &DeviceId, change: impl FnOnce(&mut Device)) {
        {
            let mut state = self.state.write().await;
            let Some(device) = state.devices.get_mut(device_id) else {
                return;
            };
            change(device);
        }
        self.emit_devices().await;
    }

    /// Keeps `devices` and `ControlState` in step with the router, which
    /// changes screens from the capture thread (hotkey, edges) as well as
    /// from commands: exactly the active screen's device is `active`.
    fn spawn_active_screen_follower(&self) {
        let mut active_rx = self.router.watch_active();
        let state = Arc::clone(&self.state);
        let devices_tx = self.devices_tx.clone();
        let control_tx = self.control_tx.clone();
        tokio::spawn(async move {
            while active_rx.changed().await.is_ok() {
                let active = active_rx.borrow_and_update().clone();
                let target = match &active {
                    ActiveScreen::Local => DeviceId(LOCAL_DEVICE_ID.to_string()),
                    ActiveScreen::Remote(id) => id.clone(),
                };
                let (devices, from, to) = {
                    let mut state = state.write().await;
                    let mut from = None;
                    for (id, device) in state.devices.iter_mut() {
                        if *id == target {
                            device.state = DeviceState::Active;
                        } else if device.state == DeviceState::Active {
                            device.state = DeviceState::Inactive;
                            from = Some(device.name.clone());
                        }
                    }
                    let to = state.devices.get(&target).map(|d| d.name.clone());
                    (devices_list(&state), from, to)
                };
                devices_tx.send_replace(devices);
                control_tx.send_modify(|control| control.active_screen = active);
                if let (Some(from), Some(to)) = (from, to) {
                    crate::logging::product::switch(&from, &to);
                }
            }
        });
    }

    /// Removes a paired device. "This device" (`LOCAL_DEVICE_ID`) is
    /// never removable, matching the mock.
    #[tracing::instrument(skip(self))]
    pub async fn remove_device(&self, device_id: &str) -> Result<(), FlowError> {
        if device_id == LOCAL_DEVICE_ID {
            return Err(FlowError::DeviceNotRemovable(DeviceId(
                device_id.to_string(),
            )));
        }

        let target_id = DeviceId(device_id.to_string());
        let (devices, no_paired_devices_left) = {
            let mut state = self.state.write().await;
            if state.devices.remove(&target_id).is_none() {
                return Err(FlowError::DeviceNotFound(target_id));
            }
            let none_left = !state.devices.keys().any(|id| id.0 != LOCAL_DEVICE_ID);
            (devices_list(&state), none_left)
        };

        // Removal is durable: a removed device must not reappear from a
        // stale devices-table row after a restart.
        // A failure here is reported to the caller only after the live
        // state is brought in line, so the UI never shows a device the
        // user was told is gone.
        let persisted = DeviceRepo::new(self.storage.clone())
            .remove(target_id.clone())
            .await;
        self.forget_peer_address(&target_id);

        self.devices_tx.send_replace(devices);
        self.mutate_layout(|layout| layout.remove(&target_id)).await;

        // Removing the last paired device means there is nothing left for
        // the link to legitimately be `Connected` to. `main.rs`'s peer
        // pipeline sets `Connected` and only clears it when its channel
        // actually breaks, which a removal doesn't trigger on its own —
        // so the UI would keep showing "Connected" to a device the user
        // just removed. Reflect reality here instead.
        if no_paired_devices_left
            && !matches!(*self.link_state_tx.borrow(), DaemonLinkState::Disconnected)
        {
            self.set_link_state(DaemonLinkState::Disconnected);
        }

        persisted.map_err(FlowError::from)
    }

    /// Begins searching for pairing candidates. Errors if a pairing
    /// session is already active anywhere but idle.
    #[tracing::instrument(skip(self))]
    pub async fn start_pairing(&self) -> Result<(), FlowError> {
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage != PairingStage::Idle {
                return Err(FlowError::PairingInProgress);
            }
            state.pairing_session = PairingSession {
                stage: PairingStage::Searching,
                ..PairingSession::idle()
            };
        }
        self.emit_pairing_session().await;
        // Announce now: every Flow that hears it answers at once, so nearby
        // computers show up in well under a second.
        self.announce_now.notify_one();

        let service = self.clone();
        let handle = tokio::spawn(async move { service.on_search_elapsed().await });
        self.set_pairing_timer(handle).await;
        Ok(())
    }

    /// Cancels any in-progress pairing session, returning it to idle.
    /// Aborts whatever timer is pending so a stale firing can't resurrect
    /// the cancelled session.
    #[tracing::instrument(skip(self))]
    pub async fn cancel_pairing(&self) -> Result<(), FlowError> {
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage == PairingStage::Idle {
                return Err(FlowError::PairingNotActive);
            }
            // Flip to idle before aborting the timer: even if the abort
            // request loses the race with an in-flight timer task, that
            // task's own stage guard (checked under this same lock) will
            // see Idle and bail out without mutating state.
            state.pairing_session = PairingSession::idle();
        }
        self.cancel_pending_timer().await;
        self.emit_pairing_session().await;
        Ok(())
    }

    /// Requests pairing with one of the current session's candidates.
    /// Requires the session to be in `Found`. A candidate that came from
    /// a live discovery (`note_discovered_peer`) is paired with over a
    /// real `Channel` handshake; a mock `candidates_pool` candidate
    /// keeps the original timer-only mock-parity flow.
    #[tracing::instrument(skip(self))]
    pub async fn pair_with_candidate(&self, candidate_id: &str) -> Result<(), FlowError> {
        let (candidate, address) = {
            let mut state = self.state.write().await;
            if state.pairing_session.stage != PairingStage::Found {
                return Err(FlowError::PairingNotReady);
            }
            let candidate = state
                .pairing_session
                .candidates
                .iter()
                .find(|c| c.id == candidate_id)
                .cloned()
                .ok_or_else(|| FlowError::CandidateNotFound(candidate_id.to_string()))?;
            let address = state
                .discovered_candidates
                .get(candidate_id)
                .map(|(_, address)| address.clone());
            state.pairing_session.stage = PairingStage::Requesting;
            state.pairing_session.target_name = Some(candidate.name.clone());
            (candidate, address)
        };
        self.emit_pairing_session().await;

        let service = self.clone();
        let handle = match address {
            Some(address) => {
                tokio::spawn(
                    async move { service.on_real_pairing_request(candidate, address).await },
                )
            }
            None => tokio::spawn(async move { service.on_pair_request_elapsed(candidate).await }),
        };
        self.set_pairing_timer(handle).await;
        Ok(())
    }

    /// Pairs with the computer at `address` (`host` or `host:port`, default
    /// port 47825) without discovery: for networks that drop broadcast
    /// (`flows-v3.md` §3.4). Same verified pairing and failure messages as
    /// a discovered candidate. Allowed whenever no request is in flight.
    #[tracing::instrument(skip(self))]
    pub async fn pair_with_address(&self, address: &str) -> Result<(), FlowError> {
        let typed = address.trim();
        let target = resolve_peer_address(typed).await?;
        let candidate = PairingCandidate {
            id: format!("addr:{target}"),
            // Shown until the link's Hello brings the computer's own name.
            name: typed.to_string(),
            // Corrected by the Hello as soon as the link comes up.
            os: current_host_os(),
            role: None,
        };
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage == PairingStage::Requesting {
                return Err(FlowError::PairingInProgress);
            }
            state.pairing_session.stage = PairingStage::Requesting;
            state.pairing_session.target_name = Some(candidate.name.clone());
            state.pairing_session.error = None;
            state.pairing_session.code = None;
        }
        self.cancel_pending_timer().await;
        self.emit_pairing_session().await;
        tracing::info!(target: "flow", "[PAIR] pairing by address with {typed} ({target})");

        let service = self.clone();
        let handle = tokio::spawn(async move {
            service
                .on_real_pairing_request(candidate, ChannelAddress::Tcp(target))
                .await
        });
        self.set_pairing_timer(handle).await;
        Ok(())
    }

    /// `Searching -> Found`, offering whichever of `candidates_pool`
    /// (the mock-parity fallback) and `discovered_candidates` (real,
    /// live-discovered peers) isn't already a known device name —
    /// matches `MockDaemonRepository.startPairing`'s `_later` callback,
    /// extended with G7's real candidates.
    async fn on_search_elapsed(&self) {
        tokio::time::sleep(PAIRING_SEARCH_TO_FOUND).await;
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage != PairingStage::Searching {
                return;
            }
            let known: HashSet<&str> = state.devices.values().map(|d| d.name.as_str()).collect();
            // Mock-parity seeds are matched by name; real candidates by the
            // identity they announced (two computers may share a name).
            let mut candidates: Vec<PairingCandidate> = state
                .candidates_pool
                .iter()
                .filter(|c| !known.contains(c.name.as_str()))
                .cloned()
                .collect();
            candidates.extend(
                state
                    .discovered_candidates
                    .values()
                    .map(|(c, _)| c)
                    .filter(|c| !is_paired_candidate(&state, c))
                    .cloned(),
            );
            candidates.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
            state.pairing_session = PairingSession {
                stage: PairingStage::Found,
                candidates,
                target_name: None,
                error: None,
                code: None,
            };
        }
        self.take_pairing_timer().await;
        self.emit_pairing_session().await;
    }

    /// Registers a live-discovered peer (`discovery::tcp`/`::bluetooth`)
    /// as a pairing candidate. If a search is already past `Searching`
    /// (i.e. `Found`), folds it into the current session's candidate
    /// list immediately, since `on_search_elapsed` already ran and won't
    /// re-run to pick it up on its own; a peer discovered during
    /// `Searching` or before `start_pairing` is simply cached here for
    /// whichever `on_search_elapsed`/`start_pairing` runs next.
    pub async fn note_discovered_peer(&self, peer: DiscoveredPeer) {
        // Keyed by the announced identity when there is one: names are
        // labels, and two computers may well share one.
        let candidate_id = match &peer.instance_id {
            Some(instance) => format!("live:{instance}"),
            None => format!("live:{}", peer.name),
        };
        let candidate = PairingCandidate {
            id: candidate_id.clone(),
            name: peer.name.clone(),
            os: peer.os,
            role: peer.role,
        };
        if let (Some(instance), ChannelAddress::Tcp(addr)) = (&peer.instance_id, &peer.address) {
            let device_id = DeviceId(format!("pk:{instance}"));
            if self.state.read().await.devices.contains_key(&device_id) {
                // A paired computer announced where it is now.
                self.note_peer_address(&device_id, *addr).await;
            }
        }
        let should_emit = {
            let mut state = self.state.write().await;
            state.discovered_candidates.insert(
                candidate_id.clone(),
                (candidate.clone(), peer.address.clone()),
            );
            state
                .candidate_seen
                .insert(candidate_id.clone(), std::time::Instant::now());
            if state.pairing_session.stage != PairingStage::Found
                || is_paired_candidate(&state, &candidate)
            {
                false
            } else if let Some(offered) = state
                .pairing_session
                .candidates
                .iter_mut()
                .find(|c| c.id == candidate.id)
            {
                // Same computer, maybe renamed or with a new role.
                let changed = *offered != candidate;
                *offered = candidate;
                changed
            } else {
                state.pairing_session.candidates.push(candidate);
                true
            }
        };
        if should_emit {
            self.emit_pairing_session().await;
        }
    }

    /// Drops discovered computers not heard for [`CANDIDATE_TTL`], from the
    /// cache and from an open pairing list. The engine calls it on every
    /// announce tick.
    pub async fn prune_stale_candidates(&self) {
        self.prune_candidates_older_than(CANDIDATE_TTL).await;
    }

    async fn prune_candidates_older_than(&self, ttl: Duration) {
        let should_emit = {
            let mut state = self.state.write().await;
            let now = std::time::Instant::now();
            let stale: Vec<String> = state
                .candidate_seen
                .iter()
                .filter(|(_, seen)| now.duration_since(**seen) >= ttl)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &stale {
                state.candidate_seen.remove(id);
                state.discovered_candidates.remove(id);
            }
            let before = state.pairing_session.candidates.len();
            state
                .pairing_session
                .candidates
                .retain(|c| !stale.contains(&c.id));
            state.pairing_session.stage == PairingStage::Found
                && state.pairing_session.candidates.len() != before
        };
        if should_emit {
            self.emit_pairing_session().await;
        }
    }

    /// `Requesting -> Paired`: persists the newly paired device and
    /// chains the paired->idle timer, matching
    /// `MockDaemonRepository.pairWithCandidate`'s nested `_later`.
    async fn on_pair_request_elapsed(&self, candidate: PairingCandidate) {
        tokio::time::sleep(PAIRING_REQUEST_TO_PAIRED).await;

        let new_device = {
            let mut state = self.state.write().await;
            if state.pairing_session.stage != PairingStage::Requesting {
                return;
            }
            let device = Device {
                id: DeviceId(candidate.id.clone()),
                name: candidate.name.clone(),
                os: candidate.os,
                state: DeviceState::Inactive,
                last_seen: Utc::now(),
                role: None,
                screen: None,
                link_error: None,
            };
            state.devices.insert(device.id.clone(), device.clone());
            state.pairing_session.stage = PairingStage::Paired;
            device
        };

        self.persist_device(DeviceRecord {
            device: new_device,
            public_key: None,
            removable: true,
        })
        .await;

        self.take_pairing_timer().await;
        self.emit_devices().await;
        self.emit_pairing_session().await;

        self.schedule_terminal_to_idle(PairingStage::Paired).await;
    }

    /// `Requesting -> Paired` or `Requesting -> Failed`, driven by a real,
    /// Noise-authenticated handshake over whichever `Channel` medium
    /// `connect_best_available` (G6) negotiates for `address` — the
    /// real-network counterpart to `on_pair_request_elapsed`'s timer-only
    /// mock flow, taken whenever `candidate` came from a live discovery
    /// rather than the mock `candidates_pool`.
    ///
    /// The paired device's stable identity is the peer's `H1` public key
    /// proven by that handshake (`DeviceId` derived from it, per the
    /// review gap on name-based identity — a peer's self-reported
    /// `device_name` is display metadata, never the trust/identity key),
    /// and that same public key is what gets persisted, so `H2`'s trust
    /// gate can recognize this device on a future connection regardless
    /// of which name it presents then.
    async fn on_real_pairing_request(&self, candidate: PairingCandidate, address: ChannelAddress) {
        match self.request_real_pairing(&address).await {
            Ok((PairingDecision::Accept, peer_public_key)) => {
                // `candidate.name`/`.os` (this device's own discovery-time
                // record of the peer) are still the best display metadata
                // available: the pairing handshake itself only carries a
                // decision back to the initiator, not the responder's own
                // name/OS. The device's *identity*, unlike its display
                // name, comes from the handshake's proven public key, not
                // from anything either side merely claims.
                let device_id = device_id_from_public_key(&peer_public_key);
                let new_device = {
                    let mut state = self.state.write().await;
                    if state.pairing_session.stage != PairingStage::Requesting {
                        return;
                    }
                    let device = Device {
                        id: device_id.clone(),
                        name: candidate.name.clone(),
                        os: candidate.os,
                        state: DeviceState::Inactive,
                        last_seen: Utc::now(),
                        role: None,
                        screen: None,
                        link_error: None,
                    };
                    state.devices.insert(device.id.clone(), device.clone());
                    state.pairing_session.stage = PairingStage::Paired;
                    device
                };

                self.persist_device(DeviceRecord {
                    device: new_device,
                    public_key: Some(peer_public_key),
                    removable: true,
                })
                .await;
                // Connect straight away at the address that just answered,
                // instead of waiting for an announce that may never come.
                if let ChannelAddress::Tcp(addr) = &address {
                    self.note_peer_address(&device_id, *addr).await;
                }

                self.take_pairing_timer().await;
                self.emit_devices().await;
                self.emit_pairing_session().await;
                self.schedule_terminal_to_idle(PairingStage::Paired).await;
            }
            Ok((PairingDecision::Reject, _peer_public_key)) => {
                tracing::warn!(
                    target: "flow",
                    "[PAIR] {} ({address:?}) declined the pairing request",
                    candidate.name
                );
                self.fail_pairing(format!(
                    "{name} didn’t accept. Accept the request on {name} when it appears (it expires after {secs} seconds), then try again.",
                    name = candidate.name,
                    secs = PAIRING_DECISION_TIMEOUT.as_secs()
                ))
                .await;
            }
            Err(failure) => {
                tracing::warn!(
                    target: "flow",
                    "[PAIR] pairing with {} at {address:?} failed: {}",
                    candidate.name,
                    failure.log_detail()
                );
                self.fail_pairing(failure.message(&candidate.name, &address))
                    .await;
            }
        }
    }

    /// Negotiates a `Channel` for `address` (G6), authenticates and
    /// encrypts it with a Noise handshake keyed by this daemon's own
    /// `H1` identity (`NoiseChannel::initiate`), then runs the initiator
    /// side of the pairing exchange (`channel::handshake`) over the
    /// resulting encrypted channel — not the raw negotiated one. Written
    /// entirely against the `Channel` trait — no branch on `ChannelKind`
    /// anywhere in this method or in `channel::handshake` — proof that
    /// G1's abstraction holds all the way up to pairing. Returns the
    /// peer's proven public key alongside the decision so the caller
    /// never has to fall back to trusting the peer's self-reported name
    /// as its identity.
    async fn request_real_pairing(
        &self,
        address: &ChannelAddress,
    ) -> Result<(PairingDecision, Vec<u8>), PairingFailure> {
        tracing::info!(target: "flow", "[PAIR] connecting to {address:?}");
        let channel = crate::channel::retry::retry_while(
            || connect_for_pairing(address),
            PairingFailure::connect_retry_window,
            PAIRING_CONNECT_RETRY_PAUSE,
        )
        .await?;
        let (mut session, peer_key) = match tokio::time::timeout(
            PAIRING_HANDSHAKE_TIMEOUT,
            self.security.initiate(channel, &self.identity),
        )
        .await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => return Err(PairingFailure::Handshake(err)),
            Err(_) => return Err(PairingFailure::HandshakeTimedOut),
        };
        let peer_public_key = peer_key.to_vec();
        tracing::info!(
            target: "flow",
            "[PAIR] secure session up with {address:?}; waiting for the other computer to accept"
        );

        // Show the verification code now, while the other person decides.
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage == PairingStage::Requesting {
                state.pairing_session.code = Some(pairing_code(
                    &self.identity.public_key_bytes(),
                    &peer_public_key,
                ));
            }
        }
        self.emit_pairing_session().await;

        let (local_name, local_os) = self.local_device_identity().await;
        let request = PairingRequest {
            device_name: local_name,
            device_os: local_os,
            // This device's own reachable address isn't tracked yet —
            // that would need a self-advertised listening address,
            // which is out of this task's scope (see this task's
            // buildNote) — left blank rather than fabricated.
            address: String::new(),
        };
        let decision = match tokio::time::timeout(
            PAIRING_DECISION_TIMEOUT + PAIRING_HANDSHAKE_TIMEOUT,
            handshake::request_pairing(session.as_mut(), request),
        )
        .await
        {
            Ok(Ok(decision)) => decision,
            Ok(Err(err)) => return Err(PairingFailure::ClosedBeforeAnswer(err)),
            Err(_) => return Err(PairingFailure::NoAnswer),
        };
        Ok((decision, peer_public_key))
    }

    /// This device's own name/OS, as already recorded for
    /// [`LOCAL_DEVICE_ID`] — used to fill out an outgoing
    /// `PairingRequest`. Falls back to a generic name if the local
    /// device record is ever missing, which shouldn't happen in
    /// practice since `ServiceState::from_storage`/`seeded_for_test`
    /// always seeds it.
    async fn local_device_identity_inner(&self) -> (String, HostOs) {
        let state = self.state.read().await;
        state
            .devices
            .get(&DeviceId(LOCAL_DEVICE_ID.to_string()))
            .map(|device| (device.name.clone(), device.os))
            .unwrap_or_else(|| ("Flow".to_string(), HostOs::Linux))
    }

    /// Accepts an already-negotiated `Channel` from an incoming pairing
    /// attempt (a peer's own `pair_with_candidate`), authenticates and
    /// encrypts it with a Noise handshake keyed by this daemon's own
    /// `H1` identity (`NoiseChannel::accept` — the responder counterpart
    /// to `request_real_pairing`'s `::initiate`), runs the responder side
    /// of the pairing exchange over the resulting encrypted channel, and
    /// — on acceptance — upserts the initiator as a paired device on this
    /// side too, keyed by its proven public key rather than the
    /// self-reported `device_name` in its `PairingRequest` (a claimed
    /// name is display metadata, never a trust identity), so
    /// `docs/product/vision.md` §16's "once accepted, the devices become
    /// trusted" holds symmetrically for both ends of one handshake, not
    /// just the initiator's.
    ///
    /// **Only accepts once the local user has approved the request** —
    /// see [`Self::accept_pairing_over`]. The daemon surfaces the request
    /// to the connected UI over `watch_incoming_request` and blocks this
    /// handshake on [`Self::respond_to_pairing_request`], rejecting on the
    /// user's behalf after [`PAIRING_DECISION_TIMEOUT`] or immediately
    /// when no UI is connected to prompt.
    pub async fn accept_pairing_request(
        &self,
        channel: Box<dyn Channel>,
        peer_addr: Option<SocketAddr>,
    ) -> Result<(), ChannelError> {
        let (mut session, peer_key) =
            inbound_step(self.security.accept(channel, &self.identity)).await?;
        self.accept_pairing_over(session.as_mut(), peer_key.to_vec(), peer_addr)
            .await
    }

    /// The post-handshake half of [`Self::accept_pairing_request`],
    /// factored out so `main.rs`'s incoming peer-connection dispatcher
    /// (`accept_incoming_peer_channel`, below) can reuse it: that
    /// dispatcher has to run the Noise handshake itself *before* it can
    /// tell a pairing attempt apart from an already-trusted peer's
    /// reconnect (there's no proven identity to branch on until the
    /// handshake produces one), so it can't go through
    /// `accept_pairing_request` without handshaking twice on the same
    /// connection.
    ///
    /// Reads the peer's `PairingRequest`, then gates trust on an explicit
    /// local decision: with no UI connected there is nobody to consent so
    /// the request is rejected outright; otherwise it is published on
    /// `watch_incoming_request` and this call blocks until
    /// [`Self::respond_to_pairing_request`] delivers a decision or
    /// [`PAIRING_DECISION_TIMEOUT`] elapses (⇒ Reject). Only one request
    /// is entertained at a time — a second concurrent one is rejected
    /// while the first is pending. This method is the sole owner of
    /// clearing the pending slot and its watch value.
    async fn accept_pairing_over(
        &self,
        channel: &mut dyn Channel,
        peer_public_key: Vec<u8>,
        peer_addr: Option<SocketAddr>,
    ) -> Result<(), ChannelError> {
        let request = inbound_step(handshake::recv_pairing_request(channel)).await?;
        let from = peer_addr
            .map(|a| a.to_string())
            .unwrap_or_else(|| "?".into());
        tracing::info!(
            target: "flow",
            "[PAIR] pairing request from {} ({from})",
            request.device_name
        );

        let decision = if self.security.pairing_auto_accepts() {
            // Insecure dev profile: accept with no prompt and no consent
            // window, so a headless daemon B can be paired by a driver
            // script with no UI attached. `FLOW_SECURITY=insecure` +
            // `FLOW_DEV=1` only. The device is still persisted through
            // the common tail below, exactly as an interactively-accepted
            // one would be.
            crate::hop_note!(
                stage = "pair_auto_accept",
                role = "responder",
                device = %request.device_name,
                "insecure dev mode: auto-accepting the incoming pairing request"
            );
            PairingDecision::Accept
        } else if self.connected_client_count() == 0 {
            // No UI connected ⇒ nobody can consent. Reject outright,
            // without publishing anything.
            tracing::warn!(target: "flow", "[PAIR] declined {}: no window is open to ask you", request.device_name);
            handshake::send_pairing_decision(channel, PairingDecision::Reject).await?;
            return Ok(());
        } else {
            let info = IncomingPairingRequest {
                request_id: format!("ipr-{:032x}", rand::random::<u128>()),
                device_name: request.device_name.clone(),
                device_os: request.device_os,
                fingerprint: pairing_code(&self.identity.public_key_bytes(), &peer_public_key),
                address: peer_addr.map(|a| a.ip().to_string()).unwrap_or_default(),
            };

            let (tx, rx) = oneshot::channel();
            {
                let mut state = self.state.write().await;
                if state.incoming_request.is_some() {
                    tracing::warn!(
                        target: "flow",
                        "[PAIR] declined {}: another pairing request is waiting for an answer",
                        request.device_name
                    );
                    drop(state);
                    handshake::send_pairing_decision(channel, PairingDecision::Reject).await?;
                    return Ok(());
                }
                state.incoming_request = Some(PendingPairingRequest {
                    info: info.clone(),
                    responder: tx,
                });
            }
            self.incoming_request_tx.send_replace(Some(info));

            // The initiator sends nothing while it waits for our answer, so
            // anything arriving now (in practice: the connection closing
            // because its user cancelled) withdraws the request.
            let mut withdrawn = false;
            let decision = tokio::select! {
                received = rx => received.unwrap_or(PairingDecision::Reject),
                _ = tokio::time::sleep(PAIRING_DECISION_TIMEOUT) => {
                    tracing::warn!(target: "flow", "[PAIR] request from {} expired with no answer", request.device_name);
                    PairingDecision::Reject
                }
                _ = channel.recv() => {
                    tracing::info!(target: "flow", "[PAIR] {} withdrew its pairing request", request.device_name);
                    withdrawn = true;
                    PairingDecision::Reject
                }
            };

            {
                let mut state = self.state.write().await;
                state.incoming_request = None;
            }
            self.incoming_request_tx.send_replace(None);
            if withdrawn {
                return Ok(());
            }
            decision
        };

        handshake::send_pairing_decision(channel, decision).await?;
        tracing::info!(
            target: "flow",
            "[PAIR] {} the request from {}",
            if decision == PairingDecision::Accept { "accepted" } else { "declined" },
            request.device_name
        );
        if decision != PairingDecision::Accept {
            return Ok(());
        }

        let device_id = device_id_from_public_key(&peer_public_key);
        let device = Device {
            id: device_id.clone(),
            name: request.device_name,
            os: request.device_os,
            state: DeviceState::Inactive,
            last_seen: Utc::now(),
            role: None,
            screen: None,
            link_error: None,
        };
        {
            let mut state = self.state.write().await;
            state.devices.insert(device_id, device.clone());
        }
        self.persist_device(DeviceRecord {
            device,
            public_key: Some(peer_public_key),
            removable: true,
        })
        .await;
        self.emit_devices().await;
        Ok(())
    }

    /// Delivers the local user's Accept/Reject for a pending incoming
    /// pairing request. [`Self::accept_pairing_over`] owns clearing the
    /// pending slot and emitting the `None` watch value, so this only
    /// routes the decision to the blocked handshake.
    ///
    /// `Err(FlowError::PairingRequestNotFound)` when `request_id` matches
    /// nothing currently pending — a stale response, a typo, or a race
    /// with the decision timeout.
    pub async fn respond_to_pairing_request(
        &self,
        request_id: &str,
        decision: PairingDecision,
    ) -> Result<(), FlowError> {
        let responder = {
            let mut state = self.state.write().await;
            match &state.incoming_request {
                Some(pending) if pending.info.request_id == request_id => {
                    state.incoming_request.take().map(|p| p.responder)
                }
                _ => None,
            }
        };
        match responder {
            Some(tx) => {
                // A send failure means the acceptor already timed out and
                // dropped `rx` — harmless, the decision is moot.
                let _ = tx.send(decision);
                Ok(())
            }
            None => Err(FlowError::PairingRequestNotFound),
        }
    }

    /// Accepts one incoming daemon-to-daemon connection on the peer
    /// channel listener (`main.rs`, not yet wired anywhere before this):
    /// runs the Noise handshake first (there's no peer identity to check
    /// against the trust store before it completes), then branches on
    /// whether the resulting proven identity already belongs to a paired
    /// device. An already-trusted peer is handed back to the caller as a
    /// live, authenticated [`Channel`] to run the input-streaming
    /// pipeline over; an untrusted peer is treated as a pairing attempt
    /// and handled in place via [`Self::accept_pairing_over`] — which
    /// blocks on an explicit local decision, so an unattended daemon
    /// rejects it rather than silently trusting whoever asked.
    pub async fn accept_incoming_peer_channel(
        &self,
        channel: Box<dyn Channel>,
        peer_addr: Option<SocketAddr>,
    ) -> Result<IncomingPeerConnection, ChannelError> {
        let (mut session, peer_key) =
            inbound_step(self.security.accept(channel, &self.identity)).await?;
        let peer_public_key = peer_key.to_vec();

        // The trust check itself is unchanged in the insecure profile:
        // an unknown peer must still go through (auto-accepted) pairing
        // so it lands in the device list and can be switched to. What the
        // profile changes is only *how* the session was established
        // (plaintext) and that pairing needs no prompt.
        let trust = TrustGate::new(self.storage.clone());
        if trust.is_trusted(&peer_public_key).await {
            let device_id = device_id_from_public_key(&peer_public_key);
            crate::hop_note!(
                stage = "peer_accept_trusted",
                role = "responder",
                peer = %device_id.0,
                "inbound peer connection is an already-trusted device; handing off to the pipeline"
            );
            // A peer this device refused dials again only after its role
            // changed: dial it back. When this side is the designated
            // dialer (`connection_precedence`) this inbound connection is
            // dropped, and without this the pair would never relink.
            self.refused_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&device_id);
            return Ok(IncomingPeerConnection::TrustedPeer(
                session,
                device_id,
                self.connection_precedence(&peer_public_key),
            ));
        }

        crate::hop_note!(
            stage = "peer_accept_pairing",
            role = "responder",
            "inbound peer connection is not yet trusted; treating it as a pairing attempt"
        );
        self.accept_pairing_over(session.as_mut(), peer_public_key, peer_addr)
            .await?;
        Ok(IncomingPeerConnection::HandledAsPairing)
    }

    /// Which of two simultaneously-established connections to the same
    /// peer both sides should keep.
    ///
    /// Two paired daemons starting together both dial each other at once
    /// (discovery announces immediately on startup), so each ends up
    /// with two connections to the other: one it opened, one it
    /// accepted. Without a rule they agree on, each side independently
    /// keeps "the one I opened" and drops the other's — killing *both*
    /// connections and leaving the pair unable to talk at all.
    ///
    /// The rule: keep the connection opened by whichever side has the
    /// numerically smaller identity public key. Both ends know both keys
    /// once the handshake completes, and the comparison is symmetric, so
    /// they always reach the same verdict — one connection survives,
    /// exactly one is dropped. Keys are unique per device (H1), so this
    /// can't tie.
    fn connection_precedence(&self, peer_public_key: &[u8]) -> ConnectionPrecedence {
        if self.identity.public_key_bytes().as_slice() < peer_public_key {
            // We're the designated dialer, so our *outbound* connection
            // is the one to keep — this inbound one loses.
            ConnectionPrecedence::Redundant
        } else {
            ConnectionPrecedence::Preferred
        }
    }

    /// The outbound counterpart to [`Self::accept_incoming_peer_channel`]:
    /// given a live-discovered peer's address, negotiates a `Channel`
    /// (`G6`) and runs the Noise handshake as initiator to find out who's
    /// actually there, purely by proven identity — never by the
    /// self-reported name a discovery announce carries, per this
    /// codebase's own standing rule that a name is never a safe way to
    /// pick out a specific device. Returns `Some` only when that identity
    /// is already a paired device, i.e. this is a reconnect to maintain,
    /// not a fresh peer to surface through the pairing flow (that path
    /// stays `note_discovered_peer`'s job, unaffected by this method).
    /// Bounded by [`DIAL_TIMEOUT`] end to end: a discovery announce is
    /// unauthenticated, so anything on the network can name an address
    /// that accepts TCP and then simply never completes the Noise
    /// handshake. Without a deadline that stalls this call forever, and
    /// with it a caller that awaits it.
    pub async fn dial_if_trusted(
        &self,
        address: ChannelAddress,
    ) -> Option<(Box<dyn Channel>, DeviceId, ConnectionPrecedence)> {
        if !self.may_dial() {
            return None;
        }
        // A daemon that has never paired with anything has nothing to
        // reconnect to — skip the whole dial (a TCP connect plus a full
        // Noise handshake, repeated for every discovered peer on every
        // announce tick) rather than run it only to fail the trust check
        // at the end. This is the common case for two fresh daemons on a
        // LAN before the user has paired them through the UI.
        let trust = TrustGate::new(self.storage.clone());
        if !trust.has_any_trusted().await {
            crate::hop!(
                stage = "dial_skip",
                role = "initiator",
                address = ?address,
                "no paired devices yet; not dialing this discovered peer"
            );
            return None;
        }

        let dial = async {
            let channel = negotiate::connect_best_available(std::slice::from_ref(&address))
                .await
                .ok()?;
            self.security.initiate(channel, &self.identity).await.ok()
        };
        let (mut session, peer_key) = match tokio::time::timeout(DIAL_TIMEOUT, dial).await {
            Ok(Some(pair)) => pair,
            Ok(None) => {
                self.note_dial_failure(
                    &address,
                    "could not connect or finish the secure handshake (is a firewall blocking it?)",
                );
                crate::hop_note!(
                    stage = "dial_failed",
                    role = "initiator",
                    address = ?address,
                    "could not connect or complete the session handshake with this peer"
                );
                return None;
            }
            Err(_) => {
                self.note_dial_failure(&address, "timed out before the secure handshake finished");
                crate::hop_note!(
                    stage = "dial_timeout",
                    role = "initiator",
                    address = ?address,
                    "dial timed out before the handshake completed"
                );
                return None;
            }
        };
        let peer_public_key = peer_key.to_vec();
        if self
            .dial_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&format!("{address:?}"))
            .is_some()
        {
            tracing::info!(target: "flow", "[NET] reached {address:?} again");
        }

        if !trust.is_trusted(&peer_public_key).await {
            let _ = session.close().await;
            crate::hop_note!(
                stage = "dial_untrusted",
                role = "initiator",
                address = ?address,
                "dialed peer's identity is not in the trust store; dropping"
            );
            return None;
        }
        let device_id = device_id_from_public_key(&peer_public_key);
        if let ChannelAddress::Tcp(addr) = &address {
            self.note_peer_address(&device_id, *addr).await;
        }
        crate::hop_note!(
            stage = "dial_trusted",
            role = "initiator",
            peer = %device_id.0,
            "outbound dial reached an already-trusted peer; will run the pipeline"
        );
        // Inverted relative to the inbound case: `connection_precedence`
        // answers "should the connection *they* opened win," so for one
        // we opened ourselves the verdict flips.
        let precedence = match self.connection_precedence(&peer_public_key) {
            ConnectionPrecedence::Preferred => ConnectionPrecedence::Redundant,
            ConnectionPrecedence::Redundant => ConnectionPrecedence::Preferred,
        };
        Some((session, device_id, precedence))
    }

    /// Logs why redialling `address` failed, once per distinct reason.
    fn note_dial_failure(&self, address: &ChannelAddress, reason: &'static str) {
        let key = format!("{address:?}");
        let previous = self
            .dial_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, reason);
        if previous != Some(reason) {
            tracing::warn!(
                target: "flow",
                "[NET] cannot reach paired computer at {address:?}: {reason}; will keep retrying"
            );
        }
    }

    /// A stable, per-daemon identifier for `main.rs`'s discovery
    /// announces to tag themselves with, so a broadcast echoing back to
    /// this same host is recognizable as our own rather than treated as
    /// a newly discovered peer (see `discovery::tcp`'s `Announce`).
    ///
    /// This daemon's `H1` identity public key, hex-encoded: unique by
    /// construction and already persisted, so no second identifier has
    /// to be invented or stored. Note this deliberately *publishes* the
    /// public key on the local network — public keys are not secrets,
    /// and the peer listener proves possession of the matching private
    /// key via Noise before anything is trusted, so a copied id buys an
    /// attacker nothing beyond being ignored by the daemon it copied.
    /// Signalled whenever this computer should announce itself now.
    pub fn announce_requests(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.announce_now)
    }

    pub fn local_instance_id(&self) -> String {
        hex_encode(&self.identity.public_key_bytes())
    }

    /// This device's own name/OS as recorded for [`LOCAL_DEVICE_ID`] —
    /// exposed for `main.rs`'s discovery-announce loop, which needs to
    /// advertise this daemon's real name/OS rather than a hardcoded
    /// placeholder.
    pub async fn local_device_identity(&self) -> (String, HostOs) {
        self.local_device_identity_inner().await
    }

    /// Moves the pairing session to `Failed` with `message`, unless it
    /// has already moved on (e.g. `cancel_pairing` raced it back to
    /// `Idle`), and schedules the same `Failed -> Idle` timer
    /// `Paired -> Idle` uses.
    async fn fail_pairing(&self, message: String) {
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage != PairingStage::Requesting {
                return;
            }
            state.pairing_session.stage = PairingStage::Failed;
            state.pairing_session.error = Some(message);
        }
        self.take_pairing_timer().await;
        self.emit_pairing_session().await;
        self.schedule_terminal_to_idle(PairingStage::Failed).await;
    }

    /// Spawns the `expected -> Idle` timer (`Paired -> Idle` or
    /// `Failed -> Idle`) and installs it as the pending pairing timer.
    async fn schedule_terminal_to_idle(&self, expected: PairingStage) {
        let service = self.clone();
        let handle = tokio::spawn(async move { service.on_terminal_elapsed(expected).await });
        self.set_pairing_timer(handle).await;
    }

    /// `Paired -> Idle` or `Failed -> Idle`, automatically, after
    /// `PAIRING_TERMINAL_TO_IDLE` — matches
    /// `MockDaemonRepository.pairWithCandidate`'s innermost `_later` for
    /// the `Paired` case; the `Failed` case is this task's own addition,
    /// since the mock-only flow never reaches `Failed` on its own.
    async fn on_terminal_elapsed(&self, expected: PairingStage) {
        tokio::time::sleep(PAIRING_TERMINAL_TO_IDLE).await;
        {
            let mut state = self.state.write().await;
            if state.pairing_session.stage != expected {
                return;
            }
            state.pairing_session = PairingSession::idle();
        }
        self.take_pairing_timer().await;
        self.emit_pairing_session().await;
    }

    async fn emit_pairing_session(&self) {
        let session = self.state.read().await.pairing_session.clone();
        self.pairing_session_tx.send_replace(session);
    }

    async fn emit_devices(&self) {
        let devices = devices_list(&*self.state.read().await);
        self.devices_tx.send_replace(devices);
    }

    /// Installs `handle` as the pending pairing timer.
    async fn set_pairing_timer(&self, handle: JoinHandle<()>) {
        *self.pairing_timer.lock().await = Some(handle);
    }

    /// Clears the pending-timer slot without aborting — used by a timer
    /// callback clearing its own now-irrelevant reference once it has
    /// already run to completion.
    async fn take_pairing_timer(&self) -> Option<JoinHandle<()>> {
        self.pairing_timer.lock().await.take()
    }

    /// Clears and aborts whatever timer is pending, if any.
    async fn cancel_pending_timer(&self) {
        if let Some(handle) = self.take_pairing_timer().await {
            handle.abort();
        }
    }

    /// Sets the switch-key binding. It must be usable on its own
    /// ([`SwitchKeyBinding::check`]) and differ from the return-home key.
    #[tracing::instrument(skip(self))]
    pub async fn set_switch_key(&self, binding: SwitchKeyBinding) -> Result<(), FlowError> {
        self.apply_settings_patch(SettingsPatch {
            switch_key: Some(binding),
            ..Default::default()
        })
        .await
    }

    /// Merges `patch` into the current settings (only the `Some` fields
    /// change), matching `FlowSettings::apply_patch`.
    #[tracing::instrument(skip(self))]
    pub async fn update_settings(&self, mut patch: SettingsPatch) -> Result<(), FlowError> {
        // Refuse a bad shortcut before the role changes, not halfway through.
        check_shortcuts(&self.state.read().await.settings, &patch)?;
        if let Some(role) = patch.role.take() {
            self.set_role(role).await?;
        }
        self.apply_settings_patch(patch).await
    }

    /// Restores [`FlowSettings::defaults`] exactly (the read-only keymap
    /// path stays as the engine set it).
    #[tracing::instrument(skip(self))]
    pub async fn reset_settings(&self) -> Result<(), FlowError> {
        let role = FlowSettings::defaults().role;
        self.set_role(role).await?;
        let defaults = {
            let mut state = self.state.write().await;
            let mut defaults = FlowSettings::defaults();
            defaults.keymap_overrides_path = state.settings.keymap_overrides_path.clone();
            state.settings = defaults.clone();
            defaults
        };
        self.persist_settings(defaults.clone()).await;
        self.router.apply_settings(&defaults);
        self.settings_tx.send_replace(defaults);
        Ok(())
    }

    async fn apply_settings_patch(&self, patch: SettingsPatch) -> Result<(), FlowError> {
        let settings = {
            let mut state = self.state.write().await;
            check_shortcuts(&state.settings, &patch)?;
            state.settings.apply_patch(patch);
            state.settings.clone()
        };
        self.persist_settings(settings.clone()).await;
        self.router.apply_settings(&settings);
        self.settings_tx.send_replace(settings);
        Ok(())
    }

    /// Reissues a connection attempt after the link has been given up on
    /// — `docs/contracts/daemon-ipc.md`'s `disconnected --(user
    /// retries)--> connecting` and `error --(user retries)--> connecting`
    /// transitions. Only moves the state to `Connecting`, never straight
    /// to `Connected`: an ordinary trusted-peer reconnect is discovered
    /// and dialed automatically the same way the original connection
    /// was (`main.rs`'s discovery loop calls `dial_if_trusted` on every
    /// announce, independent of this command), so this command's job is
    /// only to give the user an honest "trying again" signal rather than
    /// one that claims the link is already back before it is.
    #[tracing::instrument(skip(self))]
    pub async fn retry_connection(&self) -> Result<(), FlowError> {
        let current = *self.link_state_tx.borrow();
        if !matches!(
            current,
            DaemonLinkState::Disconnected | DaemonLinkState::Error
        ) {
            return Err(FlowError::LinkNotRecoverable(current));
        }
        self.redial_paused.store(false, Ordering::Relaxed);
        self.link_state_tx.send_replace(DaemonLinkState::Connecting);
        // Retry means now: dial every paired computer and announce.
        self.redial_now.notify_one();
        self.announce_now.notify_one();
        Ok(())
    }
}

/// Decrements the connected-client count when dropped.
pub struct IpcClientGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for IpcClientGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

fn diagnostics_of(
    router: &InputRouter,
    dropped_remote: &AtomicU64,
    started: std::time::Instant,
    peer_port: u16,
) -> Diagnostics {
    let stats = router.stats();
    let mut diagnostics = Diagnostics::from_samples(
        stats.switch_latencies_ms,
        stats.events_forwarded,
        stats.events_dropped + dropped_remote.load(Ordering::Relaxed),
        started.elapsed().as_secs(),
    );
    if peer_port != 0 {
        diagnostics.local_addresses = local_addresses(peer_port);
    }
    diagnostics
}

/// The LAN IPv4 addresses another computer can reach this one on, as a
/// person would type them: loopback and link-local (169.254/16, no DHCP)
/// are left out.
fn local_addresses(peer_port: u16) -> Vec<String> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut out: Vec<String> = interfaces
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() && !v4.ip.is_link_local() => {
                Some(v4.ip)
            }
            _ => None,
        })
        .map(|ip| {
            if peer_port == flow_core::channel::PEER_PORT {
                ip.to_string()
            } else {
                format!("{ip}:{peer_port}")
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Why an outgoing pairing attempt failed, step by step. Each one has its
/// own message for the person and its own log line.
#[derive(Debug)]
enum PairingFailure {
    /// The connection was refused or the address is unreachable.
    ConnectRefused(ChannelError),
    /// Nothing answered: typically a firewall silently dropping it.
    ConnectTimedOut,
    Handshake(ChannelError),
    HandshakeTimedOut,
    /// The other computer closed the connection while we waited.
    ClosedBeforeAnswer(ChannelError),
    NoAnswer,
}

/// One pairing connect attempt, bounded by [`PAIRING_CONNECT_TIMEOUT`].
async fn connect_for_pairing(address: &ChannelAddress) -> Result<Box<dyn Channel>, PairingFailure> {
    match tokio::time::timeout(
        PAIRING_CONNECT_TIMEOUT,
        negotiate::connect_best_available(std::slice::from_ref(address)),
    )
    .await
    {
        Ok(Ok(channel)) => Ok(channel),
        Ok(Err(err)) => {
            if err == ChannelError::NoRoute {
                tracing::info!(
                    target: "flow",
                    "[PAIR] no route to {address:?} yet (macOS: waiting for Local Network access?); retrying"
                );
            }
            Err(PairingFailure::ConnectRefused(err))
        }
        Err(_) => Err(PairingFailure::ConnectTimedOut),
    }
}

impl PairingFailure {
    /// How long a pairing connect that failed like this is retried.
    fn connect_retry_window(&self) -> Duration {
        match self {
            Self::ConnectRefused(ChannelError::NoRoute) => PAIRING_NO_ROUTE_RETRY_WINDOW,
            Self::ConnectRefused(_) => PAIRING_REFUSED_RETRY_WINDOW,
            // Already waited a full connect timeout; nothing answers.
            _ => Duration::ZERO,
        }
    }

    fn log_detail(&self) -> String {
        match self {
            Self::ConnectRefused(err) => format!("connect failed: {err}"),
            Self::ConnectTimedOut => format!(
                "connect timed out after {}s (no answer; a firewall dropping it?)",
                PAIRING_CONNECT_TIMEOUT.as_secs()
            ),
            Self::Handshake(err) => format!("secure handshake failed: {err}"),
            Self::HandshakeTimedOut => "secure handshake timed out".to_string(),
            Self::ClosedBeforeAnswer(err) => {
                format!("the peer closed the connection before deciding: {err}")
            }
            Self::NoAnswer => "no decision arrived in time".to_string(),
        }
    }

    fn message(&self, name: &str, address: &ChannelAddress) -> String {
        let at = match address {
            ChannelAddress::Tcp(addr) => format!(" at {addr}"),
            _ => String::new(),
        };
        match self {
            Self::ConnectRefused(ChannelError::NoRoute) => no_route_message(name, &at),
            Self::ConnectRefused(_) => format!(
                "Couldn’t connect to {name}{at}. Make sure Flow is open on {name}, then try again."
            ),
            Self::ConnectTimedOut => format!(
                "{name}{at} didn’t answer. Its firewall is probably blocking Flow: open Flow on {name} and finish its setup, then try again."
            ),
            Self::Handshake(_) | Self::HandshakeTimedOut => format!(
                "The secure connection to {name} couldn’t be set up. Make sure both computers run the same version of Flow, then try again."
            ),
            Self::ClosedBeforeAnswer(_) => format!(
                "{name} closed the connection before answering. Try again, and accept the request on {name} when it appears."
            ),
            Self::NoAnswer => format!(
                "{name} didn’t answer in time. Try again, and accept the request on {name} when it appears."
            ),
        }
    }
}

/// What to say when this computer had no route to the other one.
fn no_route_message(name: &str, at: &str) -> String {
    if cfg!(target_os = "macos") {
        format!(
            "macOS is blocking Flow from your local network, so it can’t reach {name}{at}. \
             Turn Flow on in System Settings › Privacy & Security › Local Network, then try again. \
             Pairing from {name} works too."
        )
    } else {
        format!(
            "There’s no route to {name}{at}: a firewall is rejecting Flow, or the computers are on \
             different networks. Open Flow on {name} and finish its setup, then try again."
        )
    }
}

/// A claimed link slot (see [`DaemonService::register_link`]): the
/// outbox the router and service write to, the inbox the link task drains,
/// and the claim itself, released on drop.
pub struct LinkRegistration {
    pub outbox: tokio::sync::mpsc::UnboundedSender<LinkOut>,
    pub inbox: tokio::sync::mpsc::UnboundedReceiver<LinkOut>,
    device_id: DeviceId,
    links: Arc<std::sync::Mutex<HashMap<DeviceId, LinkEntry>>>,
}

impl Drop for LinkRegistration {
    fn drop(&mut self) {
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.device_id);
    }
}

/// A real paired device's stable identity: derived from its proven `H1`
/// public key, not its self-reported name — multiple machines can
/// legitimately advertise the same display name (`docs/archive/tasks/daemon-todos.json`'s
/// review gap #4: "MacBook Pro" / "MacBook Pro" / "MacBook Pro" are not
/// the same trust identity just because they share a name), but two
/// public keys are never accidentally equal.
/// Parses what a person typed to reach another computer: an IPv4/IPv6
/// address or host name, optionally with `:port` (default 47825), and
/// resolves it to one socket address (IPv4 preferred: Flow listens on
/// IPv4).
async fn resolve_peer_address(typed: &str) -> Result<SocketAddr, FlowError> {
    let invalid = || FlowError::InvalidAddress(typed.to_string());
    if typed.is_empty() || typed.contains(char::is_whitespace) || typed.contains('/') {
        return Err(invalid());
    }
    if let Ok(addr) = typed.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = typed.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, flow_core::channel::PEER_PORT));
    }
    let (host, port) = match typed.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().map_err(|_| invalid())?),
        None => (typed, flow_core::channel::PEER_PORT),
    };
    if host.is_empty() {
        return Err(invalid());
    }
    let resolved: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| invalid())?
    .map_err(|_| invalid())?
    .collect();
    resolved
        .iter()
        .find(|a| a.is_ipv4())
        .or(resolved.first())
        .copied()
        .ok_or_else(invalid)
}

/// Whether a pairing candidate is a computer this one is already paired
/// with. A live candidate's id carries the identity it announced, which is
/// the hex public key a paired device's id is derived from.
fn is_paired_candidate(state: &ServiceState, candidate: &PairingCandidate) -> bool {
    match candidate.id.strip_prefix("live:") {
        Some(rest) if rest.len() == 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()) => state
            .devices
            .contains_key(&DeviceId(format!("pk:{}", rest.to_ascii_lowercase()))),
        _ => state.devices.values().any(|d| d.name == candidate.name),
    }
}

fn device_id_from_public_key(public_key: &[u8]) -> DeviceId {
    DeviceId(format!("pk:{}", hex_encode(public_key)))
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn current_host_os() -> HostOs {
    crate::platform_backend::native_host_os()
}

/// The permission state of a service with no platform attached (tests):
/// macOS starts ungranted so the permission flow can be exercised, the
/// others start granted. A real engine probes the OS instead
/// (`permissions::initial_permission`).
fn default_permission(host_os: HostOs) -> PermissionStatus {
    match host_os {
        HostOs::Macos => PermissionStatus {
            name: "Accessibility access".to_string(),
            granted: false,
            items: Vec::new(),
            one_click_setup: false,
            restart_required: false,
        },
        HostOs::Windows => PermissionStatus {
            name: "Input monitoring".to_string(),
            granted: true,
            items: Vec::new(),
            one_click_setup: false,
            restart_required: false,
        },
        HostOs::Linux => PermissionStatus {
            name: "Input device access".to_string(),
            granted: true,
            items: Vec::new(),
            one_click_setup: false,
            restart_required: false,
        },
    }
}

/// This machine's real hostname, for the local device's display name —
/// falls back to a generic label if the OS ever refuses to report one
/// (rare, and not worth failing daemon startup over a display string).
///
/// An explicit override (`FLOW_DEVICE_NAME` for the binary) exists so two
/// instances on one machine, which would otherwise report the identical
/// hostname, can be told apart in the UI.
fn local_hostname(name_override: Option<&str>) -> String {
    if let Some(name) = name_override.map(str::trim).filter(|n| !n.is_empty()) {
        return name.to_string();
    }
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "This device".to_string())
}

/// The real local device record [`ServiceState::from_storage`] seeds on
/// a fresh (empty) database: this machine's own real hostname and OS,
/// active, never removable — the one device every fresh install
/// legitimately has, as opposed to the fake remote devices
/// `mock_parity_device_records` seeds for tests.
fn real_local_device_record(options: &ServiceOptions) -> DeviceRecord {
    DeviceRecord {
        device: Device {
            id: DeviceId(LOCAL_DEVICE_ID.to_string()),
            name: local_hostname(options.device_name.as_deref()),
            os: options.host_os,
            state: DeviceState::Active,
            last_seen: Utc::now(),
            role: None,
            screen: None,
            link_error: None,
        },
        public_key: None,
        removable: false,
    }
}

/// The exact mock-parity 3-device seed data `MockDaemonRepository` also
/// ships — used only by [`ServiceState::seeded_for_test`], never by
/// production's [`ServiceState::from_storage`].
fn mock_parity_device_records() -> Vec<DeviceRecord> {
    let now = Utc::now();
    vec![
        DeviceRecord {
            device: Device {
                id: DeviceId(LOCAL_DEVICE_ID.to_string()),
                name: "MacBook".to_string(),
                os: HostOs::Macos,
                state: DeviceState::Active,
                last_seen: now,
                role: None,
                screen: None,
                link_error: None,
            },
            public_key: None,
            removable: false,
        },
        DeviceRecord {
            device: Device {
                id: DeviceId("d2".to_string()),
                name: "Work Laptop".to_string(),
                os: HostOs::Windows,
                state: DeviceState::Inactive,
                last_seen: now - ChronoDuration::minutes(2),
                role: None,
                screen: None,
                link_error: None,
            },
            public_key: None,
            removable: true,
        },
        DeviceRecord {
            device: Device {
                id: DeviceId("d3".to_string()),
                name: "Desktop".to_string(),
                os: HostOs::Linux,
                state: DeviceState::Disconnected,
                last_seen: now - ChronoDuration::days(3),
                role: None,
                screen: None,
                link_error: None,
            },
            public_key: None,
            removable: true,
        },
    ]
}

/// The exact mock-parity pairing-candidate seed data
/// `MockDaemonRepository` also ships — used only by
/// [`ServiceState::seeded_for_test`], never by production's
/// [`ServiceState::from_storage`] (whose `candidates_pool` starts empty;
/// real candidates only ever come from `note_discovered_peer`).
fn mock_parity_candidates() -> Vec<PairingCandidate> {
    vec![
        PairingCandidate {
            id: "cand-office-mini".to_string(),
            name: "Office Mac Mini".to_string(),
            os: HostOs::Macos,
            role: None,
        },
        PairingCandidate {
            id: "cand-studio-linux".to_string(),
            name: "Studio Linux".to_string(),
            os: HostOs::Linux,
            role: None,
        },
    ]
}

/// The shortcuts `patch` sets must each be usable
/// ([`SwitchKeyBinding::check`]), and the return-home key it leaves in
/// place must differ from the switch key (otherwise the switch key never
/// switches). Bindings the patch doesn't touch aren't re-checked, so a
/// binding stored by an older version never blocks an unrelated change.
fn check_shortcuts(current: &FlowSettings, patch: &SettingsPatch) -> Result<(), FlowError> {
    let usable = |binding: &SwitchKeyBinding| {
        binding.check().map_err(|problem| match problem {
            BindingProblem::Empty => FlowError::InvalidSwitchKey,
            BindingProblem::NeedsModifier => FlowError::SwitchKeyNeedsModifier,
        })
    };
    if let Some(switch) = &patch.switch_key {
        usable(switch)?;
    }
    if let Some(Some(home)) = &patch.return_home_key {
        usable(home)?;
    }
    if patch.switch_key.is_none() && !matches!(patch.return_home_key, Some(Some(_))) {
        return Ok(());
    }
    let switch = patch.switch_key.as_ref().unwrap_or(&current.switch_key);
    let home = match &patch.return_home_key {
        Some(home) => home.as_ref(),
        None => current.return_home_key.as_ref(),
    };
    if home.is_some_and(|home| home.same_keys(switch)) {
        return Err(FlowError::SwitchKeyConflict);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_linked_peer_is_recognised_by_its_announced_instance_id() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        assert!(!service.has_link_to_instance("abc123"));
        let registration = service
            .register_link(&DeviceId("pk:abc123".to_string()))
            .expect("slot is free");
        assert!(service.has_link_to_instance("abc123"));
        assert!(!service.has_link_to_instance("other"));
        drop(registration);
        assert!(!service.has_link_to_instance("abc123"));
    }

    use super::*;

    #[tokio::test]
    async fn fresh_database_seeds_the_mock_parity_devices() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let state = ServiceState::seeded_for_test(&storage).await;

        assert_eq!(state.devices.len(), 3);
        let local = &state.devices[&DeviceId(LOCAL_DEVICE_ID.to_string())];
        assert_eq!(local.name, "MacBook");
        assert_eq!(local.state, DeviceState::Active);

        // The seed's not-removable flag actually landed in storage, since
        // that's where B3's precondition checks will eventually read
        // trust/removability from for anything other than the hardcoded
        // LOCAL_DEVICE_ID fast path.
        let device_repo = DeviceRepo::new(storage);
        let local_record = device_repo
            .find_by_id(DeviceId(LOCAL_DEVICE_ID.to_string()))
            .await
            .expect("repo")
            .expect("local device persisted");
        assert!(!local_record.removable);

        assert_eq!(state.candidates_pool.len(), 2);
        assert_eq!(state.pairing_session, PairingSession::idle());
    }

    #[tokio::test]
    async fn a_previously_persisted_device_list_is_loaded_instead_of_reseeded() {
        let storage = Storage::open_in_memory().await.expect("open db");

        // Simulate a prior run that only ever paired one device.
        let device_repo = DeviceRepo::new(storage.clone());
        device_repo
            .upsert(DeviceRecord {
                device: Device {
                    id: DeviceId("only-device".to_string()),
                    name: "Solo".to_string(),
                    os: HostOs::Linux,
                    state: DeviceState::Active,
                    last_seen: Utc::now(),
                    role: None,
                    screen: None,
                    link_error: None,
                },
                public_key: None,
                removable: true,
            })
            .await
            .expect("repo");

        // The real (production) loader — proves the anti-reseed guarantee
        // that actually matters: a non-empty database is never seeded
        // over, mock or real.
        let state = ServiceState::from_storage(&storage, &ServiceOptions::default())
            .await
            .expect("state");

        assert_eq!(state.devices.len(), 1);
        assert!(state
            .devices
            .contains_key(&DeviceId("only-device".to_string())));
    }

    // --- Real (production) fresh-state behavior: the actual subject of
    // this task, "remove mock runtime data from Flow" — a fresh install
    // must show exactly the real local device, no fake remotes, no fake
    // pairing candidates, and no claimed connection until one really
    // exists. Every test above/below this block that uses
    // `DaemonService::new_seeded_for_test`/`ServiceState::seeded_for_test`
    // is deliberately still exercising the mock-parity fixture instead —
    // these are the ones that exercise what a real `flow-daemon` process
    // (`DaemonService::new`/`ServiceState::from_storage`, `main.rs`'s only
    // call site) actually does.

    #[tokio::test]
    async fn fresh_real_state_has_only_the_local_device_no_fake_remotes() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let state = ServiceState::from_storage(&storage, &ServiceOptions::default())
            .await
            .expect("state");

        assert_eq!(
            state.devices.len(),
            1,
            "a fresh real install must have exactly the local device, no \
             seeded fake remotes: {:?}",
            state.devices.values().map(|d| &d.name).collect::<Vec<_>>()
        );
        let local = &state.devices[&DeviceId(LOCAL_DEVICE_ID.to_string())];
        assert_eq!(local.state, DeviceState::Active);
        // The real machine's own identity, not the mock fixture's
        // hardcoded "MacBook"/macOS.
        assert_eq!(local.name, local_hostname(None));
        assert_eq!(local.os, current_host_os());

        let device_repo = DeviceRepo::new(storage);
        let local_record = device_repo
            .find_by_id(DeviceId(LOCAL_DEVICE_ID.to_string()))
            .await
            .expect("repo")
            .expect("local device persisted");
        assert!(!local_record.removable);
    }

    #[tokio::test]
    async fn fresh_real_state_starts_disconnected_with_no_seeded_candidates() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let state = ServiceState::from_storage(&storage, &ServiceOptions::default())
            .await
            .expect("state");

        assert_eq!(
            state.link_state,
            DaemonLinkState::Disconnected,
            "a fresh daemon has proven no real peer connection yet, so it \
             must not claim Connected"
        );
        assert!(
            state.candidates_pool.is_empty(),
            "production must never seed fake pairing candidates: {:?}",
            state.candidates_pool
        );
        assert_eq!(state.pairing_session, PairingSession::idle());
    }

    #[tokio::test]
    async fn starting_pairing_on_a_real_daemon_finds_no_candidates_without_real_discovery() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        let mut sessions = service.watch_pairing_session();
        let _ = sessions.borrow_and_update();

        service.start_pairing().await.expect("start pairing");
        sessions.changed().await.expect("searching update");
        assert_eq!(sessions.borrow_and_update().stage, PairingStage::Searching);

        sessions.changed().await.expect("found update");
        let found = sessions.borrow_and_update().clone();
        assert_eq!(found.stage, PairingStage::Found);
        assert!(
            found.candidates.is_empty(),
            "with no real peer ever discovered, Pair New Device must offer \
             nothing — not the mock's Office Mac Mini/Studio Linux: {:?}",
            found.candidates
        );
    }

    #[tokio::test]
    async fn pairing_with_a_computer_that_is_not_listening_says_why_and_where() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        // A port nothing listens on: the connection is refused at once.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);

        let mut sessions = service.watch_pairing_session();
        service.start_pairing().await.expect("start pairing");
        service
            .note_discovered_peer(DiscoveredPeer {
                name: "Linux Box".to_string(),
                os: HostOs::Linux,
                address: ChannelAddress::Tcp(addr),
                instance_id: None,
                role: None,
            })
            .await;
        let candidate = loop {
            let session = sessions.borrow_and_update().clone();
            if session.stage == PairingStage::Found {
                break session.candidates[0].id.clone();
            }
            sessions.changed().await.expect("update");
        };
        service.pair_with_candidate(&candidate).await.expect("pair");
        let failed = loop {
            let session = sessions.borrow_and_update().clone();
            if session.stage == PairingStage::Failed {
                break session;
            }
            tokio::time::timeout(Duration::from_secs(10), sessions.changed())
                .await
                .expect("pairing ends")
                .expect("update");
        };
        let error = failed.error.expect("a reason");
        assert!(
            error.contains("Linux Box") && error.contains(&addr.to_string()),
            "names the computer and where it was tried: {error}"
        );
        assert!(!error.contains("connection lost") && !error.contains("pairing failed:"));
    }

    fn announced(name: &str, instance: char) -> DiscoveredPeer {
        DiscoveredPeer {
            name: name.to_string(),
            os: HostOs::Macos,
            address: ChannelAddress::Tcp("127.0.0.1:9".parse().unwrap()),
            instance_id: Some(instance.to_string().repeat(64)),
            role: Some(Role::Controlled),
        }
    }

    async fn found_candidates(service: &DaemonService) -> Vec<PairingCandidate> {
        service.start_pairing().await.expect("start pairing");
        let mut sessions = service.watch_pairing_session();
        loop {
            let current = sessions.borrow_and_update().clone();
            if current.stage == PairingStage::Found {
                return current.candidates;
            }
            sessions.changed().await.expect("session update");
        }
    }

    #[tokio::test]
    async fn typed_addresses_parse_with_the_default_port_and_bad_ones_are_refused() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            resolve_peer_address("192.168.1.20").await.unwrap(),
            at("192.168.1.20:47825")
        );
        assert_eq!(
            resolve_peer_address("10.0.0.7:5000").await.unwrap(),
            at("10.0.0.7:5000")
        );
        assert_eq!(
            resolve_peer_address("[::1]").await.unwrap(),
            at("[::1]:47825")
        );
        assert_eq!(resolve_peer_address("localhost:9").await.unwrap().port(), 9);
        for bad in ["", "two words", "10.0.0.7:port", "http://10.0.0.7", ":5000"] {
            let err = resolve_peer_address(bad).await.unwrap_err();
            assert_eq!(err.code(), "invalid_address", "{bad:?}");
        }
    }

    #[test]
    fn local_addresses_leave_out_loopback_and_show_a_non_default_port() {
        for listed in local_addresses(flow_core::channel::PEER_PORT) {
            let ip: std::net::Ipv4Addr = listed.parse().expect("bare IPv4 on the default port");
            assert!(!ip.is_loopback() && !ip.is_link_local());
        }
        for listed in local_addresses(5000) {
            assert!(listed.ends_with(":5000"), "{listed}");
        }
    }

    #[tokio::test]
    async fn a_computer_that_stops_announcing_leaves_the_pairing_list() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        service
            .note_discovered_peer(announced("Gone Mac", 'a'))
            .await;
        service
            .note_discovered_peer(announced("Here Mac", 'b'))
            .await;
        assert_eq!(found_candidates(&service).await.len(), 2);

        // "Here Mac" announces again; "Gone Mac" does not.
        service.prune_candidates_older_than(Duration::ZERO).await;
        service
            .note_discovered_peer(announced("Here Mac", 'b'))
            .await;
        let names: Vec<String> = service
            .watch_pairing_session()
            .borrow()
            .candidates
            .iter()
            .map(|c| c.name.clone())
            .collect();
        assert_eq!(names, vec!["Here Mac".to_string()]);
    }

    #[tokio::test]
    async fn a_paired_computer_is_not_offered_again_even_under_a_new_name() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        let key = "c".repeat(64);
        {
            let mut state = service.state.write().await;
            let id = DeviceId(format!("pk:{key}"));
            let mut device = state.devices.values().next().expect("local device").clone();
            device.id = id.clone();
            device.name = "Old Name".to_string();
            state.devices.insert(id, device);
        }
        service
            .note_discovered_peer(announced("New Name", 'c'))
            .await;
        service
            .note_discovered_peer(announced("Old Name", 'd'))
            .await;
        let listed = found_candidates(&service).await;
        // The paired identity is hidden; a stranger that merely shares the
        // paired computer's old name is still offered.
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Old Name");
        assert_eq!(listed[0].role, Some(Role::Controlled));
    }

    #[tokio::test]
    async fn a_real_discovered_peer_is_the_only_pairing_candidate_offered() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        let mut sessions = service.watch_pairing_session();
        let _ = sessions.borrow_and_update();

        service.start_pairing().await.expect("start pairing");
        sessions.changed().await.expect("searching update");

        let peer = DiscoveredPeer {
            name: "Real Linux Box".to_string(),
            os: HostOs::Linux,
            address: ChannelAddress::Tcp("127.0.0.1:9".parse().unwrap()),
            instance_id: None,
            role: None,
        };
        service.note_discovered_peer(peer.clone()).await;

        sessions.changed().await.expect("found update");
        let found = sessions.borrow_and_update().clone();
        assert_eq!(found.stage, PairingStage::Found);
        assert_eq!(
            found.candidates.iter().map(|c| &c.name).collect::<Vec<_>>(),
            vec![&peer.name],
            "only the real discovered peer should be offered, no mock \
             candidates mixed in: {:?}",
            found.candidates
        );
    }

    #[tokio::test]
    async fn a_real_paired_device_survives_a_restart() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage.clone()).await.expect("service");

        let device_repo = DeviceRepo::new(storage.clone());
        device_repo
            .upsert(DeviceRecord {
                device: Device {
                    id: DeviceId("pk:real-peer".to_string()),
                    name: "Real Windows PC".to_string(),
                    os: HostOs::Windows,
                    state: DeviceState::Connected,
                    last_seen: Utc::now(),
                    role: None,
                    screen: None,
                    link_error: None,
                },
                public_key: Some(vec![7; 32]),
                removable: true,
            })
            .await
            .expect("repo");

        // Simulate a restart against the same database — the real
        // production path, not the mock fixture.
        drop(service);
        let reloaded = ServiceState::from_storage(&storage, &ServiceOptions::default())
            .await
            .expect("state");

        assert_eq!(
            reloaded.devices.len(),
            2,
            "local device + the real paired one"
        );
        assert!(reloaded
            .devices
            .contains_key(&DeviceId("pk:real-peer".to_string())));
    }

    #[tokio::test]
    async fn removing_a_real_device_persists_across_a_restart() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage.clone()).await.expect("service");

        let device_repo = DeviceRepo::new(storage.clone());
        device_repo
            .upsert(DeviceRecord {
                device: Device {
                    id: DeviceId("pk:removable-peer".to_string()),
                    name: "Removable Peer".to_string(),
                    os: HostOs::Linux,
                    state: DeviceState::Connected,
                    last_seen: Utc::now(),
                    role: None,
                    screen: None,
                    link_error: None,
                },
                public_key: Some(vec![9; 32]),
                removable: true,
            })
            .await
            .expect("repo");
        // Reload so the service's in-memory state actually sees the device
        // just inserted directly through the repo above.
        drop(service);
        let service = DaemonService::new(storage.clone()).await.expect("service");

        service
            .remove_device("pk:removable-peer")
            .await
            .expect("remove the real peer");

        drop(service);
        let reloaded = ServiceState::from_storage(&storage, &ServiceOptions::default())
            .await
            .expect("state");
        assert!(
            !reloaded
                .devices
                .contains_key(&DeviceId("pk:removable-peer".to_string())),
            "a removed device must never reappear on restart, real or not"
        );
    }

    #[tokio::test]
    async fn removing_the_last_paired_device_drops_link_state_to_disconnected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        DeviceRepo::new(storage.clone())
            .upsert(DeviceRecord {
                device: Device {
                    id: DeviceId("pk:only-peer".to_string()),
                    name: "Only Peer".to_string(),
                    os: HostOs::Linux,
                    state: DeviceState::Connected,
                    last_seen: Utc::now(),
                    role: None,
                    screen: None,
                    link_error: None,
                },
                public_key: Some(vec![7; 32]),
                removable: true,
            })
            .await
            .expect("repo");
        let service = DaemonService::new(storage).await.expect("service");
        // Simulate the peer pipeline having marked the link healthy.
        service.set_link_state(DaemonLinkState::Connected);

        service
            .remove_device("pk:only-peer")
            .await
            .expect("remove the only paired peer");

        assert_eq!(
            *service.watch_link_state().borrow(),
            DaemonLinkState::Disconnected,
            "removing the last paired device must stop the UI showing a live link to it"
        );
    }

    #[tokio::test]
    async fn fresh_state_permission_matches_this_platform() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");
        let permission = service.watch_permission().borrow().clone();

        // macOS is the only platform whose input capture the UI can
        // actually gate on a user grant; Windows/Linux need nothing the
        // app can do, so they must not start out asking.
        match current_host_os() {
            HostOs::Macos => {
                assert!(!permission.granted);
                assert_eq!(permission.name, "Accessibility access");
            }
            HostOs::Windows | HostOs::Linux => {
                assert!(
                    permission.granted,
                    "non-macOS platforms must not present an unsatisfiable permission prompt"
                );
            }
        }
    }

    /// The guard the task explicitly asked for: this must fail if
    /// production's `DaemonService::new`/`ServiceState::from_storage` are
    /// ever pointed back at the mock-parity fixture
    /// (`seeded_for_test`/`mock_parity_device_records`/
    /// `mock_parity_candidates`). If someone "fixes a bug" by swapping
    /// `from_storage` for `seeded_for_test` inside `DaemonService::new`,
    /// this is what catches it.
    #[tokio::test]
    async fn production_init_never_seeds_mock_parity_data() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new(storage).await.expect("service");

        let devices = service.watch_devices().borrow().clone();
        assert_eq!(
            devices.len(),
            1,
            "production seeded more than the real local device: {devices:?}"
        );
        assert!(
            !devices
                .iter()
                .any(|d| d.name == "Work Laptop" || d.name == "Desktop"),
            "production must never seed the mock-parity fake remote devices: {devices:?}"
        );

        assert_eq!(
            *service.watch_link_state().borrow(),
            DaemonLinkState::Disconnected,
            "production must never claim Connected before a real peer link exists"
        );
    }

    #[tokio::test]
    async fn a_subscriber_immediately_sees_the_seeded_state_with_no_prior_emit() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        // No emit has happened yet — a fresh subscriber must still see the
        // seeded value, proving late-subscribe replay (the exact bug class
        // the old mock's async*-based _StateChannel hit before its
        // Stream.multi rewrite).
        let devices = service.watch_devices().borrow().clone();
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].id, DeviceId("d1".to_string()));

        assert_eq!(
            *service.watch_link_state().borrow(),
            DaemonLinkState::Connected
        );
        assert_eq!(
            *service.watch_pairing_session().borrow(),
            PairingSession::idle()
        );
        assert_eq!(*service.watch_settings().borrow(), FlowSettings::defaults());
        assert!(!service.watch_permission().borrow().granted);
    }

    #[tokio::test]
    async fn each_subscriber_gets_its_own_receiver_all_seeing_the_same_replayed_value() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        let a = service.watch_devices();
        let b = service.watch_devices();
        assert_eq!(a.borrow().len(), b.borrow().len());
    }

    async fn seeded() -> DaemonService {
        let storage = Storage::open_in_memory().await.expect("open db");
        DaemonService::new_seeded_for_test(storage).await
    }

    /// Brings a controlled peer's link up the way a real link does.
    /// Takes the arrangement(s) a controller sends as soon as a controlled
    /// peer links up, so a test can wait for the message it is about.
    fn skip_arrangement(registration: &mut LinkRegistration) {
        while let Ok(message) = registration.inbox.try_recv() {
            assert!(
                matches!(message, LinkOut::Arrangement { .. }),
                "{message:?}"
            );
        }
    }

    async fn connect_peer(service: &DaemonService, id: &str, role: Role) -> LinkRegistration {
        // (`connect_peer_for_test` is the controlled-peer shorthand.)
        let id = DeviceId(id.to_string());
        let registration = service.register_link(&id).expect("slot is free");
        let peer = PeerInfo {
            role,
            os: HostOs::Windows,
            screen: ScreenSize {
                width: 1000,
                height: 800,
            },
            device_name: String::new(),
        };
        service
            .link_up(&id, &peer, registration.outbox.clone())
            .await;
        registration
    }

    async fn next_devices(
        watch: &mut watch::Receiver<Vec<Device>>,
        mut done: impl FnMut(&[Device]) -> bool,
    ) -> Vec<Device> {
        loop {
            let current = watch.borrow_and_update().clone();
            if done(&current) {
                return current;
            }
            tokio::time::timeout(Duration::from_secs(5), watch.changed())
                .await
                .expect("devices should change")
                .expect("sender alive");
        }
    }

    fn active_ids(devices: &[Device]) -> Vec<String> {
        devices
            .iter()
            .filter(|d| d.state == DeviceState::Active)
            .map(|d| d.id.0.clone())
            .collect()
    }

    #[tokio::test]
    async fn switching_to_a_missing_or_unlinked_device_is_rejected() {
        let service = seeded().await;

        assert_eq!(
            service.switch_to("no-such-device").await,
            Err(FlowError::DeviceNotFound(DeviceId(
                "no-such-device".to_string()
            )))
        );
        // d2 is paired but has no live link.
        assert_eq!(
            service.switch_to("d2").await,
            Err(FlowError::DeviceNotSwitchable(DeviceId("d2".to_string())))
        );
    }

    #[tokio::test]
    async fn switching_makes_exactly_the_active_screens_device_active() {
        let service = seeded().await;
        let mut registration = connect_peer(&service, "d2", Role::Controlled).await;
        skip_arrangement(&mut registration);
        let mut watch = service.watch_devices();

        service.switch_to("d2").await.expect("switch to d2");
        let devices = next_devices(&mut watch, |d| active_ids(d) == ["d2"]).await;
        assert_eq!(
            devices.iter().find(|d| d.id.0 == "d1").unwrap().state,
            DeviceState::Inactive
        );
        assert!(matches!(
            registration.inbox.recv().await,
            Some(LinkOut::Enter { .. })
        ));
        assert_eq!(
            service.watch_control_state().borrow().active_screen,
            ActiveScreen::Remote(DeviceId("d2".to_string()))
        );

        service.switch_to("local").await.expect("back home");
        next_devices(&mut watch, |d| active_ids(d) == ["d1"]).await;
        assert!(matches!(
            registration.inbox.recv().await,
            Some(LinkOut::Leave)
        ));
    }

    #[tokio::test]
    async fn the_hotkey_cycles_local_remote_local_and_the_peer_is_marked_active() {
        use flow_core::input::CaptureSink;
        let service = seeded().await;
        service
            .router()
            .set_debounce_window(std::time::Duration::ZERO);
        let _registration = connect_peer(&service, "d2", Role::Controlled).await;
        let mut watch = service.watch_devices();
        let press = || {
            InputEvent::Keyboard(flow_core::protocol::KeyboardEvent::KeyDown {
                key: "SCROLLLOCK".to_string(),
                modifiers: vec![],
                timestamp_ms: 0,
            })
        };

        service.router().on_event(&press());
        next_devices(&mut watch, |d| active_ids(d) == ["d2"]).await;
        service.router().on_event(&press());
        next_devices(&mut watch, |d| active_ids(d) == ["d1"]).await;
    }

    #[tokio::test]
    async fn losing_the_active_link_returns_home_and_marks_the_peer_disconnected() {
        let service = seeded().await;
        let _registration = connect_peer(&service, "d2", Role::Controlled).await;
        let mut watch = service.watch_devices();
        service.switch_to("d2").await.unwrap();
        next_devices(&mut watch, |d| active_ids(d) == ["d2"]).await;

        service.link_down(&DeviceId("d2".to_string()), None).await;

        let devices = next_devices(&mut watch, |d| active_ids(d) == ["d1"]).await;
        assert_eq!(
            devices.iter().find(|d| d.id.0 == "d2").unwrap().state,
            DeviceState::Disconnected
        );
    }

    #[tokio::test]
    async fn a_controlled_device_cannot_switch_but_can_release() {
        let service = seeded().await;
        service.set_role(Role::Controlled).await.expect("set role");
        assert_eq!(
            service.switch_to("local").await,
            Err(FlowError::NotController)
        );
        assert_eq!(
            service.release_control().await,
            Err(FlowError::NoController)
        );

        let mut registration = connect_peer(&service, "d2", Role::Controller).await;
        service.release_control().await.expect("release");
        assert_eq!(
            registration.inbox.recv().await,
            Some(LinkOut::ReleaseRequest)
        );
        assert_eq!(
            service.watch_control_state().borrow().controller_device_id,
            Some(DeviceId("d2".to_string()))
        );
    }

    #[tokio::test]
    async fn a_controller_cannot_release_control() {
        let service = seeded().await;
        assert_eq!(
            service.release_control().await,
            Err(FlowError::NotControlled)
        );
    }

    #[tokio::test]
    async fn changing_role_closes_live_links_and_is_persisted() {
        let service = seeded().await;
        let mut registration = connect_peer(&service, "d2", Role::Controlled).await;
        skip_arrangement(&mut registration);

        service.set_role(Role::Controlled).await.expect("set role");

        assert_eq!(
            registration.inbox.recv().await,
            Some(LinkOut::Close {
                reason: "role_changed".to_string()
            })
        );
        assert_eq!(service.watch_settings().borrow().role, Role::Controlled);
        assert_eq!(
            service.watch_control_state().borrow().role,
            Role::Controlled
        );
        let stored = SettingsRepo::new(service.storage.clone())
            .load()
            .await
            .expect("repo");
        assert_eq!(stored.role, Role::Controlled);
    }

    #[tokio::test]
    async fn peers_with_the_same_role_or_a_second_controller_are_refused() {
        let service = seeded().await;
        let peer = |role| PeerInfo {
            role,
            os: HostOs::Macos,
            screen: ScreenSize {
                width: 10,
                height: 10,
            },
            device_name: String::new(),
        };
        let d2 = DeviceId("d2".to_string());
        // Controller meets controller.
        assert_eq!(
            service.check_peer(&d2, &peer(Role::Controller)),
            Err("role_conflict")
        );
        assert_eq!(service.check_peer(&d2, &peer(Role::Controlled)), Ok(()));

        // A controlled device accepts exactly one controller.
        service.set_role(Role::Controlled).await.unwrap();
        let _first = connect_peer(&service, "d2", Role::Controller).await;
        assert_eq!(
            service.check_peer(&DeviceId("d3".to_string()), &peer(Role::Controller)),
            Err("role_conflict")
        );
        assert_eq!(service.check_peer(&d2, &peer(Role::Controller)), Ok(()));
    }

    #[tokio::test]
    async fn only_one_link_per_peer_can_be_registered() {
        let service = seeded().await;
        let id = DeviceId("d2".to_string());
        let first = service.register_link(&id).expect("first claim");
        assert!(service.register_link(&id).is_none());
        drop(first);
        assert!(service.register_link(&id).is_some());
    }

    #[tokio::test]
    async fn a_connected_peer_is_placed_to_the_right_of_this_screen_by_default() {
        let service = seeded().await;
        let _link = connect_peer(&service, "d2", Role::Controlled).await;

        let layout = service.watch_screen_layout().borrow().clone();
        let local = layout
            .placement(&DeviceId(LOCAL_DEVICE_ID.to_string()))
            .unwrap();
        let peer = layout.placement(&DeviceId("d2".to_string())).unwrap();
        assert_eq!(peer.x, local.x + local.width as i32);
        assert_eq!((peer.width, peer.height), (1000, 800));
        assert_eq!(layout.validate(), Ok(()));
    }

    #[tokio::test]
    async fn set_screen_layout_validates_persists_and_reaches_the_router() {
        use flow_core::control::layout::Placement;
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage.clone()).await;
        let local = DeviceId(LOCAL_DEVICE_ID.to_string());
        let d2 = DeviceId("d2".to_string());
        let stack = ScreenLayout {
            screens: vec![
                Placement {
                    device_id: local.clone(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                Placement {
                    device_id: d2.clone(),
                    x: 0,
                    y: 1080,
                    width: 1000,
                    height: 800,
                },
            ],
        };

        service
            .set_screen_layout(stack.clone())
            .await
            .expect("valid layout");

        assert_eq!(*service.watch_screen_layout().borrow(), stack);
        assert_eq!(
            LayoutRepo::new(storage).load().await.expect("repo"),
            Some(stack.clone())
        );

        let mut overlapping = stack.clone();
        overlapping.screens[1].y = 0;
        assert!(matches!(
            service.set_screen_layout(overlapping).await,
            Err(FlowError::InvalidLayout(_))
        ));
        let mut stranger = stack.clone();
        stranger.screens[1].device_id = DeviceId("nobody".to_string());
        assert!(matches!(
            service.set_screen_layout(stranger).await,
            Err(FlowError::InvalidLayout(_))
        ));
        assert_eq!(*service.watch_screen_layout().borrow(), stack);
    }

    #[tokio::test]
    async fn the_controller_sends_its_arrangement_when_a_peer_links_up_and_when_it_changes() {
        let service = seeded().await;
        let mut link = connect_peer(&service, "d2", Role::Controlled).await;
        let first = std::iter::from_fn(|| link.inbox.try_recv().ok()).last();
        assert!(matches!(
            first,
            Some(LinkOut::Arrangement { controller, controlled })
                if controller.x == 0 && controlled.x == controller.width as i32
        ));

        let local = DeviceId(LOCAL_DEVICE_ID.to_string());
        let below = ScreenLayout {
            screens: vec![
                Placement {
                    device_id: DeviceId("d2".to_string()),
                    x: 0,
                    y: 1080,
                    width: 1000,
                    height: 800,
                },
                Placement {
                    device_id: local,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ],
        };
        service.set_screen_layout(below).await.expect("valid");
        let sent = std::iter::from_fn(|| link.inbox.try_recv().ok()).last();
        assert!(matches!(
            sent,
            Some(LinkOut::Arrangement { controller, controlled })
                if controller.y == 0 && controlled.y == 1080 && controlled.x == 0
        ));
    }

    #[tokio::test]
    async fn a_controlled_device_shows_the_controllers_arrangement_until_the_link_ends() {
        let service = seeded().await;
        service.set_role(Role::Controlled).await.unwrap();
        let _link = connect_peer(&service, "d2", Role::Controller).await;
        let rect = |x, y, width, height| ScreenRect {
            x,
            y,
            width,
            height,
        };
        let controller = DeviceId("d2".to_string());

        service.controller_arrangement_changed(
            &controller,
            rect(0, 0, 1000, 800),
            rect(0, 800, 1920, 1080),
        );
        let layout = service.watch_screen_layout().borrow().clone();
        let me = layout
            .placement(&DeviceId(LOCAL_DEVICE_ID.to_string()))
            .unwrap();
        let them = layout.placement(&controller).unwrap();
        assert_eq!((me.x, me.y, them.x, them.y), (0, 800, 0, 0));

        // An overlapping report is ignored; the last good one stays.
        service.controller_arrangement_changed(
            &controller,
            rect(0, 0, 1000, 800),
            rect(10, 10, 1920, 1080),
        );
        assert_eq!(*service.watch_screen_layout().borrow(), layout);

        service.link_down(&controller, None).await;
        assert!(service
            .watch_screen_layout()
            .borrow()
            .placement(&controller)
            .is_none());
    }

    #[tokio::test]
    async fn removing_a_device_removes_its_screen_and_a_controlled_device_cannot_set_layouts() {
        let service = seeded().await;
        let _link = connect_peer(&service, "d2", Role::Controlled).await;
        service.remove_device("d2").await.unwrap();
        assert!(service
            .watch_screen_layout()
            .borrow()
            .placement(&DeviceId("d2".to_string()))
            .is_none());

        service.set_role(Role::Controlled).await.unwrap();
        let layout = service.watch_screen_layout().borrow().clone();
        assert_eq!(
            service.set_screen_layout(layout).await,
            Err(FlowError::NotController)
        );
    }

    #[tokio::test]
    async fn two_remap_rules_for_one_key_are_refused() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let caps = |to: &str| RemapRule {
            from: "CapsLock".to_string(),
            to: to.to_string(),
            when_target_os: None,
        };
        assert!(matches!(
            service
                .set_remap_rules(vec![caps("F11"), caps("F12")])
                .await,
            Err(FlowError::DuplicateRemapRule(_))
        ));
        assert!(service.watch_remap_rules().borrow().is_empty());
    }

    #[tokio::test]
    async fn remap_rules_are_validated_applied_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_with_options(
            storage,
            ServiceOptions {
                keymap_dir: Some(dir.path().to_path_buf()),
                ..ServiceOptions::default()
            },
        )
        .await
        .expect("service");
        let swap = RemapRule {
            from: "Ctrl".to_string(),
            to: "Meta".to_string(),
            when_target_os: Some(HostOs::Macos),
        };
        service.set_remap_rules(vec![swap.clone()]).await.unwrap();
        assert_eq!(*service.watch_remap_rules().borrow(), vec![swap.clone()]);
        let written = std::fs::read_to_string(dir.path().join("remap.toml")).unwrap();
        assert_eq!(
            flow_core::keymap::remap::parse_rules(&written).unwrap(),
            vec![swap]
        );

        let bad = RemapRule {
            from: "Ctrl".to_string(),
            to: "NOT_A_KEY".to_string(),
            when_target_os: None,
        };
        assert!(matches!(
            service.set_remap_rules(vec![bad]).await,
            Err(FlowError::InvalidRemapRule(_))
        ));
        assert_eq!(service.watch_remap_rules().borrow().len(), 1);
    }

    #[tokio::test]
    async fn get_keymap_merges_the_user_override_file() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_with_options(
            storage,
            ServiceOptions {
                keymap_dir: Some(dir.path().to_path_buf()),
                ..ServiceOptions::default()
            },
        )
        .await
        .expect("service");
        let embedded = service.keymap_for(HostOs::Macos);
        assert_eq!(embedded["os"], "macos");
        assert!(!embedded["keys"].as_array().unwrap().is_empty());
        assert_eq!(
            service.watch_settings().borrow().keymap_overrides_path,
            dir.path().display().to_string()
        );
    }

    /// Regression: `DeviceRepo` never persists `DeviceState`, so every
    /// device — including this machine — used to come back `Disconnected`
    /// on the second boot against the same database, leaving nothing
    /// active for the UI to show.
    #[tokio::test]
    async fn a_second_boot_still_has_the_local_device_active() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let _ = DaemonService::new_seeded_for_test(storage.clone()).await;

        let service = DaemonService::new_seeded_for_test(storage).await;
        let devices = service.watch_devices().borrow().clone();
        let local = devices
            .iter()
            .find(|d| d.id.0 == LOCAL_DEVICE_ID)
            .expect("the local device survives a reload");
        assert_eq!(local.state, DeviceState::Active);
    }

    #[tokio::test]
    async fn removing_the_local_device_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        assert_eq!(
            service.remove_device(LOCAL_DEVICE_ID).await,
            Err(FlowError::DeviceNotRemovable(DeviceId(
                LOCAL_DEVICE_ID.to_string()
            )))
        );
    }

    #[tokio::test]
    async fn removing_an_unknown_device_returns_not_found() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        assert_eq!(
            service.remove_device("no-such-device").await,
            Err(FlowError::DeviceNotFound(DeviceId(
                "no-such-device".to_string()
            )))
        );
    }

    #[tokio::test]
    async fn removing_a_device_persists_across_a_reload() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage.clone()).await;

        service.remove_device("d3").await.expect("remove d3");
        let devices = service.watch_devices().borrow().clone();
        assert!(!devices.iter().any(|d| d.id.0 == "d3"));

        // Simulate a restart against the same database.
        let reloaded = ServiceState::seeded_for_test(&storage).await;
        assert!(!reloaded.devices.contains_key(&DeviceId("d3".to_string())));
    }

    #[tokio::test]
    async fn start_pairing_while_already_pairing_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        service.start_pairing().await.expect("first start_pairing");
        assert_eq!(
            service.start_pairing().await,
            Err(FlowError::PairingInProgress)
        );
    }

    #[tokio::test]
    async fn pair_with_candidate_before_found_or_with_unknown_id_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        assert_eq!(
            service.pair_with_candidate("cand-office-mini").await,
            Err(FlowError::PairingNotReady)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pair_with_candidate_with_an_unknown_id_once_found_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let mut sessions = service.watch_pairing_session();
        let _ = sessions.borrow_and_update();

        service.start_pairing().await.expect("start pairing");
        sessions.changed().await.expect("searching update");
        sessions.changed().await.expect("found update");
        assert_eq!(sessions.borrow_and_update().stage, PairingStage::Found);

        assert_eq!(
            service.pair_with_candidate("no-such-candidate").await,
            Err(FlowError::CandidateNotFound(
                "no-such-candidate".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn cancel_pairing_when_idle_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        assert_eq!(
            service.cancel_pairing().await,
            Err(FlowError::PairingNotActive)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn full_pairing_flow_reaches_paired_then_returns_to_idle() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let mut sessions = service.watch_pairing_session();
        let mut devices = service.watch_devices();
        let _ = sessions.borrow_and_update();
        let _ = devices.borrow_and_update();

        service.start_pairing().await.expect("start pairing");

        // idle -> searching (emitted synchronously by start_pairing itself)
        sessions.changed().await.expect("searching update");
        assert_eq!(sessions.borrow_and_update().stage, PairingStage::Searching);

        // searching -> found
        sessions.changed().await.expect("found update");
        let found = sessions.borrow_and_update().clone();
        assert_eq!(found.stage, PairingStage::Found);
        assert_eq!(found.candidates.len(), 2);
        let candidate_id = found.candidates[0].id.clone();
        let candidate_name = found.candidates[0].name.clone();

        service
            .pair_with_candidate(&candidate_id)
            .await
            .expect("pair with candidate");

        // found -> requesting (emitted synchronously by pair_with_candidate itself)
        sessions.changed().await.expect("requesting update");
        assert_eq!(sessions.borrow_and_update().stage, PairingStage::Requesting);

        // requesting -> paired, plus the new device joining the list
        sessions.changed().await.expect("paired update");
        let paired = sessions.borrow_and_update().clone();
        assert_eq!(paired.stage, PairingStage::Paired);
        assert_eq!(paired.target_name.as_deref(), Some(candidate_name.as_str()));

        devices.changed().await.expect("devices update");
        let device_list = devices.borrow_and_update().clone();
        assert!(device_list.iter().any(|d| d.id.0 == candidate_id));

        // paired -> idle, automatically
        sessions.changed().await.expect("idle update");
        let idle = sessions.borrow_and_update().clone();
        assert_eq!(idle, PairingSession::idle());
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_mid_timer_leaves_no_orphaned_mutation() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let mut sessions = service.watch_pairing_session();
        let _ = sessions.borrow_and_update();

        service.start_pairing().await.expect("start pairing");
        sessions.changed().await.expect("searching update");
        assert_eq!(sessions.borrow_and_update().stage, PairingStage::Searching);

        service.cancel_pairing().await.expect("cancel pairing");
        assert_eq!(*sessions.borrow(), PairingSession::idle());

        // Advance well past every mock-parity timer; nothing should fire
        // and resurrect the cancelled session.
        tokio::time::advance(PAIRING_SEARCH_TO_FOUND + PAIRING_REQUEST_TO_PAIRED).await;
        tokio::task::yield_now().await;
        assert_eq!(*sessions.borrow(), PairingSession::idle());
    }

    #[tokio::test]
    async fn set_switch_key_with_empty_keys_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        let empty = SwitchKeyBinding {
            label: "Nothing".to_string(),
            keys: Vec::new(),
        };
        assert_eq!(
            service.set_switch_key(empty).await,
            Err(FlowError::InvalidSwitchKey)
        );
    }

    fn binding(keys: &[&str]) -> SwitchKeyBinding {
        SwitchKeyBinding {
            label: keys.join(" + "),
            keys: keys.iter().map(|k| k.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn a_typing_key_without_ctrl_alt_or_meta_is_not_a_shortcut() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let before = service.watch_settings().borrow().clone();

        for keys in [&["A"][..], &["Shift", "A"], &["Space"]] {
            assert_eq!(
                service.set_switch_key(binding(keys)).await,
                Err(FlowError::SwitchKeyNeedsModifier),
                "{keys:?}"
            );
            assert_eq!(
                service
                    .update_settings(SettingsPatch {
                        return_home_key: Some(Some(binding(keys))),
                        ..Default::default()
                    })
                    .await,
                Err(FlowError::SwitchKeyNeedsModifier),
                "{keys:?}"
            );
        }
        assert_eq!(*service.watch_settings().borrow(), before);

        service
            .set_switch_key(binding(&["Ctrl", "A"]))
            .await
            .unwrap();
        service.set_switch_key(binding(&["F13"])).await.unwrap();
    }

    #[tokio::test]
    async fn the_return_home_key_cannot_repeat_the_switch_key() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        service.set_switch_key(binding(&["Pause"])).await.unwrap();

        let home_is_switch = SettingsPatch {
            return_home_key: Some(Some(binding(&["PAUSE"]))),
            ..Default::default()
        };
        assert_eq!(
            service.update_settings(home_is_switch).await,
            Err(FlowError::SwitchKeyConflict)
        );

        service
            .update_settings(SettingsPatch {
                return_home_key: Some(Some(binding(&["F13"]))),
                ..Default::default()
            })
            .await
            .unwrap();
        // ...and the switch key cannot then take the return-home key.
        assert_eq!(
            service.set_switch_key(binding(&["F13"])).await,
            Err(FlowError::SwitchKeyConflict)
        );
        // Changing both at once is checked against each other.
        service
            .update_settings(SettingsPatch {
                switch_key: Some(binding(&["F13"])),
                return_home_key: Some(Some(binding(&["Pause"]))),
                ..Default::default()
            })
            .await
            .unwrap();
        let settings = service.watch_settings().borrow().clone();
        assert_eq!(settings.switch_key.keys, vec!["F13"]);
        assert_eq!(settings.return_home_key.unwrap().keys, vec!["Pause"]);
    }

    #[tokio::test]
    async fn a_bad_shortcut_leaves_the_role_unchanged() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let role = service.watch_settings().borrow().role;
        let other = match role {
            Role::Controller => Role::Controlled,
            Role::Controlled => Role::Controller,
        };
        let patch = SettingsPatch {
            role: Some(other),
            switch_key: Some(binding(&["A"])),
            ..Default::default()
        };
        assert_eq!(
            service.update_settings(patch).await,
            Err(FlowError::SwitchKeyNeedsModifier)
        );
        assert_eq!(service.watch_settings().borrow().role, role);
    }

    #[tokio::test]
    async fn set_switch_key_updates_only_the_switch_key_field() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        let binding = SwitchKeyBinding {
            label: "Pause".to_string(),
            keys: vec!["Pause".to_string()],
        };
        service
            .set_switch_key(binding.clone())
            .await
            .expect("set switch key");

        let settings = service.watch_settings().borrow().clone();
        assert_eq!(settings.switch_key, binding);
        assert!(settings.share_mouse); // untouched fields stay default
    }

    #[tokio::test]
    async fn update_settings_merges_only_the_given_field() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        service
            .update_settings(SettingsPatch {
                share_mouse: Some(false),
                ..Default::default()
            })
            .await
            .expect("update settings");

        let settings = service.watch_settings().borrow().clone();
        assert!(!settings.share_mouse);
        assert!(settings.share_keyboard);
        assert!(!settings.launch_at_login);
    }

    #[tokio::test]
    async fn update_settings_persists_across_a_reload() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage.clone()).await;

        service
            .update_settings(SettingsPatch {
                debug_logging: Some(true),
                ..Default::default()
            })
            .await
            .expect("update settings");

        let reloaded = SettingsRepo::new(storage).load().await.expect("repo");
        assert!(reloaded.debug_logging);
    }

    #[tokio::test]
    async fn reset_settings_restores_defaults_exactly() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        service
            .update_settings(SettingsPatch {
                share_mouse: Some(false),
                debug_logging: Some(true),
                ..Default::default()
            })
            .await
            .expect("update settings");
        service.reset_settings().await.expect("reset settings");

        let settings = service.watch_settings().borrow().clone();
        assert_eq!(settings, FlowSettings::defaults());
    }

    #[tokio::test]
    async fn request_permission_grants_when_not_yet_granted() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        assert!(!service.watch_permission().borrow().granted);
        service
            .request_permission()
            .await
            .expect("grant permission");
        assert!(service.watch_permission().borrow().granted);
    }

    #[tokio::test]
    async fn request_permission_when_already_granted_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        service
            .request_permission()
            .await
            .expect("grant permission");
        assert_eq!(
            service.request_permission().await,
            Err(FlowError::PermissionAlreadyGranted)
        );
    }

    #[tokio::test]
    async fn retry_dials_now_and_announces_now() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        service.set_link_state(DaemonLinkState::Disconnected);
        let (redial, announce) = (service.redial_requests(), service.announce_requests());

        service.retry_connection().await.expect("retry accepted");

        // Both wake-ups are stored permits: they fire even though nothing
        // was waiting at the moment Retry was pressed.
        tokio::time::timeout(Duration::from_secs(1), redial.notified())
            .await
            .expect("the reconnect supervisor is woken");
        tokio::time::timeout(Duration::from_secs(1), announce.notified())
            .await
            .expect("discovery is woken");
    }

    #[tokio::test]
    async fn retry_connection_moves_disconnected_to_connecting() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        service.set_link_state(DaemonLinkState::Disconnected);

        service.retry_connection().await.expect("retry accepted");

        assert_eq!(
            *service.watch_link_state().borrow(),
            DaemonLinkState::Connecting
        );
    }

    #[tokio::test]
    async fn retry_connection_moves_error_to_connecting() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        service.set_link_state(DaemonLinkState::Error);

        service.retry_connection().await.expect("retry accepted");

        assert_eq!(
            *service.watch_link_state().borrow(),
            DaemonLinkState::Connecting
        );
    }

    #[tokio::test]
    async fn retry_connection_when_already_connected_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        assert_eq!(
            service.retry_connection().await,
            Err(FlowError::LinkNotRecoverable(DaemonLinkState::Connected))
        );
        // Rejected, so the state must not have moved.
        assert_eq!(
            *service.watch_link_state().borrow(),
            DaemonLinkState::Connected
        );
    }

    struct IncomingAttempt {
        initiator: JoinHandle<PairingDecision>,
        acceptor: JoinHandle<Result<IncomingPeerConnection, ChannelError>>,
    }

    /// Spawns one incoming pairing attempt against `service`: a loopback
    /// TCP + Noise initiator that sends a `PairingRequest` for
    /// `device_name`, and an acceptor task running
    /// `accept_incoming_peer_channel` — which now blocks on the local
    /// user's decision, so a test must drive `watch_incoming_request()` /
    /// `respond_to_pairing_request()` (or advance past the timeout)
    /// before awaiting either handle.
    #[tokio::test(start_paused = true)]
    async fn a_silent_inbound_connection_is_dropped_at_the_handshake_deadline() {
        let service = seeded().await;
        let (ours, _silent_peer) = crate::channel::memory::pair();
        let started = tokio::time::Instant::now();
        let result = service
            .accept_incoming_peer_channel(Box::new(ours), None)
            .await;
        assert!(matches!(result, Err(ChannelError::ConnectionLost)));
        assert!(started.elapsed() >= INBOUND_HANDSHAKE_TIMEOUT);
    }

    async fn spawn_incoming_pairing(service: &DaemonService, device_name: &str) -> IncomingAttempt {
        use crate::channel::tcp::TcpChannel;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let initiator_identity_storage =
            Storage::open_in_memory().await.expect("open initiator db");
        let initiator_identity = DeviceIdentity::load_or_generate(initiator_identity_storage)
            .await
            .expect("identity");
        let name = device_name.to_string();
        let initiator = tokio::spawn(async move {
            let tcp = TcpChannel::connect(addr).await.expect("connect");
            let mut noise = NoiseChannel::initiate(tcp, &initiator_identity)
                .await
                .expect("initiator handshake");
            handshake::request_pairing(
                &mut noise,
                PairingRequest {
                    device_name: name,
                    device_os: HostOs::Linux,
                    address: String::new(),
                },
            )
            .await
            .expect("decision")
        });

        let (stream, peer_addr) = listener.accept().await.expect("accept");
        let service = service.clone();
        let acceptor = tokio::spawn(async move {
            let channel: Box<dyn Channel> =
                Box::new(TcpChannel::accept(stream).await.expect("accept ws"));
            service
                .accept_incoming_peer_channel(channel, Some(peer_addr))
                .await
        });

        IncomingAttempt {
            initiator,
            acceptor,
        }
    }

    /// Blocks until `requests` yields a published incoming pairing
    /// request and returns it.
    async fn next_published_request(
        requests: &mut watch::Receiver<Option<IncomingPairingRequest>>,
    ) -> IncomingPairingRequest {
        loop {
            if let Some(info) = requests.borrow_and_update().clone() {
                return info;
            }
            requests
                .changed()
                .await
                .expect("incoming request published");
        }
    }

    /// The happy path: the request is published on the watch channel, the
    /// local user Accepts via `respond_to_pairing_request`, the initiator
    /// sees Accept, the peer is persisted keyed by its proven key, and
    /// the pending slot is cleared.
    #[tokio::test]
    async fn an_incoming_request_is_published_and_accepted_by_respond() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let _ui = service.register_ipc_client();

        let mut requests = service.watch_incoming_request();
        let attempt = spawn_incoming_pairing(&service, "Windows Box").await;

        let pending = next_published_request(&mut requests).await;
        assert_eq!(pending.device_name, "Windows Box");
        assert_eq!(pending.device_os, HostOs::Linux);
        assert!(pending.request_id.starts_with("ipr-"));
        assert_eq!(pending.address, "127.0.0.1");
        assert!(!pending.fingerprint.is_empty());

        service
            .respond_to_pairing_request(&pending.request_id, PairingDecision::Accept)
            .await
            .expect("respond accept");

        assert_eq!(
            attempt.initiator.await.expect("initiator join"),
            PairingDecision::Accept
        );
        let outcome = attempt
            .acceptor
            .await
            .expect("acceptor join")
            .expect("accept ok");
        assert!(matches!(outcome, IncomingPeerConnection::HandledAsPairing));

        assert!(
            service.watch_incoming_request().borrow().is_none(),
            "the pending slot must be cleared once resolved"
        );
        let devices = service.watch_devices().borrow().clone();
        assert!(
            devices.iter().any(|d| d.name == "Windows Box"),
            "an accepted peer must be persisted: {devices:?}"
        );
    }

    /// A Reject decision reaches the initiator and leaves nothing behind.
    #[tokio::test]
    async fn respond_reject_persists_nothing() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let _ui = service.register_ipc_client();

        let mut requests = service.watch_incoming_request();
        let attempt = spawn_incoming_pairing(&service, "Rejected Box").await;
        let pending = next_published_request(&mut requests).await;

        service
            .respond_to_pairing_request(&pending.request_id, PairingDecision::Reject)
            .await
            .expect("respond reject");

        assert_eq!(
            attempt.initiator.await.expect("initiator join"),
            PairingDecision::Reject
        );
        attempt
            .acceptor
            .await
            .expect("acceptor join")
            .expect("acceptor ok");

        assert!(service.watch_incoming_request().borrow().is_none());
        let devices = service.watch_devices().borrow().clone();
        assert!(
            !devices.iter().any(|d| d.name == "Rejected Box"),
            "a rejected peer must not be persisted: {devices:?}"
        );
    }

    /// No decision within `PAIRING_DECISION_TIMEOUT` ⇒ the daemon rejects
    /// on the user's behalf; the initiator sees Reject and nothing is
    /// persisted.
    #[tokio::test]
    async fn no_answer_auto_rejects_after_timeout() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let _ui = service.register_ipc_client();

        let mut requests = service.watch_incoming_request();
        let attempt = spawn_incoming_pairing(&service, "Silent Box").await;
        let pending = next_published_request(&mut requests).await;
        assert!(pending.request_id.starts_with("ipr-"));

        // Paused only now: a paused clock auto-advances while real sockets
        // are pending, which would trip the handshake deadline above.
        tokio::time::pause();
        tokio::time::advance(PAIRING_DECISION_TIMEOUT + Duration::from_millis(1)).await;

        assert_eq!(
            attempt.initiator.await.expect("initiator join"),
            PairingDecision::Reject
        );
        attempt
            .acceptor
            .await
            .expect("acceptor join")
            .expect("acceptor ok");

        assert!(service.watch_incoming_request().borrow().is_none());
        let devices = service.watch_devices().borrow().clone();
        assert!(!devices.iter().any(|d| d.name == "Silent Box"));
    }

    /// With no IPC client connected there is nobody to prompt, so the
    /// request is rejected outright — never published, never persisted.
    #[tokio::test]
    async fn no_connected_ui_rejects_immediately() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        // Deliberately no `register_ipc_client()`.

        let attempt = spawn_incoming_pairing(&service, "Uninvited Box").await;

        assert_eq!(
            attempt.initiator.await.expect("initiator join"),
            PairingDecision::Reject
        );
        attempt
            .acceptor
            .await
            .expect("acceptor join")
            .expect("acceptor ok");

        assert!(
            service.watch_incoming_request().borrow().is_none(),
            "nothing may be published when no UI can consent"
        );
        let devices = service.watch_devices().borrow().clone();
        assert!(!devices.iter().any(|d| d.name == "Uninvited Box"));
    }

    /// Only one request at a time: a second attempt arriving while one is
    /// pending is rejected immediately without displacing the first.
    #[tokio::test]
    async fn a_second_request_while_one_is_pending_is_rejected() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;
        let _ui = service.register_ipc_client();

        let mut requests = service.watch_incoming_request();
        let first = spawn_incoming_pairing(&service, "First Box").await;
        let pending = next_published_request(&mut requests).await;
        assert_eq!(pending.device_name, "First Box");

        let second = spawn_incoming_pairing(&service, "Second Box").await;
        assert_eq!(
            second.initiator.await.expect("second initiator join"),
            PairingDecision::Reject
        );
        second
            .acceptor
            .await
            .expect("second acceptor join")
            .expect("second acceptor ok");

        let still = service
            .watch_incoming_request()
            .borrow()
            .clone()
            .expect("first request still pending");
        assert_eq!(still.request_id, pending.request_id);

        service
            .respond_to_pairing_request(&pending.request_id, PairingDecision::Accept)
            .await
            .expect("respond accept");
        assert_eq!(
            first.initiator.await.expect("first initiator join"),
            PairingDecision::Accept
        );
        first
            .acceptor
            .await
            .expect("first acceptor join")
            .expect("first acceptor ok");

        let devices = service.watch_devices().borrow().clone();
        assert!(devices.iter().any(|d| d.name == "First Box"));
        assert!(
            !devices.iter().any(|d| d.name == "Second Box"),
            "the rejected second peer must not be persisted: {devices:?}"
        );
        assert!(service.watch_incoming_request().borrow().is_none());
    }

    /// `respond_to_pairing_request` with an id that matches nothing
    /// pending is a `PairingRequestNotFound` error.
    #[tokio::test]
    async fn respond_with_unknown_id_errs() {
        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        let err = service
            .respond_to_pairing_request("ipr-nope", PairingDecision::Accept)
            .await
            .unwrap_err();
        assert_eq!(err, FlowError::PairingRequestNotFound);
    }

    #[tokio::test]
    async fn accept_incoming_peer_channel_hands_back_a_live_channel_for_an_already_trusted_peer() {
        use crate::channel::tcp::TcpChannel;
        use tokio::net::TcpListener;

        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage.clone()).await;

        let peer_identity_storage = Storage::open_in_memory().await.expect("open peer db");
        let peer_identity = DeviceIdentity::load_or_generate(peer_identity_storage)
            .await
            .expect("identity");
        let peer_public_key = peer_identity.public_key_bytes().to_vec();
        DeviceRepo::new(storage.clone())
            .upsert(DeviceRecord {
                device: Device {
                    id: DeviceId("peer".to_string()),
                    name: "Trusted Peer".to_string(),
                    os: HostOs::Linux,
                    state: DeviceState::Inactive,
                    last_seen: Utc::now(),
                    role: None,
                    screen: None,
                    link_error: None,
                },
                public_key: Some(peer_public_key.clone()),
                removable: true,
            })
            .await
            .expect("repo");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let initiator = tokio::spawn(async move {
            let tcp = TcpChannel::connect(addr).await.expect("connect");
            NoiseChannel::initiate(tcp, &peer_identity)
                .await
                .expect("initiator handshake")
        });

        let (stream, _peer) = listener.accept().await.expect("accept");
        let channel: Box<dyn Channel> =
            Box::new(TcpChannel::accept(stream).await.expect("accept ws"));
        let outcome = service
            .accept_incoming_peer_channel(channel, None)
            .await
            .expect("accept incoming");
        match outcome {
            IncomingPeerConnection::TrustedPeer(_, device_id, _) => {
                assert_eq!(device_id, device_id_from_public_key(&peer_public_key));
            }
            IncomingPeerConnection::HandledAsPairing => {
                panic!("expected a trusted peer, not a pairing attempt")
            }
        }
        initiator.await.expect("initiator task");
    }

    #[tokio::test]
    async fn dial_if_trusted_is_none_when_the_peer_at_that_address_is_unpaired() {
        use crate::channel::tcp::TcpChannel;
        use tokio::net::TcpListener;

        let storage = Storage::open_in_memory().await.expect("open db");
        let service = DaemonService::new_seeded_for_test(storage).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let responder_identity_storage = Storage::open_in_memory().await.expect("open db");
        let responder_identity = DeviceIdentity::load_or_generate(responder_identity_storage)
            .await
            .expect("identity");
        tokio::spawn(async move {
            let (stream, _peer) = listener.accept().await.expect("accept");
            let tcp = TcpChannel::accept(stream).await.expect("accept ws");
            let _ = NoiseChannel::accept(tcp, &responder_identity).await;
        });

        let result = service.dial_if_trusted(ChannelAddress::Tcp(addr)).await;
        assert!(result.is_none());
    }
}

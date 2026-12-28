use super::*;
const FIRST_GENERATION: DeviceGeneration = DeviceGeneration::new([0; 16], 1);
const SECOND_GENERATION: DeviceGeneration = DeviceGeneration::new([0; 16], 2);
use crate::PersistenceError;
use crate::levels::{DeviceLevels, LevelHost, LevelLock, LevelStore, SavedLevels};
use librewave_core::{AudioSnapshot, FaderGain, Origin, ServiceState};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::symlink;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

struct FakeConnection {
    config: Wave3ConfigSnapshot,
    outcomes: VecDeque<ConnectionOutcome>,
}

impl ManagedWave3Connection for FakeConnection {
    fn api(&self) -> librewave_core::ApiVersion {
        librewave_core::ApiVersion::new(5, 4)
    }

    fn observed(&self) -> Result<Wave3ConfigSnapshot, String> {
        Ok(self.config.clone())
    }

    fn refresh(&mut self) -> ConnectionRefreshOutcome {
        ConnectionRefreshOutcome::Unchanged(self.config.clone())
    }

    fn apply(&mut self, _control: Wave3Control) -> ConnectionOutcome {
        let outcome = self
            .outcomes
            .pop_front()
            .unwrap_or_else(|| ConnectionOutcome::Unchanged(self.config.clone()));
        match &outcome {
            ConnectionOutcome::Applied(config)
            | ConnectionOutcome::Unchanged(config)
            | ConnectionOutcome::StaleBaseline(config) => self.config = config.clone(),
            ConnectionOutcome::Failed { observed: Some(config), .. } => {
                self.config = config.clone();
            }
            ConnectionOutcome::Invalid(_)
            | ConnectionOutcome::Disconnected
            | ConnectionOutcome::Failed { observed: None, .. } => {}
        }
        outcome
    }
}

fn wave3_config() -> Wave3ConfigSnapshot {
    Wave3ConfigSnapshot {
        input_gain: librewave_core::FixedPointValue { raw: 0, fractional_bits: 8 },
        input_mute: false,
        clipguard_enable: false,
        lowcut_enable: false,
        headphone_volume: librewave_core::FixedPointValue { raw: 0, fractional_bits: 8 },
        headphone_mute: false,
        direct_monitor: librewave_core::FixedPointValue { raw: 0, fractional_bits: 8 },
        volume_select: librewave_core::VolumeSelection::Microphone,
        all_leds_off: false,
        leds_flip: false,
        gain_lock: false,
    }
}

#[derive(Clone, Copy)]
enum SaveAction {
    Ok,
    Before,
    After,
}

struct FakeStore {
    state: Rc<RefCell<DesiredState>>,
    actions: Rc<RefCell<VecDeque<SaveAction>>>,
    saves: Rc<RefCell<usize>>,
}

struct FakeMixerStore {
    profile: Rc<RefCell<MixerProfile>>,
    actions: Rc<RefCell<VecDeque<SaveAction>>>,
    saves: Rc<RefCell<usize>>,
}

impl MixerStateStore for FakeMixerStore {
    fn load(&mut self) -> Result<MixerProfile, PersistenceError> {
        Ok(self.profile.borrow().clone())
    }

    fn save(&mut self, profile: &MixerProfile) -> Result<(), PersistenceError> {
        *self.saves.borrow_mut() += 1;
        match self.actions.borrow_mut().pop_front().unwrap_or(SaveAction::Ok) {
            SaveAction::Ok => {
                *self.profile.borrow_mut() = profile.clone();
                Ok(())
            }
            SaveAction::Before => Err(PersistenceError::SaveBeforeRename(std::io::Error::other(
                "injected mixer save failure",
            ))),
            SaveAction::After => {
                *self.profile.borrow_mut() = profile.clone();
                Err(PersistenceError::SaveAfterRename(std::io::Error::other(
                    "injected mixer directory sync failure",
                )))
            }
        }
    }
}

fn mixer_daemon(
    actions: Vec<SaveAction>,
) -> (Daemon, Rc<RefCell<MixerProfile>>, Rc<RefCell<usize>>) {
    let profile = Rc::new(RefCell::new(MixerProfile::default()));
    let saves = Rc::new(RefCell::new(0));
    let store = FakeMixerStore {
        profile: Rc::clone(&profile),
        actions: Rc::new(RefCell::new(VecDeque::from(actions))),
        saves: Rc::clone(&saves),
    };
    let daemon = Daemon::with_mixer_store(Snapshot::empty(), Box::new(store));
    (daemon, profile, saves)
}

impl DesiredStateStore for FakeStore {
    fn load(&mut self) -> Result<DesiredState, PersistenceError> {
        Ok(self.state.borrow().clone())
    }

    fn save(&mut self, state: &DesiredState) -> Result<(), PersistenceError> {
        *self.saves.borrow_mut() += 1;
        match self.actions.borrow_mut().pop_front().unwrap_or(SaveAction::Ok) {
            SaveAction::Ok => {
                *self.state.borrow_mut() = state.clone();
                Ok(())
            }
            SaveAction::Before => Err(PersistenceError::SaveBeforeRename(std::io::Error::other(
                "injected save failure",
            ))),
            SaveAction::After => Err(PersistenceError::SaveAfterRename({
                *self.state.borrow_mut() = state.clone();
                std::io::Error::other("injected directory sync failure")
            })),
        }
    }
}

struct SharedConnection {
    config: Wave3ConfigSnapshot,
    refreshes: Rc<RefCell<VecDeque<ConnectionRefreshOutcome>>>,
    outcomes: Rc<RefCell<VecDeque<ConnectionOutcome>>>,
    calls: Rc<RefCell<Vec<Wave3Control>>>,
}

impl ManagedWave3Connection for SharedConnection {
    fn api(&self) -> librewave_core::ApiVersion {
        librewave_core::ApiVersion::new(5, 4)
    }

    fn observed(&self) -> Result<Wave3ConfigSnapshot, String> {
        Ok(self.config.clone())
    }

    fn refresh(&mut self) -> ConnectionRefreshOutcome {
        let outcome = self
            .refreshes
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| ConnectionRefreshOutcome::Unchanged(self.config.clone()));
        match &outcome {
            ConnectionRefreshOutcome::Changed(config)
            | ConnectionRefreshOutcome::Unchanged(config) => self.config = config.clone(),
            ConnectionRefreshOutcome::Failed(_) => {}
        }
        outcome
    }

    fn apply(&mut self, control: Wave3Control) -> ConnectionOutcome {
        self.calls.borrow_mut().push(control);
        let outcome = self
            .outcomes
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| ConnectionOutcome::Unchanged(self.config.clone()));
        if let Some(config) = outcome_observed(&outcome) {
            self.config = config;
        }
        outcome
    }
}

#[derive(Clone)]
struct FakeLevels {
    connection: Rc<RefCell<Option<String>>>,
    lockable: Rc<Cell<bool>>,
    held: Rc<Cell<usize>>,
    saved: Rc<RefCell<SavedLevels>>,
    saves: Rc<Cell<usize>>,
    fail_next_save: Rc<Cell<bool>>,
}

struct HeldLock(Rc<Cell<usize>>);

impl Drop for HeldLock {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl LevelHost for FakeLevels {
    fn connection_id(&mut self, _: &UsbDeviceCandidate) -> Option<String> {
        self.connection.borrow().clone()
    }

    fn lock_levels(&mut self, _: &UsbDeviceCandidate) -> Result<LevelLock, String> {
        if !self.lockable.get() {
            return Err("the device has no ALSA card yet".to_owned());
        }
        self.held.set(self.held.get() + 1);
        Ok(Box::new(HeldLock(Rc::clone(&self.held))))
    }
}

impl LevelStore for FakeLevels {
    fn load(&mut self) -> Result<SavedLevels, PersistenceError> {
        Ok(self.saved.borrow().clone())
    }

    fn save(&mut self, levels: &SavedLevels) -> Result<(), PersistenceError> {
        self.saves.set(self.saves.get() + 1);
        if self.fail_next_save.replace(false) {
            return Err(PersistenceError::SaveBeforeRename(std::io::Error::other("disk full")));
        }
        *self.saved.borrow_mut() = levels.clone();
        Ok(())
    }
}

struct Harness {
    levels: FakeLevels,
    daemon: Daemon,
    calls: Rc<RefCell<Vec<Wave3Control>>>,
    connections: Rc<RefCell<usize>>,
    refreshes: Rc<RefCell<VecDeque<ConnectionRefreshOutcome>>>,
    store_state: Rc<RefCell<DesiredState>>,
    saves: Rc<RefCell<usize>>,
    _fixture: DiscoveryFixture,
}

fn harness(
    desired: DesiredState,
    observed: Wave3ConfigSnapshot,
    outcomes: Vec<ConnectionOutcome>,
    actions: Vec<SaveAction>,
) -> Harness {
    let fixture = discovery_fixture();
    let candidate = LinuxInventory::new()
        .discover(&fixture.paths)
        .devices
        .into_iter()
        .next()
        .expect("fixture candidate");
    let topology = candidate.topology.clone();
    let snapshot = Snapshot {
        generation: 0,
        devices: vec![DeviceSnapshot {
            id: DeviceId(1),
            model: librewave_core::DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::not_inspected(),
        }],
        audio: AudioSnapshot {
            pipewire: ServiceState::Available,
            wireplumber: ServiceState::Available,
        },
        mixer: librewave_core::MixerSnapshot::default(),
    };
    let calls = Rc::new(RefCell::new(Vec::new()));
    let connections = Rc::new(RefCell::new(0));
    let refreshes = Rc::new(RefCell::new(VecDeque::new()));
    let queued = Rc::new(RefCell::new(VecDeque::from(outcomes)));
    let store_state = Rc::new(RefCell::new(desired.clone()));
    let saves = Rc::new(RefCell::new(0));
    let store = FakeStore {
        state: Rc::clone(&store_state),
        actions: Rc::new(RefCell::new(VecDeque::from(actions))),
        saves: Rc::clone(&saves),
    };
    let connection_calls = Rc::clone(&calls);
    let connection_count = Rc::clone(&connections);
    let connection_refreshes = Rc::clone(&refreshes);
    let mut daemon = Daemon::with_connector(
        snapshot,
        BTreeMap::from([(DeviceId(1), candidate)]),
        desired,
        Box::new(store),
        move |_| {
            *connection_count.borrow_mut() += 1;
            Ok(Box::new(SharedConnection {
                config: observed.clone(),
                refreshes: Rc::clone(&connection_refreshes),
                outcomes: Rc::clone(&queued),
                calls: Rc::clone(&connection_calls),
            }))
        },
    );
    daemon.paths = fixture.paths.clone();
    daemon.allocator.ids_by_topology.insert(topology, DeviceId(1));
    let levels = FakeLevels {
        connection: Rc::new(RefCell::new(Some(FIRST_CONNECTION.to_owned()))),
        lockable: Rc::new(Cell::new(true)),
        held: Rc::new(Cell::new(0)),
        saved: Rc::new(RefCell::new(SavedLevels::default())),
        saves: Rc::new(Cell::new(0)),
        fail_next_save: Rc::new(Cell::new(false)),
    };
    daemon.level_host = Box::new(levels.clone());
    daemon.level_store = Box::new(levels.clone());
    Harness { levels, daemon, calls, connections, refreshes, store_state, saves, _fixture: fixture }
}

fn inspect(daemon: &mut Daemon) -> DeviceSnapshot {
    let response = daemon
        .handle(Command::InspectDevice { id: DeviceId(1) }, librewave_core::Origin::Client)
        .expect("inspect fake device");
    let Response::DeviceInspection { device } = response else {
        panic!("unexpected inspection response")
    };
    device
}

#[test]
fn service_restarts_update_invocations_without_changing_availability() {
    use librewave_platform_linux::{
        HostAudioServices, HostServiceObservation, ServiceAvailability,
    };

    let mut daemon = harness(DesiredState::default(), wave3_config(), vec![], vec![]).daemon;
    let initial = daemon.snapshot().clone();
    for id in ["first", "second"] {
        daemon.record_services(HostServiceObservation {
            services: HostAudioServices {
                pipewire: ServiceAvailability::Available,
                wireplumber: ServiceAvailability::Available,
            },
            invocations: HostServiceInvocations { pipewire: None, wireplumber: Some(id.into()) },
        });
        assert_eq!(daemon.audio_invocations.wireplumber.as_deref(), Some(id));
        assert_eq!(daemon.snapshot(), &initial);
    }
    daemon.record_services(librewave_platform_linux::failed_observation());
    assert_eq!(daemon.snapshot().generation, initial.generation + 1);
    assert_eq!(
        daemon.snapshot().audio.wireplumber,
        ServiceState::Unavailable { reason: librewave_core::ServiceFailureReason::ProbeFailed }
    );
}

#[test]
fn cli_discovers_devices_and_rejects_stale_edits_over_private_ipc() {
    let fixture = discovery_fixture();
    let socket = fixture.root.join("daemon.sock");
    let mut daemon = Daemon::from_snapshot(Snapshot::empty());
    daemon.paths = fixture.paths.clone();
    std::thread::scope(|scope| {
        let (ready, wait) = std::sync::mpsc::channel();
        let mut ready = Some(ready);
        let path = &socket;
        let device = fixture.paths.usb_devices.join("1-8.3");
        let client = scope.spawn(move || {
            wait.recv_timeout(std::time::Duration::from_secs(5)).expect("server ready");
            let run = |args: &[&str], expected| {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let argv =
                    std::iter::once("librewavectl").chain(args.iter().copied()).map(str::to_owned);
                let exit = librewavectl::run(argv, path, &mut out, &mut err).expect("run CLI");
                assert_eq!(exit, expected, "{args:?}: {}", String::from_utf8_lossy(&err));
                String::from_utf8(if exit == 0 { out } else { err }).expect("UTF-8")
            };
            assert!(run(&["status"], 0).contains("Devices: 1"));
            assert!(run(&["devices", "list"], 0).contains("Wave:3"));
            assert!(run(&["mixer", "add", "0", "Music"], 0).contains("Mixer generation: 1"));
            assert!(run(&["mixer", "add", "0", "Stale"], 1).contains("stale"));
            fs::remove_file(device).expect("disconnect fixture");
            let refreshed = run(&["refresh"], 0);
            assert!(refreshed.contains("Devices: 0"));
            assert!(refreshed.contains("Mixer: generation 1"));
            let saved = run(&["mixer", "show"], 0);
            assert!(saved.contains("Music"));
            assert!(!saved.contains("Stale"));
        });
        librewave_platform_linux::ipc::serve_with_tick(
            &socket,
            |command| daemon.handle(command, Origin::Client),
            || {
                if let Some(sender) = ready.take() {
                    sender.send(()).expect("notify client");
                }
            },
            || {},
            |error| panic!("IPC failed: {error}"),
            || client.is_finished(),
        )
        .expect("serve CLI");
    });
    assert!(!socket.exists());
}

#[test]
fn mixer_get_and_route_change_persist_before_advancing_both_generations() {
    let (mut daemon, persisted, saves) = mixer_daemon(vec![SaveAction::Ok]);
    let response =
        daemon.handle(Command::GetMixer, librewave_core::Origin::Client).expect("get mixer");
    assert_eq!(response, Response::Mixer { mixer: MixerSnapshot::default() });

    let route = MixRoute::new(false, FaderGain::from_half_decibel_steps(-1).expect("valid fader"));
    let response = daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: librewave_core::SYSTEM_SOURCE_ID,
                target: MixTarget::Stream,
                route,
            },
            librewave_core::Origin::Client,
        )
        .expect("change mixer route");
    let Response::MixerChanged { mixer } = response else { panic!("unexpected mixer response") };
    assert_eq!(mixer.generation(), MixerGeneration(1));
    assert_eq!(daemon.snapshot().generation, 1);
    assert_eq!(
        mixer
            .profile
            .source(librewave_core::SYSTEM_SOURCE_ID)
            .expect("system source")
            .controls
            .stream(),
        route
    );
    assert_eq!(*saves.borrow(), 1);
    assert_eq!(*persisted.borrow(), mixer.profile);
}

#[test]
fn low_latency_is_generation_checked_and_persisted_once_per_change() {
    let (mut daemon, persisted, saves) = mixer_daemon(vec![SaveAction::Ok]);
    let system = librewave_core::SYSTEM_SOURCE_ID;
    let edit = |generation, source, enabled| Command::SetMixerLowLatency {
        expected_generation: MixerGeneration(generation),
        source,
        enabled,
    };
    for (source, kind) in [
        (librewave_core::MICROPHONE_SOURCE_ID, IpcErrorKind::InvalidRequest),
        (SourceId::new(90), IpcErrorKind::MixerSourceNotFound { id: SourceId::new(90) }),
    ] {
        let err = daemon.handle(edit(0, source, true), Origin::Client).expect_err("invalid source");
        assert_eq!(err.kind, kind);
    }
    let enabled = daemon.handle(edit(0, system, true), Origin::Client).expect("enable");
    let stale = daemon.handle(edit(0, system, false), Origin::Client).expect_err("stale edit");
    assert!(matches!(stale.kind, IpcErrorKind::StaleMixerGeneration { .. }));
    assert_eq!(daemon.handle(edit(1, system, true), Origin::Client).expect("unchanged"), enabled);
    assert_eq!(*saves.borrow(), 1);
    assert_eq!(daemon.snapshot().mixer.profile, *persisted.borrow());
    assert!(persisted.borrow().source(system).expect("System").controls.low_latency());
}

#[test]
fn unchanged_mixer_route_is_success_without_persistence_or_generation_change() {
    let (mut daemon, persisted, saves) = mixer_daemon(Vec::new());
    let response = daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: librewave_core::MICROPHONE_SOURCE_ID,
                target: MixTarget::Monitor,
                route: MixRoute::new(true, FaderGain::UNITY),
            },
            librewave_core::Origin::Client,
        )
        .expect("unchanged mixer route");
    assert_eq!(response, Response::MixerChanged { mixer: MixerSnapshot::default() });
    assert_eq!(daemon.snapshot().generation, 0);
    assert_eq!(*saves.borrow(), 0);
    assert_eq!(*persisted.borrow(), MixerProfile::default());
}

#[test]
fn mixer_route_rejects_stale_generation_and_unknown_source_without_saving() {
    let (mut daemon, _persisted, saves) = mixer_daemon(Vec::new());
    let route = MixRoute::new(false, FaderGain::UNITY);
    let stale = daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(4),
                source: librewave_core::MICROPHONE_SOURCE_ID,
                target: MixTarget::Monitor,
                route,
            },
            librewave_core::Origin::Client,
        )
        .expect_err("stale generation");
    assert_eq!(
        stale.kind,
        IpcErrorKind::StaleMixerGeneration {
            expected: MixerGeneration(4),
            actual: MixerGeneration(0),
        }
    );
    let unknown = daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: SourceId::new(99),
                target: MixTarget::Monitor,
                route,
            },
            librewave_core::Origin::Client,
        )
        .expect_err("unknown source");
    assert_eq!(unknown.kind, IpcErrorKind::MixerSourceNotFound { id: SourceId::new(99) });
    assert_eq!(*saves.borrow(), 0);
    assert_eq!(daemon.snapshot().generation, 0);
}

#[test]
fn exhausted_mixer_generation_rejects_without_saving_or_changing_state() {
    let mut snapshot = Snapshot::empty();
    snapshot.mixer.profile.generation = MixerGeneration(u64::MAX);
    let profile = Rc::new(RefCell::new(snapshot.mixer.profile.clone()));
    let saves = Rc::new(RefCell::new(0));
    let store = FakeMixerStore {
        profile: Rc::clone(&profile),
        actions: Rc::new(RefCell::new(VecDeque::new())),
        saves: Rc::clone(&saves),
    };
    let mut daemon = Daemon::with_mixer_store(snapshot, Box::new(store));
    let before = daemon.snapshot().clone();
    let error = daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(u64::MAX),
                source: librewave_core::MICROPHONE_SOURCE_ID,
                target: MixTarget::Monitor,
                route: MixRoute::new(false, FaderGain::UNITY),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("generation exhaustion");
    assert_eq!(error.kind, IpcErrorKind::MixerGenerationExhausted);
    assert_eq!(daemon.snapshot(), &before);
    assert_eq!(*saves.borrow(), 0);
    assert_eq!(profile.borrow().generation, MixerGeneration(u64::MAX));
}

#[test]
fn mixer_pre_rename_failure_leaves_persisted_and_retained_state_unchanged() {
    let (mut daemon, persisted, saves) = mixer_daemon(vec![SaveAction::Before]);
    let error = daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: librewave_core::MICROPHONE_SOURCE_ID,
                target: MixTarget::Stream,
                route: MixRoute::new(false, FaderGain::UNITY),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("pre-rename failure");
    assert_eq!(error.kind, IpcErrorKind::MixerPersistence);
    assert_eq!(daemon.snapshot(), &Snapshot::empty());
    assert_eq!(*persisted.borrow(), MixerProfile::default());
    assert_eq!(*saves.borrow(), 1);
}

#[test]
fn mixer_post_rename_ambiguity_keeps_retained_state_and_retry_converges() {
    let (mut daemon, persisted, saves) = mixer_daemon(vec![SaveAction::After, SaveAction::Ok]);
    let command = Command::SetMixerRoute {
        expected_generation: MixerGeneration(0),
        source: librewave_core::MICROPHONE_SOURCE_ID,
        target: MixTarget::Stream,
        route: MixRoute::new(false, FaderGain::UNITY),
    };
    let error =
        daemon.handle(command, librewave_core::Origin::Client).expect_err("post-rename ambiguity");
    assert_eq!(error.kind, IpcErrorKind::MixerPersistenceAmbiguous);
    assert_eq!(daemon.snapshot(), &Snapshot::empty());
    assert_eq!(persisted.borrow().generation, MixerGeneration(1));

    let response = daemon.handle(command, librewave_core::Origin::Client).expect("retry converges");
    let Response::MixerChanged { mixer } = response else { panic!("unexpected mixer response") };
    assert_eq!(mixer.profile, *persisted.borrow());
    assert_eq!(mixer.generation(), MixerGeneration(1));
    assert_eq!(daemon.snapshot().generation, 1);
    assert_eq!(*saves.borrow(), 2);
}

#[test]
fn from_snapshot_seeds_allocator_above_existing_ids() {
    let fixture = discovery_fixture();
    let snapshot = Snapshot {
        generation: 0,
        devices: vec![DeviceSnapshot {
            id: DeviceId(9),
            model: librewave_core::DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::not_inspected(),
        }],
        audio: AudioSnapshot {
            pipewire: ServiceState::Available,
            wireplumber: ServiceState::Available,
        },
        mixer: librewave_core::MixerSnapshot::default(),
    };
    let mut daemon = Daemon::from_snapshot(snapshot);
    daemon.paths = fixture.paths.clone();
    let status = daemon.handle(Command::GetStatus, Origin::Client).expect("discover device");
    let Response::Status { snapshot: refreshed } = status else { panic!("expected status") };
    assert_eq!(refreshed.devices[0].id, DeviceId(10));
    let repeated = daemon.handle(Command::GetStatus, Origin::Client).expect("repeat status");
    assert_eq!(repeated, Response::Status { snapshot: refreshed });
}

#[test]
fn listed_candidate_survives_disconnect_and_can_reconnect_without_refresh() {
    let fixture = discovery_fixture();
    let candidate = LinuxInventory::new()
        .discover(&fixture.paths)
        .devices
        .into_iter()
        .next()
        .expect("fixture candidate");
    let snapshot = Snapshot {
        generation: 0,
        devices: vec![DeviceSnapshot {
            id: DeviceId(1),
            model: librewave_core::DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::not_inspected(),
        }],
        audio: AudioSnapshot {
            pipewire: ServiceState::Available,
            wireplumber: ServiceState::Available,
        },
        mixer: librewave_core::MixerSnapshot::default(),
    };
    let admitted = DeviceAdmissionSnapshot::Admitted {
        api: librewave_core::ApiVersion::new(5, 4),
        generation: DeviceGeneration::new([0; 16], 1),
        write_access: DeviceWriteAccess::Ready,
        config: Some(wave3_config()),
    };
    let mut results: VecDeque<Result<Box<dyn ManagedWave3Connection>, AdmissionError>> =
        VecDeque::from([
            Err(AdmissionError::Disconnected),
            Ok(Box::new(FakeConnection { config: wave3_config(), outcomes: VecDeque::new() })
                as Box<dyn ManagedWave3Connection>),
        ]);
    let daemon_snapshot = snapshot.clone();
    let mut daemon = Daemon::with_connector(
        daemon_snapshot,
        BTreeMap::from([(DeviceId(1), candidate)]),
        DesiredState::default(),
        Box::new(MemoryStore::default()),
        move |candidate| {
            assert_eq!(candidate.topology.as_str(), "1-8.3");
            results.pop_front().expect("fake connection result")
        },
    );

    let first = daemon
        .handle(Command::InspectDevice { id: DeviceId(1) }, librewave_core::Origin::Client)
        .expect("disconnected inspection");
    let Response::DeviceInspection { device } = first else { panic!("unexpected response") };
    assert_eq!(device.connection, DeviceConnection::Disconnected);
    assert!(matches!(
        device.admission,
        DeviceAdmissionSnapshot::Failed { error: librewave_core::AdmissionError::Disconnected }
    ));
    assert_eq!(daemon.snapshot().devices.len(), 1);
    assert_eq!(daemon.snapshot().generation, 2);

    let second = daemon
        .handle(Command::InspectDevice { id: DeviceId(1) }, librewave_core::Origin::Client)
        .expect("reconnected inspection");
    let Response::DeviceInspection { device } = second else { panic!("unexpected response") };
    assert_eq!(device.connection, DeviceConnection::Connected);
    assert_eq!(device.admission, admitted);
    assert_eq!(daemon.snapshot().generation, 3);

    let mut inconsistent = Daemon::with_connector(
        snapshot,
        BTreeMap::new(),
        DesiredState::default(),
        Box::new(MemoryStore::default()),
        |_| panic!("the inspector must not run for an inconsistent map"),
    );
    let error = inconsistent
        .handle(Command::InspectDevice { id: DeviceId(1) }, librewave_core::Origin::Client)
        .expect_err("missing candidate");
    assert!(matches!(error.kind, librewave_ipc::IpcErrorKind::DeviceNotFound { id: DeviceId(1) }));
}

#[test]
fn command_success_and_unchanged_promote_only_the_explicit_control() {
    let mut changed = wave3_config();
    changed.clipguard_enable = true;
    let mut changed_harness = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::Applied(changed.clone())],
        vec![],
    );
    let device = inspect(&mut changed_harness.daemon);
    assert_eq!(device.admission.generation(), Some(DeviceGeneration::new([0; 16], 1)));
    let response = changed_harness
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect("apply control");
    let Response::ControlChanged { device } = response else {
        panic!("unexpected control response")
    };
    assert_eq!(device.admission.generation(), Some(DeviceGeneration::new([0; 16], 2)));
    assert_eq!(device.admission.config(), Some(&changed));
    let state = changed_harness.store_state.borrow();
    let desired = state.get("1-8.3").expect("managed topology");
    assert_eq!(desired.managed.clipguard, Some(true));
    assert_eq!(desired.managed.gain_lock, None);
    assert_eq!(desired.pending, None);
    assert_eq!(*changed_harness.saves.borrow(), 2);

    let mut unchanged = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::Unchanged(wave3_config())],
        vec![],
    );
    inspect(&mut unchanged.daemon);
    let response = unchanged
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::MicrophoneMute(false),
            },
            librewave_core::Origin::Client,
        )
        .expect("accept unchanged control");
    let Response::ControlChanged { device } = response else {
        panic!("unexpected unchanged response")
    };
    assert_eq!(device.admission.generation(), Some(DeviceGeneration::new([0; 16], 1)));
}

#[test]
fn invalid_range_step_and_stale_generation_stop_before_persistence_and_usb() {
    for control in [
        Wave3Control::InputGain(librewave_core::FixedPointValue {
            raw: 10_241,
            fractional_bits: 8,
        }),
        Wave3Control::InputGain(librewave_core::FixedPointValue { raw: 1, fractional_bits: 8 }),
    ] {
        let mut harness = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
        inspect(&mut harness.daemon);
        let error = harness
            .daemon
            .handle(
                Command::SetWave3Control {
                    id: DeviceId(1),
                    expected_generation: DeviceGeneration::new([0; 16], 1),
                    control,
                },
                librewave_core::Origin::Client,
            )
            .expect_err("invalid semantic value");
        assert_eq!(error.kind, IpcErrorKind::InvalidControl);
        assert!(harness.calls.borrow().is_empty());
        assert_eq!(*harness.saves.borrow(), 0);
    }

    let mut stale = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    inspect(&mut stale.daemon);
    let error = stale
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 0),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("stale generation");
    assert!(matches!(error.kind, IpcErrorKind::StaleDeviceGeneration { .. }));
    assert!(stale.calls.borrow().is_empty());
    assert_eq!(*stale.saves.borrow(), 0);
}

#[test]
fn retained_inspection_keeps_unchanged_generations_and_accepts_device_state_without_writes() {
    let mut desired = DesiredState::default();
    desired
        .stage("1-8.3".to_owned(), Wave3Control::Clipguard(true))
        .expect("stage managed control");
    desired.promote("1-8.3").expect("promote managed control");
    let mut original = wave3_config();
    original.clipguard_enable = true;
    let mut harness = harness(desired, original.clone(), vec![], vec![]);
    let admitted = inspect(&mut harness.daemon);
    assert_eq!(admitted.admission.generation(), Some(DeviceGeneration::new([0; 16], 1)));
    let state_generation = harness.daemon.snapshot().generation;

    let unchanged = inspect(&mut harness.daemon);
    assert_eq!(unchanged.admission.generation(), Some(DeviceGeneration::new([0; 16], 1)));
    assert_eq!(harness.daemon.snapshot().generation, state_generation);

    let mut physical = original;
    physical.input_mute = true;
    physical.clipguard_enable = false;
    harness.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(physical.clone()));
    let refreshed = inspect(&mut harness.daemon);
    assert_eq!(refreshed.admission.generation(), Some(DeviceGeneration::new([0; 16], 2)));
    assert_eq!(refreshed.admission.config(), Some(&physical));
    assert!(harness.calls.borrow().is_empty());
    assert_eq!(*harness.saves.borrow(), 0);
    assert_eq!(
        harness.store_state.borrow().get("1-8.3").expect("managed topology").managed.clipguard,
        Some(true)
    );
}

#[test]
fn refresh_command_polls_retained_connections_but_status_and_list_do_not() {
    let original = wave3_config();
    let mut harness = harness(DesiredState::default(), original.clone(), vec![], vec![]);
    inspect(&mut harness.daemon);
    let mut physical = original.clone();
    physical.input_mute = true;
    harness.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(physical.clone()));

    let status = harness
        .daemon
        .handle(Command::GetStatus, librewave_core::Origin::Client)
        .expect("get status");
    let Response::Status { snapshot } = status else { panic!("unexpected status response") };
    assert_eq!(snapshot.devices[0].admission.config(), Some(&original));
    let listed = harness
        .daemon
        .handle(Command::ListDevices, librewave_core::Origin::Client)
        .expect("list devices");
    let Response::Devices { devices } = listed else { panic!("unexpected devices response") };
    assert_eq!(devices[0].admission.config(), Some(&original));
    assert_eq!(harness.refreshes.borrow().len(), 1);

    let refreshed = harness
        .daemon
        .handle(Command::Refresh, librewave_core::Origin::Client)
        .expect("refresh retained connections");
    let Response::Refreshed { snapshot } = refreshed else { panic!("unexpected refresh response") };
    assert_eq!(snapshot.devices[0].admission.generation(), Some(DeviceGeneration::new([0; 16], 2)));
    assert_eq!(snapshot.devices[0].admission.config(), Some(&physical));
    assert!(harness.refreshes.borrow().is_empty());
    assert!(harness.calls.borrow().is_empty());
    assert_eq!(*harness.saves.borrow(), 0);

    let state_generation = snapshot.generation;
    let unchanged = harness
        .daemon
        .handle(Command::Refresh, librewave_core::Origin::Client)
        .expect("unchanged retained refresh");
    let Response::Refreshed { snapshot } = unchanged else {
        panic!("unexpected unchanged refresh response")
    };
    assert_eq!(snapshot.generation, state_generation);
    assert_eq!(snapshot.devices[0].admission.generation(), Some(DeviceGeneration::new([0; 16], 2)));
}

#[test]
fn retained_refresh_preserves_pending_lock_and_rejects_a_stale_client() {
    let mut pending = DesiredState::default();
    pending
        .stage("1-8.3".to_owned(), Wave3Control::Clipguard(true))
        .expect("stage pending control");
    let mut pending_harness = harness(pending, wave3_config(), vec![], vec![]);
    let admitted = inspect(&mut pending_harness.daemon);
    assert!(matches!(
        admitted.admission,
        DeviceAdmissionSnapshot::Admitted {
            generation: FIRST_GENERATION,
            write_access: DeviceWriteAccess::Locked {
                reason: DeviceWriteLockReason::PersistenceAmbiguous
            },
            ..
        }
    ));

    let mut physical = wave3_config();
    physical.input_mute = true;
    pending_harness
        .refreshes
        .borrow_mut()
        .push_back(ConnectionRefreshOutcome::Changed(physical.clone()));
    let refreshed = pending_harness
        .daemon
        .handle(Command::Refresh, librewave_core::Origin::Client)
        .expect("refresh pending retained connection");
    let Response::Refreshed { snapshot } = refreshed else {
        panic!("unexpected pending refresh response")
    };
    let refreshed = snapshot.devices[0].clone();
    assert!(matches!(
        refreshed.admission,
        DeviceAdmissionSnapshot::Admitted {
            generation: SECOND_GENERATION,
            write_access: DeviceWriteAccess::Locked {
                reason: DeviceWriteLockReason::PersistenceAmbiguous
            },
            ref config,
            ..
        } if config.as_ref() == Some(&physical)
    ));
    assert!(pending_harness.calls.borrow().is_empty());
    assert_eq!(*pending_harness.saves.borrow(), 0);
    assert_eq!(*pending_harness.connections.borrow(), 1);

    let error = pending_harness
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::MicrophoneMute(false),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("pending lock precedes stale generation");
    assert!(matches!(
        error.kind,
        IpcErrorKind::DeviceWriteLocked { reason: DeviceWriteLockReason::PersistenceAmbiguous }
    ));

    let mut ready = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    inspect(&mut ready.daemon);
    let mut changed = wave3_config();
    changed.input_mute = true;
    ready.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(changed));
    inspect(&mut ready.daemon);
    let error = ready
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::MicrophoneMute(false),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("stale client generation");
    assert!(matches!(
        error.kind,
        IpcErrorKind::StaleDeviceGeneration {
            expected: FIRST_GENERATION,
            actual: SECOND_GENERATION
        }
    ));
    assert!(ready.calls.borrow().is_empty());
    assert_eq!(*ready.saves.borrow(), 0);
}

#[test]
fn recovery_locks_reopen_and_readmit_instead_of_using_configuration_refresh() {
    for (restoration_unverified, reason) in [
        (false, DeviceWriteLockReason::RestoreFailed),
        (true, DeviceWriteLockReason::RestorationUnverified),
    ] {
        let mut desired = DesiredState::default();
        desired
            .stage("1-8.3".to_owned(), Wave3Control::Clipguard(true))
            .expect("stage desired control");
        desired.promote("1-8.3").expect("promote desired control");
        let failure = ConnectionOutcome::Failed {
            observed: if restoration_unverified { None } else { Some(wave3_config()) },
            restoration_unverified,
            message: "injected restore failure".to_owned(),
        };
        let mut harness = harness(desired, wave3_config(), vec![failure.clone(), failure], vec![]);

        let first = inspect(&mut harness.daemon);
        assert!(matches!(
            first.admission,
            DeviceAdmissionSnapshot::Admitted {
                write_access: DeviceWriteAccess::Locked { reason: actual },
                ..
            } if actual == reason
        ));
        assert_eq!(*harness.connections.borrow(), 1);

        let second = inspect(&mut harness.daemon);
        assert!(matches!(
            second.admission,
            DeviceAdmissionSnapshot::Admitted {
                write_access: DeviceWriteAccess::Locked { reason: actual },
                ..
            } if actual == reason
        ));
        assert_eq!(*harness.connections.borrow(), 2);
        assert_eq!(harness.calls.borrow().len(), 2);
        assert!(harness.refreshes.borrow().is_empty());
    }
}

#[test]
fn retained_refresh_drops_failed_connections_and_reports_safe_admission_state() {
    for (error, connection) in [
        (AdmissionError::MalformedResponse, DeviceConnection::Connected),
        (AdmissionError::Disconnected, DeviceConnection::Disconnected),
    ] {
        let mut harness = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
        inspect(&mut harness.daemon);
        harness.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Failed(error.clone()));

        let refreshed = inspect(&mut harness.daemon);
        assert_eq!(refreshed.connection, connection);
        assert_eq!(refreshed.admission, DeviceAdmissionSnapshot::Failed { error });
        assert!(!harness.daemon.connections.contains_key(&DeviceId(1)));
        assert!(harness.calls.borrow().is_empty());
        assert_eq!(*harness.saves.borrow(), 0);
    }
}

#[test]
fn persistence_failure_precedes_usb_and_disconnect_clears_pending() {
    let mut failed =
        harness(DesiredState::default(), wave3_config(), vec![], vec![SaveAction::Before]);
    inspect(&mut failed.daemon);
    let error = failed
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("persistence failure");
    assert_eq!(error.kind, IpcErrorKind::Persistence);
    assert!(failed.calls.borrow().is_empty());

    let mut disconnected = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::Disconnected],
        vec![],
    );
    inspect(&mut disconnected.daemon);
    let error = disconnected
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("disconnect");
    assert!(matches!(error.kind, IpcErrorKind::DeviceDisconnected { .. }));
    assert_eq!(
        disconnected.daemon.snapshot().devices[0].connection,
        DeviceConnection::Disconnected
    );
    assert!(
        disconnected.store_state.borrow().get("1-8.3").is_some_and(|state| state.pending.is_none())
    );
}

#[test]
fn reconnect_keeps_physical_controls_instead_of_replaying_saved_levels() {
    let physical = wave3_config();
    let mut desired = DesiredState::default();
    for control in [
        Wave3Control::InputGain(librewave_core::FixedPointValue { raw: 1024, fractional_bits: 8 }),
        Wave3Control::HeadphoneLevel(librewave_core::FixedPointValue {
            raw: -5632,
            fractional_bits: 8,
        }),
        Wave3Control::MicrophoneMute(!physical.input_mute),
        Wave3Control::HeadphoneMute(!physical.headphone_mute),
        Wave3Control::MonitorMix(librewave_core::FixedPointValue {
            raw: 12800,
            fractional_bits: 8,
        }),
        Wave3Control::KnobTarget(librewave_core::VolumeSelection::Headphone),
    ] {
        desired.stage("1-8.3".to_owned(), control).expect("stage history");
        desired.promote("1-8.3").expect("save history");
    }
    let mut harness = harness(desired, physical.clone(), vec![], vec![]);
    let device = inspect(&mut harness.daemon);
    assert_eq!(device.admission.config(), Some(&physical));
    assert!(harness.calls.borrow().is_empty());
}

const FIRST_CONNECTION: &str = "0f3a6c1e-2b4d-4e5f-8a9b-0c1d2e3f4a5b/001/009";
const SECOND_CONNECTION: &str = "0f3a6c1e-2b4d-4e5f-8a9b-0c1d2e3f4a5b/001/019";

fn saved_levels(h: &Harness) -> Option<DeviceLevels> {
    h.levels.saved.borrow().get("1-8.3").cloned()
}

#[test]
fn failed_level_save_retries_the_latest_value_after_unplug() {
    for mute in [false, true] {
        let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
        h.levels.fail_next_save.set(true);
        h.daemon.observe_controls(Instant::now());
        assert_eq!(saved_levels(&h), None);

        let mut latest = wave3_config();
        if mute {
            latest.input_mute = true;
            h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(latest.clone()));
        }
        observe_again(&mut h);
        assert_eq!(h.levels.saves.get(), 1);
        fs::remove_file(h.daemon.paths.usb_devices.join("1-8.3")).expect("unplug");
        h.daemon.handle(Command::Refresh, Origin::Client).expect("refresh");
        h.daemon.observe_controls(Instant::now() + Duration::from_secs(6));
        h.daemon.observe_controls(Instant::now() + Duration::from_secs(12));

        assert_eq!(
            saved_levels(&h),
            Some(DeviceLevels::read(Some(FIRST_CONNECTION.into()), &latest))
        );
        assert_eq!(h.levels.saves.get(), 2);
        assert_eq!(*h.calls.borrow(), []);
    }
}

#[test]
fn shutdown_retries_only_unsaved_levels() {
    for failed in [false, true] {
        let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
        h.levels.fail_next_save.set(failed);
        h.daemon.observe_controls(Instant::now());
        h.daemon.quiesce_for_shutdown().expect("shutdown");
        assert_eq!(h.levels.saves.get(), if failed { 2 } else { 1 });
        assert_eq!(
            saved_levels(&h),
            Some(DeviceLevels::read(Some(FIRST_CONNECTION.into()), &wave3_config()))
        );
        assert_eq!(*h.calls.borrow(), []);
    }
}

#[test]
fn a_new_connection_puts_back_the_saved_levels() {
    let mut alsa = wave3_config();
    alsa.input_gain.raw = 4096;
    alsa.headphone_volume.raw = -6016;
    let mut before = alsa.clone();
    before.input_gain.raw = 4726;
    before.headphone_volume.raw = -1536;
    before.headphone_mute = true;
    let mut gain = alsa.clone();
    gain.input_gain.raw = 4736;
    let mut headphone = gain.clone();
    headphone.headphone_volume = before.headphone_volume;
    let mut both = headphone.clone();
    both.headphone_mute = true;
    let mut h = unplug_after(
        &alsa,
        &before,
        vec![
            ConnectionOutcome::Applied(gain),
            ConnectionOutcome::Applied(headphone),
            ConnectionOutcome::Applied(both.clone()),
        ],
    );
    assert_eq!(h.levels.held.get(), 0, "a disconnect releases the ALSA lock");
    replug(&mut h);
    assert_eq!(
        *h.calls.borrow(),
        vec![
            Wave3Control::InputGain(librewave_core::FixedPointValue {
                raw: 4736,
                fractional_bits: 8
            }),
            Wave3Control::HeadphoneLevel(before.headphone_volume),
            Wave3Control::HeadphoneMute(true),
        ],
        "the dial gain rounds to the nearest write step"
    );
    assert_eq!(h.daemon.snapshot().devices[0].admission.config(), Some(&both));
    assert_eq!(h.levels.held.get(), 1, "the lock stays while the device is connected");
    assert_eq!(*h.saves.borrow(), 0, "restored levels do not become managed state");
    assert_eq!(
        saved_levels(&h),
        Some(DeviceLevels::read(Some(SECOND_CONNECTION.to_owned()), &both)),
        "the restored levels are saved for the new connection"
    );

    let mut fresh = harness(DesiredState::default(), alsa, vec![], vec![]);
    fresh.daemon.observe_controls(Instant::now());
    assert!(fresh.calls.borrow().is_empty());
}

fn unplug_after(
    connected: &Wave3ConfigSnapshot,
    before: &Wave3ConfigSnapshot,
    outcomes: Vec<ConnectionOutcome>,
) -> Harness {
    let mut h = harness(DesiredState::default(), connected.clone(), outcomes, vec![]);
    h.daemon.observe_controls(Instant::now());
    let due = h.daemon.control_reads[&DeviceId(1)];
    h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(before.clone()));
    h.daemon.observe_controls(due);
    let due = h.daemon.control_reads[&DeviceId(1)];
    h.refreshes
        .borrow_mut()
        .push_back(ConnectionRefreshOutcome::Failed(AdmissionError::Disconnected));
    h.daemon.observe_controls(due);
    assert!(h.daemon.connections.is_empty());
    h
}

fn replug(h: &mut Harness) {
    *h.levels.connection.borrow_mut() = Some(SECOND_CONNECTION.to_owned());
    observe_again(h);
}

fn observe_again(h: &mut Harness) {
    let retry = h.daemon.control_reads[&DeviceId(1)];
    h.daemon.observe_controls(retry);
}

#[test]
fn a_new_connection_unmutes_and_leaves_an_unchanged_dial_level() {
    let mut alsa = wave3_config();
    alsa.input_gain.raw = 4726;
    let before = alsa.clone();
    alsa.input_mute = true;
    let mut h = unplug_after(&alsa, &before, vec![ConnectionOutcome::Applied(before.clone())]);
    replug(&mut h);
    assert_eq!(*h.calls.borrow(), vec![Wave3Control::MicrophoneMute(false)]);
}

#[test]
fn a_daemon_restart_on_the_same_connection_keeps_the_device_levels() {
    let mut device = wave3_config();
    device.headphone_volume.raw = -2048;
    let mut h = harness(DesiredState::default(), device.clone(), vec![], vec![]);
    let mut saved = SavedLevels::default();
    saved.set(
        "1-8.3".to_owned(),
        DeviceLevels::read(Some(FIRST_CONNECTION.into()), &wave3_config()),
    );
    h.daemon.levels = saved;
    h.daemon.observe_controls(Instant::now());
    assert!(h.calls.borrow().is_empty(), "the same connection writes nothing");
    assert_eq!(saved_levels(&h), Some(DeviceLevels::read(Some(FIRST_CONNECTION.into()), &device)));

    let mut h = harness(DesiredState::default(), device, vec![], vec![]);
    let mut saved = SavedLevels::default();
    saved.set(
        "1-8.3".to_owned(),
        DeviceLevels::read(Some(FIRST_CONNECTION.into()), &wave3_config()),
    );
    h.daemon.levels = saved;
    *h.levels.connection.borrow_mut() = Some(SECOND_CONNECTION.to_owned());
    h.daemon.observe_controls(Instant::now());
    assert_eq!(
        *h.calls.borrow(),
        vec![Wave3Control::HeadphoneLevel(wave3_config().headphone_volume)]
    );
}

#[test]
fn saved_levels_wait_for_the_alsa_lock() {
    let alsa = wave3_config();
    let mut before = alsa.clone();
    before.headphone_volume.raw = -1536;
    let mut h = unplug_after(&alsa, &before, vec![ConnectionOutcome::Applied(before.clone())]);
    h.levels.lockable.set(false);
    replug(&mut h);
    assert!(h.calls.borrow().is_empty(), "ALSA could still overwrite a write now");
    assert_eq!(
        saved_levels(&h).map(|saved| saved.headphone_level),
        Some(before.headphone_volume),
        "ALSA's values do not replace the saved levels"
    );
    assert_eq!(
        h.daemon.snapshot().devices[0].admission.control_access(),
        librewave_core::ControlAccessState::Writable
    );

    h.levels.lockable.set(true);
    observe_again(&mut h);
    assert_eq!(*h.calls.borrow(), vec![Wave3Control::HeadphoneLevel(before.headphone_volume)]);
    assert_eq!(h.daemon.snapshot().devices[0].admission.config(), Some(&before));
    assert_eq!(h.levels.held.get(), 1);
}

fn change_level_before_alsa_lock() -> (Harness, Wave3ConfigSnapshot) {
    let alsa = wave3_config();
    let mut before = alsa.clone();
    before.headphone_volume.raw = -1536;
    let mut chosen = alsa.clone();
    chosen.headphone_volume.raw = -3072;
    let mut h = unplug_after(&alsa, &before, vec![ConnectionOutcome::Applied(chosen.clone())]);
    h.levels.lockable.set(false);
    replug(&mut h);
    let generation = h.daemon.snapshot().devices[0].admission.generation().expect("admitted");
    h.daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: generation,
                control: Wave3Control::HeadphoneLevel(chosen.headphone_volume),
            },
            librewave_core::Origin::Client,
        )
        .expect("write the headphone level");
    assert_eq!(saved_levels(&h), Some(DeviceLevels::read(Some(FIRST_CONNECTION.into()), &chosen)));
    (h, chosen)
}

#[test]
fn read_failure_after_a_level_edit_cannot_reapply_the_previous_volume() {
    let (mut h, chosen) = change_level_before_alsa_lock();
    h.levels.lockable.set(true);
    h.refreshes.borrow_mut().extend([
        ConnectionRefreshOutcome::Unchanged(chosen.clone()),
        ConnectionRefreshOutcome::Failed(AdmissionError::TimedOut),
        ConnectionRefreshOutcome::Changed(chosen.clone()),
    ]);
    let failure = h.daemon.handle(Command::CheckAudioAccess, Origin::Client).expect_err("timeout");
    assert_eq!(failure.kind, IpcErrorKind::AudioAccess { error: AdmissionError::TimedOut });
    h.daemon.handle(Command::CheckAudioAccess, Origin::Client).expect("fresh admission");
    assert_eq!(*h.calls.borrow(), [Wave3Control::HeadphoneLevel(chosen.headphone_volume)]);
    assert_eq!(saved_levels(&h), Some(DeviceLevels::read(Some(SECOND_CONNECTION.into()), &chosen)));
}

#[test]
fn a_level_written_while_the_restore_waits_replaces_the_saved_one() {
    let (mut h, chosen) = change_level_before_alsa_lock();
    h.levels.lockable.set(true);
    observe_again(&mut h);
    assert_eq!(
        *h.calls.borrow(),
        vec![Wave3Control::HeadphoneLevel(chosen.headphone_volume)],
        "the restore does not put back the older level"
    );
    assert_eq!(saved_levels(&h).map(|saved| saved.headphone_level), Some(chosen.headphone_volume));
}

#[test]
fn a_dial_change_during_the_restore_keeps_the_device_writable() {
    let alsa = wave3_config();
    let mut before = alsa.clone();
    before.input_gain.raw = 4096;
    before.headphone_volume.raw = -1536;
    let mut changed = alsa.clone();
    changed.headphone_volume.raw = -2048;
    let mut h =
        unplug_after(&alsa, &before, vec![ConnectionOutcome::StaleBaseline(changed.clone())]);
    replug(&mut h);
    assert_eq!(h.calls.borrow().len(), 1, "the restore stops at the stale baseline");
    let device = &h.daemon.snapshot().devices[0];
    assert_eq!(device.admission.config(), Some(&changed));
    assert_eq!(device.admission.control_access(), librewave_core::ControlAccessState::Writable);
    assert_eq!(
        saved_levels(&h).map(|saved| saved.headphone_level),
        Some(changed.headphone_volume),
        "the dial's value is saved"
    );
}

#[test]
fn a_locked_connection_saves_no_levels() {
    let mut desired = DesiredState::default();
    desired.stage("1-8.3".to_owned(), Wave3Control::GainLock(true)).expect("pending control");
    let mut h = harness(desired, wave3_config(), vec![], vec![]);
    h.daemon.observe_controls(Instant::now());
    assert!(matches!(
        h.daemon.snapshot().devices[0].admission,
        DeviceAdmissionSnapshot::Admitted { write_access: DeviceWriteAccess::Locked { .. }, .. }
    ));
    assert_eq!(saved_levels(&h), None);
}

#[test]
fn reconnect_restores_sparse_controls_and_locks_after_partial_failure() {
    let mut desired = DesiredState::default();
    desired.stage("1-8.3".to_owned(), Wave3Control::Clipguard(true)).expect("stage clipguard");
    desired.promote("1-8.3").expect("promote clipguard");
    desired.stage("1-8.3".to_owned(), Wave3Control::LowCut(true)).expect("stage low cut");
    desired.promote("1-8.3").expect("promote low cut");
    let mut after_first = wave3_config();
    after_first.clipguard_enable = true;
    let mut restored = after_first.clone();
    restored.lowcut_enable = true;
    let mut success = harness(
        desired.clone(),
        wave3_config(),
        vec![
            ConnectionOutcome::Applied(after_first.clone()),
            ConnectionOutcome::Applied(restored.clone()),
        ],
        vec![],
    );
    let device = inspect(&mut success.daemon);
    assert_eq!(device.admission.config(), Some(&restored));
    assert_eq!(device.admission.control_access(), librewave_core::ControlAccessState::Writable);
    assert_eq!(success.calls.borrow().len(), 2);

    let mut partial = harness(
        desired,
        wave3_config(),
        vec![
            ConnectionOutcome::Applied(after_first.clone()),
            ConnectionOutcome::Failed {
                observed: Some(after_first.clone()),
                restoration_unverified: false,
                message: "injected restore failure".to_owned(),
            },
        ],
        vec![],
    );
    let device = inspect(&mut partial.daemon);
    assert_eq!(device.admission.config(), Some(&after_first));
    assert!(matches!(
        device.admission,
        DeviceAdmissionSnapshot::Admitted {
            write_access: DeviceWriteAccess::Locked {
                reason: DeviceWriteLockReason::RestoreFailed
            },
            ..
        }
    ));
    let error = partial
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::MicrophoneMute(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("write lockout");
    assert!(matches!(error.kind, IpcErrorKind::DeviceWriteLocked { .. }));
    assert_eq!(partial.calls.borrow().len(), 2);
}

#[test]
fn pending_state_and_unverified_restore_never_publish_a_default_config() {
    let mut pending = DesiredState::default();
    pending.stage("1-8.3".to_owned(), Wave3Control::GainLock(true)).expect("stage pending control");
    let mut pending_restart = harness(pending, wave3_config(), vec![], vec![]);
    let device = inspect(&mut pending_restart.daemon);
    assert!(matches!(
        device.admission,
        DeviceAdmissionSnapshot::Admitted {
            write_access: DeviceWriteAccess::Locked {
                reason: DeviceWriteLockReason::PersistenceAmbiguous
            },
            ..
        }
    ));
    assert!(pending_restart.calls.borrow().is_empty());

    let mut desired = DesiredState::default();
    desired
        .stage("1-8.3".to_owned(), Wave3Control::Clipguard(true))
        .expect("stage desired control");
    desired.promote("1-8.3").expect("promote desired control");
    let mut unverified = harness(
        desired,
        wave3_config(),
        vec![ConnectionOutcome::Failed {
            observed: None,
            restoration_unverified: true,
            message: "unverified restoration".to_owned(),
        }],
        vec![],
    );
    let device = inspect(&mut unverified.daemon);
    assert_eq!(device.admission.config(), None);
    assert!(matches!(
        device.admission,
        DeviceAdmissionSnapshot::Admitted {
            write_access: DeviceWriteAccess::Locked {
                reason: DeviceWriteLockReason::RestorationUnverified
            },
            config: None,
            ..
        }
    ));
}

#[test]
fn final_save_failure_leaves_pending_state_for_restart_lockout() {
    let mut changed = wave3_config();
    changed.clipguard_enable = true;
    let mut failed_promotion = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::Applied(changed)],
        vec![SaveAction::Ok, SaveAction::Before],
    );
    inspect(&mut failed_promotion.daemon);
    let error = failed_promotion
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("promotion failure");
    assert_eq!(error.kind, IpcErrorKind::PersistenceAmbiguous);
    let persisted = failed_promotion.store_state.borrow().clone();
    assert!(persisted.get("1-8.3").is_some_and(|state| state.pending.is_some()));
    let mut restarted = harness(persisted, wave3_config(), vec![], vec![]);
    let device = inspect(&mut restarted.daemon);
    assert_eq!(device.admission.control_access(), librewave_core::ControlAccessState::WriteLocked);
    assert!(restarted.calls.borrow().is_empty());

    let mut failed_cleanup = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::StaleBaseline(wave3_config())],
        vec![SaveAction::Ok, SaveAction::Before],
    );
    inspect(&mut failed_cleanup.daemon);
    let error = failed_cleanup
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("pending cleanup failure");
    assert_eq!(error.kind, IpcErrorKind::PersistenceAmbiguous);
    assert!(
        failed_cleanup
            .store_state
            .borrow()
            .get("1-8.3")
            .is_some_and(|state| state.pending.is_some())
    );
}

#[test]
fn post_rename_save_failures_lock_without_false_acknowledgement() {
    let mut uncertain_stage =
        harness(DesiredState::default(), wave3_config(), vec![], vec![SaveAction::After]);
    inspect(&mut uncertain_stage.daemon);
    let error = uncertain_stage
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("uncertain pending stage");
    assert_eq!(error.kind, IpcErrorKind::PersistenceAmbiguous);
    assert!(uncertain_stage.calls.borrow().is_empty());
    assert!(
        uncertain_stage
            .store_state
            .borrow()
            .get("1-8.3")
            .is_some_and(|state| state.pending.is_some())
    );

    let mut uncertain_promotion = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::Applied(wave3_config())],
        vec![SaveAction::Ok, SaveAction::After],
    );
    inspect(&mut uncertain_promotion.daemon);
    let error = uncertain_promotion
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("uncertain pending promotion");
    assert_eq!(error.kind, IpcErrorKind::PersistenceAmbiguous);
    assert_eq!(
        uncertain_promotion.daemon.snapshot().devices[0].admission.control_access(),
        librewave_core::ControlAccessState::WriteLocked
    );
    assert!(
        uncertain_promotion.store_state.borrow().get("1-8.3").is_some_and(|state| state
            .managed
            .clipguard
            == Some(true)
            && state.pending.is_none())
    );

    let mut uncertain_cleanup = harness(
        DesiredState::default(),
        wave3_config(),
        vec![ConnectionOutcome::StaleBaseline(wave3_config())],
        vec![SaveAction::Ok, SaveAction::After],
    );
    inspect(&mut uncertain_cleanup.daemon);
    let error = uncertain_cleanup
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: DeviceGeneration::new([0; 16], 1),
                control: Wave3Control::Clipguard(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("uncertain pending cleanup");
    assert_eq!(error.kind, IpcErrorKind::PersistenceAmbiguous);
    assert_eq!(
        uncertain_cleanup.daemon.snapshot().devices[0].admission.control_access(),
        librewave_core::ControlAccessState::WriteLocked
    );
    assert!(
        uncertain_cleanup
            .store_state
            .borrow()
            .get("1-8.3")
            .is_some_and(|state| state.pending.is_none())
    );
}

#[test]
fn invalid_loaded_topology_or_control_fails_before_connection() {
    let invalid_control = librewave_core::FixedPointValue { raw: 1, fractional_bits: 8 };
    let mut invalid_semantic = DesiredState::default();
    invalid_semantic
        .stage("1-8.3".to_owned(), Wave3Control::InputGain(invalid_control))
        .expect("stage malformed fixture");
    let mut invalid_topology = DesiredState::default();
    invalid_topology
        .stage("1-8.3.invalid".to_owned(), Wave3Control::Clipguard(true))
        .expect("stage malformed topology fixture");

    for state in [invalid_semantic, invalid_topology] {
        let calls = Rc::new(RefCell::new(0_u32));
        let connector_calls = Rc::clone(&calls);
        let store = FakeStore {
            state: Rc::new(RefCell::new(state)),
            actions: Rc::new(RefCell::new(VecDeque::new())),
            saves: Rc::new(RefCell::new(0)),
        };
        let result = Daemon::with_components(
            LinuxInventory::new(),
            librewave_platform_linux::DiscoveryPaths::default(),
            Box::new(store),
            Box::new(MemoryMixerStore::default()),
            move |_| {
                *connector_calls.borrow_mut() += 1;
                Err(AdmissionError::Transport)
            },
        );
        assert!(matches!(result, Err(PersistenceError::InvalidState(_))));
        assert_eq!(*calls.borrow(), 0);
    }
}

#[test]
fn reconnect_disconnect_drops_connection_and_reports_disconnected() {
    let mut desired = DesiredState::default();
    desired
        .stage("1-8.3".to_owned(), Wave3Control::Clipguard(true))
        .expect("stage desired control");
    desired.promote("1-8.3").expect("promote desired control");
    let mut disconnected =
        harness(desired, wave3_config(), vec![ConnectionOutcome::Disconnected], vec![]);
    let device = inspect(&mut disconnected.daemon);
    assert_eq!(device.connection, DeviceConnection::Disconnected);
    assert!(matches!(
        device.admission,
        DeviceAdmissionSnapshot::Failed { error: AdmissionError::Disconnected }
    ));
    assert!(!disconnected.daemon.connections.contains_key(&DeviceId(1)));
}

pub(crate) struct DiscoveryFixture {
    root: std::path::PathBuf,
    pub(crate) paths: librewave_platform_linux::DiscoveryPaths,
}

impl Drop for DiscoveryFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn discovery_fixture() -> DiscoveryFixture {
    let nonce =
        SystemTime::now().duration_since(UNIX_EPOCH).expect("clock before epoch").as_nanos();
    let root = std::env::temp_dir().join(format!("librewave-daemon-fixture-{nonce}"));
    let usb_target = root.join("sys/devices/pci/usb1/1-8.3");
    let usb_bus = root.join("sys/bus/usb/devices");
    let sound_cards = root.join("sys/class/sound");
    let asound_root = root.join("proc/asound");
    fs::create_dir_all(&usb_target).expect("create USB fixture");
    fs::create_dir_all(&usb_bus).expect("create USB bus fixture");
    fs::create_dir_all(&sound_cards).expect("create sound fixture");
    fs::create_dir_all(&asound_root).expect("create ALSA fixture");
    fs::write(usb_target.join("idVendor"), "0fd9\n").expect("write vendor");
    fs::write(usb_target.join("idProduct"), "0070\n").expect("write product");
    symlink(&usb_target, usb_bus.join("1-8.3")).expect("link USB fixture");
    let asound_cards = root.join("proc/asound/cards");
    fs::write(&asound_cards, "").expect("write ALSA cards");
    DiscoveryFixture {
        root: root.clone(),
        paths: librewave_platform_linux::DiscoveryPaths {
            usb_devices: usb_bus,
            sound_cards,
            asound_cards,
            asound_root,
        },
    }
}

#[test]
fn audio_and_controls_share_discovery_but_explicit_refresh_is_immediate() {
    let fixture = discovery_fixture();
    let mut daemon = Daemon::with_inventory(LinuxInventory::new(), fixture.paths.clone());
    daemon.enable_audio().expect("request audio");
    daemon.audio_tick();
    assert_eq!(daemon.snapshot().devices.len(), 1);

    fs::remove_file(fixture.paths.usb_devices.join("1-8.3")).expect("disconnect fixture");
    assert_eq!(daemon.control_tick(), None);
    assert_eq!(daemon.snapshot().devices.len(), 1, "same observation interval");
    daemon.handle(Command::Refresh, Origin::Client).expect("refresh");
    assert_eq!(daemon.snapshot().devices, []);
}

#[test]
fn idle_deadline_follows_control_reads_inventory_and_failed_saves() {
    let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    let now = Instant::now();
    let inventory = now + Duration::from_secs(30);
    h.daemon.next_inventory = inventory;
    h.daemon.observe_controls(now + Duration::from_secs(5));
    assert_eq!(h.daemon.control_tick(), Some(now + Duration::from_millis(5500)));
    h.daemon.next_inventory = now + Duration::from_secs(4);
    assert_eq!(h.daemon.control_tick(), Some(now + Duration::from_secs(4)));
    h.daemon.level_save_retry = Some(now + Duration::from_secs(2));
    assert_eq!(h.daemon.control_tick(), Some(now + Duration::from_secs(2)));
    h.daemon.preview = Some(Preview::PlayingSince(now));
    assert_eq!(h.daemon.control_tick(), None);
    assert!(h.calls.borrow().is_empty());
}

#[test]
fn stable_ids_survive_card_order_swaps_and_topology_reconnects() {
    let (fixture, usb_bus, usb_a, usb_c, card7_link, card8_link) = two_device_fixture();
    let mut daemon = Daemon::with_inventory(LinuxInventory::new(), fixture.paths.clone());
    daemon.refresh_inventory(librewave_core::Origin::Recovery);
    let id_a = daemon
        .candidates
        .iter()
        .find(|(_, candidate)| candidate.topology.as_str() == "1-8.2")
        .map(|(id, _)| *id)
        .expect("topology A ID");
    let id_b = daemon
        .candidates
        .iter()
        .find(|(_, candidate)| candidate.topology.as_str() == "1-8.3")
        .map(|(id, _)| *id)
        .expect("topology B ID");
    assert_ne!(id_a, id_b);
    daemon
        .state
        .update_device_inspection(
            id_a,
            DeviceConnection::Connected,
            DeviceAdmissionSnapshot::Failed {
                error: librewave_core::AdmissionError::PermissionDenied,
            },
            librewave_core::Origin::Client,
        )
        .expect("topology A exists");

    fs::remove_file(&card7_link).expect("remove card 7 link");
    fs::remove_file(&card8_link).expect("remove card 8 link");
    symlink(fixture.root.join("sys/devices/pci/usb1/1-8.3/1-8.3:1.0/sound/card7"), &card7_link)
        .expect("swap card 7 link");
    symlink(fixture.root.join("sys/devices/pci/usb1/1-8.2/1-8.2:1.0/sound/card8"), &card8_link)
        .expect("swap card 8 link");
    daemon.refresh_inventory(librewave_core::Origin::Recovery);

    assert_eq!(daemon.candidates.get(&id_a).expect("topology A candidate").alsa_cards[0].number, 8);
    assert_eq!(daemon.candidates.get(&id_b).expect("topology B candidate").alsa_cards[0].number, 7);
    assert!(matches!(
        daemon
            .snapshot()
            .devices
            .iter()
            .find(|device| device.id == id_a)
            .expect("topology A snapshot")
            .admission,
        DeviceAdmissionSnapshot::Failed { error: librewave_core::AdmissionError::PermissionDenied }
    ));
    let ids: Vec<_> = daemon.snapshot().devices.iter().map(|device| device.id).collect();
    let mut expected_ids = vec![id_a, id_b];
    expected_ids.sort_unstable();
    assert_eq!(ids, expected_ids);
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));

    fs::remove_file(usb_bus.join("1-8.2")).expect("disconnect topology A");
    daemon.refresh_inventory(librewave_core::Origin::Recovery);
    assert_eq!(daemon.snapshot().devices.len(), 1);
    assert!(!daemon.candidates.contains_key(&id_a));

    symlink(&usb_a, usb_bus.join("1-8.2")).expect("reconnect topology A");
    daemon.refresh_inventory(librewave_core::Origin::Recovery);
    assert_eq!(
        daemon
            .candidates
            .iter()
            .find(|(_, candidate)| candidate.topology.as_str() == "1-8.2")
            .map(|(id, _)| *id),
        Some(id_a)
    );

    let new_topology = usb_bus.join("1-8.4");
    symlink(&usb_c, &new_topology).expect("observe new topology");
    daemon.refresh_inventory(librewave_core::Origin::Recovery);
    let id_c = daemon
        .candidates
        .iter()
        .find(|(_, candidate)| candidate.topology.as_str() == "1-8.4")
        .map(|(id, _)| *id)
        .expect("topology C ID");
    assert_ne!(id_c, id_a);
    assert_ne!(id_c, id_b);
    assert!(id_c > id_a && id_c > id_b);
}

fn two_device_fixture() -> (
    DiscoveryFixture,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let nonce =
        SystemTime::now().duration_since(UNIX_EPOCH).expect("clock before epoch").as_nanos();
    let root = std::env::temp_dir().join(format!("librewave-two-device-{nonce}"));
    let usb_bus = root.join("sys/bus/usb/devices");
    let usb_a = root.join("sys/devices/pci/usb1/1-8.2");
    let usb_b = root.join("sys/devices/pci/usb1/1-8.3");
    let usb_c = root.join("sys/devices/pci/usb1/1-8.4");
    let sound_cards = root.join("sys/class/sound");
    let asound_root = root.join("proc/asound");
    for path in [&usb_a, &usb_b, &usb_c, &sound_cards, &asound_root, &usb_bus] {
        fs::create_dir_all(path).expect("create two-device fixture");
    }
    for (topology, usb) in [("1-8.2", &usb_a), ("1-8.3", &usb_b), ("1-8.4", &usb_c)] {
        fs::write(usb.join("idVendor"), "0fd9\n").expect("write vendor");
        fs::write(usb.join("idProduct"), "0070\n").expect("write product");
        fs::create_dir_all(usb.join(format!("{topology}:1.0/sound/card7")))
            .expect("create card 7 target");
        fs::create_dir_all(usb.join(format!("{topology}:1.0/sound/card8")))
            .expect("create card 8 target");
        if topology != "1-8.4" {
            symlink(usb, usb_bus.join(topology)).expect("link USB device");
        }
    }
    let card7 = root.join("sys/class/sound/card7");
    let card8 = root.join("sys/class/sound/card8");
    fs::create_dir_all(&card7).expect("create card 7");
    fs::create_dir_all(&card8).expect("create card 8");
    let card7_link = card7.join("device");
    let card8_link = card8.join("device");
    symlink(usb_a.join("1-8.2:1.0/sound/card7"), &card7_link).expect("link card 7");
    symlink(usb_b.join("1-8.3:1.0/sound/card8"), &card8_link).expect("link card 8");
    fs::create_dir_all(asound_root.join("card7")).expect("create ALSA card 7");
    fs::create_dir_all(asound_root.join("card8")).expect("create ALSA card 8");
    fs::write(asound_root.join("card7/id"), "Wave3A\n").expect("write card 7 ID");
    fs::write(asound_root.join("card8/id"), "Wave3B\n").expect("write card 8 ID");
    let asound_cards = root.join("proc/asound/cards");
    fs::write(
        &asound_cards,
        " 7 [Wave3A] - USB-Audio - Elgato Wave:3\n 8 [Wave3B] - USB-Audio - Elgato Wave:3\n",
    )
    .expect("write ALSA summary");
    let fixture = DiscoveryFixture {
        root: root.clone(),
        paths: librewave_platform_linux::DiscoveryPaths {
            usb_devices: usb_bus.clone(),
            sound_cards,
            asound_cards,
            asound_root,
        },
    };
    (fixture, usb_bus, usb_a, usb_c, card7_link, card8_link)
}

#[test]
fn unverified_restoration_and_cleanup_failure_publish_no_observed_config() {
    for failure in [SaveAction::Before, SaveAction::After] {
        let mut h = harness(
            DesiredState::default(),
            wave3_config(),
            vec![ConnectionOutcome::Failed {
                observed: None,
                restoration_unverified: true,
                message: "readback and restoration failed".to_owned(),
            }],
            vec![SaveAction::Ok, failure],
        );
        inspect(&mut h.daemon);
        let error = h
            .daemon
            .handle(
                Command::SetWave3Control {
                    id: DeviceId(1),
                    expected_generation: DeviceGeneration::new([0; 16], 1),
                    control: Wave3Control::Clipguard(true),
                },
                librewave_core::Origin::Client,
            )
            .expect_err("ambiguous cleanup");
        assert_eq!(error.kind, IpcErrorKind::PersistenceAmbiguous);
        assert_eq!(
            h.daemon.snapshot().devices[0].admission.config(),
            None,
            "failed verification must not publish the old baseline as observed hardware state"
        );
    }
}

#[test]
fn restart_rejects_previous_daemon_device_generation() {
    let mut first = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    let old = inspect(&mut first.daemon).admission.generation().expect("admitted generation");
    let mut changed = wave3_config();
    changed.lowcut_enable = true;
    let mut restarted = harness(DesiredState::default(), changed, vec![], vec![]);
    restarted.daemon.epoch = [1; 16];
    let current = inspect(&mut restarted.daemon).admission.generation().expect("new generation");
    assert_eq!(current, DeviceGeneration::new([1; 16], 1));
    let result = restarted.daemon.handle(
        Command::SetWave3Control {
            id: DeviceId(1),
            expected_generation: old,
            control: Wave3Control::LowCut(false),
        },
        librewave_core::Origin::Client,
    );
    assert!(matches!(
        result.expect_err("previous daemon token").kind,
        IpcErrorKind::StaleDeviceGeneration { .. }
    ));
    assert_eq!(*restarted.saves.borrow(), 0);
    assert!(restarted.calls.borrow().is_empty(), "stale command reached hardware adapter");
    restarted
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: current,
                control: Wave3Control::LowCut(false),
            },
            librewave_core::Origin::Client,
        )
        .expect("current daemon token");
    assert_eq!(restarted.calls.borrow().len(), 1);
}

#[test]
fn exhausted_hardware_generation_stops_before_persistence_and_usb() {
    let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    let generation = inspect(&mut h.daemon).admission.generation().expect("admission");
    h.daemon.device_generations.insert("1-8.3".to_owned(), u64::MAX);
    let error = h
        .daemon
        .handle(
            Command::SetWave3Control {
                id: DeviceId(1),
                expected_generation: generation,
                control: Wave3Control::LowCut(true),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("exhausted generation");
    assert_eq!(error.kind, IpcErrorKind::DeviceGenerationExhausted);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.saves.borrow(), 0);
}

#[test]
fn raw_gain_readback_and_reconnect_never_become_unmanaged_desired_state() {
    let mut before = wave3_config();
    before.input_gain.raw = 4_726;
    let mut after = before.clone();
    after.input_gain.raw = 4_096;
    after.volume_select = librewave_core::VolumeSelection::Headphone;
    let mut test = harness(DesiredState::default(), before.clone(), vec![], vec![]);
    assert_eq!(inspect(&mut test.daemon).admission.config(), Some(&before));
    test.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(after.clone()));
    assert_eq!(inspect(&mut test.daemon).admission.config(), Some(&after));
    assert!(test.calls.borrow().is_empty());
    assert_eq!(*test.saves.borrow(), 0);
    assert_eq!(*test.store_state.borrow(), DesiredState::default());

    let mut reopened = harness(test.store_state.borrow().clone(), after.clone(), vec![], vec![]);
    assert_eq!(inspect(&mut reopened.daemon).admission.config(), Some(&after));
    assert!(reopened.calls.borrow().is_empty());
    assert_eq!(*reopened.saves.borrow(), 0);
}

#[test]
fn inspection_preserves_physical_knob_mode_and_raw_gain() {
    let mut before = wave3_config();
    before.input_gain.raw = 4_726;
    let mut after = before.clone();
    after.volume_select = librewave_core::VolumeSelection::Headphone;
    let control = Wave3Control::KnobTarget(librewave_core::VolumeSelection::Headphone);
    let mut desired = DesiredState::default();
    desired.stage("1-8.3".to_owned(), control).expect("valid fake-device operation");
    desired.promote("1-8.3").expect("valid fake-device operation");
    let mut test =
        harness(desired, before.clone(), vec![ConnectionOutcome::Applied(after.clone())], vec![]);
    assert_eq!(inspect(&mut test.daemon).admission.config(), Some(&before));
    assert!(test.calls.borrow().is_empty());
    assert_eq!(
        test.store_state
            .borrow()
            .get("1-8.3")
            .expect("valid fake-device operation")
            .managed
            .input_gain,
        None
    );
}

#[test]
fn audio_commands_preserve_profiles_and_repeated_start_is_idempotent() {
    let mut daemon = Daemon::from_snapshot(Snapshot::empty());
    let profile = daemon.snapshot().mixer.profile.clone();
    let response = daemon
        .handle(Command::StartAudio, librewave_core::Origin::Client)
        .expect("valid fake-device operation");
    assert!(matches!(response, Response::AudioStarting { .. }));
    let generation = daemon.snapshot().generation;
    daemon
        .handle(Command::StartAudio, librewave_core::Origin::Client)
        .expect("valid fake-device operation");
    assert_eq!(daemon.snapshot().generation, generation);
    daemon.audio_maintenance_tick();
    let response = daemon
        .handle(Command::StopAudio, librewave_core::Origin::Client)
        .expect("valid fake-device operation");
    assert!(matches!(response, Response::AudioStopped { .. }));
    assert!(!daemon.audio.as_ref().expect("retained attempt counter").needs_tick());
    assert_eq!(daemon.snapshot().mixer.profile, profile);
    let generation = daemon.snapshot().generation;
    daemon
        .handle(Command::StopAudio, librewave_core::Origin::Client)
        .expect("valid fake-device operation");
    daemon.audio_tick();
    assert_eq!(daemon.snapshot().generation, generation);
}

#[test]
fn automatic_observation_adopts_without_restoring_managed_values_or_saving() {
    let mut desired = DesiredState::default();
    desired
        .stage("1-8.3".into(), Wave3Control::MicrophoneMute(true))
        .expect("valid observation fixture");
    desired.promote("1-8.3").expect("valid observation fixture");
    let mut h = harness(desired.clone(), wave3_config(), vec![], vec![]);
    h.daemon.observe_controls(Instant::now());
    let first = h.daemon.snapshot().clone();
    assert!(!first.devices[0].admission.config().expect("valid observation fixture").input_mute);
    assert_eq!(*h.connections.borrow(), 1);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.saves.borrow(), 0);
    let due = h.daemon.control_reads[&DeviceId(1)];
    h.daemon.observe_controls(due);
    assert_eq!(h.daemon.snapshot(), &first, "unchanged reads cannot churn generations");
    assert_eq!(*h.store_state.borrow(), desired);
}

#[test]
fn timed_observation_preserves_physical_changes_and_mixer_generation() {
    let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    h.daemon.observe_controls(Instant::now());
    let due = h.daemon.control_reads[&DeviceId(1)];
    let mixer = h.daemon.snapshot().mixer.clone();
    let mut physical = wave3_config();
    physical.input_mute = true;
    physical.volume_select = librewave_core::VolumeSelection::Headphone;
    physical.input_gain.raw = 4726;
    h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(physical.clone()));
    h.daemon.observe_controls(due.checked_sub(Duration::from_millis(1)).expect("read deadline"));
    assert_eq!(h.refreshes.borrow().len(), 1);
    h.daemon.observe_controls(due);
    assert!(h.refreshes.borrow().is_empty());
    assert_eq!(h.daemon.snapshot().devices[0].admission.config(), Some(&physical));
    assert_eq!(h.daemon.snapshot().devices[0].admission.generation(), Some(SECOND_GENERATION));
    assert_eq!(h.daemon.snapshot().mixer, mixer);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.saves.borrow(), 0);
    assert_eq!(*h.store_state.borrow(), DesiredState::default());
}

#[test]
fn automatic_observation_keeps_pending_writes_locked() {
    let mut desired = DesiredState::default();
    desired
        .stage("1-8.3".into(), Wave3Control::MicrophoneMute(true))
        .expect("valid observation fixture");
    let mut h = harness(desired.clone(), wave3_config(), vec![], vec![]);
    h.daemon.observe_controls(Instant::now());
    assert!(matches!(
        h.daemon.snapshot().devices[0].admission,
        DeviceAdmissionSnapshot::Admitted {
            write_access: DeviceWriteAccess::Locked {
                reason: DeviceWriteLockReason::PersistenceAmbiguous
            },
            ..
        }
    ));
    let due = h.daemon.control_reads[&DeviceId(1)];
    h.daemon.observe_controls(due);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.store_state.borrow(), desired);
    assert_eq!(*h.saves.borrow(), 0);
}

#[test]
fn automatic_observation_fails_closed_and_backs_off_transient_errors() {
    for (error, retryable) in [
        (AdmissionError::MalformedResponse, false),
        (AdmissionError::DescriptorMismatch, false),
        (AdmissionError::UnsupportedApi { api: librewave_core::ApiVersion::new(99, 0) }, false),
        (AdmissionError::Disconnected, true),
        (AdmissionError::PermissionDenied, true),
        (AdmissionError::InterfaceBusy, true),
        (AdmissionError::TimedOut, true),
    ] {
        let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
        h.daemon.observe_controls(Instant::now());
        let due = h.daemon.control_reads[&DeviceId(1)];
        h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Failed(error.clone()));
        h.daemon.observe_controls(due);
        assert!(h.daemon.connections.is_empty());
        assert_eq!(
            h.daemon.snapshot().devices[0].admission,
            DeviceAdmissionSnapshot::Failed { error: error.clone() }
        );
        let retry = h.daemon.control_reads[&DeviceId(1)];
        assert!(retry >= due + Duration::from_secs(5));
        h.daemon
            .observe_controls(retry.checked_sub(Duration::from_millis(1)).expect("retry deadline"));
        assert_eq!(*h.connections.borrow(), 1);
        h.daemon.observe_controls(retry);
        assert_eq!(*h.connections.borrow(), if retryable { 2 } else { 1 }, "{error}");
        assert_eq!(h.daemon.connections.contains_key(&DeviceId(1)), retryable);
        assert_eq!(h.daemon.snapshot().devices[0].admission.config().is_some(), retryable);
        assert!(h.calls.borrow().is_empty());
    }
}

#[test]
fn microphone_mute_after_observation_changes_only_the_requested_control() {
    let mut physical = wave3_config();
    physical.input_gain.raw = 4726;
    physical.headphone_mute = true;
    let mut muted = physical.clone();
    muted.input_mute = true;
    let mut h = harness(
        DesiredState::default(),
        physical.clone(),
        vec![
            ConnectionOutcome::Applied(muted.clone()),
            ConnectionOutcome::Applied(physical.clone()),
        ],
        vec![],
    );
    h.daemon.observe_controls(Instant::now());
    for (value, expected) in [(true, &muted), (false, &physical)] {
        let generation = h.daemon.snapshot().devices[0]
            .admission
            .generation()
            .expect("valid observation fixture");
        let response = h
            .daemon
            .handle(
                Command::SetWave3Control {
                    id: DeviceId(1),
                    expected_generation: generation,
                    control: Wave3Control::MicrophoneMute(value),
                },
                librewave_core::Origin::Client,
            )
            .expect("valid observation fixture");
        assert!(matches!(response, Response::ControlChanged { .. }));
        assert_eq!(h.daemon.snapshot().devices[0].admission.config(), Some(expected));
    }
    assert_eq!(
        *h.calls.borrow(),
        vec![Wave3Control::MicrophoneMute(true), Wave3Control::MicrophoneMute(false)]
    );
    assert_eq!(*h.connections.borrow(), 1);
    let saved = h.store_state.borrow();
    assert!(saved.get("1-8.3").expect("valid observation fixture").pending.is_none());
    let managed = &saved.get("1-8.3").expect("valid observation fixture").managed;
    assert_eq!(managed.microphone_mute, Some(false));
    assert_eq!(managed.input_gain, None);
    assert_eq!(managed.headphone_mute, None);
}

#[test]
fn managed_restoration_requires_explicit_inspection_after_automatic_adoption() {
    let mut desired = DesiredState::default();
    desired.stage("1-8.3".into(), Wave3Control::Clipguard(true)).expect("stage");
    desired.promote("1-8.3").expect("promote");
    let mut muted = wave3_config();
    muted.clipguard_enable = true;
    let mut h =
        harness(desired, wave3_config(), vec![ConnectionOutcome::Applied(muted.clone())], vec![]);
    h.daemon.observe_controls(Instant::now());
    assert!(h.calls.borrow().is_empty());
    let inspected = inspect(&mut h.daemon);
    assert_eq!(inspected.admission.config(), Some(&muted));
    assert_eq!(*h.calls.borrow(), vec![Wave3Control::Clipguard(true)]);
    let due = h.daemon.control_reads[&DeviceId(1)];
    h.daemon.observe_controls(due);
    assert_eq!(h.calls.borrow().len(), 1, "polling never restores managed values");
}

#[test]
fn inactive_meter_requests_do_not_read_hardware_save_or_advance_generations() {
    let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
    let before = h.daemon.snapshot().clone();
    for _ in 0..10 {
        assert!(matches!(
            h.daemon.handle(Command::GetMeters, librewave_core::Origin::Client),
            Ok(Response::Meters { meters: librewave_core::MeterSnapshot::Unavailable { .. } })
        ));
    }
    assert_eq!(h.daemon.snapshot(), &before);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.connections.borrow(), 0);
    assert_eq!(*h.saves.borrow(), 0);
}

#[test]
fn input_changes_are_durable_atomic_and_refuse_stale_or_running_layout_changes() {
    let (mut daemon, retained, saves) = mixer_daemon(vec![]);
    let name = librewave_core::InputName::try_new("Music").expect("name");
    let response = daemon
        .handle(
            Command::AddMixerInput { expected_generation: MixerGeneration(0), name },
            librewave_core::Origin::Client,
        )
        .expect("add input");
    assert!(matches!(response, Response::MixerChanged { .. }));
    assert_eq!(retained.borrow().source(SourceId::new(3)).expect("saved source").name, "Music");
    let before = daemon.snapshot().clone();
    let error = daemon
        .handle(
            Command::RemoveMixerInput {
                expected_generation: MixerGeneration(0),
                source: SourceId::new(3),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("stale layout change");
    assert!(matches!(error.kind, IpcErrorKind::StaleMixerGeneration { .. }));
    assert_eq!(daemon.snapshot(), &before);
    assert_eq!(*saves.borrow(), 1);
    daemon.audio_session.enabled = true;
    assert!(
        daemon
            .handle(
                Command::AddMixerInput { expected_generation: MixerGeneration(1), name },
                librewave_core::Origin::Client
            )
            .is_err()
    );
    assert_eq!(*saves.borrow(), 1);
    daemon.audio_session.enabled = false;
    daemon
        .handle(
            Command::RemoveMixerInput {
                expected_generation: MixerGeneration(1),
                source: SourceId::new(3),
            },
            librewave_core::Origin::Client,
        )
        .expect("remove input");
    assert!(retained.borrow().source(SourceId::new(3)).is_none());
}

#[test]
fn previews_change_no_saved_state_and_a_commit_ends_them() {
    let (mut daemon, retained, saves) = mixer_daemon(vec![]);
    let before = daemon.snapshot().clone();
    let level = librewave_core::MixerLevel::Route {
        source: SourceId::new(2),
        target: librewave_core::MixTarget::Monitor,
        fader: librewave_core::FaderGain::MIN,
    };
    for _ in 0..3 {
        let response = daemon
            .handle(
                Command::PreviewMixer { expected_generation: MixerGeneration(0), level },
                librewave_core::Origin::Client,
            )
            .expect("preview");
        assert!(matches!(response, Response::Mixer { .. }));
    }
    assert_eq!(daemon.snapshot(), &before);
    assert_eq!(*saves.borrow(), 0);
    assert!(daemon.preview.is_some());
    let stale = daemon
        .handle(
            Command::PreviewMixer { expected_generation: MixerGeneration(7), level },
            librewave_core::Origin::Client,
        )
        .expect_err("stale preview");
    assert!(matches!(stale.kind, IpcErrorKind::StaleMixerGeneration { .. }));
    daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: SourceId::new(2),
                target: librewave_core::MixTarget::Monitor,
                route: librewave_core::MixRoute::new(true, librewave_core::FaderGain::MIN),
            },
            librewave_core::Origin::Client,
        )
        .expect("commit");
    assert!(daemon.preview.is_none());
    assert_eq!(*saves.borrow(), 1);
    assert_eq!(retained.borrow().generation, MixerGeneration(1));
}

#[test]
fn a_preview_without_a_follow_up_expires() {
    let (mut daemon, _, saves) = mixer_daemon(vec![]);
    let level = librewave_core::MixerLevel::Output {
        target: librewave_core::MixTarget::Monitor,
        fader: librewave_core::FaderGain::MIN,
    };
    daemon
        .handle(
            Command::PreviewMixer { expected_generation: MixerGeneration(0), level },
            librewave_core::Origin::Client,
        )
        .expect("preview");
    let Some(Preview::PlayingSince(since)) = daemon.preview else {
        panic!("preview runs");
    };
    daemon.expire_preview(since + PREVIEW_TIMEOUT.saturating_sub(Duration::from_millis(1)));
    assert!(daemon.preview.is_some(), "a renewed drag keeps its preview");
    daemon.expire_preview(since + PREVIEW_TIMEOUT);
    assert!(daemon.preview.is_none(), "the saved level returns");
    assert_eq!(*saves.borrow(), 0);
}

#[test]
fn a_busy_engine_retries_the_saved_level_without_restarting_audio() {
    let (mut audio, control) = crate::audio::tests::running_supervisor();
    let saved = MixerProfile::default();
    let quieter =
        librewave_core::MixerLevel::Output { target: MixTarget::Monitor, fader: FaderGain::MIN }
            .apply(&saved)
            .expect("valid preview");
    apply_to_engine(Some(&mut audio), &quieter).expect("start preview");
    let mut preview = Some(Preview::PlayingSince(Instant::now()));
    control.events.borrow_mut().clear();
    control.prepare_error.set(true);
    let now = Instant::now();
    let error = restore_preview(&mut preview, Some(&mut audio), &saved).expect_err("busy");
    assert_eq!(error.kind, IpcErrorKind::AudioNotReady);
    assert_eq!(control.last_prepared_profile.borrow().as_ref(), Some(&quieter));
    let retry = preview.expect("restore remains pending");
    assert!(!retry.due(now + Duration::from_millis(5)));
    assert!(retry.due(Instant::now() + Duration::from_millis(250)));

    control.prepare_error.set(false);
    restore_preview(&mut preview, Some(&mut audio), &saved).expect("retry");
    assert!(preview.is_none());
    assert_eq!(control.last_prepared_profile.borrow().as_ref(), Some(&saved));
    assert_eq!(
        &*control.events.borrow(),
        &["prepare profile", "prepare profile", "commit profile"]
    );
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
}

#[test]
fn a_no_op_or_unsaved_commit_ends_the_preview() {
    let level = librewave_core::MixerLevel::Route {
        source: SourceId::new(2),
        target: librewave_core::MixTarget::Monitor,
        fader: librewave_core::FaderGain::MIN,
    };
    let preview = |daemon: &mut Daemon| {
        daemon
            .handle(
                Command::PreviewMixer { expected_generation: MixerGeneration(0), level },
                librewave_core::Origin::Client,
            )
            .expect("preview");
        assert!(daemon.preview.is_some());
    };
    let saved_route = |daemon: &Daemon| {
        daemon.snapshot().mixer.profile.source(SourceId::new(2)).expect("System").controls.monitor()
    };
    let (mut daemon, _, saves) = mixer_daemon(vec![]);
    preview(&mut daemon);
    let route = saved_route(&daemon);
    daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: SourceId::new(2),
                target: librewave_core::MixTarget::Monitor,
                route,
            },
            librewave_core::Origin::Client,
        )
        .expect("unchanged commit");
    assert!(daemon.preview.is_none(), "the saved level replaces the preview");
    assert_eq!(*saves.borrow(), 0);

    let (mut daemon, _, _) = mixer_daemon(vec![SaveAction::Before]);
    preview(&mut daemon);
    daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: SourceId::new(2),
                target: librewave_core::MixTarget::Monitor,
                route: librewave_core::MixRoute::new(true, librewave_core::FaderGain::MIN),
            },
            librewave_core::Origin::Client,
        )
        .expect_err("unsaved commit");
    assert!(daemon.preview.is_none());
}

#[test]
fn the_first_run_profile_is_saved_and_reloads_unchanged() {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos();
    let root = std::env::temp_dir().join(format!("librewave-first-run-{nonce}"));
    fs::create_dir_all(&root).expect("profile directory");
    let path = root.join("mixer-state.json");
    let mut store = crate::persistence::FileMixerStateStore::new(path.clone());
    let first = store.load().expect("first-run profile");
    assert!(path.exists(), "the first-run profile is saved");
    let again = store.load().expect("saved profile");
    assert_eq!(again, first, "a restart sees the same profile");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn reset_replaces_the_layout_with_new_default_inputs_and_keeps_hardware_state() {
    let (mut daemon, retained, saves) = mixer_daemon(vec![]);
    let name = librewave_core::InputName::try_new("Extra").expect("name");
    daemon
        .handle(
            Command::AddMixerInput { expected_generation: MixerGeneration(0), name },
            librewave_core::Origin::Client,
        )
        .expect("add input");
    let devices = daemon.snapshot().devices.clone();
    daemon
        .handle(
            Command::ResetMixer { expected_generation: MixerGeneration(1) },
            librewave_core::Origin::Client,
        )
        .expect("reset");
    let profile = retained.borrow().clone();
    assert_eq!(profile.generation, MixerGeneration(2));
    assert_eq!(
        profile.sources.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["Microphone", "System", "Music", "Browser", "Voice Chat", "Game"]
    );
    assert!(profile.source(SourceId::new(3)).is_none());
    assert_eq!(daemon.snapshot().devices, devices);
    assert_eq!(*saves.borrow(), 2);
    assert!(
        daemon
            .handle(
                Command::ResetMixer { expected_generation: MixerGeneration(1) },
                librewave_core::Origin::Client,
            )
            .is_err()
    );
}

#[test]
fn failed_input_saves_leave_the_retained_layout_unchanged() {
    for action in [SaveAction::Before, SaveAction::After] {
        let (mut daemon, _, saves) = mixer_daemon(vec![action]);
        let before = daemon.snapshot().clone();
        assert!(
            daemon
                .handle(
                    Command::AddMixerInput {
                        expected_generation: MixerGeneration(0),
                        name: librewave_core::InputName::try_new("Music").expect("name")
                    },
                    librewave_core::Origin::Client
                )
                .is_err()
        );
        assert_eq!(daemon.snapshot(), &before);
        assert_eq!(*saves.borrow(), 1);
    }
}

#[test]
fn paired_faders_and_software_outputs_use_one_durable_profile_revision() {
    use librewave_core::SYSTEM_SOURCE_ID;
    let (mut daemon, retained, saves) = mixer_daemon(vec![]);
    let muted = MixRoute::new(false, FaderGain::UNITY);
    daemon
        .handle(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: SYSTEM_SOURCE_ID,
                target: MixTarget::Stream,
                route: muted,
            },
            librewave_core::Origin::Client,
        )
        .expect("mute stream route");
    let level = FaderGain::from_decibels(-6.5).expect("level");
    daemon
        .handle(
            Command::SetMixerFaders {
                expected_generation: MixerGeneration(1),
                source: SYSTEM_SOURCE_ID,
                monitor: level,
                stream: level,
            },
            librewave_core::Origin::Client,
        )
        .expect("paired faders");
    let controls = retained.borrow().source(SYSTEM_SOURCE_ID).expect("source").controls;
    assert!(controls.monitor().enabled());
    assert!(!controls.stream().enabled());
    assert_eq!(controls.monitor().fader(), level);
    assert_eq!(controls.stream().fader(), level);
    assert_eq!(retained.borrow().generation, MixerGeneration(2));
    let before = daemon.snapshot().clone();
    let command = Command::SetMixerOutput {
        expected_generation: MixerGeneration(2),
        target: MixTarget::Monitor,
        route: MixRoute::new(false, level),
    };
    daemon.handle(command, librewave_core::Origin::Client).expect("output mute");
    assert_eq!(retained.borrow().outputs.route(MixTarget::Monitor), MixRoute::new(false, level));
    assert_eq!(
        retained.borrow().outputs.route(MixTarget::Stream),
        librewave_core::OutputControls::default().route(MixTarget::Stream)
    );
    assert_eq!(daemon.snapshot().devices, before.devices);
    assert_eq!(daemon.snapshot().mixer.profile.sources, before.mixer.profile.sources);
    assert_eq!(*saves.borrow(), 3);
    assert!(matches!(
        daemon
            .handle(command, librewave_core::Origin::Client)
            .expect_err("stale output request")
            .kind,
        IpcErrorKind::StaleMixerGeneration { .. }
    ));
    assert_eq!(*saves.borrow(), 3);
}

#[test]
fn output_and_paired_fader_save_failures_do_not_advance_retained_state() {
    use librewave_core::SYSTEM_SOURCE_ID;
    for action in [SaveAction::Before, SaveAction::After] {
        for command in [
            Command::SetMixerFaders {
                expected_generation: MixerGeneration(0),
                source: SYSTEM_SOURCE_ID,
                monitor: FaderGain::MIN,
                stream: FaderGain::MAX,
            },
            Command::SetMixerOutput {
                expected_generation: MixerGeneration(0),
                target: MixTarget::Stream,
                route: MixRoute::new(false, FaderGain::MIN),
            },
        ] {
            let (mut daemon, _, saves) = mixer_daemon(vec![action]);
            let before = daemon.snapshot().clone();
            assert!(daemon.handle(command, librewave_core::Origin::Client).is_err());
            assert_eq!(daemon.snapshot(), &before);
            assert_eq!(*saves.borrow(), 1);
        }
    }
}

#[test]
fn audio_access_reuses_the_observed_connection_without_restoring_managed_controls() {
    let mut desired = DesiredState::default();
    desired.stage("1-8.3".into(), Wave3Control::MicrophoneMute(true)).expect("desired fixture");
    desired.promote("1-8.3").expect("desired fixture");
    let mut h = harness(desired.clone(), wave3_config(), vec![], vec![]);
    h.daemon.observe_controls(Instant::now());
    assert_eq!(*h.connections.borrow(), 1);
    h.daemon.connector = Box::new(|_| panic!("audio access opened a second USB connection"));
    let mut physical = wave3_config();
    physical.input_gain.raw = 4726;
    h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Changed(physical.clone()));
    let mixer = h.daemon.snapshot().mixer.clone();
    assert!(matches!(
        h.daemon.handle(Command::CheckAudioAccess, Origin::Client),
        Ok(Response::AudioAccessChecked)
    ));
    assert!(h.refreshes.borrow().is_empty(), "access must perform a fresh configuration read");
    assert_eq!(h.daemon.snapshot().devices[0].admission.config(), Some(&physical));
    assert_eq!(h.daemon.snapshot().mixer, mixer);
    assert!(matches!(
        h.daemon.handle(Command::CheckAudioAccess, Origin::Client),
        Ok(Response::AudioAccessChecked)
    ));
    assert_eq!(*h.connections.borrow(), 1);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.saves.borrow(), 0);
    assert_eq!(*h.store_state.borrow(), desired);
    assert!(!h.daemon.audio_session.enabled && h.daemon.audio_session.defaults.is_none());
}

#[test]
fn audio_access_skips_managed_controls_on_first_observation() {
    let mut desired = DesiredState::default();
    desired.stage("1-8.3".into(), Wave3Control::MicrophoneMute(true)).expect("desired fixture");
    desired.promote("1-8.3").expect("desired fixture");
    let mut h = harness(desired.clone(), wave3_config(), vec![], vec![]);
    assert!(matches!(
        h.daemon.handle(Command::CheckAudioAccess, Origin::Client),
        Ok(Response::AudioAccessChecked)
    ));
    assert_eq!(*h.connections.borrow(), 1);
    assert!(!h.daemon.snapshot().devices[0].admission.config().expect("config").input_mute);
    assert!(h.calls.borrow().is_empty());
    assert_eq!(*h.saves.borrow(), 0);
    assert_eq!(*h.store_state.borrow(), desired);
}

#[test]
fn audio_access_waits_for_the_level_lock_before_restoring_due_levels() {
    for lockable in [false, true] {
        let mut saved = wave3_config();
        saved.headphone_volume.raw = -1536;
        let mut h = harness(
            DesiredState::default(),
            wave3_config(),
            vec![ConnectionOutcome::Applied(saved.clone())],
            vec![],
        );
        h.daemon
            .levels
            .set("1-8.3".into(), DeviceLevels::read(Some(SECOND_CONNECTION.into()), &saved));
        h.levels.lockable.set(lockable);
        h.daemon.handle(Command::CheckAudioAccess, Origin::Client).expect("admission");
        if !lockable {
            assert_eq!(*h.calls.borrow(), []);
            assert_eq!(h.levels.held.get(), 0);
            h.levels.lockable.set(true);
            h.daemon.handle(Command::CheckAudioAccess, Origin::Client).expect("retry");
        }
        assert_eq!(h.levels.held.get(), 1);
        assert_eq!(*h.calls.borrow(), [Wave3Control::HeadphoneLevel(saved.headphone_volume)]);
        assert_eq!(h.daemon.snapshot().devices[0].admission.config(), Some(&saved));
    }
}

#[test]
fn audio_access_rejects_a_failed_read_after_taking_the_level_lock() {
    for already_observed in [false, true] {
        let config = wave3_config();
        let mut h = harness(DesiredState::default(), config.clone(), vec![], vec![]);
        h.daemon
            .levels
            .set("1-8.3".into(), DeviceLevels::read(Some(SECOND_CONNECTION.into()), &config));
        if already_observed {
            h.levels.lockable.set(false);
            h.daemon.observe_controls(Instant::now());
            h.levels.lockable.set(true);
            h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Unchanged(config));
        }
        h.refreshes
            .borrow_mut()
            .push_back(ConnectionRefreshOutcome::Failed(AdmissionError::TimedOut));

        let failure = h
            .daemon
            .handle(Command::CheckAudioAccess, Origin::Client)
            .expect_err("post-lock read failed");
        assert_eq!(failure.kind, IpcErrorKind::AudioAccess { error: AdmissionError::TimedOut });
        assert_eq!(h.levels.held.get(), 0);
        assert_eq!(h.daemon.snapshot().devices[0].admission.config(), None);
        h.daemon.handle(Command::CheckAudioAccess, Origin::Client).expect("fresh admission");
        assert_eq!(*h.connections.borrow(), 2);
        assert_eq!(h.levels.held.get(), 1);
        assert_eq!(*h.calls.borrow(), []);
    }
}

#[test]
fn audio_access_reports_retained_read_and_initial_admission_failures_without_takeover() {
    for error in [
        AdmissionError::MalformedResponse,
        AdmissionError::PermissionDenied,
        AdmissionError::Disconnected,
    ] {
        let mut h = harness(DesiredState::default(), wave3_config(), vec![], vec![]);
        h.daemon.observe_controls(Instant::now());
        h.refreshes.borrow_mut().push_back(ConnectionRefreshOutcome::Failed(error.clone()));
        let failure =
            h.daemon.handle(Command::CheckAudioAccess, Origin::Client).expect_err("read must fail");
        assert!(failure.message.starts_with("Wave:3 audio admission failed:"));
        assert_eq!(failure.kind, IpcErrorKind::AudioAccess { error: error.clone() });
        assert_eq!(
            h.daemon.snapshot().devices[0].admission,
            DeviceAdmissionSnapshot::Failed { error: error.clone() }
        );
        assert!(h.daemon.connections.is_empty());
        assert_eq!(*h.connections.borrow(), 1);
        assert!(h.calls.borrow().is_empty());
        assert!(!h.daemon.audio_session.enabled && h.daemon.audio_session.defaults.is_none());
        h.daemon.connector = Box::new(move |_| Err(error.clone()));
        assert!(matches!(
            h.daemon
                .handle(Command::CheckAudioAccess, Origin::Client)
                .expect_err("admission must fail")
                .kind,
            IpcErrorKind::AudioAccess { .. }
        ));
        assert_eq!(*h.saves.borrow(), 0);
    }
}

#[path = "manager/admission_tests.rs"]
mod audio_admission;

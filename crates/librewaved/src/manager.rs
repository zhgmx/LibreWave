mod observation;
mod session;
use crate::audio_session::{
    AudioSession, AudioSessionStore, FileAudioSessionStore, MemoryAudioSessionStore,
};
use crate::control::{ConnectionOutcome, ConnectionRefreshOutcome, ManagedWave3Connection};
use crate::levels::{
    DeviceLevels, FileLevelStore, LevelHost, LevelLock, LevelStore, LinuxLevelHost,
    MemoryLevelStore, NoLevelHost, SavedLevels,
};
use crate::persistence::{
    DesiredState, DesiredStateStore, DesiredWave3Controls, FileDesiredStateStore,
    FileMixerStateStore, MixerStateStore,
};
use crate::{PersistenceError, audio::AudioSupervisor, control, device_snapshot};
use librewave_core::{
    AdmissionError, Command, DeviceAdmissionSnapshot, DeviceConnection, DeviceGeneration, DeviceId,
    DeviceSnapshot, DeviceWriteAccess, DeviceWriteLockReason, Event, MixRoute, MixTarget,
    MixerGeneration, MixerInactiveReason, MixerProfile, MixerRuntimeState, MixerSnapshot, Snapshot,
    SourceId, State, Wave3ConfigSnapshot, Wave3Control,
};
use librewave_ipc::{IpcError, IpcErrorKind, Response};
use librewave_platform_linux::{
    HostServiceInvocations, LinuxInventory, UsbDeviceCandidate, UsbTopology, Wave3UsbConnection,
    admission_error,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn ignore_reconciliation_event(_event: Option<Event>) {}

pub struct Daemon {
    inventory: LinuxInventory,
    paths: librewave_platform_linux::DiscoveryPaths,
    state: State,
    candidates: BTreeMap<DeviceId, UsbDeviceCandidate>,
    connector: Box<ConnectionFactory>,
    connections: BTreeMap<DeviceId, OwnedConnection>,
    epoch: [u8; 16],
    device_generations: BTreeMap<String, u64>,
    desired: DesiredState,
    store: Box<dyn DesiredStateStore>,
    mixer_store: Box<dyn MixerStateStore>,
    detect_applications: fn() -> Vec<(librewave_core::ApplicationId, librewave_core::DefaultInput)>,
    allocator: DeviceIdAllocator,
    audio: Option<AudioSupervisor>,
    next_inventory: Instant,
    audio_invocations: HostServiceInvocations,
    service_probe: Option<librewave_platform_linux::ServiceProbe>,
    next_service_probe: Instant,
    desktop_defaults: Box<dyn librewave_platform_linux::desktop_defaults::DesktopDefaultStore>,
    audio_endpoints: Box<dyn FnMut() -> std::io::Result<Vec<String>>>,
    audio_session: AudioSession,
    audio_session_store: Box<dyn AudioSessionStore>,
    defaults_recovery_pending: bool,
    preview: Option<Preview>,
    next_defaults_recovery: Instant,
    control_reads: BTreeMap<DeviceId, Instant>,
    levels: SavedLevels,
    level_save_retry: Option<Instant>,
    level_store: Box<dyn LevelStore>,
    level_host: Box<dyn LevelHost>,
}

type ConnectionFactory =
    dyn FnMut(&UsbDeviceCandidate) -> Result<Box<dyn ManagedWave3Connection>, AdmissionError>;

struct OwnedConnection {
    topology: String,
    connection: Box<dyn ManagedWave3Connection>,
    locked: Option<DeviceWriteLockReason>,
    observed_only: bool,
    connection_id: Option<String>,
    level_lock: Option<LevelLock>,
    levels_due: Option<DeviceLevels>,
    lock_error: Option<String>,
}

enum RestoreResult {
    Ready(Wave3ConfigSnapshot),
    Locked { config: Option<Wave3ConfigSnapshot>, reason: DeviceWriteLockReason },
    Failed(AdmissionError),
}

#[derive(Clone, Copy)]
enum AdmissionPurpose {
    Observe,
    RestoreManaged,
}

const INVENTORY_INTERVAL: Duration = Duration::from_secs(1);
const SERVICE_RECHECK_INTERVAL: Duration = Duration::from_millis(250);
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(3);
const PREVIEW_RETRY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
enum Preview {
    PlayingSince(Instant),
    RestoreAt(Instant),
}

impl Preview {
    fn due(self, now: Instant) -> bool {
        match self {
            Self::PlayingSince(started) => now.duration_since(started) >= PREVIEW_TIMEOUT,
            Self::RestoreAt(retry) => now >= retry,
        }
    }
}

impl Daemon {
    /// # Errors
    /// Returns an error when the desired-state path or its strict persisted state is invalid.
    pub fn new() -> Result<Self, PersistenceError> {
        let store = FileDesiredStateStore::new(profile_state_path("device-state.json")?);
        let mixer_store = FileMixerStateStore::new(profile_state_path("mixer-state.json")?);
        let mut daemon = Self::with_components(
            LinuxInventory::new(),
            librewave_platform_linux::DiscoveryPaths::default(),
            Box::new(store),
            Box::new(mixer_store),
            |candidate| {
                Wave3UsbConnection::open(candidate)
                    .map(|connection| Box::new(connection) as Box<dyn ManagedWave3Connection>)
                    .map_err(admission_error)
            },
        )?;
        daemon.audio_session_store =
            Box::new(FileAudioSessionStore(profile_state_path("audio-state.json")?));
        daemon.load_audio_session()?;
        daemon.level_store = Box::new(FileLevelStore(profile_state_path("device-levels.json")?));
        daemon.levels = daemon.level_store.load()?;
        daemon.level_host =
            Box::new(LinuxLevelHost(librewave_platform_linux::DiscoveryPaths::default()));
        Ok(daemon)
    }

    fn with_components(
        inventory: LinuxInventory,
        paths: librewave_platform_linux::DiscoveryPaths,
        mut store: Box<dyn DesiredStateStore>,
        mut mixer_store: Box<dyn MixerStateStore>,
        connector: impl FnMut(
            &UsbDeviceCandidate,
        ) -> Result<Box<dyn ManagedWave3Connection>, AdmissionError>
        + 'static,
    ) -> Result<Self, PersistenceError> {
        let desired = store.load()?;
        validate_desired_state(&desired)?;
        let mixer = mixer_store.load()?;
        let mut state = State::default();
        let mut snapshot = state.snapshot().clone();
        snapshot.mixer = MixerSnapshot::inactive(mixer);
        snapshot.audio = unprobed_audio();
        ignore_reconciliation_event(state.replace(snapshot, librewave_core::Origin::Recovery));
        Ok(Self {
            inventory,
            paths,
            state,
            candidates: BTreeMap::new(),
            connector: Box::new(connector),
            connections: BTreeMap::new(),
            epoch: librewave_platform_linux::new_daemon_epoch()?,
            device_generations: BTreeMap::new(),
            desired,
            store,
            mixer_store,
            detect_applications: librewave_platform_linux::desktop_entries::default_assignments,
            allocator: DeviceIdAllocator::default(),
            audio: None,
            next_inventory: Instant::now(),
            audio_invocations: HostServiceInvocations::default(),
            service_probe: Some(librewave_platform_linux::ServiceProbe::default()),
            next_service_probe: Instant::now(),
            desktop_defaults: Box::new(
                librewave_platform_linux::desktop_defaults::PipeWireDesktopDefaults,
            ),
            audio_session: AudioSession::default(),
            audio_session_store: Box::new(MemoryAudioSessionStore(AudioSession::default())),
            defaults_recovery_pending: false,
            preview: None,
            next_defaults_recovery: Instant::now(),
            control_reads: BTreeMap::new(),
            levels: SavedLevels::default(),
            level_save_retry: None,
            level_store: Box::new(MemoryLevelStore::default()),
            level_host: Box::new(NoLevelHost),
            audio_endpoints: Box::new(librewave_platform_linux::desktop_defaults::audio_endpoints),
        })
    }

    #[must_use]
    pub fn from_snapshot(snapshot: Snapshot) -> Self {
        let mixer_profile = snapshot.mixer.profile.clone();
        let mut state = State::default();
        ignore_reconciliation_event(state.replace(snapshot, librewave_core::Origin::Recovery));
        let allocator = DeviceIdAllocator::from_snapshot(state.snapshot());
        Self {
            inventory: LinuxInventory::new(),
            paths: librewave_platform_linux::DiscoveryPaths::default(),
            state,
            candidates: BTreeMap::new(),
            connector: Box::new(|_| Err(AdmissionError::Disconnected)),
            connections: BTreeMap::new(),
            epoch: [0; 16],
            device_generations: BTreeMap::new(),
            desired: DesiredState::default(),
            store: Box::new(MemoryStore::default()),
            mixer_store: Box::new(MemoryMixerStore { profile: mixer_profile }),
            detect_applications: Vec::new,
            allocator,
            audio: None,
            next_inventory: Instant::now(),
            audio_invocations: HostServiceInvocations::default(),
            service_probe: None,
            next_service_probe: Instant::now(),
            desktop_defaults: Box::new(UnavailableDesktopDefaults),
            audio_endpoints: Box::new(|| Ok(Vec::new())),
            audio_session: AudioSession::default(),
            audio_session_store: Box::new(MemoryAudioSessionStore(AudioSession::default())),
            defaults_recovery_pending: false,
            preview: None,
            next_defaults_recovery: Instant::now(),
            control_reads: BTreeMap::new(),
            levels: SavedLevels::default(),
            level_save_retry: None,
            level_store: Box::new(MemoryLevelStore::default()),
            level_host: Box::new(NoLevelHost),
        }
    }

    #[cfg(test)]
    #[must_use]
    fn with_connector(
        snapshot: Snapshot,
        candidates: BTreeMap<DeviceId, UsbDeviceCandidate>,
        desired: DesiredState,
        store: Box<dyn DesiredStateStore>,
        connector: impl FnMut(
            &UsbDeviceCandidate,
        ) -> Result<Box<dyn ManagedWave3Connection>, AdmissionError>
        + 'static,
    ) -> Self {
        let mut daemon = Self::from_snapshot(snapshot);
        daemon.candidates = candidates;
        daemon.desired = desired;
        daemon.store = store;
        daemon.connector = Box::new(connector);
        daemon
    }

    #[cfg(test)]
    #[must_use]
    fn with_mixer_store(snapshot: Snapshot, mixer_store: Box<dyn MixerStateStore>) -> Self {
        let mut daemon = Self::from_snapshot(snapshot);
        daemon.mixer_store = mixer_store;
        daemon
    }

    #[cfg(test)]
    fn with_inventory(
        inventory: LinuxInventory,
        paths: librewave_platform_linux::DiscoveryPaths,
    ) -> Self {
        let mut daemon = Self::with_components(
            inventory,
            paths,
            Box::new(MemoryStore::default()),
            Box::new(MemoryMixerStore::default()),
            |_| Err(AdmissionError::Disconnected),
        )
        .expect("memory store loads");
        daemon.service_probe = None;
        daemon
    }

    #[must_use]
    pub const fn snapshot(&self) -> &Snapshot {
        self.state.snapshot()
    }

    /// # Errors
    /// Returns an error while a canceled attempt still owns resources.
    pub fn enable_audio(&mut self) -> Result<(), IpcError> {
        if self.snapshot().mixer.runtime
            == (MixerRuntimeState::Inactive {
                reason: librewave_core::MixerInactiveReason::CleanupPending,
            })
        {
            return Err(audio_cleanup_error());
        }
        let starting = !self.audio_session.enabled;
        let mut session = self.audio_session.clone();
        session.enabled = true;
        self.save_audio_session(session)?;
        if starting && self.service_probe.is_some() {
            self.service_probe = Some(librewave_platform_linux::ServiceProbe::default());
            self.audio_invocations = HostServiceInvocations::default();
            self.next_service_probe = Instant::now();
            let mut snapshot = self.snapshot().clone();
            snapshot.audio = unprobed_audio();
            ignore_reconciliation_event(
                self.state.replace(snapshot, librewave_core::Origin::Recovery),
            );
        }
        self.activate_audio(librewave_core::Origin::Client)
    }

    fn activate_audio(&mut self, origin: librewave_core::Origin) -> Result<(), IpcError> {
        if let Some(audio) = self.audio.as_mut() {
            audio.enable().map_err(|()| audio_cleanup_error())?;
        } else {
            self.audio = Some(AudioSupervisor::new(self.epoch));
        }
        self.next_inventory = Instant::now();
        self.update_mixer_runtime(origin);
        Ok(())
    }

    fn stop_audio(&mut self, origin: librewave_core::Origin) -> Result<(), IpcError> {
        let mut session = self.audio_session.clone();
        session.enabled = false;
        let persistence = self.save_audio_session(session);
        self.defaults_recovery_pending = false;
        let result = self.audio.as_mut().map_or(Ok(()), AudioSupervisor::stop);
        self.update_mixer_runtime(origin);
        result.map_err(|()| audio_cleanup_error())?;
        persistence
    }

    pub(crate) fn quiesce_for_shutdown(&mut self) -> std::io::Result<()> {
        // A service restart must keep accepted intent on disk. Release only
        // the current process's resources, using the normal teardown order.
        let stopped = self.audio.as_mut().map_or(Ok(()), AudioSupervisor::stop);
        if self.level_save_retry.is_some() {
            self.save_levels();
        }
        stopped.map_err(|()| std::io::Error::other("audio cleanup failed during daemon shutdown"))
    }

    fn save_audio_session(&mut self, session: AudioSession) -> Result<(), IpcError> {
        if let Err(error) = self.audio_session_store.save(&session.persistent_state()) {
            if matches!(error, PersistenceError::SaveAfterRename(_)) {
                self.audio_session = session;
            }
            return Err(internal_error(format!("cannot save audio recovery state: {error}")));
        }
        self.audio_session = session;
        Ok(())
    }

    fn update_mixer_runtime(&mut self, origin: librewave_core::Origin) {
        let runtime = self.audio.as_ref().map(AudioSupervisor::runtime);
        if runtime == Some(self.snapshot().mixer.runtime) {
            return;
        }
        let mut snapshot = self.snapshot().clone();
        let profile = snapshot.mixer.profile;
        snapshot.mixer = match runtime {
            Some(MixerRuntimeState::Active) => MixerSnapshot::active(profile),
            Some(MixerRuntimeState::Inactive { reason }) => {
                MixerSnapshot::inactive_for(profile, reason)
            }
            None => MixerSnapshot::inactive(profile),
        };
        ignore_reconciliation_event(self.state.replace(snapshot, origin));
    }

    pub(crate) fn audio_wakeup_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        Some(self.audio.as_ref()?.graph_fd()?.as_raw_fd())
    }

    pub fn audio_tick(&mut self) {
        self.tick_audio(true);
    }

    pub(crate) fn audio_maintenance_tick(&mut self) {
        self.tick_audio(false);
    }

    fn tick_audio(&mut self, allow_start: bool) {
        self.expire_preview(Instant::now());
        if self.audio.as_ref().is_none_or(|audio| !audio.needs_tick()) {
            return;
        }
        let Some(mut supervisor) = self.audio.take() else {
            return;
        };
        self.supervise_audio(&mut supervisor, allow_start);
        self.audio = Some(supervisor);
        self.update_mixer_runtime(librewave_core::Origin::Recovery);
    }

    fn supervise_audio<H: crate::audio::SupervisedAudioHost>(
        &mut self,
        supervisor: &mut AudioSupervisor<H>,
        allow_start: bool,
    ) {
        let now = Instant::now();
        if allow_start && now >= self.next_inventory {
            ignore_reconciliation_event(self.refresh_inventory(librewave_core::Origin::Recovery));
        } else {
            self.poll_services();
        }
        let candidate =
            if self.candidates.len() == 1 { self.candidates.values().next() } else { None };
        let audio = &self.snapshot().audio;
        let previous_runtime = supervisor.runtime();
        let start = supervisor.reconcile(crate::audio::ReconcileContext {
            candidate,
            pipewire: &audio.pipewire,
            wireplumber: &audio.wireplumber,
            invocations: &self.audio_invocations,
            allow_start,
        });
        if let Some(request) = start {
            let profile = self.snapshot().mixer.profile.clone();
            supervisor.start_attempt(request, &profile, &mut |candidate| {
                self.admit_audio_candidate(candidate, librewave_core::Origin::Recovery).map_err(
                    |error| match error.kind {
                        IpcErrorKind::AudioAccess { error } => {
                            librewave_platform_linux::audio_host::LinuxAudioError::DeviceAdmission(
                                error,
                            )
                        }
                        _ => librewave_platform_linux::audio_host::LinuxAudioError::AudioAttempt {
                            phase: "daemon admission",
                            reason: error.message,
                        },
                    },
                )
            });
        }
        supervisor.poll_meters();
        let runtime = supervisor.runtime();
        if runtime != previous_runtime {
            match runtime {
                MixerRuntimeState::Active => {
                    self.defaults_recovery_pending = self.audio_session.selected;
                }
                MixerRuntimeState::Inactive { reason }
                    if previous_runtime == MixerRuntimeState::Active
                        || reason == MixerInactiveReason::HostServicesUnavailable =>
                {
                    self.next_service_probe =
                        self.next_service_probe.min(now + SERVICE_RECHECK_INTERVAL);
                }
                MixerRuntimeState::Inactive { .. } => {}
            }
        }
        if self.defaults_recovery_pending
            && runtime == MixerRuntimeState::Active
            && now >= self.next_defaults_recovery
        {
            self.next_defaults_recovery = now + Duration::from_secs(2);
            match self.desktop_defaults.recover() {
                Ok(_) => self.defaults_recovery_pending = false,
                Err(error) => eprintln!("librewaved: desktop default recovery pending: {error}"),
            }
        }
    }

    /// # Errors
    /// Returns an explicit IPC error when the command cannot be represented or completed.
    #[allow(
        clippy::too_many_lines,
        reason = "one dispatch table for the versioned daemon commands"
    )]
    pub fn handle(
        &mut self,
        command: Command,
        origin: librewave_core::Origin,
    ) -> Result<Response, IpcError> {
        match command {
            Command::Refresh => {
                ignore_reconciliation_event(self.refresh_inventory(origin));
                self.refresh_retained_connections()?;
                Ok(Response::Refreshed { snapshot: self.snapshot().clone() })
            }
            Command::GetStatus => {
                ignore_reconciliation_event(self.refresh_inventory(origin));
                Ok(Response::Status { snapshot: self.snapshot().clone() })
            }
            Command::ListDevices => {
                ignore_reconciliation_event(self.refresh_inventory(origin));
                Ok(Response::Devices { devices: self.snapshot().devices.clone() })
            }
            Command::InspectDevice { id } => {
                self.inspect(id, origin)?;
                let device = self.device(id)?.clone();
                Ok(Response::DeviceInspection { device })
            }
            Command::SetWave3Control { id, expected_generation, control } => {
                let device = self.set_control(id, expected_generation, control, origin)?;
                Ok(Response::ControlChanged { device })
            }
            Command::GetMixer => Ok(Response::Mixer { mixer: self.snapshot().mixer.clone() }),
            Command::GetApplications => Ok(Response::Applications {
                applications: self.audio.as_ref().map_or(
                    librewave_core::ApplicationSnapshot::Unavailable {
                        reason: librewave_core::MixerInactiveReason::AudioHostEngineNotConnected,
                    },
                    AudioSupervisor::applications,
                ),
            }),
            Command::RouteApplication { expected_generation, application, source } => {
                let audio = self.audio.as_mut().ok_or_else(|| IpcError {
                    kind: IpcErrorKind::InvalidRequest,
                    message: "Audio is inactive.".into(),
                })?;
                let applications = audio
                    .route_application(expected_generation, application, source)
                    .map_err(|message| IpcError { kind: IpcErrorKind::InvalidRequest, message })?;
                Ok(Response::Applications { applications })
            }
            Command::AddMixerInput { expected_generation, name } => {
                self.prepare_input_change(expected_generation)?;
                let next = self.snapshot().mixer.profile.with_input(name).map_err(|error| {
                    IpcError { kind: IpcErrorKind::InvalidRequest, message: error.to_string() }
                })?;
                Ok(Response::MixerChanged { mixer: self.commit_mixer_profile(next, origin)? })
            }
            Command::RemoveMixerInput { expected_generation, source } => {
                self.prepare_input_change(expected_generation)?;
                let next =
                    self.snapshot().mixer.profile.without_input(source).map_err(|error| {
                        IpcError { kind: IpcErrorKind::InvalidRequest, message: error.to_string() }
                    })?;
                Ok(Response::MixerChanged { mixer: self.commit_mixer_profile(next, origin)? })
            }
            Command::RenameMixerInput { expected_generation, source, name } => {
                self.check_mixer_generation(expected_generation)?;
                let next = self.snapshot().mixer.profile.renamed(source, name).map_err(|e| {
                    IpcError { kind: IpcErrorKind::InvalidRequest, message: e.to_string() }
                })?;
                Ok(Response::MixerChanged { mixer: self.commit_mixer_profile(next, origin)? })
            }
            Command::MoveMixerInput { expected_generation, source, position } => {
                self.check_mixer_generation(expected_generation)?;
                let next =
                    self.snapshot().mixer.profile.moved(source, usize::from(position)).map_err(
                        |e| IpcError { kind: IpcErrorKind::InvalidRequest, message: e.to_string() },
                    )?;
                Ok(Response::MixerChanged { mixer: self.commit_mixer_profile(next, origin)? })
            }
            Command::ResetMixer { expected_generation } => {
                self.prepare_input_change(expected_generation)?;
                let applications = (self.detect_applications)();
                let next = self.snapshot().mixer.profile.reset(&applications).map_err(|e| {
                    IpcError { kind: IpcErrorKind::InvalidRequest, message: e.to_string() }
                })?;
                Ok(Response::MixerChanged { mixer: self.commit_mixer_profile(next, origin)? })
            }
            Command::SetApplicationAssignment { expected_generation, application, source } => {
                self.check_mixer_generation(expected_generation)?;
                let next =
                    self.snapshot().mixer.profile.assigned(application, source).map_err(|e| {
                        IpcError { kind: IpcErrorKind::InvalidRequest, message: e.to_string() }
                    })?;
                Ok(Response::MixerChanged { mixer: self.commit_mixer_profile(next, origin)? })
            }
            Command::GetMeters => Ok(Response::Meters {
                meters: self.audio.as_ref().map_or_else(
                    || librewave_core::MeterSnapshot::Unavailable {
                        reason: librewave_core::MixerInactiveReason::AudioHostEngineNotConnected,
                    },
                    AudioSupervisor::meter_snapshot,
                ),
            }),
            Command::StartAudio => {
                self.enable_audio()?;
                Ok(Response::AudioStarting { mixer: self.snapshot().mixer.clone() })
            }
            Command::StopAudio => {
                self.stop_audio(origin)?;
                Ok(Response::AudioStopped { mixer: self.snapshot().mixer.clone() })
            }
            Command::CheckAudioAccess => self.check_audio_access(origin),
            Command::GetDesktopDefaults => {
                Ok(Response::DesktopDefaults { defaults: self.read_desktop_defaults()? })
            }
            Command::GetAudioEndpoints => self.read_audio_endpoints(),
            Command::CaptureDesktopDefaults => self.capture_desktop_defaults(),
            Command::SelectDesktopDefaults => self.select_desktop_defaults(),
            Command::RestoreDesktopDefaults => self.restore_desktop_defaults(),
            Command::CompleteDesktopRestore => self.complete_desktop_restore(),
            Command::SetMixerRoute { expected_generation, source, target, route } => {
                let mixer =
                    self.set_mixer_route(expected_generation, source, target, route, origin)?;
                Ok(Response::MixerChanged { mixer })
            }
            Command::SetMixerLowLatency { expected_generation, source, enabled } => {
                self.check_mixer_generation(expected_generation)?;
                let next = self
                    .snapshot()
                    .mixer
                    .profile
                    .with_low_latency(source, enabled)
                    .map_err(mixer_profile_error)?;
                let mixer = if next.generation == expected_generation {
                    self.end_preview()?;
                    self.snapshot().mixer.clone()
                } else {
                    self.commit_mixer_profile(next, origin)?
                };
                Ok(Response::MixerChanged { mixer })
            }
            Command::SetMixerFaders { expected_generation, source, monitor, stream } => {
                self.set_mixer_faders(expected_generation, source, monitor, stream, origin)
            }
            Command::SetMixerOutput { expected_generation, target, route } => {
                self.set_mixer_output(expected_generation, target, route, origin)
            }
            Command::PreviewMixer { expected_generation, level } => {
                self.preview_mixer(expected_generation, level)
            }
        }
    }

    fn preview_mixer(
        &mut self,
        expected_generation: MixerGeneration,
        level: librewave_core::MixerLevel,
    ) -> Result<Response, IpcError> {
        self.check_mixer_generation(expected_generation)?;
        let preview = level.apply(&self.snapshot().mixer.profile).map_err(|error| IpcError {
            kind: IpcErrorKind::InvalidRequest,
            message: error.to_string(),
        })?;
        apply_to_engine(self.audio.as_mut(), &preview)?;
        self.preview = Some(Preview::PlayingSince(Instant::now()));
        Ok(Response::Mixer { mixer: self.snapshot().mixer.clone() })
    }

    fn expire_preview(&mut self, now: Instant) {
        if self.preview.is_some_and(|preview| preview.due(now)) {
            self.restore_saved_levels();
        }
    }

    fn restore_saved_levels(&mut self) {
        let first_attempt = matches!(self.preview, Some(Preview::PlayingSince(_)));
        if let Err(error) = self.end_preview()
            && first_attempt
        {
            eprintln!("librewaved: retrying saved mixer levels: {}", error.message);
        }
    }

    fn end_preview(&mut self) -> Result<(), IpcError> {
        restore_preview(
            &mut self.preview,
            self.audio.as_mut(),
            &self.state.snapshot().mixer.profile,
        )
    }

    fn set_mixer_faders(
        &mut self,
        expected_generation: MixerGeneration,
        source: SourceId,
        monitor: librewave_core::FaderGain,
        stream: librewave_core::FaderGain,
        origin: librewave_core::Origin,
    ) -> Result<Response, IpcError> {
        self.check_mixer_generation(expected_generation)?;
        let current = &self.snapshot().mixer.profile;
        let controls = current
            .source(source)
            .ok_or_else(|| IpcError {
                kind: IpcErrorKind::MixerSourceNotFound { id: source },
                message: format!("mixer source {source} is not configured"),
            })?
            .controls;
        let mixer = if controls.monitor().fader() == monitor && controls.stream().fader() == stream
        {
            self.end_preview()?;
            self.snapshot().mixer.clone()
        } else {
            let next = current.with_faders(source, monitor, stream).map_err(mixer_profile_error)?;
            self.commit_mixer_profile(next, origin)?
        };
        Ok(Response::MixerChanged { mixer })
    }
    fn set_mixer_output(
        &mut self,
        expected_generation: MixerGeneration,
        target: MixTarget,
        route: MixRoute,
        origin: librewave_core::Origin,
    ) -> Result<Response, IpcError> {
        self.check_mixer_generation(expected_generation)?;
        let current = &self.snapshot().mixer.profile;
        let mixer = if current.outputs.route(target) == route {
            self.end_preview()?;
            self.snapshot().mixer.clone()
        } else {
            let next = current.with_output(target, route).map_err(mixer_profile_error)?;
            self.commit_mixer_profile(next, origin)?
        };
        Ok(Response::MixerChanged { mixer })
    }

    fn set_mixer_route(
        &mut self,
        expected_generation: MixerGeneration,
        source: SourceId,
        target: MixTarget,
        route: MixRoute,
        origin: librewave_core::Origin,
    ) -> Result<MixerSnapshot, IpcError> {
        let current = &self.snapshot().mixer.profile;
        if expected_generation != current.generation {
            return Err(IpcError {
                kind: IpcErrorKind::StaleMixerGeneration {
                    expected: expected_generation,
                    actual: current.generation,
                },
                message: format!(
                    "mixer generation {expected_generation} is stale; current generation is {}",
                    current.generation
                ),
            });
        }
        let source_snapshot = current.source(source).ok_or_else(|| IpcError {
            kind: IpcErrorKind::MixerSourceNotFound { id: source },
            message: format!("mixer source {source} is not configured"),
        })?;
        if source_snapshot.controls.route(target) == route {
            self.end_preview()?;
            return Ok(self.snapshot().mixer.clone());
        }
        let next = current.with_route(source, target, route).map_err(|error| match error {
            librewave_core::MixerProfileError::GenerationExhausted => IpcError {
                kind: IpcErrorKind::MixerGenerationExhausted,
                message: "mixer generation is exhausted".to_owned(),
            },
            other => internal_error(format!("validated mixer profile update failed: {other}")),
        })?;
        self.commit_mixer_profile(next, origin)
    }

    fn prepare_input_change(&self, expected: MixerGeneration) -> Result<(), IpcError> {
        self.check_mixer_generation(expected)?;
        if (self.audio_session.enabled
            || self.audio.as_ref().is_some_and(AudioSupervisor::needs_tick))
            && self.snapshot().mixer.runtime != MixerRuntimeState::Active
        {
            return Err(IpcError {
                kind: IpcErrorKind::AudioNotReady,
                message: "wait for mixer readiness or finish cleanup before changing input layout"
                    .to_owned(),
            });
        }
        Ok(())
    }

    fn check_mixer_generation(&self, expected: MixerGeneration) -> Result<(), IpcError> {
        let actual = self.snapshot().mixer.generation();
        if expected != actual {
            return Err(IpcError {
                kind: IpcErrorKind::StaleMixerGeneration { expected, actual },
                message: format!(
                    "mixer generation {expected} is stale; current generation is {actual}"
                ),
            });
        }
        Ok(())
    }

    fn commit_mixer_profile(
        &mut self,
        next: MixerProfile,
        origin: librewave_core::Origin,
    ) -> Result<MixerSnapshot, IpcError> {
        if let Err(error) =
            persist_mixer_profile(self.audio.as_mut(), &mut *self.mixer_store, &next)
        {
            self.restore_saved_levels();
            return Err(error);
        }
        self.preview = None;
        let mut snapshot = self.snapshot().clone();
        snapshot.mixer = match self.audio.as_ref().map(AudioSupervisor::runtime) {
            Some(MixerRuntimeState::Active) => MixerSnapshot::active(next),
            Some(MixerRuntimeState::Inactive { reason }) => {
                MixerSnapshot::inactive_for(next, reason)
            }
            None => MixerSnapshot::inactive(next),
        };
        let event = self.state.replace(snapshot, origin);
        if event.is_none() {
            return Err(internal_error(
                "persisted mixer state did not change the retained snapshot".to_owned(),
            ));
        }
        Ok(self.snapshot().mixer.clone())
    }

    fn inspect(&mut self, id: DeviceId, origin: librewave_core::Origin) -> Result<(), IpcError> {
        self.admit(id, origin, AdmissionPurpose::RestoreManaged)
    }

    fn admit(
        &mut self,
        id: DeviceId,
        origin: librewave_core::Origin,
        purpose: AdmissionPurpose,
    ) -> Result<(), IpcError> {
        self.device(id)?;
        if self.connections.get(&id).is_some_and(|owned| {
            matches!(owned.locked, None | Some(DeviceWriteLockReason::PersistenceAmbiguous))
                && !(matches!(purpose, AdmissionPurpose::RestoreManaged)
                    && owned.observed_only
                    && self.desired.get(&owned.topology).is_some())
        }) {
            return self.refresh_connection(id);
        }
        self.connections.remove(&id);
        let candidate =
            self.candidates.get(&id).cloned().ok_or_else(|| IpcError::device_not_found(id))?;
        let topology = candidate.topology.as_str().to_owned();
        let mut connection = match (self.connector)(&candidate) {
            Ok(connection) => connection,
            Err(error) => return self.fail_admission(id, error, origin),
        };
        let api = connection.api();
        let observed = connection.observed().map_err(internal_error)?;
        let restore = match self.desired.get(&topology).cloned() {
            Some(device) if device.pending.is_some() => RestoreResult::Locked {
                config: Some(observed),
                reason: DeviceWriteLockReason::PersistenceAmbiguous,
            },
            Some(device) if matches!(purpose, AdmissionPurpose::RestoreManaged) => {
                Self::restore_desired(connection.as_mut(), observed, &device.managed)
            }
            Some(_) | None => RestoreResult::Ready(observed),
        };
        let connection_id = self.level_host.connection_id(&candidate);
        let levels_due = self
            .levels
            .get(&topology)
            .filter(|saved| saved.due_on(connection_id.as_ref()))
            .cloned();
        let mut owned = OwnedConnection {
            topology,
            connection,
            locked: None,
            observed_only: matches!(purpose, AdmissionPurpose::Observe),
            connection_id,
            level_lock: None,
            levels_due,
            lock_error: None,
        };
        let restore = match restore {
            RestoreResult::Ready(observed) => {
                Self::settle_levels(self.level_host.as_mut(), &mut owned, &candidate, observed)
            }
            restore => restore,
        };
        let (config, locked) = match restore {
            RestoreResult::Ready(config) => (Some(config), None),
            RestoreResult::Locked { config, reason } => (config, Some(reason)),
            RestoreResult::Failed(error) => return self.fail_admission(id, error, origin),
        };
        owned.locked = locked;
        let generation = self.next_device_generation(&owned.topology)?;
        let write_access =
            locked.map_or(DeviceWriteAccess::Ready, |reason| DeviceWriteAccess::Locked { reason });
        self.connections.insert(id, owned);
        self.update_admission(
            id,
            DeviceConnection::Connected,
            DeviceAdmissionSnapshot::Admitted { api, generation, write_access, config },
            origin,
        )
    }

    /// Locks the ALSA level controls, then writes back saved levels that are
    /// due. Without the lock, due levels wait, because ALSA could still
    /// overwrite them. The daemon tries again on its next read.
    fn settle_levels(
        host: &mut dyn LevelHost,
        owned: &mut OwnedConnection,
        candidate: &UsbDeviceCandidate,
        mut observed: Wave3ConfigSnapshot,
    ) -> RestoreResult {
        if owned.level_lock.is_none() {
            match host.lock_levels(candidate) {
                Ok(lock) => {
                    owned.level_lock = Some(lock);
                    owned.lock_error = None;
                }
                Err(error) => {
                    if owned.levels_due.is_some() && owned.lock_error.as_ref() != Some(&error) {
                        eprintln!("librewaved: saved levels wait for the ALSA lock: {error}");
                    }
                    owned.lock_error = Some(error);
                    return RestoreResult::Ready(observed);
                }
            }
            if owned.levels_due.is_none() {
                return RestoreResult::Ready(observed);
            }
            match owned.connection.refresh() {
                ConnectionRefreshOutcome::Changed(config)
                | ConnectionRefreshOutcome::Unchanged(config) => observed = config,
                ConnectionRefreshOutcome::Failed(error) => return RestoreResult::Failed(error),
            }
        }
        let Some(due) = owned.levels_due.take() else {
            return RestoreResult::Ready(observed);
        };
        let controls = due.controls_for(&observed);
        Self::restore_levels(owned.connection.as_mut(), observed, controls)
    }

    fn refresh_connection(&mut self, id: DeviceId) -> Result<(), IpcError> {
        let (api, topology, locked, mut outcome) = {
            let owned = self
                .connections
                .get_mut(&id)
                .ok_or_else(|| write_locked(DeviceWriteLockReason::NoOwnedConnection))?;
            (
                owned.connection.api(),
                owned.topology.clone(),
                owned.locked,
                owned.connection.refresh(),
            )
        };
        let current = match &outcome {
            ConnectionRefreshOutcome::Changed(config)
            | ConnectionRefreshOutcome::Unchanged(config)
                if locked.is_none() =>
            {
                Some(config.clone())
            }
            _ => None,
        };
        if let Some(current) = current
            && let Some(candidate) = self.candidates.get(&id)
            && let Some(owned) = self.connections.get_mut(&id)
            && owned.level_lock.is_none()
        {
            match Self::settle_levels(self.level_host.as_mut(), owned, candidate, current.clone()) {
                RestoreResult::Ready(settled) if settled != current => {
                    outcome = ConnectionRefreshOutcome::Changed(settled);
                }
                RestoreResult::Ready(_) => {}
                RestoreResult::Failed(error) => {
                    outcome = ConnectionRefreshOutcome::Failed(error);
                }
                RestoreResult::Locked { config, reason } => {
                    return self.lock_connection(
                        id,
                        &topology,
                        config,
                        reason,
                        librewave_core::Origin::Recovery,
                    );
                }
            }
        }
        match outcome {
            ConnectionRefreshOutcome::Changed(config) => {
                let generation = self.next_device_generation(&topology)?;
                let write_access = locked.map_or(DeviceWriteAccess::Ready, |reason| {
                    DeviceWriteAccess::Locked { reason }
                });
                self.update_admission(
                    id,
                    DeviceConnection::Connected,
                    DeviceAdmissionSnapshot::Admitted {
                        api,
                        generation,
                        write_access,
                        config: Some(config),
                    },
                    librewave_core::Origin::Device,
                )
            }
            ConnectionRefreshOutcome::Unchanged(config) => {
                let generation = self
                    .device(id)?
                    .admission
                    .generation()
                    .ok_or_else(|| write_locked(DeviceWriteLockReason::NoOwnedConnection))?;
                let write_access = locked.map_or(DeviceWriteAccess::Ready, |reason| {
                    DeviceWriteAccess::Locked { reason }
                });
                self.update_admission(
                    id,
                    DeviceConnection::Connected,
                    DeviceAdmissionSnapshot::Admitted {
                        api,
                        generation,
                        write_access,
                        config: Some(config),
                    },
                    librewave_core::Origin::Device,
                )
            }
            ConnectionRefreshOutcome::Failed(error) => {
                self.fail_admission(id, error, librewave_core::Origin::Device)
            }
        }
    }

    fn fail_admission(
        &mut self,
        id: DeviceId,
        error: AdmissionError,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        self.connections.remove(&id);
        let connection = if error == AdmissionError::Disconnected {
            DeviceConnection::Disconnected
        } else {
            DeviceConnection::Connected
        };
        self.update_admission(id, connection, DeviceAdmissionSnapshot::Failed { error }, origin)
    }

    fn refresh_retained_connections(&mut self) -> Result<(), IpcError> {
        let ids: Vec<_> = self
            .connections
            .iter()
            .filter_map(|(id, owned)| {
                matches!(owned.locked, None | Some(DeviceWriteLockReason::PersistenceAmbiguous))
                    .then_some(*id)
            })
            .collect();
        for id in ids {
            self.refresh_connection(id)?;
        }
        Ok(())
    }

    fn set_control(
        &mut self,
        id: DeviceId,
        expected_generation: DeviceGeneration,
        control: Wave3Control,
        origin: librewave_core::Origin,
    ) -> Result<DeviceSnapshot, IpcError> {
        let (topology, current) = self.prepare_control(id, expected_generation, control)?;
        self.stage_control(id, &topology, control, current.clone(), origin)?;
        let outcome = self
            .connections
            .get_mut(&id)
            .expect("connection checked during control preparation")
            .connection
            .apply(control);
        if matches!(outcome, ConnectionOutcome::Applied(_) | ConnectionOutcome::Unchanged(_))
            && let Some(due) = self.connections.get_mut(&id).and_then(|o| o.levels_due.as_mut())
        {
            due.update(control);
        }
        self.settle_pending(id, &topology, &outcome, current, origin)?;
        self.finish_control(id, &topology, outcome, origin)?;
        self.device(id).cloned()
    }

    fn prepare_control(
        &self,
        id: DeviceId,
        expected_generation: DeviceGeneration,
        control: Wave3Control,
    ) -> Result<(String, Wave3ConfigSnapshot), IpcError> {
        let device = self.device(id)?;
        let (actual_generation, current) = match &device.admission {
            DeviceAdmissionSnapshot::Admitted { generation, config, write_access, .. } => {
                if let DeviceWriteAccess::Locked { reason } = write_access {
                    return Err(write_locked(*reason));
                }
                let config = config.clone().ok_or_else(|| IpcError {
                    kind: IpcErrorKind::DeviceWriteLocked {
                        reason: DeviceWriteLockReason::RestorationUnverified,
                    },
                    message: "the observed device configuration is unavailable".to_owned(),
                })?;
                (*generation, config)
            }
            DeviceAdmissionSnapshot::NotInspected | DeviceAdmissionSnapshot::Failed { .. } => {
                return Err(write_locked(DeviceWriteLockReason::NoOwnedConnection));
            }
        };
        if expected_generation != actual_generation {
            return Err(IpcError {
                kind: IpcErrorKind::StaleDeviceGeneration {
                    expected: expected_generation,
                    actual: actual_generation,
                },
                message: format!(
                    "device generation {expected_generation} is stale; current generation is {actual_generation}"
                ),
            });
        }
        let mut requested = current.clone();
        apply_control_snapshot(&mut requested, control).map_err(invalid_control)?;
        let topology = self
            .connections
            .get(&id)
            .map(|owned| owned.topology.clone())
            .ok_or_else(|| write_locked(DeviceWriteLockReason::NoOwnedConnection))?;
        if self.device_generations.get(&topology) == Some(&u64::MAX) {
            return Err(generation_exhausted());
        }
        Ok((topology, current))
    }

    fn stage_control(
        &mut self,
        id: DeviceId,
        topology: &str,
        control: Wave3Control,
        current: Wave3ConfigSnapshot,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        let mut staged = self.desired.clone();
        staged
            .stage(topology.to_owned(), control)
            .map_err(|()| write_locked(DeviceWriteLockReason::PersistenceAmbiguous))?;
        match self.store.save(&staged) {
            Ok(()) => {
                self.desired = staged;
                Ok(())
            }
            Err(PersistenceError::SaveAfterRename(error)) => {
                self.desired = staged;
                self.lock_pending(id, topology, Some(current), origin)?;
                Err(IpcError {
                    kind: IpcErrorKind::PersistenceAmbiguous,
                    message: format!(
                        "the pending control was not durably staged; no USB write was attempted: {error}"
                    ),
                })
            }
            Err(error) => Err(IpcError {
                kind: IpcErrorKind::Persistence,
                message: format!("{error}; no USB write was attempted"),
            }),
        }
    }

    fn settle_pending(
        &mut self,
        id: DeviceId,
        topology: &str,
        outcome: &ConnectionOutcome,
        current: Wave3ConfigSnapshot,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        let (settled, failure_message) =
            if matches!(outcome, ConnectionOutcome::Applied(_) | ConnectionOutcome::Unchanged(_)) {
                let mut promoted = self.desired.clone();
                promoted.promote(topology).map_err(|()| {
                    internal_error("pending control disappeared before promotion".to_owned())
                })?;
                (
                    promoted,
                    "the hardware change was verified but its desired state was not promoted",
                )
            } else {
                let mut cleared = self.desired.clone();
                cleared.clear_pending(topology).map_err(|()| {
                    internal_error("pending control disappeared before failure cleanup".to_owned())
                })?;
                (
                    cleared,
                    "the control transaction failed and its pending intent could not be cleared",
                )
            };
        match self.store.save(&settled) {
            Ok(()) => {
                self.desired = settled;
                Ok(())
            }
            Err(error) => {
                let observed = match outcome {
                    ConnectionOutcome::Failed { .. } | ConnectionOutcome::Disconnected => {
                        outcome_observed(outcome)
                    }
                    _ => outcome_observed(outcome).or(Some(current)),
                };
                if matches!(outcome, ConnectionOutcome::Disconnected) {
                    self.connections.remove(&id);
                    self.update_admission(
                        id,
                        DeviceConnection::Disconnected,
                        DeviceAdmissionSnapshot::Failed { error: AdmissionError::Disconnected },
                        origin,
                    )?;
                } else {
                    self.lock_pending(id, topology, observed, origin)?;
                }
                Err(IpcError {
                    kind: IpcErrorKind::PersistenceAmbiguous,
                    message: format!("{failure_message}: {error}"),
                })
            }
        }
    }

    fn finish_control(
        &mut self,
        id: DeviceId,
        topology: &str,
        outcome: ConnectionOutcome,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        let api = self
            .connections
            .get(&id)
            .map(|owned| owned.connection.api())
            .ok_or_else(|| write_locked(DeviceWriteLockReason::NoOwnedConnection))?;
        match outcome {
            ConnectionOutcome::Applied(config) => {
                let generation = self.next_device_generation(topology)?;
                self.update_admission(
                    id,
                    DeviceConnection::Connected,
                    DeviceAdmissionSnapshot::Admitted {
                        api,
                        generation,
                        write_access: DeviceWriteAccess::Ready,
                        config: Some(config),
                    },
                    origin,
                )
            }
            ConnectionOutcome::Unchanged(config) => {
                let generation = self
                    .device(id)?
                    .admission
                    .generation()
                    .ok_or_else(|| write_locked(DeviceWriteLockReason::NoOwnedConnection))?;
                self.update_admission(
                    id,
                    DeviceConnection::Connected,
                    DeviceAdmissionSnapshot::Admitted {
                        api,
                        generation,
                        write_access: DeviceWriteAccess::Ready,
                        config: Some(config),
                    },
                    origin,
                )
            }
            ConnectionOutcome::Invalid(message) => Err(invalid_control(message)),
            ConnectionOutcome::StaleBaseline(config) => {
                let generation = self.next_device_generation(topology)?;
                self.update_admission(
                    id,
                    DeviceConnection::Connected,
                    DeviceAdmissionSnapshot::Admitted {
                        api,
                        generation,
                        write_access: DeviceWriteAccess::Ready,
                        config: Some(config),
                    },
                    librewave_core::Origin::Device,
                )?;
                Err(IpcError {
                    kind: IpcErrorKind::StaleDeviceBaseline,
                    message: format!(
                        "the device baseline changed; inspect device {id} and retry with its new generation"
                    ),
                })
            }
            ConnectionOutcome::Disconnected => {
                self.connections.remove(&id);
                self.update_admission(
                    id,
                    DeviceConnection::Disconnected,
                    DeviceAdmissionSnapshot::Failed { error: AdmissionError::Disconnected },
                    librewave_core::Origin::Device,
                )?;
                Err(IpcError {
                    kind: IpcErrorKind::DeviceDisconnected { id },
                    message: format!("device {id} disconnected during the control transaction"),
                })
            }
            ConnectionOutcome::Failed { observed, restoration_unverified, message } => {
                let reason = if restoration_unverified {
                    DeviceWriteLockReason::RestorationUnverified
                } else {
                    DeviceWriteLockReason::RestoreFailed
                };
                if let Some(owned) = self.connections.get_mut(&id) {
                    owned.locked = Some(reason);
                }
                let generation = self.next_device_generation(topology)?;
                self.update_admission(
                    id,
                    DeviceConnection::Connected,
                    DeviceAdmissionSnapshot::Admitted {
                        api,
                        generation,
                        write_access: DeviceWriteAccess::Locked { reason },
                        config: observed,
                    },
                    librewave_core::Origin::Recovery,
                )?;
                Err(IpcError { kind: IpcErrorKind::TransactionFailed, message })
            }
        }
    }

    fn lock_pending(
        &mut self,
        id: DeviceId,
        topology: &str,
        config: Option<Wave3ConfigSnapshot>,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        self.lock_connection(
            id,
            topology,
            config,
            DeviceWriteLockReason::PersistenceAmbiguous,
            origin,
        )
    }

    fn lock_connection(
        &mut self,
        id: DeviceId,
        topology: &str,
        config: Option<Wave3ConfigSnapshot>,
        reason: DeviceWriteLockReason,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        let api = self.connections.get(&id).map(|owned| owned.connection.api());
        if let Some(owned) = self.connections.get_mut(&id) {
            owned.locked = Some(reason);
        }
        let Some(api) = api else {
            return Err(write_locked(DeviceWriteLockReason::NoOwnedConnection));
        };
        let generation = self.next_device_generation(topology)?;
        self.update_admission(
            id,
            DeviceConnection::Connected,
            DeviceAdmissionSnapshot::Admitted {
                api,
                generation,
                write_access: DeviceWriteAccess::Locked { reason },
                config,
            },
            origin,
        )
    }

    fn restore_levels(
        connection: &mut dyn ManagedWave3Connection,
        observed: Wave3ConfigSnapshot,
        controls: Vec<Wave3Control>,
    ) -> RestoreResult {
        let mut current = observed;
        for control in controls {
            match connection.apply(control) {
                ConnectionOutcome::Applied(config) | ConnectionOutcome::Unchanged(config) => {
                    current = config;
                }
                ConnectionOutcome::StaleBaseline(config) => {
                    eprintln!("librewaved: the level restore stopped: the device changed");
                    return RestoreResult::Ready(config);
                }
                outcome => {
                    return Self::apply_controls_outcome(outcome, current);
                }
            }
        }
        RestoreResult::Ready(current)
    }

    fn restore_desired(
        connection: &mut dyn ManagedWave3Connection,
        observed: Wave3ConfigSnapshot,
        desired: &DesiredWave3Controls,
    ) -> RestoreResult {
        let controls = controls_to_restore(&observed, desired);
        Self::apply_controls(connection, observed, controls)
    }

    fn apply_controls(
        connection: &mut dyn ManagedWave3Connection,
        mut observed: Wave3ConfigSnapshot,
        controls: Vec<Wave3Control>,
    ) -> RestoreResult {
        for control in controls {
            match connection.apply(control) {
                ConnectionOutcome::Applied(config) | ConnectionOutcome::Unchanged(config) => {
                    observed = config;
                }
                outcome => return Self::apply_controls_outcome(outcome, observed),
            }
        }
        RestoreResult::Ready(observed)
    }

    fn apply_controls_outcome(
        outcome: ConnectionOutcome,
        observed: Wave3ConfigSnapshot,
    ) -> RestoreResult {
        match outcome {
            ConnectionOutcome::Applied(config) | ConnectionOutcome::Unchanged(config) => {
                RestoreResult::Ready(config)
            }
            ConnectionOutcome::Failed { observed: current, restoration_unverified, .. } => {
                RestoreResult::Locked {
                    config: current,
                    reason: if restoration_unverified {
                        DeviceWriteLockReason::RestorationUnverified
                    } else {
                        DeviceWriteLockReason::RestoreFailed
                    },
                }
            }
            ConnectionOutcome::StaleBaseline(current) => RestoreResult::Locked {
                config: Some(current),
                reason: DeviceWriteLockReason::RestoreFailed,
            },
            ConnectionOutcome::Disconnected => RestoreResult::Failed(AdmissionError::Disconnected),
            ConnectionOutcome::Invalid(_) => RestoreResult::Locked {
                config: Some(observed),
                reason: DeviceWriteLockReason::RestoreFailed,
            },
        }
    }

    fn update_admission(
        &mut self,
        id: DeviceId,
        connection: DeviceConnection,
        admission: DeviceAdmissionSnapshot,
        origin: librewave_core::Origin,
    ) -> Result<(), IpcError> {
        ignore_reconciliation_event(
            self.state
                .update_device_inspection(id, connection, admission, origin)
                .map_err(|_| IpcError::device_not_found(id))?,
        );
        self.remember_levels(id);
        Ok(())
    }

    fn remember_levels(&mut self, id: DeviceId) {
        let Some(owned) = self.connections.get(&id) else {
            return;
        };
        if owned.locked.is_some() {
            return;
        }
        let Ok(DeviceSnapshot {
            admission:
                DeviceAdmissionSnapshot::Admitted {
                    write_access: DeviceWriteAccess::Ready,
                    config: Some(config),
                    ..
                },
            ..
        }) = self.device(id)
        else {
            return;
        };
        let levels = owned
            .levels_due
            .clone()
            .unwrap_or_else(|| DeviceLevels::read(owned.connection_id.clone(), config));
        if self.levels.get(&owned.topology) == Some(&levels) {
            return;
        }
        self.levels.set(owned.topology.clone(), levels);
        if self.level_save_retry.is_none() {
            self.save_levels();
        }
    }

    fn save_levels(&mut self) {
        self.level_save_retry = match self.level_store.save(&self.levels) {
            Ok(()) => None,
            Err(error) => {
                eprintln!("librewaved: the device levels are not saved: {error}");
                Some(Instant::now() + Duration::from_secs(5))
            }
        };
    }

    fn device(&self, id: DeviceId) -> Result<&DeviceSnapshot, IpcError> {
        self.snapshot()
            .devices
            .iter()
            .find(|device| device.id == id)
            .ok_or_else(|| IpcError::device_not_found(id))
    }

    fn next_device_generation(&mut self, topology: &str) -> Result<DeviceGeneration, IpcError> {
        let generation = self.device_generations.entry(topology.to_owned()).or_default();
        *generation = generation.checked_add(1).ok_or_else(generation_exhausted)?;
        Ok(DeviceGeneration::new(self.epoch, *generation))
    }

    fn refresh_inventory(&mut self, origin: librewave_core::Origin) -> Option<Event> {
        self.poll_services();
        let discovery = self.inventory.discover(&self.paths);
        self.candidates = discovery
            .devices
            .into_iter()
            .map(|candidate| (self.allocator.id_for(&candidate.topology), candidate))
            .collect();
        self.connections.retain(|id, _| self.candidates.contains_key(id));
        let current = self.state.snapshot();
        let devices: Vec<_> = self
            .candidates
            .iter()
            .map(|(&id, candidate)| {
                let previous = current.devices.iter().find(|device| device.id == id);
                device_snapshot(id, candidate, previous)
            })
            .collect();
        self.next_inventory = Instant::now() + INVENTORY_INTERVAL;
        if devices == current.devices {
            return None;
        }
        self.state.replace(
            Snapshot {
                generation: current.generation,
                devices,
                audio: current.audio.clone(),
                mixer: current.mixer.clone(),
            },
            origin,
        )
    }

    fn poll_services(&mut self) {
        let stable = matches!(
            self.snapshot().mixer.runtime,
            MixerRuntimeState::Active
                | MixerRuntimeState::Inactive {
                    reason: MixerInactiveReason::AudioHostEngineNotConnected
                        | MixerInactiveReason::NoSingleDevice
                }
        );
        let Some(probe) = self.service_probe.as_mut() else {
            return;
        };
        let std::task::Poll::Ready(mut observation) = probe.poll() else {
            return;
        };
        let now = Instant::now();
        if now >= self.next_service_probe {
            if stable && probe.services_running(now) {
                self.next_service_probe = now + SERVICE_RECHECK_INTERVAL;
            } else {
                self.next_service_probe = now + Duration::from_secs(1);
                if let Err(error) = probe.request() {
                    eprintln!("librewaved: service probe could not start: {error}");
                    observation = Some(librewave_platform_linux::failed_observation());
                }
            }
        }
        if let Some(observation) = observation {
            self.record_services(observation);
        }
    }

    fn record_services(&mut self, observation: librewave_platform_linux::HostServiceObservation) {
        self.audio_invocations = observation.invocations;
        let audio = librewave_core::AudioSnapshot {
            pipewire: crate::service_state(observation.services.pipewire),
            wireplumber: crate::service_state(observation.services.wireplumber),
        };
        if self.snapshot().audio == audio {
            return;
        }
        let mut snapshot = self.snapshot().clone();
        snapshot.audio = audio;
        ignore_reconciliation_event(self.state.replace(snapshot, librewave_core::Origin::Recovery));
    }
}

#[derive(Default)]
struct MemoryStore {
    state: DesiredState,
}

impl DesiredStateStore for MemoryStore {
    fn load(&mut self) -> Result<DesiredState, PersistenceError> {
        Ok(self.state.clone())
    }

    fn save(&mut self, state: &DesiredState) -> Result<(), PersistenceError> {
        self.state = state.clone();
        Ok(())
    }
}

#[derive(Default)]
struct MemoryMixerStore {
    profile: MixerProfile,
}

impl MixerStateStore for MemoryMixerStore {
    fn load(&mut self) -> Result<MixerProfile, PersistenceError> {
        Ok(self.profile.clone())
    }

    fn save(&mut self, profile: &MixerProfile) -> Result<(), PersistenceError> {
        self.profile = profile.clone();
        Ok(())
    }
}

fn apply_control_snapshot(
    config: &mut Wave3ConfigSnapshot,
    control: Wave3Control,
) -> Result<(), String> {
    control::validate_control(control)?;
    match control {
        Wave3Control::InputGain(value) => config.input_gain = value,
        Wave3Control::MicrophoneMute(value) => config.input_mute = value,
        Wave3Control::Clipguard(value) => config.clipguard_enable = value,
        Wave3Control::LowCut(value) => config.lowcut_enable = value,
        Wave3Control::HeadphoneLevel(value) => config.headphone_volume = value,
        Wave3Control::HeadphoneMute(value) => config.headphone_mute = value,
        Wave3Control::MonitorMix(value) => config.direct_monitor = value,
        Wave3Control::KnobTarget(value) => config.volume_select = value,
        Wave3Control::AllLedsOff(value) => config.all_leds_off = value,
        Wave3Control::LedsFlip(value) => config.leds_flip = value,
        Wave3Control::GainLock(value) => config.gain_lock = value,
    }
    Ok(())
}

fn apply_to_engine<H: crate::audio::SupervisedAudioHost>(
    audio: Option<&mut AudioSupervisor<H>>,
    profile: &MixerProfile,
) -> Result<(), IpcError> {
    let Some(audio) = audio else {
        return Ok(());
    };
    let unavailable = |error| IpcError {
        kind: IpcErrorKind::AudioNotReady,
        message: format!("the mixer could not apply the level: {error}"),
    };
    if audio.prepare_profile(profile).map_err(unavailable)? {
        audio.finish_profile(true).map_err(unavailable)?;
    }
    Ok(())
}

fn restore_preview<H: crate::audio::SupervisedAudioHost>(
    preview: &mut Option<Preview>,
    audio: Option<&mut AudioSupervisor<H>>,
    saved: &MixerProfile,
) -> Result<(), IpcError> {
    if preview.is_none() {
        return Ok(());
    }
    if let Err(error) = apply_to_engine(audio, saved) {
        *preview = Some(Preview::RestoreAt(Instant::now() + PREVIEW_RETRY));
        return Err(error);
    }
    *preview = None;
    Ok(())
}

pub(crate) fn persist_mixer_profile<H: crate::audio::SupervisedAudioHost>(
    mut audio: Option<&mut AudioSupervisor<H>>,
    store: &mut dyn MixerStateStore,
    next: &MixerProfile,
) -> Result<(), IpcError> {
    let prepared = if let Some(audio) = audio.as_deref_mut() {
        audio.prepare_profile(next).map_err(|error| IpcError {
            kind: IpcErrorKind::AudioNotReady,
            message: format!("mixer edit preparation failed; profile was not saved: {error}"),
        })?
    } else {
        false
    };
    let saved = store.save(next);
    if saved.is_err()
        && prepared
        && let Some(audio) = audio.as_deref_mut()
    {
        audio.finish_profile(false).map_err(|error| {
            internal_error(format!(
                "profile save failed and prepared-resource cleanup failed: {error}"
            ))
        })?;
    }
    match saved {
        Ok(()) => {}
        Err(PersistenceError::SaveAfterRename(_)) => {
            return Err(IpcError {
                    kind: IpcErrorKind::MixerPersistenceAmbiguous,
                    message: "mixer state was replaced, but its crash durability is ambiguous; retained state was not advanced and retrying the command will converge it"
                        .to_owned(),
                });
        }
        Err(_) => {
            return Err(IpcError {
                kind: IpcErrorKind::MixerPersistence,
                message: "mixer state could not be persisted; retained state was not changed"
                    .to_owned(),
            });
        }
    }
    if prepared && let Some(audio) = audio {
        match audio.finish_profile(true) {
            Ok(()) => audio.reconcile_meter_sources(next),
            Err(error) => eprintln!("librewaved: saved profile awaits audio recovery: {error}"),
        }
    }
    Ok(())
}

fn controls_to_restore(
    observed: &Wave3ConfigSnapshot,
    desired: &DesiredWave3Controls,
) -> Vec<Wave3Control> {
    let mut controls = Vec::new();
    let mut add = |control, changed| {
        if changed {
            controls.push(control);
        }
    };

    if let Some(value) = desired.clipguard {
        add(Wave3Control::Clipguard(value), observed.clipguard_enable != value);
    }
    if let Some(value) = desired.low_cut {
        add(Wave3Control::LowCut(value), observed.lowcut_enable != value);
    }

    if let Some(value) = desired.all_leds_off {
        add(Wave3Control::AllLedsOff(value), observed.all_leds_off != value);
    }
    if let Some(value) = desired.leds_flip {
        add(Wave3Control::LedsFlip(value), observed.leds_flip != value);
    }
    if let Some(value) = desired.gain_lock {
        add(Wave3Control::GainLock(value), observed.gain_lock != value);
    }
    controls
}

pub(crate) fn profile_state_path(file_name: &str) -> Result<PathBuf, PersistenceError> {
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(config).join("librewave/profiles").join(file_name));
    }
    let home = std::env::var_os("HOME").ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME is not set and XDG_CONFIG_HOME is unavailable",
        )
    })?;
    Ok(PathBuf::from(home).join(".config/librewave/profiles").join(file_name))
}

pub(crate) fn validate_desired_state(state: &DesiredState) -> Result<(), PersistenceError> {
    for (topology, device) in state.devices() {
        librewave_platform_linux::validate_usb_topology(topology).map_err(|error| {
            PersistenceError::InvalidState(format!(
                "desired-state topology `{topology}` is invalid: {error}"
            ))
        })?;
        for control in device.managed.controls().into_iter().chain(device.pending) {
            control::validate_control(control).map_err(|error| {
                PersistenceError::InvalidState(format!(
                    "desired state for topology `{topology}` is invalid: {error}"
                ))
            })?;
        }
    }
    Ok(())
}

fn invalid_control(message: String) -> IpcError {
    IpcError { kind: IpcErrorKind::InvalidControl, message }
}

fn internal_error(message: String) -> IpcError {
    IpcError { kind: IpcErrorKind::Internal, message }
}
fn mixer_profile_error(error: librewave_core::MixerProfileError) -> IpcError {
    match error {
        librewave_core::MixerProfileError::GenerationExhausted => {
            IpcError { kind: IpcErrorKind::MixerGenerationExhausted, message: error.to_string() }
        }
        librewave_core::MixerProfileError::MicrophoneLatency => {
            IpcError { kind: IpcErrorKind::InvalidRequest, message: error.to_string() }
        }
        librewave_core::MixerProfileError::UnknownSource(id) => {
            IpcError { kind: IpcErrorKind::MixerSourceNotFound { id }, message: error.to_string() }
        }
        other => internal_error(format!("validated mixer profile update failed: {other}")),
    }
}

fn audio_cleanup_error() -> IpcError {
    IpcError {
        kind: IpcErrorKind::AudioCleanupPending,
        message:
            "audio cleanup is pending; do not restore desktop ownership until `audio stop` succeeds"
                .to_owned(),
    }
}

fn write_locked(reason: DeviceWriteLockReason) -> IpcError {
    IpcError {
        kind: IpcErrorKind::DeviceWriteLocked { reason },
        message: format!("hardware writes are locked: {reason}"),
    }
}

fn outcome_observed(outcome: &ConnectionOutcome) -> Option<Wave3ConfigSnapshot> {
    match outcome {
        ConnectionOutcome::Applied(config)
        | ConnectionOutcome::Unchanged(config)
        | ConnectionOutcome::StaleBaseline(config) => Some(config.clone()),
        ConnectionOutcome::Failed { observed, .. } => observed.clone(),
        ConnectionOutcome::Invalid(_) | ConnectionOutcome::Disconnected => None,
    }
}

#[derive(Default)]
struct DeviceIdAllocator {
    ids_by_topology: BTreeMap<UsbTopology, DeviceId>,
    next_id: u64,
}

impl DeviceIdAllocator {
    fn from_snapshot(snapshot: &Snapshot) -> Self {
        let next_id =
            snapshot.devices.iter().map(|device| u64::from(device.id.0)).max().unwrap_or(0);
        Self { ids_by_topology: BTreeMap::new(), next_id }
    }

    fn id_for(&mut self, topology: &UsbTopology) -> DeviceId {
        if let Some(id) = self.ids_by_topology.get(topology) {
            return *id;
        }
        let next_id = self.next_id.checked_add(1).expect("LibreWave device ID space exhausted");
        let id = DeviceId(
            u32::try_from(next_id).expect("LibreWave device ID space exhausted before allocation"),
        );
        self.next_id = next_id;
        self.ids_by_topology.insert(topology.clone(), id);
        id
    }
}

#[cfg(test)]
#[path = "tests.rs"]
pub(crate) mod tests;

fn generation_exhausted() -> IpcError {
    IpcError {
        kind: IpcErrorKind::DeviceGenerationExhausted,
        message: "device generation is exhausted".to_owned(),
    }
}

struct UnavailableDesktopDefaults;
impl librewave_platform_linux::desktop_defaults::DesktopDefaultStore
    for UnavailableDesktopDefaults
{
    fn read(&mut self) -> std::io::Result<librewave_core::DesktopDefaults> {
        Err(std::io::Error::other("desktop defaults are not configured in this test daemon"))
    }
    fn select(&mut self) -> std::io::Result<librewave_core::DesktopDefaults> {
        self.read()
    }
    fn recover(&mut self) -> std::io::Result<librewave_core::DesktopDefaults> {
        self.read()
    }
    fn restore(
        &mut self,
        _: &librewave_core::DesktopDefaults,
    ) -> std::io::Result<librewave_core::DesktopDefaults> {
        self.read()
    }
}

fn unprobed_audio() -> librewave_core::AudioSnapshot {
    librewave_core::AudioSnapshot {
        pipewire: librewave_core::ServiceState::Unavailable {
            reason: librewave_core::ServiceFailureReason::NotProbed,
        },
        wireplumber: librewave_core::ServiceState::Unavailable {
            reason: librewave_core::ServiceFailureReason::NotProbed,
        },
    }
}

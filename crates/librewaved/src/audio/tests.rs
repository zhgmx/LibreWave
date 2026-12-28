use super::*;
use librewave_core::EndpointId;
use librewave_platform_linux::audio_lifecycle::{
    CaptureConsumption, CaptureObservation, HiddenPhysicalNode,
};
use librewave_platform_linux::{AlsaCardInfo, LinuxInventory};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Default)]
pub(crate) struct Control {
    live_graph: Cell<bool>,
    application_revision: Cell<u64>,
    pub(crate) prepare_error: Cell<bool>,
    pub(crate) last_prepared_profile: RefCell<Option<MixerProfile>>,
    application_moves: Cell<usize>,
    pub(crate) events: RefCell<Vec<&'static str>>,
    meters: RefCell<std::collections::VecDeque<librewave_engine::BlockMeters>>,
    pub(crate) creates: Cell<usize>,
    cleanup_failures: Cell<usize>,
    admission_error: RefCell<Option<LinuxAudioError>>,
    physical_error: Cell<bool>,
    pub(crate) progress_error: Cell<bool>,
    quantum_changed: Cell<bool>,
    pub(crate) claim: Option<Rc<Cell<usize>>>,
    pub(crate) admission_reads: Option<Rc<Cell<usize>>>,
}

pub(crate) struct FakeHost(pub(crate) Rc<Control>);

impl AudioSupervisor<FakeHost> {
    pub(crate) fn elapse_retry_delay(&mut self, failure_started: Instant, delay: Duration) {
        let expected = failure_started + delay..=Instant::now() + delay;
        assert!(expected.contains(&self.retry_at), "retry due outside {expected:?}");
        self.retry_at -= delay;
    }
}

impl AudioHost for FakeHost {
    type Error = LinuxAudioError;
    fn verify_physical_nodes_hidden(
        &mut self,
        _: &UsbDeviceCandidate,
        _: &[HiddenPhysicalNode],
    ) -> Result<(), Self::Error> {
        self.0.events.borrow_mut().push("physical check");
        if self.0.physical_error.get() { Err(LinuxAudioError::PhysicalNodeExposed) } else { Ok(()) }
    }
    fn start_capture(
        &mut self,
        _: librewave_platform_linux::audio_lifecycle::AudioAdmission<'_>,
    ) -> Result<CaptureConsumption, Self::Error> {
        if let Some(error) = self.0.admission_error.borrow_mut().take() {
            return Err(error);
        }
        if let Some(claim) = &self.0.claim {
            assert_eq!(claim.get(), 1, "capture lost the sole daemon control claim");
        }
        if let Some(reads) = &self.0.admission_reads {
            assert!(reads.get() > 0, "capture bypassed fresh admission");
        }
        self.0.events.borrow_mut().push("capture");
        Ok(CaptureConsumption::new())
    }
    fn observe_capture(
        &mut self,
        _: &UsbDeviceCandidate,
        _: &CaptureConsumption,
    ) -> Result<CaptureObservation, Self::Error> {
        self.0.events.borrow_mut().push("capture progress");
        Ok(CaptureObservation { active: true, frames_consumed: 256 })
    }
    fn prepare_playback(&mut self, _: &UsbDeviceCandidate) -> Result<(), Self::Error> {
        self.0.events.borrow_mut().push("playback");
        Ok(())
    }
    fn publish_endpoints(
        &mut self,
        _: &UsbDeviceCandidate,
        _: &[EndpointId],
    ) -> Result<(), Self::Error> {
        self.0.events.borrow_mut().push("endpoints");
        Ok(())
    }
    fn restore_software_routing(&mut self, _: &UsbDeviceCandidate) -> Result<(), Self::Error> {
        self.0.events.borrow_mut().push("routes");
        Ok(())
    }
    fn teardown(&mut self) -> Result<(), Self::Error> {
        self.0.events.borrow_mut().push("cleanup");
        let remaining = self.0.cleanup_failures.get();
        if remaining > 0 {
            self.0.cleanup_failures.set(remaining - 1);
            Err(LinuxAudioError::TeardownFailed)
        } else {
            Ok(())
        }
    }
}
impl SupervisedAudioHost for FakeHost {
    fn retain_endpoints(&mut self) -> bool {
        self.0.live_graph.get()
    }
    fn endpoints_live(&mut self) -> bool {
        self.0.live_graph.get()
    }
    fn prepare_retry(
        &mut self,
        _: ClockAttemptEpoch,
        _: &MixerProfile,
    ) -> Result<(), LinuxAudioError> {
        self.0.events.borrow_mut().push("retry");
        Ok(())
    }
    fn release_endpoints(&mut self) -> Result<(), LinuxAudioError> {
        self.0.live_graph.set(false);
        self.teardown()
    }
    fn applications(&self) -> librewave_core::ApplicationSnapshot {
        librewave_core::ApplicationSnapshot::Ready {
            generation: librewave_core::ApplicationGeneration {
                daemon: [0; 16],
                epoch: 0,
                revision: self.0.application_revision.get(),
            },
            applications: Vec::new(),
            unidentified_streams: 0,
            movement: librewave_core::ApplicationMovement::Allowed,
            route: None,
        }
    }
    fn route_application(
        &mut self,
        revision: u64,
        _: librewave_core::ApplicationId,
        _: librewave_core::SourceId,
    ) -> Result<(), String> {
        if revision != self.0.application_revision.get() {
            return Err("stale observation".into());
        }
        self.0.application_moves.set(self.0.application_moves.get() + 1);
        Ok(())
    }
    fn take_meters(&mut self) -> Option<librewave_engine::BlockMeters> {
        self.0.meters.borrow_mut().pop_front()
    }
    fn poll(&mut self) -> Result<(), LinuxAudioError> {
        if self.0.quantum_changed.replace(false) {
            return Err(LinuxAudioError::PipeWireQuantumChanged { previous: 256, requested: 128 });
        }
        if self.0.progress_error.get() { Err(LinuxAudioError::TeardownFailed) } else { Ok(()) }
    }
    fn prepare_profile(&mut self, profile: &MixerProfile) -> Result<(), LinuxAudioError> {
        self.0.events.borrow_mut().push("prepare profile");
        if self.0.prepare_error.get() {
            return Err(LinuxAudioError::TeardownFailed);
        }
        *self.0.last_prepared_profile.borrow_mut() = Some(profile.clone());
        Ok(())
    }
    fn commit_profile(&mut self) -> Result<(), LinuxAudioError> {
        self.0.events.borrow_mut().push("commit profile");
        Ok(())
    }
    fn cancel_profile(&mut self) -> Result<(), LinuxAudioError> {
        self.0.events.borrow_mut().push("cancel profile");
        Ok(())
    }
}
fn supervisor() -> (AudioSupervisor<FakeHost>, Rc<Control>) {
    let control = Rc::new(Control::default());
    let shared = Rc::clone(&control);
    (
        AudioSupervisor::with_factory(move |_, _| {
            shared.creates.set(shared.creates.get() + 1);
            Ok(FakeHost(Rc::clone(&shared)))
        }),
        control,
    )
}
fn candidate() -> UsbDeviceCandidate {
    let fixture = crate::manager::tests::discovery_fixture();
    let mut candidate = LinuxInventory::new().discover(&fixture.paths).devices.remove(0);
    candidate.alsa_cards =
        vec![AlsaCardInfo { number: 7, id: Some("Wave3".to_owned()), name: None }];
    candidate
}
fn reconcile(audio: &mut AudioSupervisor<FakeHost>, context: ReconcileContext<'_>) {
    if let Some(request) = audio.reconcile(context) {
        audio.start_attempt(request, &MixerProfile::default(), &mut |_| Ok(()));
    }
}
fn tick(
    audio: &mut AudioSupervisor<FakeHost>,
    candidate: Option<&UsbDeviceCandidate>,
    allow_start: bool,
) {
    reconcile(
        audio,
        ReconcileContext {
            candidate,
            pipewire: &ServiceState::Available,
            wireplumber: &ServiceState::Available,
            invocations: &HostServiceInvocations::default(),
            allow_start,
        },
    );
}
pub(crate) fn running_supervisor() -> (AudioSupervisor<FakeHost>, Rc<Control>) {
    let (mut audio, control) = supervisor();
    tick(&mut audio, Some(&candidate()), true);
    (audio, control)
}

fn reason(audio: &AudioSupervisor<FakeHost>) -> MixerInactiveReason {
    let MixerRuntimeState::Inactive { reason } = audio.runtime() else {
        panic!("expected inactive")
    };
    reason
}

#[test]
fn start_stop_preserves_order_and_repeated_start_keeps_the_owner() {
    let (mut audio, control) = supervisor();
    tick(&mut audio, Some(&candidate()), false);
    assert_eq!(control.creates.get(), 0, "frame maintenance cannot start audio");
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    assert_eq!(
        &*control.events.borrow(),
        &["physical check", "capture", "capture progress", "playback", "endpoints", "routes"]
    );
    audio.enable().expect("valid fake lifecycle transition");
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(control.creates.get(), 1);
    assert_eq!(audio.next_epoch, 2);
    audio.stop().expect("valid fake lifecycle transition");
    audio.stop().expect("valid fake lifecycle transition");
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(control.creates.get(), 1, "stop disables automatic recovery");
    assert_eq!(reason(&audio), MixerInactiveReason::AudioHostEngineNotConnected);
    assert_eq!(control.events.borrow().iter().filter(|event| **event == "cleanup").count(), 1);
    audio.enable().expect("restart after clean stop");
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(control.creates.get(), 2);
    assert_eq!(audio.next_epoch, 3, "stop/start preserves the attempt counter");
}

#[test]
fn application_requests_cannot_cross_an_audio_attempt_or_use_stale_observations() {
    use librewave_core::{
        ApplicationGeneration, ApplicationId, ApplicationSnapshot, InputName, SYSTEM_SOURCE_ID,
    };
    let (mut audio, control) = supervisor();
    let application =
        ApplicationId::Desktop(InputName::try_new("org.test.Player").expect("identity"));
    assert!(
        audio
            .route_application(
                ApplicationGeneration { daemon: [0; 16], epoch: 0, revision: 0 },
                application,
                SYSTEM_SOURCE_ID
            )
            .is_err()
    );
    tick(&mut audio, Some(&candidate()), true);
    let ApplicationSnapshot::Ready { generation, .. } = audio.applications() else {
        panic!("ready application observations");
    };
    assert_eq!(generation.epoch, 1);
    control.application_revision.set(1);
    assert!(audio.route_application(generation, application, SYSTEM_SOURCE_ID).is_err());
    assert_eq!(control.application_moves.get(), 0);
    audio
        .route_application(
            ApplicationGeneration { daemon: [0; 16], epoch: 1, revision: 1 },
            application,
            SYSTEM_SOURCE_ID,
        )
        .expect("current move");
    audio.stop().expect("stop");
    audio.enable().expect("enable");
    tick(&mut audio, Some(&candidate()), true);
    assert!(
        audio
            .route_application(
                ApplicationGeneration { daemon: [0; 16], epoch: 1, revision: 1 },
                application,
                SYSTEM_SOURCE_ID
            )
            .is_err()
    );
    assert_eq!(control.application_moves.get(), 1);
}

#[test]
fn failed_stop_retains_owner_blocks_start_and_retries_cleanup_without_restarting() {
    let (mut audio, control) = supervisor();
    tick(&mut audio, Some(&candidate()), true);
    control.cleanup_failures.set(1);
    assert!(audio.stop().is_err());
    assert_eq!(reason(&audio), MixerInactiveReason::CleanupPending);
    assert!(audio.attempt.is_some());
    assert!(audio.enable().is_err());
    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&candidate()), true);
    assert!(audio.attempt.is_none());
    assert_eq!(control.creates.get(), 1);
    assert_eq!(reason(&audio), MixerInactiveReason::AudioHostEngineNotConnected);
    audio.enable().expect("valid fake lifecycle transition");
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(control.creates.get(), 2);
}

#[test]
fn parked_cleanup_observes_backoff_and_finishes_before_starting_a_new_graph() {
    let device = candidate();
    let (mut audio, control) = supervisor();
    tick(&mut audio, Some(&device), true);
    control.live_graph.set(true);
    tick(&mut audio, None, true);
    control.events.borrow_mut().clear();
    control.live_graph.set(false);
    control.cleanup_failures.set(101);
    tick(&mut audio, Some(&device), true);
    assert_eq!(reason(&audio), MixerInactiveReason::CleanupPending);

    for i in 0..100 {
        tick(&mut audio, Some(&device), i % 2 == 0);
    }
    assert_eq!(control.events.borrow().len(), 1);
    assert_eq!(control.creates.get(), 1);

    control.cleanup_failures.set(0);
    control.live_graph.set(true);
    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&device), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    assert_eq!(&control.events.borrow()[..3], &["cleanup", "cleanup", "physical check"]);
    assert_eq!(control.creates.get(), 2);
}

#[test]
fn access_and_ownership_errors_are_distinct_and_retry_requires_clean_teardown() {
    for (error, expected, message) in [
        (
            LinuxAudioError::DeviceAdmission(AdmissionError::PermissionDenied),
            MixerInactiveReason::DeviceAccessDenied,
            "USB access denied",
        ),
        (
            LinuxAudioError::DeviceAdmission(AdmissionError::MalformedResponse),
            MixerInactiveReason::DeviceAdmissionFailed,
            "device admission failed",
        ),
    ] {
        let (mut audio, control) = supervisor();
        *control.admission_error.borrow_mut() = Some(error);
        tick(&mut audio, Some(&candidate()), true);
        assert_eq!(reason(&audio), expected);
        assert!(reason(&audio).to_string().starts_with(message));
        assert!(!control.events.borrow().contains(&"playback"));
        assert!(audio.attempt.is_none());
        audio.retry_at = Instant::now();
        tick(&mut audio, Some(&candidate()), true);
        assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    }
    let (mut audio, control) = supervisor();
    control.physical_error.set(true);
    control.cleanup_failures.set(2);
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(reason(&audio), MixerInactiveReason::CleanupPending);
    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(control.creates.get(), 1, "failed cleanup blocks a replacement");
    assert_eq!(reason(&audio), MixerInactiveReason::CleanupPending);
    control.physical_error.set(false);
    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&candidate()), true);
    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&candidate()), true);
    assert_eq!(control.creates.get(), 2);
}

#[test]
fn missing_device_or_service_does_not_construct_an_audio_host() {
    let (mut audio, control) = supervisor();
    tick(&mut audio, None, true);
    assert_eq!(reason(&audio), MixerInactiveReason::NoSingleDevice);
    reconcile(
        &mut audio,
        ReconcileContext {
            candidate: Some(&candidate()),
            pipewire: &ServiceState::Unavailable {
                reason: librewave_core::ServiceFailureReason::NotRunning,
            },
            wireplumber: &ServiceState::Available,
            invocations: &HostServiceInvocations::default(),
            allow_start: true,
        },
    );
    assert_eq!(reason(&audio), MixerInactiveReason::HostServicesUnavailable);
    assert_eq!(control.creates.get(), 0);
}

fn observe_services(
    audio: &mut AudioSupervisor<FakeHost>,
    device: &UsbDeviceCandidate,
    pipewire: Option<&str>,
    wireplumber: Option<&str>,
) {
    let invocations = HostServiceInvocations {
        pipewire: pipewire.map(str::to_owned),
        wireplumber: wireplumber.map(str::to_owned),
    };
    reconcile(
        audio,
        ReconcileContext {
            candidate: Some(device),
            pipewire: &ServiceState::Available,
            wireplumber: &ServiceState::Available,
            invocations: &invocations,
            allow_start: true,
        },
    );
}

#[test]
fn service_identities_learned_after_startup_detect_restarts() {
    let device = candidate();
    for (pipewire, wireplumber) in [(Some("pw2"), None), (None, Some("wp2"))] {
        let (mut audio, control) = supervisor();
        tick(&mut audio, Some(&device), true);
        observe_services(&mut audio, &device, Some("pw1"), None);
        observe_services(&mut audio, &device, None, Some("wp1"));
        tick(&mut audio, Some(&device), true);
        assert_eq!(audio.runtime(), MixerRuntimeState::Active);
        assert!(!control.events.borrow().contains(&"cleanup"));
        observe_services(&mut audio, &device, pipewire, wireplumber);
        assert_eq!(reason(&audio), MixerInactiveReason::AudioAttemptFailed);
        assert!(control.events.borrow().contains(&"cleanup"));
        observe_services(&mut audio, &device, pipewire, wireplumber);
        assert_eq!(audio.runtime(), MixerRuntimeState::Active);
        assert_eq!(control.creates.get(), 2);
    }
}

#[test]
fn a_session_quantum_change_rebuilds_after_cleanup_and_backs_off_on_failure() {
    let device = candidate();
    let (mut audio, control) = supervisor();
    tick(&mut audio, Some(&device), true);
    control.quantum_changed.set(true);
    tick(&mut audio, Some(&device), true);
    assert_eq!(reason(&audio), MixerInactiveReason::AudioAttemptFailed);
    assert_eq!(control.events.borrow().last(), Some(&"cleanup"));
    tick(&mut audio, Some(&device), false);
    assert_eq!(control.creates.get(), 1);
    tick(&mut audio, Some(&device), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    assert_eq!(control.creates.get(), 2);

    control.quantum_changed.set(true);
    tick(&mut audio, Some(&device), false);
    *control.admission_error.borrow_mut() =
        Some(LinuxAudioError::DeviceAdmission(AdmissionError::PermissionDenied));
    tick(&mut audio, Some(&device), true);
    assert_eq!(reason(&audio), MixerInactiveReason::DeviceAccessDenied);
    tick(&mut audio, Some(&device), true);
    assert_eq!(control.creates.get(), 3);
}

#[test]
fn a_new_service_after_graph_loss_allows_one_early_retry() {
    let device = candidate();
    let (mut audio, control) = supervisor();
    observe_services(&mut audio, &device, Some("pw1"), Some("wp1"));
    control.progress_error.set(true);
    observe_services(&mut audio, &device, Some("pw1"), Some("wp1"));
    control.progress_error.set(false);
    assert_eq!(reason(&audio), MixerInactiveReason::AudioAttemptFailed);
    observe_services(&mut audio, &device, None, None);
    observe_services(&mut audio, &device, Some("pw1"), Some("wp1"));
    assert_eq!(control.creates.get(), 1);

    let replacement = HostServiceInvocations {
        pipewire: Some("pw2".to_owned()),
        wireplumber: Some("wp2".to_owned()),
    };
    let context = ReconcileContext {
        candidate: Some(&device),
        pipewire: &ServiceState::Available,
        wireplumber: &ServiceState::Available,
        invocations: &replacement,
        allow_start: true,
    };
    reconcile(&mut audio, ReconcileContext { allow_start: false, ..context });
    reconcile(
        &mut audio,
        ReconcileContext {
            wireplumber: &ServiceState::Unavailable {
                reason: librewave_core::ServiceFailureReason::ProbeFailed,
            },
            ..context
        },
    );
    assert_eq!(control.creates.get(), 1);

    *control.admission_error.borrow_mut() =
        Some(LinuxAudioError::DeviceAdmission(AdmissionError::PermissionDenied));
    reconcile(&mut audio, context);
    assert_eq!(control.creates.get(), 2);
    assert_eq!(reason(&audio), MixerInactiveReason::DeviceAccessDenied);
    reconcile(&mut audio, context);
    assert_eq!(control.creates.get(), 2, "failed admission has its own backoff");
}

#[test]
fn a_failed_service_lookup_during_resume_preserves_the_graph_identity() {
    let device = candidate();
    let (mut audio, control) = supervisor();
    observe_services(&mut audio, &device, None, Some("original"));
    control.live_graph.set(true);
    tick(&mut audio, None, true);
    tick(&mut audio, Some(&device), true);
    assert!(control.events.borrow().contains(&"retry"));
    assert_eq!(control.creates.get(), 1);
    observe_services(&mut audio, &device, None, Some("replacement"));
    assert!(audio.parked.is_none());
    assert_eq!(reason(&audio), MixerInactiveReason::AudioAttemptFailed);
}

#[test]
fn failed_pipewire_probes_keep_only_a_healthy_graph_running() {
    use librewave_core::ServiceFailureReason::{NotInstalled, NotRunning, PermissionDenied};

    let device = candidate();
    for failure in [NotRunning, NotInstalled, PermissionDenied] {
        let (mut audio, control) = supervisor();
        tick(&mut audio, Some(&device), true);
        let unavailable = ReconcileContext {
            candidate: Some(&device),
            pipewire: &ServiceState::Unavailable { reason: failure },
            wireplumber: &ServiceState::Available,
            invocations: &HostServiceInvocations::default(),
            allow_start: true,
        };
        reconcile(&mut audio, unavailable);
        assert_eq!(audio.runtime(), MixerRuntimeState::Active);
        assert!(!control.events.borrow().contains(&"cleanup"));

        control.progress_error.set(true);
        reconcile(&mut audio, unavailable);
        assert!(control.events.borrow().contains(&"cleanup"));
        assert_eq!(reason(&audio), MixerInactiveReason::HostServicesUnavailable);

        audio.retry_at = Instant::now();
        control.progress_error.set(false);
        reconcile(&mut audio, unavailable);
        assert_eq!(control.creates.get(), 1);
        tick(&mut audio, Some(&device), true);
        assert_eq!(control.creates.get(), 2);
        assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    }
}

#[test]
fn inconclusive_service_probes_do_not_interrupt_a_healthy_attempt() {
    use librewave_core::ServiceFailureReason::{NotRunning, ProbeFailed};

    let device = candidate();
    let (mut audio, control) = supervisor();
    let observe = |audio: &mut AudioSupervisor<FakeHost>, pipewire, wireplumber| {
        reconcile(
            audio,
            ReconcileContext {
                candidate: Some(&device),
                pipewire: &pipewire,
                wireplumber: &wireplumber,
                invocations: &HostServiceInvocations::default(),
                allow_start: true,
            },
        );
    };
    let unknown = ServiceState::Unavailable { reason: ProbeFailed };
    observe(&mut audio, unknown.clone(), ServiceState::Available);
    assert_eq!(control.creates.get(), 0, "startup needs positive evidence");

    tick(&mut audio, Some(&device), true);
    observe(&mut audio, unknown.clone(), ServiceState::Available);
    observe(&mut audio, ServiceState::Available, unknown.clone());
    tick(&mut audio, Some(&device), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    assert!(!control.events.borrow().contains(&"cleanup"));
    assert_eq!(control.creates.get(), 1);

    observe(&mut audio, unknown.clone(), ServiceState::Unavailable { reason: NotRunning });
    assert_eq!(reason(&audio), MixerInactiveReason::HostServicesUnavailable);
    assert!(control.events.borrow().contains(&"cleanup"));

    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&device), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    control.progress_error.set(true);
    observe(&mut audio, unknown, ServiceState::Available);
    assert!(audio.attempt.is_none(), "worker failure still requires teardown");
}

fn processed_meters() -> (MixerProfile, librewave_engine::BlockMeters) {
    use librewave_core::{InputName, MICROPHONE_SOURCE_ID, SYSTEM_SOURCE_ID, SourceId};
    use librewave_engine::{InputBuffer, MixerConfig, MixerEngine, OutputBuffer};
    let extra = SourceId::new(3);
    let profile = MixerProfile::default()
        .with_input(InputName::try_new("Music").expect("name"))
        .expect("input");
    let controls: Vec<_> = profile.sources.iter().map(|s| s.controls).collect();
    let config = MixerConfig::try_new(
        1,
        MICROPHONE_SOURCE_ID,
        &[MICROPHONE_SOURCE_ID, SYSTEM_SOURCE_ID, extra],
    )
    .expect("meter engine config");
    let (mut engine, _stager) =
        MixerEngine::new(config, &controls, librewave_core::OutputControls::default())
            .expect("meter engine");
    let mut microphone = [0.; 2];
    let mut monitor = [0.; 2];
    let mut stream = [0.; 2];
    let report = engine
        .process(
            1,
            &[
                InputBuffer::new(MICROPHONE_SOURCE_ID, &[0.5, 0.25]),
                InputBuffer::new(SYSTEM_SOURCE_ID, &[0.25, 0.5]),
                InputBuffer::new(extra, &[0.0, 0.0]),
            ],
            &mut [
                OutputBuffer::new(EndpointId::Microphone, &mut microphone),
                OutputBuffer::new(EndpointId::MonitorMix, &mut monitor),
                OutputBuffer::new(EndpointId::StreamMix, &mut stream),
            ],
        )
        .expect("real processed block");
    (profile, report.meters())
}

#[test]
fn software_meter_values_expire_and_cannot_survive_stop_or_restart() {
    use librewave_core::{MeterSnapshot, SourceId};
    let extra = SourceId::new(3);
    let (_, block) = processed_meters();
    let (mut audio, control) = supervisor();
    let candidate = candidate();
    tick(&mut audio, Some(&candidate), true);
    let now = Instant::now();
    assert_eq!(audio.meter_snapshot_at(now), MeterSnapshot::Waiting);
    control.meters.borrow_mut().push_back(block);
    audio.poll_meters_at(now);
    let MeterSnapshot::Live { frame } = audio.meter_snapshot_at(now) else {
        panic!("live block");
    };
    assert_eq!(frame.sources[0].levels.peak_left, 500_000);
    assert_eq!(frame.sources[0].levels.rms_right, 250_000);
    assert_eq!(frame.outputs[1].peak_left, 750_000);
    assert_eq!(frame.outputs[2].rms_right, 750_000);
    assert!(control.meters.borrow().is_empty());
    let mut smaller = block;
    smaller.map_sources(|id| (id != extra).then_some(id));
    control.meters.borrow_mut().push_back(smaller);
    audio.poll_meters_at(now + Duration::from_millis(99));
    assert_eq!(control.meters.borrow().len(), 1, "drain cadence is bounded");
    audio.poll_meters_at(now + Duration::from_millis(100));
    assert!(control.meters.borrow().is_empty());
    let MeterSnapshot::Live { frame: next } =
        audio.meter_snapshot_at(now + Duration::from_millis(100))
    else {
        panic!("second live block");
    };
    assert_eq!(frame.sources[2].source, extra);
    assert_eq!(next.sequence, frame.sequence + 1);
    assert_eq!(next.sources, frame.sources[..2]);
    assert_eq!(audio.meter_snapshot_at(now + Duration::from_millis(451)), MeterSnapshot::Waiting);
    audio.stop().expect("stop");
    assert!(matches!(audio.meter_snapshot(), MeterSnapshot::Unavailable { .. }));
    audio.enable().expect("enable");
    tick(&mut audio, Some(&candidate), true);
    assert_eq!(audio.meter_snapshot(), MeterSnapshot::Waiting);
}

#[test]
fn profile_persistence_commits_only_after_save_and_cancels_on_failure() {
    use crate::manager::persist_mixer_profile;
    use librewave_core::{InputName, MeterSnapshot, SourceId};
    struct Store {
        control: Rc<Control>,
        failure: u8,
    }
    impl crate::persistence::MixerStateStore for Store {
        fn load(&mut self) -> Result<MixerProfile, crate::PersistenceError> {
            Ok(MixerProfile::default())
        }
        fn save(&mut self, _: &MixerProfile) -> Result<(), crate::PersistenceError> {
            self.control.events.borrow_mut().push("save profile");
            match self.failure {
                1 => Err(crate::PersistenceError::SaveBeforeRename(std::io::Error::other(
                    "injected",
                ))),
                2 => {
                    Err(crate::PersistenceError::SaveAfterRename(std::io::Error::other("injected")))
                }
                _ => Ok(()),
            }
        }
    }
    for failure in 0..=3 {
        let (mut audio, control) = running_supervisor();
        let mut store = Store { control: Rc::clone(&control), failure: 0 };
        let (profile, block) = processed_meters();
        persist_mixer_profile(Some(&mut audio), &mut store, &profile).expect("initial profile");
        let now = Instant::now();
        control.meters.borrow_mut().push_back(block);
        audio.poll_meters_at(now);
        let before = audio.meter_snapshot_at(now);
        assert!(matches!(before, MeterSnapshot::Live { .. }));
        let id = SourceId::new(3);
        let moved = profile.moved(id, 0).expect("reorder");
        persist_mixer_profile(Some(&mut audio), &mut store, &moved).expect("commit reorder");
        assert_eq!(audio.meter_snapshot_at(now), before);
        let replacement = moved
            .without_input(id)
            .expect("remove Music")
            .with_input(InputName::try_new("Game").expect("name"))
            .expect("add Game");
        control.events.borrow_mut().clear();
        control.prepare_error.set(failure == 3);
        store.failure = failure;
        let result = persist_mixer_profile(Some(&mut audio), &mut store, &replacement);
        if failure == 0 {
            assert_eq!(audio.meter_snapshot_at(now), MeterSnapshot::Waiting);
            let mut fresh = block;
            fresh.map_sources(|source| Some(if source == id { SourceId::new(4) } else { source }));
            control.meters.borrow_mut().push_back(fresh);
            audio.poll_meters();
            let MeterSnapshot::Live { frame } = audio.meter_snapshot() else {
                panic!("the next block should be available immediately");
            };
            assert_eq!(frame.sources[2].source, SourceId::new(4));
        } else {
            assert_eq!(audio.meter_snapshot_at(now), before);
        }
        assert_eq!(result.is_ok(), failure == 0);
        let expected: &[&str] = match failure {
            0 => &["prepare profile", "save profile", "commit profile"],
            3 => &["prepare profile"],
            _ => &["prepare profile", "save profile", "cancel profile"],
        };
        assert_eq!(&*control.events.borrow(), expected);
        assert_eq!(
            audio.runtime(),
            MixerRuntimeState::Active,
            "rejected edit must retain the healthy audio owner"
        );
        assert_eq!(control.creates.get(), 1);
    }
}

#[test]
fn physical_recovery_reuses_graph_through_failed_admission_and_stop() {
    let (mut audio, control) = supervisor();
    let device = candidate();
    tick(&mut audio, Some(&device), true);
    control.live_graph.set(true);
    control.progress_error.set(true);
    *control.admission_error.borrow_mut() =
        Some(LinuxAudioError::DeviceAdmission(AdmissionError::PermissionDenied));
    tick(&mut audio, Some(&device), true);
    assert_eq!(reason(&audio), MixerInactiveReason::DeviceAccessDenied);
    assert!(audio.parked.is_some());
    control.progress_error.set(false);
    audio.retry_at = Instant::now();
    tick(&mut audio, Some(&device), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    assert_eq!(control.creates.get(), 1);
    assert_eq!(audio.next_epoch, 4);
    tick(&mut audio, None, true);
    assert!(audio.parked.is_some());
    audio.stop().expect("stop during recovery");
    assert!(!control.live_graph.get());
    assert!(!audio.needs_tick());
}

#[test]
fn losing_the_alsa_summary_keeps_audio_until_the_card_id_disappears() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let fixture = crate::manager::tests::discovery_fixture();
    let paths = &fixture.paths;
    let card = paths.sound_cards.join("card7");
    fs::create_dir(&card).expect("card");
    symlink(paths.usb_devices.join("1-8.3"), card.join("device")).expect("device link");
    let proc_card = paths.asound_root.join("card7");
    fs::create_dir(&proc_card).expect("card details");
    fs::write(proc_card.join("id"), "Wave3\n").expect("card ID");
    fs::write(&paths.asound_cards, " 7 [Wave3]: USB-Audio - Elgato Wave:3\n").expect("summary");
    let discover = || LinuxInventory::new().discover(paths).devices.remove(0);
    let (mut audio, control) = supervisor();
    let initial = discover();
    assert_eq!(initial.alsa_cards[0].name.as_deref(), Some("Elgato Wave:3"));
    tick(&mut audio, Some(&initial), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);

    fs::remove_file(&paths.asound_cards).expect("summary unavailable");
    let without_name = discover();
    assert_eq!(without_name.alsa_cards[0].name, None);
    tick(&mut audio, Some(&without_name), true);
    assert_eq!(audio.runtime(), MixerRuntimeState::Active);
    assert!(!control.events.borrow().contains(&"cleanup"));
    assert_eq!(control.creates.get(), 1);

    fs::remove_file(proc_card.join("id")).expect("lost ID");
    tick(&mut audio, Some(&discover()), true);
    assert_eq!(reason(&audio), MixerInactiveReason::AudioAttemptFailed);
    assert!(control.events.borrow().contains(&"cleanup"));
}

#[test]
fn a_renumbered_replaced_or_ambiguous_card_still_stops_the_attempt() {
    let original = candidate();
    let mut renumbered = original.clone();
    renumbered.alsa_cards[0].number += 1;
    let mut replaced = original.clone();
    replaced.alsa_cards[0].id = Some("Wave3Alt".into());
    let mut ambiguous = original.clone();
    ambiguous.alsa_cards.push(renumbered.alsa_cards[0].clone());
    for changed in [renumbered, replaced, ambiguous] {
        let (mut audio, control) = supervisor();
        tick(&mut audio, Some(&original), true);
        tick(&mut audio, Some(&changed), true);
        assert_eq!(reason(&audio), MixerInactiveReason::AudioAttemptFailed);
        assert!(control.events.borrow().contains(&"cleanup"));
    }
}

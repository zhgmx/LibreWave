mod meters;

use librewave_core::{
    AdmissionError, MixerInactiveReason, MixerProfile, MixerRuntimeState, ServiceFailureReason,
    ServiceState,
};
use librewave_engine::ClockAttemptEpoch;
use librewave_platform_linux::audio_host::{
    AudioAttemptPolicy, ComposedAudioHost, LinuxAudioError,
};
use librewave_platform_linux::audio_lifecycle::{
    AudioHost, AudioLifecycle, HIDDEN_PHYSICAL_NODES, LifecycleError, LifecycleState,
};
use librewave_platform_linux::{HostServiceInvocations, UsbDeviceCandidate};
use std::time::{Duration, Instant};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

pub(super) trait SupervisedAudioHost: AudioHost<Error = LinuxAudioError> {
    fn applications(&self) -> librewave_core::ApplicationSnapshot {
        librewave_core::ApplicationSnapshot::Unavailable {
            reason: MixerInactiveReason::AudioHostEngineNotConnected,
        }
    }
    fn route_application(
        &mut self,
        _revision: u64,
        _application: librewave_core::ApplicationId,
        _source: librewave_core::SourceId,
    ) -> Result<(), String> {
        Err("Application routing is unavailable on this audio host.".into())
    }
    fn retain_endpoints(&mut self) -> bool;
    fn endpoints_live(&mut self) -> bool;
    fn prepare_retry(
        &mut self,
        epoch: ClockAttemptEpoch,
        profile: &MixerProfile,
    ) -> Result<(), LinuxAudioError>;
    fn release_endpoints(&mut self) -> Result<(), LinuxAudioError>;
    fn poll(&mut self) -> Result<(), LinuxAudioError>;
    fn prepare_profile(&mut self, profile: &MixerProfile) -> Result<(), LinuxAudioError>;
    fn commit_profile(&mut self) -> Result<(), LinuxAudioError>;
    fn cancel_profile(&mut self) -> Result<(), LinuxAudioError>;
    fn take_meters(&mut self) -> Option<librewave_engine::BlockMeters>;
}

impl SupervisedAudioHost for ComposedAudioHost {
    fn retain_endpoints(&mut self) -> bool {
        Self::retain_endpoints(self)
    }
    fn endpoints_live(&mut self) -> bool {
        Self::endpoints_live(self)
    }
    fn prepare_retry(
        &mut self,
        epoch: ClockAttemptEpoch,
        profile: &MixerProfile,
    ) -> Result<(), LinuxAudioError> {
        Self::prepare_retry(self, epoch, profile)
    }
    fn release_endpoints(&mut self) -> Result<(), LinuxAudioError> {
        Self::release_endpoints(self)
    }
    fn applications(&self) -> librewave_core::ApplicationSnapshot {
        Self::applications(self)
    }
    fn route_application(
        &mut self,
        revision: u64,
        application: librewave_core::ApplicationId,
        source: librewave_core::SourceId,
    ) -> Result<(), String> {
        Self::route_application(self, revision, application, source)
    }
    fn take_meters(&mut self) -> Option<librewave_engine::BlockMeters> {
        Self::take_meters(self)
    }
    fn poll(&mut self) -> Result<(), LinuxAudioError> {
        Self::poll(self)
    }

    fn prepare_profile(&mut self, profile: &MixerProfile) -> Result<(), LinuxAudioError> {
        Self::prepare_profile(self, profile)
    }
    fn commit_profile(&mut self) -> Result<(), LinuxAudioError> {
        Self::commit_profile(self)
    }
    fn cancel_profile(&mut self) -> Result<(), LinuxAudioError> {
        Self::cancel_profile(self)
    }
}

struct RunningAttempt<H> {
    candidate: UsbDeviceCandidate,
    lifecycle: AudioLifecycle,
    host: H,
}

impl<H> RunningAttempt<H> {
    fn matches_audio_device(&self, current: &UsbDeviceCandidate) -> bool {
        let ([active], [observed]) =
            (self.candidate.alsa_cards.as_slice(), current.alsa_cards.as_slice())
        else {
            return false;
        };
        self.candidate.identity == current.identity
            && self.candidate.topology == current.topology
            && active.number == observed.number
            && active.id.is_some()
            && active.id == observed.id
    }
}

type HostFactory<H> = dyn FnMut(ClockAttemptEpoch, &MixerProfile) -> Result<H, LinuxAudioError>;

#[derive(Clone, Copy)]
pub(super) struct ReconcileContext<'a> {
    pub candidate: Option<&'a UsbDeviceCandidate>,
    pub pipewire: &'a ServiceState,
    pub wireplumber: &'a ServiceState,
    pub invocations: &'a HostServiceInvocations,
    pub allow_start: bool,
}

pub(super) struct StartRequest {
    candidate: UsbDeviceCandidate,
    invocations: HostServiceInvocations,
}

pub(super) struct AudioSupervisor<H = ComposedAudioHost> {
    attempt: Option<RunningAttempt<H>>,
    parked: Option<H>,
    factory: Box<HostFactory<H>>,
    enabled: bool,
    reason: MixerInactiveReason,
    next_epoch: u64,
    daemon_epoch: [u8; 16],
    retry_at: Instant,
    next_reconcile: Instant,
    invocations: Option<HostServiceInvocations>,
    meter_sequence: u64,
    meter_frame: Option<(librewave_core::MeterFrame, Instant)>,
    next_meter_read: Instant,
}

impl AudioSupervisor {
    pub(super) fn graph_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        if !self.enabled || self.runtime() != MixerRuntimeState::Active {
            return None;
        }
        self.attempt.as_ref()?.host.graph_fd()
    }

    pub(super) fn new(daemon_epoch: [u8; 16]) -> Self {
        let mut supervisor = Self::with_factory(|epoch, profile| {
            AudioAttemptPolicy::conservative(epoch)
                .map(|policy| ComposedAudioHost::new(policy, profile.clone()))
        });
        supervisor.daemon_epoch = daemon_epoch;
        supervisor
    }
}

impl<H: SupervisedAudioHost> AudioSupervisor<H> {
    pub(super) fn applications(&self) -> librewave_core::ApplicationSnapshot {
        if self.runtime() != MixerRuntimeState::Active {
            return librewave_core::ApplicationSnapshot::Unavailable { reason: self.reason };
        }
        let mut snapshot =
            self.attempt.as_ref().expect("active runtime has one attempt").host.applications();
        if let librewave_core::ApplicationSnapshot::Ready { generation, .. } = &mut snapshot {
            generation.epoch = self.next_epoch - 1;
            generation.daemon = self.daemon_epoch;
        }
        snapshot
    }
    pub(super) fn route_application(
        &mut self,
        expected: librewave_core::ApplicationGeneration,
        application: librewave_core::ApplicationId,
        source: librewave_core::SourceId,
    ) -> Result<librewave_core::ApplicationSnapshot, String> {
        if self.runtime() != MixerRuntimeState::Active {
            return Err("Audio must be ready before moving an application.".into());
        }
        if expected.daemon != self.daemon_epoch || expected.epoch != self.next_epoch - 1 {
            return Err("The audio attempt changed; refresh the application list.".into());
        }
        self.attempt.as_mut().expect("active runtime has one attempt").host.route_application(
            expected.revision,
            application,
            source,
        )?;
        Ok(self.applications())
    }
    pub(super) fn with_factory(
        factory: impl FnMut(ClockAttemptEpoch, &MixerProfile) -> Result<H, LinuxAudioError> + 'static,
    ) -> Self {
        let now = Instant::now();
        Self {
            attempt: None,
            parked: None,
            factory: Box::new(factory),
            enabled: true,
            reason: MixerInactiveReason::Starting,
            next_epoch: 1,
            daemon_epoch: [0; 16],
            retry_at: now,
            next_reconcile: now,
            invocations: None,
            meter_sequence: 0,
            meter_frame: None,
            next_meter_read: now,
        }
    }

    pub(super) fn runtime(&self) -> MixerRuntimeState {
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.lifecycle.state() == LifecycleState::Ready)
        {
            MixerRuntimeState::Active
        } else {
            MixerRuntimeState::Inactive { reason: self.reason }
        }
    }

    pub(super) fn needs_tick(&self) -> bool {
        self.enabled || self.attempt.is_some() || self.parked.is_some()
    }

    pub(super) fn enable(&mut self) -> Result<(), ()> {
        if !self.enabled {
            if self.attempt.is_some() || self.parked.is_some() {
                return Err(());
            }
            self.enabled = true;
            self.reason = MixerInactiveReason::Starting;
            self.retry_at = Instant::now();
        }
        Ok(())
    }

    fn release_parked(&mut self) -> Result<(), ()> {
        if let Some(host) = self.parked.as_mut()
            && let Err(error) = host.release_endpoints()
        {
            eprintln!("librewaved: retained graph cleanup pending: {error}");
            self.reason = MixerInactiveReason::CleanupPending;
            self.retry_at = Instant::now() + RETRY_INTERVAL;
            return Err(());
        }
        self.parked = None;
        Ok(())
    }

    pub(super) fn stop(&mut self) -> Result<(), ()> {
        self.meter_frame = None;
        self.enabled = false;
        self.release_parked()?;
        if let Some(attempt) = self.attempt.as_mut()
            && let Err(error) = attempt.lifecycle.teardown(&mut attempt.host)
        {
            eprintln!("librewaved: audio cleanup pending: {error:?}");
            self.reason = MixerInactiveReason::CleanupPending;
            self.retry_at = Instant::now() + RETRY_INTERVAL;
            return Err(());
        }
        self.attempt = None;
        self.invocations = None;
        self.reason = MixerInactiveReason::AudioHostEngineNotConnected;
        Ok(())
    }

    fn observe_service_restart(&mut self, observed: &HostServiceInvocations) -> bool {
        let Some(known) = self.invocations.as_mut() else {
            return false;
        };
        [(&mut known.pipewire, &observed.pipewire), (&mut known.wireplumber, &observed.wireplumber)]
            .into_iter()
            .any(|(previous, current)| {
                current.as_ref().is_some_and(|id| previous.get_or_insert_with(|| id.clone()) != id)
            })
    }

    pub(super) fn reconcile(&mut self, context: ReconcileContext<'_>) -> Option<StartRequest> {
        let ReconcileContext { candidate, pipewire, wireplumber, invocations, allow_start } =
            context;
        let now = Instant::now();
        if !self.enabled {
            if (self.attempt.is_some() || self.parked.is_some()) && now >= self.retry_at {
                let _ = self.stop();
            }
            return None;
        }
        let cleanup_pending = self.reason == MixerInactiveReason::CleanupPending;
        if cleanup_pending && now < self.retry_at {
            return None;
        }
        let services_ready = matches!(pipewire, ServiceState::Available)
            && matches!(wireplumber, ServiceState::Available);
        let restarted = self.observe_service_restart(invocations);
        let retry_after_restart = restarted && self.attempt.is_none() && self.parked.is_none();
        if let Some(host) = self.parked.as_mut()
            && (cleanup_pending || !host.endpoints_live() || restarted)
            && self.release_parked().is_err()
        {
            return None;
        }
        if let Some(attempt) = self.attempt.as_mut() {
            let same_candidate =
                candidate.is_some_and(|current| attempt.matches_audio_device(current));
            let ready = attempt.lifecycle.state() == LifecycleState::Ready;
            let can_continue = [pipewire, wireplumber].iter().all(|state| {
                matches!(
                    state,
                    ServiceState::Available
                        | ServiceState::Unavailable { reason: ServiceFailureReason::ProbeFailed }
                )
            });
            let progress = if ready && same_candidate && can_continue && !restarted {
                attempt.host.poll()
            } else {
                Err(LinuxAudioError::AudioAttempt {
                    phase: "reconciliation",
                    reason: "candidate or host service changed".to_owned(),
                })
            };
            let physical_hidden = if allow_start && progress.is_ok() && now >= self.next_reconcile {
                self.next_reconcile = now + RECONCILE_INTERVAL;
                attempt
                    .host
                    .verify_physical_nodes_hidden(&attempt.candidate, &HIDDEN_PHYSICAL_NODES)
            } else {
                Ok(())
            };
            if let Err(error) = progress.and(physical_hidden) {
                eprintln!("librewaved: audio attempt lost: {error:?}");
                self.reason = host_failure_reason(&error);
                let retain = ready && !restarted && attempt.host.retain_endpoints();
                if let Err(error) = attempt.lifecycle.teardown(&mut attempt.host) {
                    eprintln!("librewaved: audio cleanup pending: {error:?}");
                    self.reason = MixerInactiveReason::CleanupPending;
                    self.retry_at = now + RETRY_INTERVAL;
                    return None;
                }
                if retain {
                    self.parked = self.attempt.take().map(|attempt| attempt.host);
                    self.retry_at = now;
                } else {
                    self.attempt = None;
                    if matches!(error, LinuxAudioError::PipeWireQuantumChanged { .. }) {
                        self.retry_at = now;
                        return None;
                    }
                    self.retry_at = now + RETRY_INTERVAL;
                }
            } else {
                return None;
            }
        }
        if !services_ready {
            self.reason = MixerInactiveReason::HostServicesUnavailable;
            return None;
        }
        let Some(candidate) = candidate else {
            self.reason = MixerInactiveReason::NoSingleDevice;
            return None;
        };
        if !allow_start || self.attempt.is_some() || (now < self.retry_at && !retry_after_restart) {
            return None;
        }
        let invocations = if self.parked.is_some() {
            self.invocations.as_ref().unwrap_or(invocations)
        } else {
            self.invocations = None;
            invocations
        };
        Some(StartRequest { candidate: candidate.clone(), invocations: invocations.clone() })
    }

    pub(super) fn start_attempt(
        &mut self,
        request: StartRequest,
        profile: &MixerProfile,
        admission: &mut dyn FnMut(&UsbDeviceCandidate) -> Result<(), LinuxAudioError>,
    ) {
        let StartRequest { candidate, invocations } = request;
        let now = Instant::now();
        let Ok(epoch) = ClockAttemptEpoch::try_new(self.next_epoch) else {
            self.reason = MixerInactiveReason::AudioAttemptFailed;
            return;
        };
        let Some(next_epoch) = self.next_epoch.checked_add(1) else {
            self.reason = MixerInactiveReason::AudioAttemptFailed;
            return;
        };
        self.next_epoch = next_epoch;
        let host = if let Some(mut host) = self.parked.take() {
            if let Err(error) = host.prepare_retry(epoch, profile) {
                eprintln!("librewaved: cannot reuse endpoints: {error}");
                self.parked = Some(host);
                if self.release_parked().is_ok() {
                    self.retry_at = now + RETRY_INTERVAL;
                }
                return;
            }
            host
        } else {
            match (self.factory)(epoch, profile) {
                Ok(host) => host,
                Err(error) => {
                    eprintln!("librewaved: audio policy invalid: {error}");
                    self.reason = host_failure_reason(&error);
                    self.retry_at = now + RETRY_INTERVAL;
                    return;
                }
            }
        };
        let mut attempt = RunningAttempt { candidate, lifecycle: AudioLifecycle::new(), host };
        self.meter_frame = None;
        match attempt.lifecycle.start(&mut attempt.host, Some(&attempt.candidate), admission) {
            Ok(()) => {
                self.next_reconcile = Instant::now() + RECONCILE_INTERVAL;
                self.invocations = Some(invocations);
                self.attempt = Some(attempt);
            }
            Err(error) => {
                eprintln!("librewaved: audio attempt unavailable: {error:?}");
                self.reason = match &error {
                    LifecycleError::Host { source, .. } => host_failure_reason(source),
                    LifecycleError::Cleanup { .. } => MixerInactiveReason::CleanupPending,
                    _ => MixerInactiveReason::AudioAttemptFailed,
                };
                self.retry_at = Instant::now() + RETRY_INTERVAL;
                if self.reason == MixerInactiveReason::CleanupPending {
                    self.attempt = Some(attempt);
                } else if attempt.host.endpoints_live() {
                    self.parked = Some(attempt.host);
                }
            }
        }
    }

    pub(super) fn prepare_profile(
        &mut self,
        profile: &MixerProfile,
    ) -> Result<bool, LinuxAudioError> {
        let Some(attempt) = self.attempt.as_mut() else {
            return Ok(false);
        };
        if !self.enabled || attempt.lifecycle.state() != LifecycleState::Ready {
            return Ok(false);
        }
        attempt.host.prepare_profile(profile)?;
        Ok(true)
    }

    pub(super) fn finish_profile(&mut self, commit: bool) -> Result<(), LinuxAudioError> {
        let Some(attempt) = self.attempt.as_mut() else {
            return Ok(());
        };
        let result =
            if commit { attempt.host.commit_profile() } else { attempt.host.cancel_profile() };
        if let Err(error) = result {
            self.reason = host_failure_reason(&error);
            if attempt.lifecycle.teardown(&mut attempt.host).is_err() {
                self.reason = MixerInactiveReason::CleanupPending;
            } else {
                self.attempt = None;
                self.invocations = None;
            }
            self.retry_at = Instant::now() + RETRY_INTERVAL;
            return Err(error);
        }
        Ok(())
    }
}

fn host_failure_reason(error: &LinuxAudioError) -> MixerInactiveReason {
    match error {
        LinuxAudioError::DeviceAdmission(AdmissionError::PermissionDenied) => {
            MixerInactiveReason::DeviceAccessDenied
        }
        LinuxAudioError::DeviceAdmission(_) => MixerInactiveReason::DeviceAdmissionFailed,
        LinuxAudioError::PhysicalNodeExposed => MixerInactiveReason::PhysicalNodesExposed,
        _ => MixerInactiveReason::AudioAttemptFailed,
    }
}

#[cfg(test)]
pub(crate) mod tests;

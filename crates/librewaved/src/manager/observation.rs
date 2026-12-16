use super::{
    AdmissionPurpose, AudioSupervisor, Daemon, DeviceAdmissionSnapshot, DeviceId,
    DeviceWriteLockReason, Duration, Instant, ignore_reconciliation_event,
};
use librewave_core::{AdmissionError, Origin};

const READ_INTERVAL: Duration = Duration::from_millis(500);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

impl Daemon {
    pub(crate) fn control_tick(&mut self) -> Option<Instant> {
        self.audio_tick();
        let now = Instant::now();
        if now >= self.next_inventory {
            ignore_reconciliation_event(self.refresh_inventory(Origin::Device));
        }
        self.observe_controls(now);
        if self.preview_since.is_some()
            || self.audio.as_ref().is_some_and(AudioSupervisor::needs_tick)
        {
            return None;
        }
        let mut next = self.next_inventory;
        if let Some((deadline, _)) = self.next_control_read(now) {
            next = next.min(deadline);
        }
        if let Some(retry) = self.level_save_retry {
            next = next.min(retry);
        }
        Some(next)
    }

    fn next_control_read(&self, now: Instant) -> Option<(Instant, DeviceId)> {
        self.candidates
            .keys()
            .filter(|id| self.can_observe(**id))
            .map(|id| (self.control_reads.get(id).copied().unwrap_or(now), *id))
            .min()
    }

    pub(super) fn observe_controls(&mut self, now: Instant) {
        if self.level_save_retry.is_some_and(|retry| now >= retry) {
            self.save_levels();
        }
        self.control_reads.retain(|id, _| self.candidates.contains_key(id));
        let Some((deadline, id)) = self.next_control_read(now) else { return };
        if deadline > now {
            return;
        }
        if let Err(error) = self.admit(id, Origin::Device, AdmissionPurpose::Observe) {
            eprintln!("librewaved: device observation failed: {error}");
        }
        // Schedule from completion, so a slow read cannot cause catch-up reads.
        let interval =
            if self.connections.contains_key(&id) { READ_INTERVAL } else { RETRY_INTERVAL };
        self.control_reads.insert(id, Instant::now().max(now) + interval);
    }

    fn can_observe(&self, id: DeviceId) -> bool {
        if let Some(owned) = self.connections.get(&id) {
            return matches!(
                owned.locked,
                None | Some(DeviceWriteLockReason::PersistenceAmbiguous)
            );
        }
        self.device(id).is_ok_and(|device| {
            matches!(
                device.admission,
                DeviceAdmissionSnapshot::NotInspected
                    | DeviceAdmissionSnapshot::Failed {
                        error: AdmissionError::PermissionDenied
                            | AdmissionError::Disconnected
                            | AdmissionError::InterfaceBusy
                            | AdmissionError::TimedOut
                    }
            )
        })
    }
}

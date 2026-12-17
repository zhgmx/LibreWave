use librewave_core::{
    FaderGain, MAX_MIXER_SOURCES, MICROPHONE_SOURCE_ID, MixRoute, MixerProfile, SYSTEM_SOURCE_ID,
    SourceControls, SourceId, SourceRole,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct InputLayout {
    slots: [Option<SourceId>; MAX_MIXER_SOURCES - 2],
}

impl InputLayout {
    pub(super) fn new(profile: &MixerProfile) -> Self {
        Self { slots: [None; MAX_MIXER_SOURCES - 2] }.updated(profile)
    }

    pub(super) fn updated(&self, profile: &MixerProfile) -> Self {
        let mut next = self.clone();
        for slot in &mut next.slots {
            if slot.is_some_and(|id| profile.source(id).is_none()) {
                *slot = None;
            }
        }
        for input in profile.sources.iter().filter(|s| s.role == SourceRole::Software) {
            let id = input.controls.source();
            if !next.slots.contains(&Some(id))
                && let Some(slot) = next.slots.iter_mut().find(|s| s.is_none())
            {
                *slot = Some(id);
            }
        }
        next
    }

    pub(super) fn slot(&self, source: SourceId) -> Option<SourceId> {
        if matches!(source, MICROPHONE_SOURCE_ID | SYSTEM_SOURCE_ID) {
            return Some(source);
        }
        self.slots
            .iter()
            .position(|s| *s == Some(source))
            .map(|index| SourceId::new(u16::try_from(index).expect("bounded slot") + 3))
    }

    pub(super) fn active_mask(&self) -> u32 {
        self.slots
            .iter()
            .enumerate()
            .fold(1, |mask, (i, source)| mask | if source.is_some() { 1 << (i + 1) } else { 0 })
    }

    pub(super) fn source(&self, slot: SourceId) -> Option<SourceId> {
        match slot {
            MICROPHONE_SOURCE_ID | SYSTEM_SOURCE_ID => Some(slot),
            _ => *self.slots.get(usize::from(slot.get()).checked_sub(3)?)?,
        }
    }

    pub(super) fn controls(&self, profile: &MixerProfile) -> [SourceControls; MAX_MIXER_SOURCES] {
        let muted = MixRoute::new(false, FaderGain::UNITY);
        std::array::from_fn(|index| {
            let slot = SourceId::new(u16::try_from(index + 1).expect("bounded slot"));
            self.source(slot)
                .and_then(|source| profile.source(source))
                .map_or(SourceControls::new(slot, muted, muted), |source| {
                    source.controls.for_slot(slot)
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librewave_core::{InputName, MixTarget};

    #[test]
    fn edits_preserve_unaffected_slots_and_mute_vacant_slots() {
        let original = MixerProfile::first_run(&[]);
        let layout = InputLayout::new(&original);
        let removed = original.without_input(SourceId::new(3)).expect("remove");
        let next = removed.with_input(InputName::try_new("Extra").expect("name")).expect("add");
        let updated = layout.updated(&next);
        assert_eq!(updated.slot(SourceId::new(4)), layout.slot(SourceId::new(4)));
        assert_eq!(updated.slot(SourceId::new(7)), Some(SourceId::new(3)));
        let vacant = layout.updated(&removed);
        let dsp = vacant.controls(&removed);
        assert_eq!(dsp.len(), 12);
        assert_eq!(vacant.source(SourceId::new(3)), None);
        assert!(!dsp[2].monitor().enabled());
        assert!(!dsp[2].stream().enabled());

        let monitor = MixRoute::new(false, FaderGain::from_decibels(-6.0).expect("gain"));
        let next = next.with_route(SourceId::new(7), MixTarget::Monitor, monitor).expect("route");
        let (dsp, allocations) =
            crate::audio_host::worker::tests::count_allocations(|| updated.controls(&next));
        assert_eq!(allocations, 0);
        assert_eq!(updated.source(SourceId::new(3)), Some(SourceId::new(7)));
        assert_eq!(
            dsp[2],
            SourceControls::new(SourceId::new(3), monitor, MixRoute::new(true, FaderGain::UNITY))
        );
        assert!(dsp[5].low_latency());
        let next = next.with_low_latency(SourceId::new(7), true).expect("enable");
        let reassigned = updated.controls(&next);
        assert!(reassigned[2].low_latency());
        assert!(!reassigned[6].low_latency());
        for id in [MICROPHONE_SOURCE_ID, SYSTEM_SOURCE_ID, SourceId::new(4)] {
            assert_eq!(updated.source(id), Some(id));
            assert_eq!(dsp[usize::from(id.get() - 1)], next.source(id).expect("existing").controls);
        }
    }
}

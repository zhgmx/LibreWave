use crate::{MixerInactiveReason, SourceId};
use serde::{Deserialize, Serialize};

pub const MAX_MIXER_SOURCES: usize = 12;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StereoLevels {
    pub peak_left: u32,
    pub peak_right: u32,
    pub rms_left: u32,
    pub rms_right: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceLevels {
    pub source: SourceId,
    pub levels: StereoLevels,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "FrameWire")]
pub struct MeterFrame {
    pub sequence: u64,
    pub sources: Vec<SourceLevels>,
    pub outputs: [StereoLevels; 3],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameWire {
    sequence: u64,
    sources: Vec<SourceLevels>,
    outputs: [StereoLevels; 3],
}

impl TryFrom<FrameWire> for MeterFrame {
    type Error = &'static str;
    fn try_from(wire: FrameWire) -> Result<Self, Self::Error> {
        if wire.sequence == 0 || wire.sources.is_empty() || wire.sources.len() > MAX_MIXER_SOURCES {
            return Err("invalid meter sequence or source count");
        }
        for (index, source) in wire.sources.iter().enumerate() {
            if source.source.get() == 0
                || wire.sources[..index].iter().any(|previous| previous.source == source.source)
            {
                return Err("invalid or duplicate meter source");
            }
        }
        Ok(Self { sequence: wire.sequence, sources: wire.sources, outputs: wire.outputs })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum MeterSnapshot {
    Unavailable { reason: MixerInactiveReason },
    Waiting,
    Live { frame: MeterFrame },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn meter_wire_rejects_unbounded_duplicate_and_invalid_sources() {
        let levels = json!({"peak_left":0,"peak_right":0,"rms_left":0,"rms_right":0});
        let source = |id: u16| json!({"source": id, "levels": levels});
        let frame = |sequence: u64, sources: Vec<_>| {
            serde_json::from_value::<MeterFrame>(json!({
                "sequence": sequence,
                "sources": sources,
                "outputs": [levels, levels, levels],
            }))
        };
        assert!(frame(1, vec![source(1)]).is_ok());
        assert!(frame(1, (1..=12).map(source).collect()).is_ok());
        assert!(frame(1, (1..=13).map(source).collect()).is_err());
        assert!(frame(1, vec![]).is_err());
        assert!(frame(1, vec![source(0)]).is_err());
        assert!(frame(1, vec![source(1), source(1)]).is_err());
        assert!(frame(0, vec![source(1)]).is_err());
    }
}

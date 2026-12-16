use crate::{InputName, MixerInactiveReason, SourceId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub enum ApplicationId {
    Desktop(InputName),
    Executable(InputName),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationGeneration {
    pub daemon: [u8; 16],
    pub epoch: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Application {
    pub id: ApplicationId,
    pub name: InputName,
    pub streams: usize,
    pub move_blocked: bool,
    pub source: Option<SourceId>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ApplicationMovement {
    Allowed,
    Disabled,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum ApplicationRoute {
    Pending { application: ApplicationId, source: SourceId },
    Verified { application: ApplicationId, source: SourceId },
    Restoring { application: ApplicationId, reason: String },
    Failed { application: ApplicationId, reason: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum ApplicationSnapshot {
    Unavailable {
        reason: MixerInactiveReason,
    },
    Ready {
        generation: ApplicationGeneration,
        applications: Vec<Application>,
        unidentified_streams: usize,
        movement: ApplicationMovement,
        route: Option<ApplicationRoute>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationAssignment {
    pub application: ApplicationId,
    pub source: SourceId,
}

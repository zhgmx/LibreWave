use librewave_core::{
    Application, ApplicationId, ApplicationMovement, ApplicationRoute, InputName, SourceId,
};
use std::collections::{BTreeMap, HashMap, hash_map::Entry};
use std::time::{Duration, Instant};

pub(super) const MAX_STREAMS: usize = 128;
const MOVE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub(super) struct Stream {
    pub node: u32,
    pub serial: u64,
    pub identity: ApplicationId,
    pub name: InputName,
    pub blocked: bool,
    pub ports: Vec<u32>,
    pub links: Vec<(u32, u32)>,
}

impl Stream {
    fn linked_to(&self, target: u32) -> bool {
        !self.ports.is_empty()
            && self.ports.iter().all(|port| self.links.contains(&(*port, target)))
            && self.links.iter().all(|(_, node)| *node == target)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MetadataValue {
    pub type_: Option<String>,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Write {
    pub subject: u32,
    pub value: Option<MetadataValue>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum StreamObservation {
    Complete,
    AwaitingDetails,
    OverLimit,
}

impl StreamObservation {
    pub fn check(self) -> Result<(), &'static str> {
        match self {
            Self::Complete => Ok(()),
            Self::AwaitingDetails => Err("Application streams are still being observed."),
            Self::OverLimit => Err("The application stream observation limit was reached."),
        }
    }
}

enum TargetUpdate {
    AwaitingMove,
    Settled,
    AwaitingRestore(Option<MetadataValue>),
    RestoreEcho(Option<MetadataValue>),
}

struct Member {
    node: u32,
    serial: u64,
    previous: Option<MetadataValue>,
    update: TargetUpdate,
    overridden: bool,
}
impl Member {
    fn restore(&mut self) -> Write {
        self.update = TargetUpdate::AwaitingRestore(self.previous.clone());
        Write { subject: self.node, value: self.previous.clone() }
    }

    fn observe_restore(&mut self, value: Option<&MetadataValue>) {
        match &self.update {
            TargetUpdate::AwaitingRestore(sent) if sent.as_ref() == value => {
                self.update = TargetUpdate::RestoreEcho(value.cloned());
            }
            _ => {
                if value != self.previous.as_ref() {
                    self.overridden = true;
                    self.previous = value.cloned();
                }
                if matches!(self.update, TargetUpdate::RestoreEcho(_)) {
                    self.update = TargetUpdate::Settled;
                }
            }
        }
    }

    fn blocks_retry(&mut self, group: &[&Stream], targets: &HashMap<u32, MetadataValue>) -> bool {
        if !group.iter().any(|stream| self.matches(stream)) {
            return false;
        }
        self.overridden |= targets.get(&self.node) != self.previous.as_ref();
        self.overridden || matches!(self.update, TargetUpdate::AwaitingRestore(_))
    }

    fn present(&self, streams: &[Stream]) -> bool {
        streams.iter().any(|stream| self.matches(stream))
    }

    fn matches(&self, stream: &Stream) -> bool {
        stream.node == self.node && stream.serial == self.serial
    }
}

enum AssignmentHistory {
    Submitted(Vec<u64>),
    Interrupted(Vec<Member>),
}

struct RememberedAssignment {
    source: SourceId,
    history: AssignmentHistory,
}

struct Pending {
    application: ApplicationId,
    source: SourceId,
    target: u32,
    target_serial: u64,
    desired: MetadataValue,
    members: Vec<Member>,
    deadline: Instant,
    checked_revision: Option<u64>,
    automatic: bool,
    observation: StreamObservation,
    cancellation: Option<&'static str>,
}
struct Rollback {
    movement: Pending,
    reason: String,
}

#[derive(Default)]
pub(super) struct Router {
    pub revision: u64,
    pub targets: HashMap<u32, MetadataValue>,
    pub moving: Option<bool>,
    pub default_ready: bool,
    pub settings_ready: bool,
    remembered: BTreeMap<ApplicationId, RememberedAssignment>,
    pending: Option<Pending>,
    rollback: Option<Rollback>,
    pub result: Option<ApplicationRoute>,
}

impl Router {
    pub fn retain_assignments(&mut self, rules: &[librewave_core::ApplicationAssignment]) {
        self.remembered.retain(|app, saved| {
            rules.iter().any(|rule| rule.application == *app && rule.source == saved.source)
        });
    }

    pub fn move_in_progress(&self) -> bool {
        self.pending.is_some() || self.rollback.is_some()
    }

    pub fn move_due(&self, now: Instant) -> bool {
        self.pending
            .as_ref()
            .or_else(|| self.rollback.as_ref().map(|rollback| &rollback.movement))
            .is_some_and(|movement| {
                movement.checked_revision != Some(self.revision) || now >= movement.deadline
            })
    }

    pub fn observe_streams(&mut self, observation: StreamObservation, now: Instant) {
        if let Some(pending) = &mut self.pending
            && pending.cancellation.is_none()
            && (pending.observation == StreamObservation::Complete || now < pending.deadline)
        {
            pending.observation = observation;
        }
    }

    pub fn reconcile(
        &mut self,
        rules: &[librewave_core::ApplicationAssignment],
        streams: &[Stream],
        sinks: &[(SourceId, u32, u64)],
        now: Instant,
    ) -> Vec<Write> {
        self.remembered.retain(|app, _| streams.iter().any(|s| s.identity == *app));
        if self.move_in_progress() || self.movement() != ApplicationMovement::Allowed {
            return Vec::new();
        }
        for rule in rules {
            let group: Vec<_> = streams.iter().filter(|s| s.identity == rule.application).collect();
            if group.is_empty() || group.iter().any(|s| s.ports.is_empty() || s.blocked) {
                continue;
            }
            let mut serials: Vec<_> = group.iter().map(|s| s.serial).collect();
            serials.sort_unstable();
            if let Some(saved) = self.remembered.get_mut(&rule.application)
                && saved.source == rule.source
            {
                let blocked = match &mut saved.history {
                    AssignmentHistory::Submitted(previous) => *previous == serials,
                    AssignmentHistory::Interrupted(members) => {
                        members.iter_mut().any(|member| member.blocks_retry(&group, &self.targets))
                    }
                };
                if blocked {
                    continue;
                }
            }
            let Ok(writes) =
                self.begin(self.revision, rule.application, rule.source, streams, sinks, now)
            else {
                continue;
            };
            self.pending.as_mut().expect("started move").automatic = true;
            self.remembered.insert(
                rule.application,
                RememberedAssignment {
                    source: rule.source,
                    history: AssignmentHistory::Submitted(serials),
                },
            );
            return writes;
        }
        Vec::new()
    }

    pub fn update_target(&mut self, subject: u32, value: Option<MetadataValue>) {
        if let Some(pending) = &mut self.pending {
            for member in
                pending.members.iter_mut().filter(|m| m.node == subject || subject == u32::MAX)
            {
                if matches!(member.update, TargetUpdate::AwaitingMove)
                    && value.as_ref() == Some(&pending.desired)
                {
                    member.update = TargetUpdate::Settled;
                } else if self.targets.get(&member.node) != value.as_ref() {
                    member.overridden = true;
                    member.previous.clone_from(&value);
                }
            }
        } else if let Some(rollback) = &mut self.rollback {
            for member in rollback
                .movement
                .members
                .iter_mut()
                .filter(|m| m.node == subject || subject == u32::MAX)
            {
                if self.targets.get(&member.node) != value.as_ref() {
                    member.observe_restore(value.as_ref());
                }
            }
        }
        if subject == u32::MAX {
            self.targets.clear();
        } else if let Some(value) = value {
            self.targets.insert(subject, value);
        } else {
            self.targets.remove(&subject);
        }
        self.changed();
    }
    pub fn changed(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }
    pub fn movement(&self) -> ApplicationMovement {
        if !self.default_ready || !self.settings_ready {
            return ApplicationMovement::Unavailable;
        }
        match self.moving {
            Some(true) => ApplicationMovement::Allowed,
            Some(false) => ApplicationMovement::Disabled,
            None => ApplicationMovement::Unavailable,
        }
    }

    pub fn project(streams: &[Stream], sinks: &[(SourceId, u32, u64)]) -> Vec<Application> {
        let mut groups = BTreeMap::<ApplicationId, Vec<&Stream>>::new();
        for stream in streams {
            groups.entry(stream.identity).or_default().push(stream);
        }
        groups
            .into_iter()
            .map(|(id, group)| Application {
                id,
                name: group.iter().map(|s| s.name).min().expect("nonempty group"),
                streams: group.len(),
                move_blocked: group.iter().any(|s| s.blocked),
                source: sinks
                    .iter()
                    .find(|(_, node, _)| group.iter().all(|s| s.linked_to(*node)))
                    .map(|s| s.0),
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &mut self,
        revision: u64,
        application: ApplicationId,
        source: SourceId,
        streams: &[Stream],
        sinks: &[(SourceId, u32, u64)],
        now: Instant,
    ) -> Result<Vec<Write>, String> {
        if revision != self.revision {
            return Err("Application observations changed; refresh the application list.".into());
        }
        if self.move_in_progress() {
            return Err("Another application move is pending.".into());
        }
        if self.movement() != ApplicationMovement::Allowed {
            return Err("WirePlumber stream movement is disabled or unavailable.".into());
        }
        let (_, target, target_serial) = sinks
            .iter()
            .find(|s| s.0 == source)
            .ok_or_else(|| "The selected software input is absent.".to_owned())?;
        let group: Vec<_> = streams.iter().filter(|s| s.identity == application).collect();
        if group.is_empty() || group.len() > MAX_STREAMS {
            return Err("The application has no bounded active stream group.".into());
        }
        if group.iter().any(|s| s.blocked || s.serial == 0) {
            return Err(
                "An application stream forbids movement or lacks a verified incarnation.".into()
            );
        }
        if *target_serial == 0 {
            return Err("The selected input lacks a verified incarnation.".into());
        }
        let desired =
            MetadataValue { type_: Some("Spa:Id".into()), value: target_serial.to_string() };
        let mut members = Vec::with_capacity(group.len());
        let mut writes = Vec::new();
        for stream in group {
            let previous = self.targets.get(&stream.node).cloned();
            let update = if previous.as_ref() == Some(&desired) {
                TargetUpdate::Settled
            } else {
                writes.push(Write { subject: stream.node, value: Some(desired.clone()) });
                TargetUpdate::AwaitingMove
            };
            members.push(Member {
                node: stream.node,
                serial: stream.serial,
                previous,
                update,
                overridden: false,
            });
        }
        self.pending = Some(Pending {
            application,
            source,
            target: *target,
            target_serial: *target_serial,
            desired,
            members,
            deadline: now + MOVE_TIMEOUT,
            checked_revision: None,
            automatic: false,
            observation: StreamObservation::Complete,
            cancellation: None,
        });
        self.result = Some(ApplicationRoute::Pending { application, source });
        Ok(writes)
    }

    pub fn advance(
        &mut self,
        streams: &[Stream],
        sinks: &[(SourceId, u32, u64)],
        now: Instant,
    ) -> Vec<Write> {
        if let Some(mut rollback) = self.rollback.take() {
            rollback.movement.checked_revision = Some(self.revision);
            let mut writes = Vec::new();
            let mut resolved = self.default_ready;
            for member in rollback.movement.members.iter_mut().filter(|m| m.present(streams)) {
                match &member.update {
                    TargetUpdate::AwaitingRestore(_) => resolved = false,
                    TargetUpdate::RestoreEcho(sent)
                        if sent != &member.previous
                            && self.targets.get(&member.node) == sent.as_ref() =>
                    {
                        resolved = false;
                        if self.default_ready && now < rollback.movement.deadline {
                            writes.push(member.restore());
                        }
                    }
                    _ => {}
                }
            }
            if resolved || !self.default_ready || now >= rollback.movement.deadline {
                let suffix = if resolved {
                    "Prior metadata acknowledged or external changes preserved."
                } else {
                    "Metadata restoration could not be confirmed."
                };
                self.finish_cancelled_move(
                    rollback.movement,
                    format!("{} {suffix}", rollback.reason),
                );
            } else {
                self.rollback = Some(rollback);
            }
            return writes;
        }
        let movement = self.movement();
        let Some(pending) = &mut self.pending else {
            return Vec::new();
        };
        pending.checked_revision =
            (pending.observation == StreamObservation::Complete).then_some(self.revision);
        let group: Vec<_> = streams.iter().filter(|s| s.identity == pending.application).collect();
        let overridden = pending.members.iter().any(|member| member.overridden);
        let failure = if let Some(reason) = pending.cancellation {
            Some(reason)
        } else if let Err(reason) = pending.observation.check()
            && (pending.observation == StreamObservation::OverLimit || now >= pending.deadline)
        {
            Some(reason)
        } else if movement != ApplicationMovement::Allowed {
            Some("WirePlumber movement policy disappeared or changed.")
        } else if !sinks.contains(&(pending.source, pending.target, pending.target_serial)) {
            Some("The selected input disappeared or was replaced.")
        } else if group.len() != pending.members.len()
            || pending.members.iter().any(|m| !group.iter().any(|s| m.matches(s)))
        {
            Some("The application stream group changed during movement.")
        } else if group.iter().any(|s| s.blocked) {
            Some("An application stream now forbids movement.")
        } else if overridden
            || pending.members.iter().any(|m| {
                self.targets
                    .get(&m.node)
                    .is_some_and(|v| v != &pending.desired && Some(v) != m.previous.as_ref())
            })
        {
            Some("The desktop changed an application target during movement.")
        } else if now >= pending.deadline {
            Some("WirePlumber did not verify every application audio link within two seconds.")
        } else {
            None
        };
        if let Some(reason) = failure {
            if self.default_ready
                && now < pending.deadline
                && pending.members.iter().any(|m| {
                    matches!(m.update, TargetUpdate::AwaitingMove)
                        && self.targets.get(&m.node) != Some(&pending.desired)
                        && m.present(streams)
                })
            {
                pending.cancellation = Some(reason);
                return Vec::new();
            }
            return self.cancel(streams, reason);
        }
        if pending.observation == StreamObservation::Complete
            && pending.members.iter().all(|m| self.targets.get(&m.node) == Some(&pending.desired))
            && group.iter().all(|s| s.linked_to(pending.target))
        {
            self.result = Some(ApplicationRoute::Verified {
                application: pending.application,
                source: pending.source,
            });
            self.pending = None;
        }
        Vec::new()
    }

    pub fn cancel(&mut self, streams: &[Stream], reason: &str) -> Vec<Write> {
        let Some(mut pending) = self.pending.take() else {
            return Vec::new();
        };
        let writes: Vec<_> = pending
            .members
            .iter_mut()
            .filter(|m| {
                self.default_ready
                    && self.targets.get(&m.node) == Some(&pending.desired)
                    && m.previous.as_ref() != Some(&pending.desired)
                    && m.present(streams)
            })
            .map(Member::restore)
            .collect();
        if writes.is_empty() {
            self.finish_cancelled_move(pending, reason.into());
        } else {
            self.result = Some(ApplicationRoute::Restoring {
                application: pending.application,
                reason: reason.into(),
            });
            pending.deadline = Instant::now() + MOVE_TIMEOUT;
            self.rollback = Some(Rollback { movement: pending, reason: reason.into() });
        }
        writes
    }

    fn finish_cancelled_move(&mut self, pending: Pending, reason: String) {
        if pending.automatic
            && (pending.observation != StreamObservation::Complete
                || pending.members.iter().any(|member| {
                    member.overridden || matches!(member.update, TargetUpdate::AwaitingRestore(_))
                }))
            && let Some(saved) = self.remembered.get_mut(&pending.application)
        {
            saved.history = AssignmentHistory::Interrupted(pending.members);
        }
        self.result = Some(ApplicationRoute::Failed { application: pending.application, reason });
    }
}

const APP_ID: &str = "application.id";
const APP_NAME: &str = "application.name";
const BINARY: &str = "application.process.binary";
const PORTAL_ID: &str = "pipewire.access.portal.app_id";
pub(super) const DONT_MOVE: &str = "node.dont-move";

pub(super) fn update_routing_properties(
    entry: Entry<'_, u32, pw::properties::PropertiesBox>,
    initial: Option<&pw::properties::PropertiesBox>,
    details: Option<&pw::spa::utils::dict::DictRef>,
) -> bool {
    let mut changed = matches!(entry, Entry::Vacant(_));
    let properties = entry.or_insert_with(|| initial.cloned().unwrap_or_default());
    if let Some(details) = details {
        for (key, value) in details.iter() {
            if matches!(key, APP_ID | APP_NAME | BINARY | PORTAL_ID | DONT_MOVE)
                && properties.dict().get(key) != Some(value)
            {
                properties.insert(key, value);
                changed = true;
            }
        }
    }
    changed
}

pub(super) fn identity(
    node: &pw::spa::utils::dict::DictRef,
    client: Option<&pw::spa::utils::dict::DictRef>,
) -> Option<(ApplicationId, InputName)> {
    let named = |dict: &pw::spa::utils::dict::DictRef, key: &str| {
        dict.get(key).and_then(|s| InputName::try_new(s).ok())
    };
    let id = named(node, APP_ID)
        .map(ApplicationId::Desktop)
        .or_else(|| named(node, BINARY).map(ApplicationId::Executable))
        .or_else(|| {
            let client = client?;
            named(client, PORTAL_ID)
                .or_else(|| named(client, APP_ID))
                .map(ApplicationId::Desktop)
                .or_else(|| named(client, BINARY).map(ApplicationId::Executable))
        })?;
    let fallback = match id {
        ApplicationId::Desktop(v) | ApplicationId::Executable(v) => v,
    };
    Some((
        id,
        named(node, APP_NAME)
            .or_else(|| client.and_then(|client| named(client, APP_NAME)))
            .unwrap_or(fallback),
    ))
}

use pipewire as pw;

#[cfg(test)]
mod tests {
    use super::*;
    fn stream(node: u32) -> Stream {
        let name = InputName::try_new("Player").expect("valid fixture");
        Stream {
            node,
            serial: u64::from(node),
            identity: ApplicationId::Executable(name),
            name,
            blocked: false,
            ports: vec![node * 2, node * 2 + 1],
            links: Vec::new(),
        }
    }
    fn router() -> Router {
        Router {
            default_ready: true,
            settings_ready: true,
            moving: Some(true),
            ..Router::default()
        }
    }
    fn sinks() -> [(SourceId, u32, u64); 1] {
        [(SourceId::new(3), 42, 100)]
    }
    #[test]
    fn remembered_rules_apply_to_new_incarnations_without_fighting_external_moves() {
        let mut router = router();
        let mut streams = vec![stream(1)];
        let rule = librewave_core::ApplicationAssignment {
            application: streams[0].identity,
            source: SourceId::new(3),
        };
        let now = Instant::now();
        let writes = router.reconcile(&[rule], &streams, &sinks(), now);
        assert_eq!(writes.len(), 1);
        for write in writes {
            router.update_target(write.subject, write.value);
        }
        streams[0].links = vec![(2, 42), (3, 42)];
        router.advance(&streams, &sinks(), now);
        assert!(matches!(router.result, Some(ApplicationRoute::Verified { .. })));
        router.update_target(1, None);
        streams[0].links.clear();
        assert_eq!(router.reconcile(&[rule], &streams, &sinks(), now), [] as [Write; 0]);
        streams.push(stream(2));
        assert_eq!(router.reconcile(&[rule], &streams, &sinks(), now).len(), 2);
        router.cancel(&streams, "test reconnect");
        let mut restarted = super::Router {
            default_ready: true,
            settings_ready: true,
            moving: Some(true),
            ..Default::default()
        };
        assert_eq!(restarted.reconcile(&[rule], &streams, &sinks(), now).len(), 2);
    }

    #[test]
    fn overflow_waits_for_delayed_targets_and_retries_after_restoration() {
        let mut router = router();
        let streams = [stream(1), stream(2)];
        let now = Instant::now();
        let rules = [librewave_core::ApplicationAssignment {
            application: streams[0].identity,
            source: SourceId::new(3),
        }];
        let writes = router.reconcile(&rules, &streams, &sinks(), now);
        router.update_target(1, writes[0].value.clone());
        router.observe_streams(StreamObservation::OverLimit, now);
        assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
        assert!(router.move_in_progress());
        router.update_target(2, writes[1].value.clone());
        let rollback = router.advance(&streams, &sinks(), now);
        assert_eq!(
            rollback,
            [Write { subject: 1, value: None }, Write { subject: 2, value: None }]
        );
        router.update_target(1, None);
        router.advance(&streams, &sinks(), now);
        assert_eq!(router.reconcile(&rules, &streams, &sinks(), now), [] as [Write; 0]);
        router.update_target(2, None);
        router.advance(&streams, &sinks(), now);
        assert_eq!(router.reconcile(&rules, &streams, &sinks(), now), writes);
    }

    #[test]
    fn overflow_preserves_desktop_overrides_before_and_during_restoration() {
        for during_rollback in [false, true] {
            for survivors in
                [vec![stream(1)], vec![stream(1), stream(2)], vec![stream(1), stream(3)]]
            {
                let mut router = router();
                let streams = [stream(1), stream(2)];
                let now = Instant::now();
                let rules = [librewave_core::ApplicationAssignment {
                    application: streams[0].identity,
                    source: SourceId::new(3),
                }];
                let writes = router.reconcile(&rules, &streams, &sinks(), now);
                let desktop = Some(MetadataValue { type_: None, value: "desktop".into() });
                router.update_target(1, writes[0].value.clone());
                router.observe_streams(StreamObservation::OverLimit, now);
                assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
                if !during_rollback {
                    router.update_target(1, desktop.clone());
                }
                router.update_target(2, writes[1].value.clone());
                let rollback = router.advance(&streams, &sinks(), now);
                assert_eq!(rollback.len(), if during_rollback { 2 } else { 1 });
                assert!(rollback.contains(&Write { subject: 2, value: None }));
                if during_rollback {
                    router.update_target(1, desktop.clone());
                    assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
                    router.update_target(1, None);
                    let correction = router.advance(&streams, &sinks(), now);
                    assert_eq!(correction, [Write { subject: 1, value: desktop.clone() }]);
                    router.update_target(1, desktop.clone());
                }
                router.update_target(2, None);
                router.advance(&streams, &sinks(), now);
                assert!(!router.move_in_progress());
                assert_eq!(router.targets.get(&1), desktop.as_ref());
                for _ in 0..2 {
                    assert_eq!(
                        router.reconcile(&rules, &survivors, &sinks(), now),
                        [] as [Write; 0]
                    );
                }
                let relaunched = [stream(4)];
                let writes = router.reconcile(&rules, &relaunched, &sinks(), now);
                assert_eq!(writes.len(), 1);
                assert_eq!(writes[0].subject, 4);
            }
        }
    }

    #[test]
    fn restoration_writes_only_to_the_original_stream_while_its_reply_is_current() {
        for (replaced, superseded, expired) in
            [(true, false, false), (false, true, false), (false, false, true)]
        {
            let mut router = router();
            let mut streams = [stream(1)];
            let now = Instant::now();
            let writes = router
                .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
                .expect("move");
            router.update_target(1, writes[0].value.clone());
            router.observe_streams(StreamObservation::OverLimit, now);
            assert_eq!(
                router.advance(&streams, &sinks(), now),
                [Write { subject: 1, value: None }]
            );
            router.update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
            router.update_target(1, None);
            if replaced {
                streams[0].serial += 100;
            }
            if superseded {
                router.update_target(1, Some(MetadataValue { type_: None, value: "newer".into() }));
            }
            let after = if expired { Instant::now() + MOVE_TIMEOUT } else { now };
            assert_eq!(router.advance(&streams, &sinks(), after), [] as [Write; 0]);
            assert!(!router.move_in_progress());
        }
    }

    #[test]
    fn overflow_retry_respects_changes_to_members_without_a_reply() {
        let mut router = router();
        let streams = [stream(1), stream(2)];
        let rules = [librewave_core::ApplicationAssignment {
            application: streams[0].identity,
            source: SourceId::new(3),
        }];
        let now = Instant::now();
        let writes = router.reconcile(&rules, &streams, &sinks(), now);
        router.update_target(1, writes[0].value.clone());
        router.observe_streams(StreamObservation::OverLimit, now);
        let rollback = router.advance(&streams, &sinks(), now + MOVE_TIMEOUT);
        assert_eq!(rollback, [Write { subject: 1, value: None }]);
        let desktop = Some(MetadataValue { type_: None, value: "desktop".into() });
        router.update_target(2, desktop.clone());
        router.update_target(1, None);
        let after = now + MOVE_TIMEOUT + Duration::from_millis(1);
        router.advance(&streams, &sinks(), after);
        assert!(!router.move_in_progress());
        assert_eq!(router.targets.get(&2), desktop.as_ref());
        assert_eq!(router.reconcile(&rules, &streams, &sinks(), after), [] as [Write; 0]);
    }

    #[test]
    fn overflow_retry_checks_for_desktop_changes_after_restoration() {
        for acknowledged in [false, true] {
            let mut router = router();
            let streams = [stream(1)];
            let rules = [librewave_core::ApplicationAssignment {
                application: streams[0].identity,
                source: SourceId::new(3),
            }];
            let now = Instant::now();
            let writes = router.reconcile(&rules, &streams, &sinks(), now);
            router.observe_streams(StreamObservation::OverLimit, now);
            if acknowledged {
                router.update_target(1, writes[0].value.clone());
                assert_eq!(
                    router.advance(&streams, &sinks(), now),
                    [Write { subject: 1, value: None }]
                );
                router.update_target(1, None);
            }
            let later = now + MOVE_TIMEOUT;
            router.advance(&streams, &sinks(), later);
            assert!(!router.move_in_progress());
            router.update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
            assert_eq!(router.reconcile(&rules, &streams, &sinks(), later), [] as [Write; 0]);
        }
    }

    #[test]
    fn overflow_retry_respects_a_desktop_choice_on_a_surviving_member() {
        let mut router = router();
        let streams = [stream(1), stream(2)];
        let rules = [librewave_core::ApplicationAssignment {
            application: streams[0].identity,
            source: SourceId::new(3),
        }];
        let now = Instant::now();
        let writes = router.reconcile(&rules, &streams, &sinks(), now);
        router.observe_streams(StreamObservation::OverLimit, now);
        for write in writes {
            router.update_target(write.subject, write.value);
        }
        for write in router.advance(&streams, &sinks(), now) {
            router.update_target(write.subject, write.value);
        }
        router.advance(&streams, &sinks(), now);
        router.update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
        for _ in 0..2 {
            assert_eq!(router.reconcile(&rules, &streams[..1], &sinks(), now), [] as [Write; 0]);
        }
        let replacement = [stream(3)];
        assert_eq!(router.reconcile(&rules, &replacement, &sinks(), now).len(), 1);
    }

    #[test]
    fn clearing_a_target_before_the_move_reply_restores_the_desktop_choice() {
        let mut router = router();
        let streams = [stream(1)];
        let now = Instant::now();
        router.update_target(1, Some(MetadataValue { type_: None, value: "old".into() }));
        let writes = router
            .begin(router.revision, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("move");
        router.update_target(1, None);
        assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
        router.update_target(1, writes[0].value.clone());
        assert_eq!(router.advance(&streams, &sinks(), now), [Write { subject: 1, value: None }]);
        router.update_target(1, None);
        router.advance(&streams, &sinks(), now);
        assert!(!router.move_in_progress());
        assert!(!router.targets.contains_key(&1));
    }

    #[test]
    fn a_stream_reclassified_as_another_app_does_not_block_its_former_group() {
        let mut router = router();
        let mut streams = [stream(1), stream(2)];
        let rules = [librewave_core::ApplicationAssignment {
            application: streams[0].identity,
            source: SourceId::new(3),
        }];
        let now = Instant::now();
        for write in router.reconcile(&rules, &streams, &sinks(), now) {
            router.update_target(write.subject, write.value);
        }
        let desktop = Some(MetadataValue { type_: None, value: "desktop".into() });
        router.update_target(1, desktop.clone());
        let rollback = router.advance(&streams, &sinks(), now);
        assert_eq!(rollback, [Write { subject: 2, value: None }]);
        router.update_target(2, None);
        router.advance(&streams, &sinks(), now);
        assert_eq!(router.reconcile(&rules, &streams, &sinks(), now), [] as [Write; 0]);

        streams[0].identity =
            ApplicationId::Desktop(InputName::try_new("org.test.Other").expect("app"));
        assert_eq!(
            router.reconcile(&rules, &streams, &sinks(), now),
            [Write {
                subject: 2,
                value: Some(MetadataValue { type_: Some("Spa:Id".into()), value: "100".into() })
            }]
        );
        assert_eq!(router.targets.get(&1), desktop.as_ref());
    }

    #[test]
    fn a_group_change_during_an_assignment_preserves_a_desktop_override() {
        for during_rollback in [false, true] {
            let mut router = router();
            let streams = [stream(1), stream(2)];
            let now = Instant::now();
            let rules = [librewave_core::ApplicationAssignment {
                application: streams[0].identity,
                source: SourceId::new(3),
            }];
            let writes = router.reconcile(&rules, &streams[..1], &sinks(), now);
            router.update_target(1, writes[0].value.clone());
            if during_rollback {
                assert_eq!(
                    router.advance(&streams, &sinks(), now),
                    [Write { subject: 1, value: None }]
                );
                router.update_target(1, None);
            }
            router.update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
            assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
            assert!(!router.move_in_progress());
            assert_eq!(router.reconcile(&rules, &streams, &sinks(), now), [] as [Write; 0]);
            assert_eq!(router.reconcile(&rules, &streams[1..], &sinks(), now).len(), 1);
        }
    }

    #[test]
    fn unconfirmed_restoration_protects_survivors_until_the_app_relaunches() {
        for survivor in 0..2 {
            let mut router = router();
            let streams = [stream(1), stream(2), stream(3)];
            let rules = [librewave_core::ApplicationAssignment {
                application: streams[0].identity,
                source: SourceId::new(3),
            }];
            let now = Instant::now();
            for write in router.reconcile(&rules, &streams, &sinks(), now) {
                router.update_target(write.subject, write.value);
            }
            router.observe_streams(StreamObservation::OverLimit, now);
            assert_eq!(router.advance(&streams, &sinks(), now).len(), 3);
            router.update_target(1, None);
            router.update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
            let later = Instant::now() + MOVE_TIMEOUT;
            router.advance(&streams[..2], &sinks(), later);
            assert!(!router.move_in_progress());
            for group in [&streams[..2], &streams[survivor..=survivor]] {
                assert_eq!(router.reconcile(&rules, group, &sinks(), later), [] as [Write; 0]);
            }
            let writes = router.reconcile(&rules, &[stream(4)], &sinks(), later);
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].subject, 4);
        }
    }

    #[test]
    fn already_targeted_members_need_links_but_no_move_reply() {
        for desktop_edit in [true, false] {
            let mut router = router();
            let mut streams = [stream(1), stream(2)];
            let now = Instant::now();
            let desired = Some(MetadataValue { type_: Some("Spa:Id".into()), value: "100".into() });
            router.update_target(1, desired.clone());
            let rules = [librewave_core::ApplicationAssignment {
                application: streams[0].identity,
                source: SourceId::new(3),
            }];
            let writes = router.reconcile(&rules, &streams, &sinks(), now);
            router.update_target(2, desired.clone());
            streams[1].links = vec![(4, 42), (5, 42)];
            assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
            assert!(router.move_in_progress());
            if desktop_edit {
                router
                    .update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
                router.update_target(1, desired.clone());
                assert_eq!(
                    router.advance(&streams, &sinks(), now),
                    [Write { subject: 2, value: None }]
                );
                router.update_target(2, None);
                router.advance(&streams, &sinks(), now);
                assert!(matches!(router.result, Some(ApplicationRoute::Failed { .. })));
                assert_eq!(router.targets.get(&1), desired.as_ref());
            } else {
                streams[0].links = vec![(2, 42), (3, 42)];
                router.advance(&streams, &sinks(), now);
                assert!(matches!(router.result, Some(ApplicationRoute::Verified { .. })));
            }
            assert_eq!(writes, [Write { subject: 2, value: desired }]);
        }
    }

    #[test]
    fn an_observed_policy_failure_survives_a_late_reply_and_matching_links() {
        let mut router = router();
        let mut streams = [stream(1)];
        let now = Instant::now();
        let writes = router
            .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("move");
        router.moving = Some(false);
        assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
        router.moving = Some(true);
        router.update_target(1, writes[0].value.clone());
        streams[0].links = vec![(2, 42), (3, 42)];
        assert_eq!(router.advance(&streams, &sinks(), now), [Write { subject: 1, value: None }]);
        router.update_target(1, None);
        router.advance(&streams, &sinks(), now);
        assert!(
            matches!(router.result, Some(ApplicationRoute::Failed { ref reason, .. }) if reason.contains("policy"))
        );
    }

    #[test]
    fn desktop_return_to_the_requested_target_is_not_another_move_reply() {
        let mut router = router();
        let streams = [stream(1)];
        let now = Instant::now();
        let writes = router
            .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("move");
        router.update_target(1, writes[0].value.clone());
        router.update_target(1, Some(MetadataValue { type_: None, value: "desktop".into() }));
        router.update_target(1, writes[0].value.clone());
        assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
        assert!(matches!(router.result, Some(ApplicationRoute::Failed { .. })));
        assert_eq!(router.targets.get(&1), writes[0].value.as_ref());
    }

    #[test]
    fn overflow_without_an_acknowledgement_releases_the_move_at_its_deadline() {
        let mut router = router();
        let streams = [stream(1)];
        let now = Instant::now();
        router
            .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("move");
        router.observe_streams(StreamObservation::OverLimit, now);
        assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
        assert!(router.move_in_progress());
        assert_eq!(router.advance(&streams, &sinks(), now + MOVE_TIMEOUT), [] as [Write; 0]);
        assert!(!router.move_in_progress());
        assert!(matches!(router.result, Some(ApplicationRoute::Failed { .. })));
    }

    #[test]
    fn a_new_stream_during_movement_does_not_strand_a_late_target_reply() {
        let mut router = router();
        let streams = [stream(1), stream(2), stream(3)];
        let now = Instant::now();
        let writes = router
            .begin(0, streams[0].identity, SourceId::new(3), &streams[..2], &sinks(), now)
            .expect("move");
        router.update_target(1, writes[0].value.clone());
        assert_eq!(router.advance(&streams, &sinks(), now), [] as [Write; 0]);
        router.update_target(2, writes[1].value.clone());
        assert_eq!(
            router.advance(&streams, &sinks(), now),
            [Write { subject: 1, value: None }, Write { subject: 2, value: None }]
        );
    }

    #[test]
    fn grouped_move_requires_metadata_ack_and_every_audio_link() {
        let mut r = router();
        let mut streams = vec![stream(1), stream(2)];
        let now = Instant::now();
        assert_eq!(Router::project(&streams, &sinks())[0].streams, 2);
        let writes = r
            .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("valid fixture");
        assert_eq!(writes.len(), 2);
        assert!(writes.iter().all(|w| w.value
            == Some(MetadataValue { type_: Some("Spa:Id".into()), value: "100".into() })));
        for w in writes {
            r.update_target(w.subject, w.value.clone());
            r.update_target(w.subject, w.value);
        }
        streams[0].links = vec![(2, 42), (3, 42)];
        streams[1].links = vec![(4, 42)];
        assert_eq!(r.advance(&streams, &sinks(), now), [] as [Write; 0]);
        assert!(matches!(r.result, Some(ApplicationRoute::Pending { .. })));
        streams[1].links.push((5, 42));
        r.advance(&streams, &sinks(), now);
        assert!(matches!(r.result, Some(ApplicationRoute::Verified { .. })));
        assert_eq!(Router::project(&streams, &sinks())[0].source, Some(SourceId::new(3)));
    }
    #[test]
    fn preflight_refuses_stale_disabled_protected_and_missing_targets_without_writes() {
        let mut r = router();
        let mut s = vec![stream(1)];
        let now = Instant::now();
        assert!(r.begin(1, s[0].identity, SourceId::new(3), &s, &sinks(), now).is_err());
        r.moving = Some(false);
        assert!(r.begin(0, s[0].identity, SourceId::new(3), &s, &sinks(), now).is_err());
        r.moving = Some(true);
        s[0].blocked = true;
        assert!(r.begin(0, s[0].identity, SourceId::new(3), &s, &sinks(), now).is_err());
        s[0].blocked = false;
        assert!(r.begin(0, s[0].identity, SourceId::new(1), &s, &sinks(), now).is_err());
        assert!(r.pending.is_none());
        assert!(r.targets.is_empty());
    }
    #[test]
    fn timeout_restores_exact_owned_values_but_preserves_desktop_override_and_reused_ids() {
        let mut r = router();
        let mut s = vec![stream(1), stream(2), stream(3)];
        let now = Instant::now();
        let old = MetadataValue { type_: Some("custom".into()), value: "old".into() };
        r.targets.insert(1, old.clone());
        let writes =
            r.begin(0, s[0].identity, SourceId::new(3), &s, &sinks(), now).expect("valid fixture");
        for w in writes {
            r.targets.insert(w.subject, w.value.expect("valid fixture"));
        }
        r.targets.insert(2, MetadataValue { type_: None, value: "desktop".into() });
        s[2].serial += 1;
        let rollback = r.advance(&s, &sinks(), now + MOVE_TIMEOUT);
        assert_eq!(rollback, vec![Write { subject: 1, value: Some(old) }]);
        assert!(matches!(r.result, Some(ApplicationRoute::Restoring { .. })));
    }
    #[test]
    fn restart_and_new_stream_cancel_without_replaying_assignments() {
        let mut r = router();
        let mut s = vec![stream(1)];
        let now = Instant::now();
        let w =
            r.begin(0, s[0].identity, SourceId::new(3), &s, &sinks(), now).expect("valid fixture");
        r.targets.insert(1, w[0].value.clone().expect("valid fixture"));
        s.push(stream(2));
        assert_eq!(r.advance(&s, &sinks(), now), vec![Write { subject: 1, value: None }]);
        assert!(r.pending.is_none());
        r.default_ready = false;
        r.targets.clear();
        assert_eq!(r.movement(), ApplicationMovement::Unavailable);
    }

    #[test]
    fn desktop_clear_after_acknowledgement_cancels_without_overwriting_it() {
        let mut r = router();
        let streams = vec![stream(1)];
        let now = Instant::now();
        let writes = r
            .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("move");
        r.update_target(1, writes[0].value.clone());
        r.update_target(1, None);
        assert_eq!(r.advance(&streams, &sinks(), now), [] as [Write; 0]);
        assert!(
            matches!(r.result,Some(ApplicationRoute::Failed { ref reason, .. }) if reason.contains("desktop"))
        );
        assert!(!r.targets.contains_key(&1));
    }

    #[test]
    fn stable_identity_prefers_desktop_id_and_never_uses_process_ids_or_titles() {
        let properties = pipewire::properties::properties! {
            "application.id" => "org.test.Player", "application.name" => "Player",
            "application.process.binary" => "player", "application.process.id" => "1234",
            "media.name" => "A changing tab title"
        };
        let (id, name) = identity(properties.as_ref(), None).expect("stable identity");
        assert_eq!(id, ApplicationId::Desktop(InputName::try_new("org.test.Player").expect("id")));
        assert_eq!(name.as_str(), "Player");
        let properties = pipewire::properties::properties! { "application.process.id" => "1234", "media.name" => "A changing tab title" };
        assert!(identity(properties.as_ref(), None).is_none());
    }

    #[test]
    fn sandboxed_streams_take_the_portal_app_id_from_their_client() {
        let node = pipewire::properties::properties! {
            "application.name" => "Spotify", "media.name" => "Spotify", "client.id" => "130"
        };
        let client = pipewire::properties::properties! {
            "application.name" => "Spotify", "application.process.binary" => "spotify",
            "application.process.id" => "4", "pipewire.access" => "flatpak",
            "pipewire.access.portal.app_id" => "com.spotify.Client"
        };
        assert!(identity(node.as_ref(), None).is_none());
        let (id, name) = identity(node.as_ref(), Some(client.as_ref())).expect("client identity");
        assert_eq!(
            id,
            ApplicationId::Desktop(InputName::try_new("com.spotify.Client").expect("id"))
        );
        assert_eq!(name.as_str(), "Spotify");
    }

    #[test]
    fn stream_node_identity_wins_so_remembered_rules_keep_matching() {
        let node = pipewire::properties::properties! { "application.process.binary" => "player" };
        let client = pipewire::properties::properties! {
            "application.id" => "org.test.Player", "application.name" => "Test Player"
        };
        let (id, name) = identity(node.as_ref(), Some(client.as_ref())).expect("node identity");
        assert_eq!(id, ApplicationId::Executable(InputName::try_new("player").expect("id")));
        assert_eq!(name.as_str(), "Test Player");
        let unsandboxed = pipewire::properties::properties! {
            "application.process.binary" => "player", "application.process.id" => "99"
        };
        let node = pipewire::properties::properties! { "media.name" => "Track" };
        let (id, _) = identity(node.as_ref(), Some(unsandboxed.as_ref())).expect("binary");
        assert_eq!(id, ApplicationId::Executable(InputName::try_new("player").expect("id")));
    }

    #[test]
    fn rollback_is_pending_until_previous_metadata_is_acknowledged() {
        let mut r = router();
        let streams = vec![stream(1)];
        let now = Instant::now();
        let writes = r
            .begin(0, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
            .expect("begin");
        r.update_target(1, writes[0].value.clone());
        let rollback = r.advance(&streams, &sinks(), now + MOVE_TIMEOUT);
        assert_eq!(rollback, vec![Write { subject: 1, value: None }]);
        assert!(matches!(r.result, Some(ApplicationRoute::Restoring { .. })));
        assert!(
            r.begin(r.revision, streams[0].identity, SourceId::new(3), &streams, &sinks(), now)
                .is_err()
        );
        r.update_target(1, None);
        r.advance(&streams, &sinks(), now);
        assert!(
            matches!(r.result,Some(ApplicationRoute::Failed { ref reason, .. }) if reason.contains("acknowledged"))
        );
        assert!(r.rollback.is_none());
    }
}

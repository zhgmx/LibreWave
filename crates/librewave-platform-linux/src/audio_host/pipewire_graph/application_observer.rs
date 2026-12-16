use super::applications::{MetadataValue, Stream, StreamObservation, Write};
use super::{
    ActiveGraph, EndpointPlan, GraphProcessor, Instant, ObjectType, ObservedNode, Rc,
    RegistryState, Router, applications, pw,
};
use librewave_core::{
    ApplicationGeneration, ApplicationId, ApplicationSnapshot, EndpointId, SourceId,
};

pub(super) struct MetadataBinding {
    id: u32,
    _sync_listener: pw::core::Listener,
    _listener: pw::metadata::MetadataListener,
    metadata: pw::metadata::Metadata,
}

impl<P: GraphProcessor> ActiveGraph<P> {
    pub(in crate::audio_host) fn assignments_changed(
        &mut self,
        rules: &[librewave_core::ApplicationAssignment],
    ) {
        self.inner.registry_state.borrow_mut().router.retain_assignments(rules);
        self.checked_assignments_at = None;
    }

    pub(in crate::audio_host) fn reconcile_assignments(
        &mut self,
        rules: &[librewave_core::ApplicationAssignment],
    ) {
        let writes = {
            let mut state = self.inner.registry_state.borrow_mut();
            if rules.is_empty() || self.checked_assignments_at == Some(state.router.revision) {
                return;
            }
            self.checked_assignments_at = Some(state.router.revision);
            if state.stream_observation().check().is_err() {
                return;
            }
            let (streams, _, sinks) = state.application_view(&self.inner.endpoints);
            state.router.reconcile(rules, &streams, &sinks, Instant::now())
        };
        self.write_targets(writes);
    }

    pub(super) fn observe_applications(&mut self) {
        let removed = {
            let mut state = self.inner.registry_state.borrow_mut();
            if !std::mem::take(&mut state.bindings_dirty) {
                return;
            }
            std::mem::take(&mut state.removed_bindings)
        };
        for id in removed {
            self.application_nodes.remove(&id);
            self.application_clients.remove(&id);
            self.default_metadata.take_if(|binding| binding.id == id);
            self.settings_metadata.take_if(|binding| binding.id == id);
        }
        let objects: Vec<_> = self
            .inner
            .registry_state
            .borrow()
            .stream_nodes()
            .map(|(id, _)| id)
            .filter(|id| !self.application_nodes.contains_key(id))
            .take(applications::MAX_STREAMS.saturating_sub(self.application_nodes.len()))
            .collect();
        for id in objects {
            let node = {
                let state = self.inner.registry_state.borrow();
                self.inner.registry.bind::<pw::node::Node, _>(&state.objects[&id])
            };
            let Ok(node) = node else {
                self.inner.registry_state.borrow_mut().bindings_dirty = true;
                continue;
            };
            let observed = Rc::clone(&self.inner.registry_state);
            let listener = node
                .add_listener_local()
                .info(move |info| {
                    if !info.change_mask().contains(pw::node::NodeChangeMask::PROPS) {
                        return;
                    }
                    observed.borrow_mut().observe_node_properties(id, info.props());
                })
                .register();
            self.application_nodes.insert(id, (listener, node));
        }
        self.observe_stream_clients();
        self.refresh_metadata(false);
        self.refresh_metadata(true);
    }

    fn observe_stream_clients(&mut self) {
        let clients: Vec<u32> = {
            let state = self.inner.registry_state.borrow();
            let mut clients: Vec<u32> = self
                .application_nodes
                .keys()
                .filter_map(|id| state.nodes.get(id)?.client)
                .filter(|client| {
                    state.objects.get(client).is_some_and(|o| o.type_ == ObjectType::Client)
                })
                .collect();
            clients.sort_unstable();
            clients.dedup();
            clients
        };
        self.application_clients.retain(|id, _| {
            if clients.binary_search(id).is_ok() {
                return true;
            }
            self.inner.registry_state.borrow_mut().client_properties.remove(id);
            false
        });
        for id in clients {
            if self.application_clients.contains_key(&id) {
                continue;
            }
            let client = {
                let state = self.inner.registry_state.borrow();
                self.inner.registry.bind::<pw::client::Client, _>(&state.objects[&id])
            };
            let Ok(client) = client else {
                self.inner.registry_state.borrow_mut().bindings_dirty = true;
                continue;
            };
            let observed = Rc::clone(&self.inner.registry_state);
            let listener = client
                .add_listener_local()
                .info(move |info| {
                    let mut state = observed.borrow_mut();
                    if applications::update_routing_properties(
                        state.client_properties.entry(id),
                        None,
                        info.props(),
                    ) {
                        state.router.changed();
                    }
                })
                .register();
            self.application_clients.insert(id, (listener, client));
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "keeps listener and readiness lifetimes in one binding transaction"
    )]
    fn refresh_metadata(&mut self, settings: bool) {
        let name = if settings { "sm-settings" } else { "default" };
        let objects: Vec<_> = self
            .inner
            .registry_state
            .borrow()
            .objects
            .values()
            .filter(|o| {
                o.type_ == ObjectType::Metadata
                    && o.props.as_ref().is_some_and(|p| p.get("metadata.name") == Some(name))
            })
            .map(|o| o.id)
            .collect();
        let slot = if settings { &mut self.settings_metadata } else { &mut self.default_metadata };
        if let [object] = objects.as_slice()
            && slot.as_ref().is_some_and(|b| b.id == *object)
        {
            return;
        }
        slot.take();
        {
            let mut state = self.inner.registry_state.borrow_mut();
            if settings {
                state.router.settings_ready = false;
                state.router.moving = None;
            } else {
                state.router.default_ready = false;
                state.router.targets.clear();
            }
            state.router.changed();
        }
        let [object] = objects.as_slice() else {
            return;
        };
        let metadata = {
            let state = self.inner.registry_state.borrow();
            self.inner.registry.bind::<pw::metadata::Metadata, _>(&state.objects[object])
        };
        let Ok(metadata) = metadata else {
            self.inner.registry_state.borrow_mut().bindings_dirty = true;
            return;
        };
        let observed = Rc::clone(&self.inner.registry_state);
        let listener = metadata
            .add_listener_local()
            .property(move |subject, key, type_, value| {
                let mut state = observed.borrow_mut();
                if settings {
                    if subject == 0
                        && (key.is_none() || key == Some("linking.allow-moving-streams"))
                    {
                        state.router.moving = match value {
                            Some("true") => Some(true),
                            Some("false") => Some(false),
                            _ => None,
                        };
                        state.router.changed();
                    }
                } else if key.is_none() || key == Some("target.object") {
                    let next = key.and(value).map(|value| MetadataValue {
                        type_: type_.map(str::to_owned),
                        value: value.to_owned(),
                    });
                    state.router.update_target(subject, next);
                }
                0
            })
            .register();
        let Ok(sequence) = self.inner.core.sync(0) else {
            self.inner.registry_state.borrow_mut().bindings_dirty = true;
            return;
        };
        let observed = Rc::clone(&self.inner.registry_state);
        let sync_listener = self
            .inner
            .core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == sequence {
                    let mut state = observed.borrow_mut();
                    if settings {
                        state.router.settings_ready = true;
                    } else {
                        state.router.default_ready = true;
                    }
                    state.router.changed();
                }
            })
            .register();
        *slot = Some(MetadataBinding {
            id: *object,
            _sync_listener: sync_listener,
            _listener: listener,
            metadata,
        });
    }

    pub(super) fn write_targets(&self, writes: Vec<Write>) {
        if let Some(binding) = &self.default_metadata {
            for write in writes {
                binding.metadata.set_property(
                    write.subject,
                    "target.object",
                    write.value.as_ref().and_then(|v| v.type_.as_deref()),
                    write.value.as_ref().map(|v| v.value.as_str()),
                );
            }
        }
    }

    pub(in crate::audio_host) fn applications(&self) -> ApplicationSnapshot {
        let state = self.inner.registry_state.borrow();
        let (streams, unidentified_streams, sinks) = state.application_view(&self.inner.endpoints);
        ApplicationSnapshot::Ready {
            generation: ApplicationGeneration {
                daemon: [0; 16],
                epoch: 0,
                revision: state.router.revision,
            },
            applications: Router::project(&streams, &sinks),
            unidentified_streams,
            movement: state.router.movement(),
            route: state.router.result.clone(),
        }
    }

    pub(in crate::audio_host) fn route_application(
        &mut self,
        revision: u64,
        application: ApplicationId,
        source: SourceId,
    ) -> Result<(), String> {
        let writes = {
            let mut state = self.inner.registry_state.borrow_mut();
            state.stream_observation().check()?;
            let (streams, _, sinks) = state.application_view(&self.inner.endpoints);
            state.router.begin(revision, application, source, &streams, &sinks, Instant::now())?
        };
        self.write_targets(writes);
        Ok(())
    }
}

impl RegistryState {
    pub(super) fn advance_application_move(
        &mut self,
        endpoints: &[EndpointPlan],
        now: Instant,
    ) -> Vec<Write> {
        if !self.router.move_due(now) {
            return Vec::new();
        }
        self.router.observe_streams(self.stream_observation(), now);
        let (streams, _, sinks) = self.application_view(endpoints);
        self.router.advance(&streams, &sinks, now)
    }

    fn observe_node_properties(
        &mut self,
        id: u32,
        details: Option<&pw::spa::utils::dict::DictRef>,
    ) {
        let Some(node) = self.objects.get(&id) else { return };
        if applications::update_routing_properties(
            self.node_properties.entry(id),
            node.props.as_ref(),
            details,
        ) {
            self.router.changed();
        }
    }

    pub(super) fn application_object_changed(&mut self, id: u32, kind: &ObjectType) {
        if *kind != ObjectType::Client
            || self.stream_nodes().any(|(_, node)| node.client == Some(id))
        {
            self.router.changed();
        }
        if matches!(kind, ObjectType::Node | ObjectType::Client | ObjectType::Metadata) {
            self.bindings_dirty = true;
        }
    }

    fn stream_nodes(&self) -> impl Iterator<Item = (u32, &ObservedNode)> + Clone {
        self.nodes
            .iter()
            .filter(|(_, node)| node.media_class.as_deref() == Some("Stream/Output/Audio"))
            .map(|(&id, node)| (id, node))
    }

    fn stream_observation(&self) -> StreamObservation {
        let mut streams = self.stream_nodes();
        if streams.clone().nth(applications::MAX_STREAMS).is_some() {
            return StreamObservation::OverLimit;
        }
        if streams.any(|(id, node)| {
            !self.node_properties.contains_key(&id)
                || node.client.is_some_and(|id| {
                    self.objects.get(&id).is_some_and(|o| o.type_ == ObjectType::Client)
                        && !self.client_properties.contains_key(&id)
                })
        }) {
            return StreamObservation::AwaitingDetails;
        }
        StreamObservation::Complete
    }

    pub(super) fn application_view(
        &self,
        endpoints: &[EndpointPlan],
    ) -> (Vec<Stream>, usize, Vec<(SourceId, u32, u64)>) {
        let mut streams = Vec::new();
        let mut unidentified = 0;
        for (id, node) in self.stream_nodes() {
            let Some(properties) = self.node_properties.get(&id) else {
                unidentified += 1;
                continue;
            };
            let client = node
                .client
                .and_then(|client| self.client_properties.get(&client))
                .map(AsRef::as_ref);
            let Some((identity, name)) = applications::identity(properties.as_ref(), client) else {
                unidentified += 1;
                continue;
            };
            let Some(serial) = node.serial else {
                unidentified += 1;
                continue;
            };
            if streams.len() >= applications::MAX_STREAMS {
                unidentified += 1;
                continue;
            }
            streams.push(Stream {
                node: id,
                serial,
                identity,
                name,
                blocked: !matches!(properties.get(applications::DONT_MOVE), None | Some("false")),
                ports: Vec::new(),
                links: Vec::new(),
            });
        }
        self.populate_stream_links(&mut streams);
        let sinks = endpoints
            .iter()
            .filter_map(|p| {
                let source = match p.endpoint {
                    EndpointId::System => librewave_core::SYSTEM_SOURCE_ID,
                    EndpointId::Input { source } => source,
                    _ => return None,
                };
                let id = *self.node_names.get(&p.node_name)?;
                let serial = self.nodes.get(&id)?.serial?;
                if self
                    .owned_application_sinks
                    .as_ref()
                    .is_some_and(|owned| owned.get(&source) != Some(&(id, serial)))
                {
                    return None;
                }
                Some((source, id, serial))
            })
            .collect();
        (streams, unidentified, sinks)
    }

    fn populate_stream_links(&self, streams: &mut [Stream]) {
        if streams.is_empty() {
            return;
        }
        let mut by_node: std::collections::HashMap<_, _> =
            streams.iter_mut().map(|stream| (stream.node, stream)).collect();
        for port in &self.ports {
            if port.direction == "out"
                && port.format_dsp.as_deref() == Some("32 bit float mono audio")
                && let Some(stream) = by_node.get_mut(&port.node_id)
            {
                stream.ports.push(port.id);
            }
        }
        for link in self.links.values() {
            if let Some(node) = link.output_node
                && let Some(stream) = by_node.get_mut(&node)
                && let Some(port) = link.output_port
                && let Some(target) = link.input_node
            {
                stream.links.push((port, target));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::{permissions::PermissionFlags, properties::properties, registry::GlobalObject};
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    fn observe(
        state: &mut RegistryState,
        id: u32,
        type_: ObjectType,
        props: &pw::properties::PropertiesBox,
    ) {
        state.observe(&GlobalObject {
            id,
            permissions: PermissionFlags::all(),
            type_,
            version: 3,
            props: Some(props.as_ref()),
        });
    }

    fn playing_stream() -> RegistryState {
        let mut state = RegistryState::new(Arc::new(std::array::from_fn(|_| AtomicU64::new(0))));
        state.router.default_ready = true;
        state.router.settings_ready = true;
        state.router.moving = Some(true);
        observe(
            &mut state,
            10,
            ObjectType::Node,
            &properties! {
                "node.name" => "librewave.system", "object.serial" => "100",
            },
        );
        let player = properties! {
            "media.class" => "Stream/Output/Audio", "object.serial" => "41",
            "application.id" => "org.test.Player",
        };
        observe(&mut state, 1, ObjectType::Node, &player);
        state.node_properties.insert(1, player);
        observe(
            &mut state,
            3,
            ObjectType::Port,
            &properties! {
                "node.id" => "1", "port.direction" => "out", "port.name" => "out",
                "format.dsp" => "32 bit float mono audio",
            },
        );
        state
    }

    #[test]
    fn pending_routes_wait_without_allocating_and_still_honor_links_and_timeouts() {
        use librewave_core::{ApplicationRoute, SYSTEM_SOURCE_ID};
        use std::time::Duration;
        let plans = crate::audio_host::endpoint_plans(&[EndpointId::System]).expect("sink");
        for linked in [false, true] {
            let mut state = playing_stream();
            let now = Instant::now();
            let (streams, _, sinks) = state.application_view(&plans);
            let writes = state
                .router
                .begin(
                    state.router.revision,
                    streams[0].identity,
                    SYSTEM_SOURCE_ID,
                    &streams,
                    &sinks,
                    now,
                )
                .expect("move");
            state.router.update_target(1, writes[0].value.clone());
            assert_eq!(state.advance_application_move(&plans, now), [] as [Write; 0]);
            let (waiting, allocations) =
                crate::audio_host::worker::tests::count_allocations(|| {
                    state.advance_application_move(&plans, now + Duration::from_secs(1))
                });
            assert_eq!(waiting, [] as [Write; 0]);
            assert_eq!(allocations, 0);
            assert!(matches!(state.router.result, Some(ApplicationRoute::Pending { .. })));
            if linked {
                observe(
                    &mut state,
                    4,
                    ObjectType::Link,
                    &properties! {
                        "link.output.node" => "1", "link.output.port" => "3", "link.input.node" => "10",
                    },
                );
                let writes =
                    state.advance_application_move(&plans, now + Duration::from_millis(1500));
                assert_eq!(writes, [] as [Write; 0]);
                assert!(matches!(state.router.result, Some(ApplicationRoute::Verified { .. })));
            } else {
                let restore = state.advance_application_move(&plans, now + Duration::from_secs(2));
                assert_eq!(restore, [Write { subject: 1, value: None }]);
                assert!(matches!(state.router.result, Some(ApplicationRoute::Restoring { .. })));
                state.advance_application_move(&plans, now + Duration::from_secs(5));
                assert!(matches!(state.router.result, Some(ApplicationRoute::Failed { .. })));
            }
        }
    }

    #[test]
    fn partial_player_updates_preserve_identity_and_apply_movement_protection() {
        use librewave_core::SYSTEM_SOURCE_ID;
        let plans = crate::audio_host::endpoint_plans(&[EndpointId::System]).expect("sink");
        let mut state = playing_stream();
        let revision = state.router.revision;
        let update = properties! { "application.name" => "Radio", "node.dont-move" => "true" };
        state.observe_node_properties(1, Some(update.as_ref()));
        let (streams, _, sinks) = state.application_view(&plans);
        let player = &Router::project(&streams, &sinks)[0];
        assert_eq!(player.name.as_str(), "Radio");
        assert!(player.move_blocked);

        let allow = properties! { "node.dont-move" => "false" };
        state.observe_node_properties(1, Some(allow.as_ref()));
        let (streams, _, sinks) = state.application_view(&plans);
        let now = Instant::now();
        assert!(
            state
                .router
                .begin(revision, player.id, SYSTEM_SOURCE_ID, &streams, &sinks, now)
                .is_err()
        );
        let current = state.router.revision;
        state
            .router
            .begin(current, player.id, SYSTEM_SOURCE_ID, &streams, &sinks, now)
            .expect("the refreshed player can move after protection is lifted");
    }

    #[test]
    fn losing_a_stream_owner_invalidates_the_selected_group() {
        use librewave_core::SYSTEM_SOURCE_ID;
        let plans = crate::audio_host::endpoint_plans(&[EndpointId::System]).expect("sink");
        let mut state = playing_stream();
        let stream = properties! {
            "media.class" => "Stream/Output/Audio", "client.id" => "5", "object.serial" => "42",
        };
        observe(&mut state, 2, ObjectType::Node, &stream);
        state.node_properties.insert(2, stream);
        let owner = properties! { "application.id" => "org.test.Player" };
        observe(&mut state, 5, ObjectType::Client, &owner);
        state.client_properties.insert(5, owner);
        let revision = state.router.revision;
        let (streams, _, sinks) = state.application_view(&plans);
        let selected = &Router::project(&streams, &sinks)[0];
        assert_eq!(selected.streams, 2);

        state.remove(5);
        let (streams, unknown, sinks) = state.application_view(&plans);
        assert_eq!(unknown, 1);
        let now = Instant::now();
        assert!(
            state
                .router
                .begin(revision, selected.id, SYSTEM_SOURCE_ID, &streams, &sinks, now)
                .is_err()
        );
        let current = state.router.revision;
        state
            .router
            .begin(current, selected.id, SYSTEM_SOURCE_ID, &streams, &sinks, now)
            .expect("the refreshed selection can move the remaining stream");
    }

    #[test]
    fn a_final_link_cannot_verify_a_move_before_the_new_stream_is_identified() {
        use librewave_core::{ApplicationRoute, SYSTEM_SOURCE_ID};
        let plans = crate::audio_host::endpoint_plans(&[EndpointId::System]).expect("sink");
        for (new_app, desktop_override) in [
            (Some("org.test.Player"), false),
            (Some("org.test.Other"), false),
            (None, false),
            (None, true),
        ] {
            let mut state = playing_stream();
            let now = Instant::now();
            let (streams, _, sinks) = state.application_view(&plans);
            let rules = [librewave_core::ApplicationAssignment {
                application: streams[0].identity,
                source: SYSTEM_SOURCE_ID,
            }];
            let writes = state.router.reconcile(&rules, &streams, &sinks, now);
            state.router.update_target(1, writes[0].value.clone());
            observe(
                &mut state,
                4,
                ObjectType::Link,
                &properties! {
                    "link.output.node" => "1", "link.output.port" => "3", "link.input.node" => "10",
                },
            );
            let second = properties! {
                "media.class" => "Stream/Output/Audio", "client.id" => "5", "object.serial" => "42",
            };
            observe(&mut state, 2, ObjectType::Node, &second);
            observe(
                &mut state,
                5,
                ObjectType::Client,
                &properties! { "application.name" => "Player" },
            );
            assert_eq!(state.advance_application_move(&plans, now), [] as [Write; 0]);
            assert!(matches!(state.router.result, Some(ApplicationRoute::Pending { .. })));
            state.node_properties.insert(2, second);
            assert!(state.stream_observation().check().is_err());
            assert_eq!(state.advance_application_move(&plans, now), [] as [Write; 0]);
            assert!(matches!(state.router.result, Some(ApplicationRoute::Pending { .. })));
            let mut after = now;
            if let Some(app) = new_app {
                state.client_properties.insert(5, properties! { "application.id" => app });
                state.stream_observation().check().expect("complete observation");
            } else {
                after += std::time::Duration::from_secs(3);
            }
            let writes = state.advance_application_move(&plans, after);
            if new_app == Some("org.test.Other") {
                assert_eq!(writes, [] as [Write; 0]);
                assert!(matches!(state.router.result, Some(ApplicationRoute::Verified { .. })));
            } else {
                assert_eq!(writes, [Write { subject: 1, value: None }]);
                state.router.update_target(1, None);
                state.advance_application_move(&plans, after);
                assert!(matches!(state.router.result, Some(ApplicationRoute::Failed { .. })));
                if new_app.is_none() {
                    state
                        .client_properties
                        .insert(5, properties! { "application.id" => "org.test.Other" });
                    if desktop_override {
                        state.router.update_target(
                            1,
                            Some(MetadataValue { type_: None, value: "desktop".into() }),
                        );
                    }
                    let (streams, _, sinks) = state.application_view(&plans);
                    let retry = state.router.reconcile(&rules, &streams, &sinks, after);
                    if desktop_override {
                        assert_eq!(retry, [] as [Write; 0]);
                    } else {
                        assert_eq!(retry.len(), 1);
                        assert_eq!(retry[0].subject, 1);
                    }
                }
            }
        }
    }

    #[test]
    fn incomplete_observation_cannot_hide_a_known_movement_failure() {
        use librewave_core::{ApplicationRoute, SYSTEM_SOURCE_ID};
        let plans = crate::audio_host::endpoint_plans(&[EndpointId::System]).expect("sink");
        for (blocked, late_reply) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut state = playing_stream();
            let now = Instant::now();
            let (streams, _, sinks) = state.application_view(&plans);
            let writes = state
                .router
                .begin(
                    state.router.revision,
                    streams[0].identity,
                    SYSTEM_SOURCE_ID,
                    &streams,
                    &sinks,
                    now,
                )
                .expect("move");
            if !late_reply {
                state.router.update_target(1, writes[0].value.clone());
            }
            observe(
                &mut state,
                4,
                ObjectType::Link,
                &properties! {
                    "link.output.node" => "1", "link.output.port" => "3", "link.input.node" => "10",
                },
            );
            let other = properties! {
                "media.class" => "Stream/Output/Audio", "object.serial" => "43",
                "application.id" => "org.test.Other",
            };
            observe(&mut state, 6, ObjectType::Node, &other);
            if blocked {
                state.node_properties.get_mut(&1).expect("player").insert("node.dont-move", "true");
            } else {
                let same_app = properties! {
                    "media.class" => "Stream/Output/Audio", "object.serial" => "42",
                    "application.id" => "org.test.Player",
                };
                observe(&mut state, 2, ObjectType::Node, &same_app);
                state.node_properties.insert(2, same_app);
            }
            let mut restoration = state.advance_application_move(&plans, now);
            if blocked {
                state
                    .node_properties
                    .get_mut(&1)
                    .expect("player")
                    .insert("node.dont-move", "false");
            } else {
                state.remove(2);
            }
            state.node_properties.insert(6, other);
            if late_reply {
                assert_eq!(restoration, [] as [Write; 0]);
                state.router.update_target(1, writes[0].value.clone());
                restoration = state.advance_application_move(&plans, now);
            }
            assert_eq!(restoration, [Write { subject: 1, value: None }]);
            state.router.update_target(1, None);
            state.advance_application_move(&plans, now);
            assert!(matches!(state.router.result, Some(ApplicationRoute::Failed { .. })));
        }
    }

    #[test]
    fn each_playback_channel_stays_live_until_its_last_link_closes() {
        use std::sync::atomic::Ordering;
        let mut state = playing_stream();
        state.set_input_playback_ports(vec![[21, 22]]);
        let channels =
            |state: &RegistryState| state.input_link_words[0].load(Ordering::Acquire) & 0b11;
        for (id, port) in [(11, "21"), (12, "22"), (13, "21")] {
            observe(&mut state, id, ObjectType::Link, &properties! { "link.input.port" => port });
        }
        state.publish_single_channels();
        assert_eq!(channels(&state), 0b11);
        state.remove(11);
        state.publish_single_channels();
        assert_eq!(channels(&state), 0b11);
        state.remove(13);
        assert_eq!(channels(&state), 0b11);
        state.publish_single_channels();
        assert_eq!(channels(&state), 0b10);
        state.remove(12);
        state.publish_single_channels();
        assert_eq!(channels(&state), 0);
    }

    #[test]
    fn stream_groups_keep_their_own_ports_and_link_targets() {
        let count = u32::try_from(applications::MAX_STREAMS).expect("stream bound");
        let mut state = RegistryState::new(Arc::new(std::array::from_fn(|_| AtomicU64::new(0))));
        for node in 1..=count {
            let properties = properties! {
                "media.class" => "Stream/Output/Audio",
                "application.id" => format!("app{node}"),
                "object.serial" => node.to_string(),
            };
            observe(&mut state, node, ObjectType::Node, &properties);
            state.node_properties.insert(node, properties);
            for channel in 0..2 {
                let port = node * 2 + channel + 1000;
                observe(
                    &mut state,
                    port,
                    ObjectType::Port,
                    &properties! {
                        "node.id" => node.to_string(),
                        "port.direction" => "out",
                        "port.name" => format!("output{channel}"),
                        "format.dsp" => "32 bit float mono audio",
                    },
                );
                observe(
                    &mut state,
                    port + 5000,
                    ObjectType::Link,
                    &properties! {
                        "link.output.node" => node.to_string(),
                        "link.output.port" => port.to_string(),
                        "link.input.node" => (500 + node).to_string(),
                        "link.input.port" => (10000 + port).to_string(),
                    },
                );
            }
        }
        state.remove(1002 + 5000);
        let (streams, unknown, _) = state.application_view(&[]);
        assert_eq!(unknown, 0);
        assert_eq!(streams.len(), count as usize);
        for stream in streams {
            let left = stream.node * 2 + 1000;
            assert_eq!(stream.ports, [left, left + 1]);
            assert_eq!(stream.links.len(), if stream.node == 1 { 1 } else { 2 });
            assert!(stream.links.contains(&(left + 1, 500 + stream.node)));
            if stream.node != 1 {
                assert!(stream.links.contains(&(left, 500 + stream.node)));
            }
        }
    }
}

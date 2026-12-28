use super::input_layout::InputLayout;
use super::pipewire_filter_ffi::{
    FILTER_STATE_STREAMING, FilterDiagnostics, FilterHandle, GraphProcessor, InputActivation,
    MAX_SOFTWARE_INPUTS, ProcessFault, SoftwareLayout, publish_input_channels,
};
use super::{EndpointPlan, PipeWireEndpointDirection};
use librewave_core::DELIBERATE_ENDPOINTS;
use pipewire as pw;
use pw::loop_::Timeout;
use pw::types::ObjectType;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

pub(super) const MAX_GRAPH_QUANTUM: u32 = 1_024;
const ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(2);
const LOOP_ITERATION: Duration = Duration::from_millis(10);
const FILTER_NODE_NAME: &str = "librewave.internal.mixer";
mod application_observer;
mod applications;
mod input_adapter;
mod input_edit;
use application_observer::MetadataBinding;
use applications::Router;
use input_adapter::InputAdapter;

#[derive(Clone, Debug)]
struct ObservedPort {
    id: u32,
    node_id: u32,
    direction: String,
    name: String,
    channel: Option<String>,
    format_dsp: Option<String>,
}

struct ObservedNode {
    media_class: Option<String>,
    client: Option<u32>,
    serial: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ObservedLink {
    input_port: Option<u32>,
    input_node: Option<u32>,
    output_port: Option<u32>,
    output_node: Option<u32>,
}

struct RegistryState {
    objects: HashMap<u32, pw::registry::GlobalObject<pw::properties::PropertiesBox>>,
    node_names: HashMap<String, u32>,
    nodes: HashMap<u32, ObservedNode>,
    ports: Vec<ObservedPort>,
    links: HashMap<u32, ObservedLink>,
    pending_single_channels: [Option<[bool; 2]>; MAX_SOFTWARE_INPUTS],
    input_playback_ports: Vec<[u32; 2]>,
    input_link_words: Arc<[AtomicU64; MAX_SOFTWARE_INPUTS]>,
    node_properties: HashMap<u32, pw::properties::PropertiesBox>,
    client_properties: HashMap<u32, pw::properties::PropertiesBox>,
    bindings_dirty: bool,
    removed_bindings: Vec<u32>,
    router: Router,
    owned_application_sinks: Option<HashMap<librewave_core::SourceId, (u32, u64)>>,
}

impl RegistryState {
    fn new(input_link_words: Arc<[AtomicU64; MAX_SOFTWARE_INPUTS]>) -> Self {
        Self {
            objects: HashMap::new(),
            node_names: HashMap::new(),
            nodes: HashMap::new(),
            ports: Vec::new(),
            links: HashMap::new(),
            pending_single_channels: [None; MAX_SOFTWARE_INPUTS],
            input_playback_ports: Vec::new(),
            input_link_words,
            node_properties: HashMap::new(),
            client_properties: HashMap::new(),
            bindings_dirty: true,
            removed_bindings: Vec::new(),
            router: Router::default(),
            owned_application_sinks: None,
        }
    }

    fn set_input_playback_ports(&mut self, ports: Vec<[u32; 2]>) {
        for (index, previous) in self.input_playback_ports.iter().enumerate() {
            if ports.get(index) != Some(previous) {
                publish_input_channels(&self.input_link_words[index], [false; 2]);
            }
        }
        self.input_playback_ports = ports;
        self.pending_single_channels.fill(None);
        for (index, &ports) in self.input_playback_ports.iter().enumerate() {
            publish_input_channels(&self.input_link_words[index], self.connected_channels(ports));
        }
    }

    fn connected_channels(&self, ports: [u32; 2]) -> [bool; 2] {
        ports.map(|port| self.links.values().any(|link| link.input_port == Some(port)))
    }

    fn update_input_link(&mut self, port: Option<u32>) {
        let Some(port) = port else { return };
        let Some(index) = self.input_playback_ports.iter().position(|pair| pair.contains(&port))
        else {
            return;
        };
        let connected = self.connected_channels(self.input_playback_ports[index]);
        if connected[0] == connected[1] {
            self.pending_single_channels[index] = None;
            publish_input_channels(&self.input_link_words[index], connected);
        } else {
            self.pending_single_channels[index] = Some(connected);
        }
    }

    fn publish_single_channels(&mut self) {
        for (word, pending) in self.input_link_words.iter().zip(&mut self.pending_single_channels) {
            if let Some(connected) = pending.take() {
                publish_input_channels(word, connected);
            }
        }
    }
}

impl RegistryState {
    fn observe(&mut self, global: &pw::registry::GlobalObject<&pw::spa::utils::dict::DictRef>) {
        self.application_object_changed(global.id, &global.type_);
        if global.type_ == ObjectType::Node {
            if let Some(properties) = global.props {
                if let Some(name) = properties.get("node.name") {
                    self.node_names.insert(name.to_owned(), global.id);
                }
                self.nodes.insert(
                    global.id,
                    ObservedNode {
                        media_class: properties.get("media.class").map(str::to_owned),
                        client: properties.get("client.id").and_then(|value| value.parse().ok()),
                        serial: properties
                            .get("object.serial")
                            .and_then(|value| value.parse().ok()),
                    },
                );
            }
        } else if global.type_ == ObjectType::Port {
            if let Some(properties) = global.props {
                let node_id = properties.get("node.id").and_then(|id| id.parse().ok());
                let direction = properties.get("port.direction");
                let name = properties.get("port.name");
                if let (Some(node_id), Some(direction), Some(name)) = (node_id, direction, name) {
                    self.ports.push(ObservedPort {
                        id: global.id,
                        node_id,
                        direction: direction.to_owned(),
                        name: name.to_owned(),
                        channel: properties.get(*pw::keys::AUDIO_CHANNEL).map(str::to_owned),
                        format_dsp: properties.get(*pw::keys::FORMAT_DSP).map(str::to_owned),
                    });
                }
            }
        } else if global.type_ == ObjectType::Link
            && let Some(properties) = global.props
        {
            let number = |key| properties.get(key)?.parse::<u32>().ok();
            let link = ObservedLink {
                input_port: number("link.input.port"),
                input_node: number("link.input.node"),
                output_port: number("link.output.port"),
                output_node: number("link.output.node"),
            };
            if let Some(previous) = self.links.insert(global.id, link) {
                self.update_input_link(previous.input_port);
            }
            self.update_input_link(link.input_port);
        }
        self.objects.insert(global.id, global.to_owned());
    }

    fn remove(&mut self, id: u32) {
        let Some(object) = self.objects.remove(&id) else { return };
        self.application_object_changed(id, &object.type_);
        self.node_properties.remove(&id);
        self.client_properties.remove(&id);
        if matches!(object.type_, ObjectType::Node | ObjectType::Client | ObjectType::Metadata) {
            self.removed_bindings.push(id);
            self.router.targets.remove(&id);
        }
        if let Some(link) = self.links.remove(&id) {
            self.update_input_link(link.input_port);
        }
        self.node_names.retain(|_, node_id| *node_id != id);
        self.nodes.remove(&id);
        self.ports.retain(|port| port.id != id && port.node_id != id);
    }

    fn node_class(&self, id: u32) -> Option<&str> {
        self.nodes.get(&id)?.media_class.as_deref()
    }

    fn node_id(&self, name: &str) -> Result<u32, GraphError> {
        self.node_names.get(name).copied().ok_or_else(|| GraphError::MissingNode(name.to_owned()))
    }

    fn port_id(&self, node_id: u32, direction: &str, name: &str) -> Result<u32, GraphError> {
        self.ports
            .iter()
            .find(|port| {
                port.node_id == node_id && port.direction == direction && port.name == name
            })
            .map(|port| port.id)
            .ok_or_else(|| GraphError::MissingPort {
                node_id,
                direction: direction.to_owned(),
                name: name.to_owned(),
            })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum GraphError {
    InvalidEndpointContract,
    PipeWire(String),
    RoundtripTimeout,
    PortConfigurationTimeout,
    MissingNode(String),
    MissingPort { node_id: u32, direction: String, name: String },
    DriverMismatch { node: String, expected: u32, actual: Option<u32> },
    EndpointCount(usize),
    InvalidFilterPort(String),
    CallbackDidNotQuiesce,
    AttemptFault(ProcessFault),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEndpointContract => {
                formatter.write_str("invalid PipeWire endpoint contract")
            }
            Self::PipeWire(error) => formatter.write_str(error),
            Self::RoundtripTimeout => formatter.write_str("PipeWire roundtrip timed out"),
            Self::PortConfigurationTimeout => {
                formatter.write_str("WirePlumber adapter ports did not become stable")
            }
            Self::MissingNode(name) => write!(formatter, "PipeWire node {name} did not appear"),
            Self::MissingPort { node_id, direction, name } => {
                write!(formatter, "PipeWire node {node_id} has no {direction} port named {name}")
            }
            Self::DriverMismatch { node, expected, actual } => {
                write!(formatter, "PipeWire node {node} has driver {actual:?}, expected {expected}")
            }
            Self::EndpointCount(count) => {
                write!(formatter, "PipeWire exposed {count} LibreWave audio endpoints, expected 4")
            }
            Self::InvalidFilterPort(name) => {
                write!(formatter, "PipeWire filter port {name} has an invalid DSP contract")
            }
            Self::CallbackDidNotQuiesce => {
                formatter.write_str("PipeWire filter callback did not quiesce")
            }
            Self::AttemptFault(fault) => {
                write!(formatter, "PipeWire graph attempt faulted: {fault:?}")
            }
        }
    }
}

impl std::error::Error for GraphError {}

#[derive(Default)]
struct TeardownState {
    terminal: Option<Result<(), GraphError>>,
}

impl TeardownState {
    fn terminal(&self) -> Option<Result<(), GraphError>> {
        self.terminal.clone()
    }

    fn finish(&mut self, result: Result<(), GraphError>) -> Result<(), GraphError> {
        if let Some(terminal) = self.terminal() {
            return terminal;
        }
        self.terminal = Some(result.clone());
        result
    }
}

pub(super) struct InactiveGraph<P: GraphProcessor> {
    session_quantum: Option<SessionQuantum>,
    _core_listener: pw::core::Listener,
    main_loop: pw::main_loop::MainLoopRc,
    core: pw::core::CoreRc,
    peer_disconnected: Rc<Cell<bool>>,
    registry: pw::registry::RegistryRc,
    registry_listener: Option<pw::registry::Listener>,
    registry_state: Rc<RefCell<RegistryState>>,
    filter: FilterHandle<P>,
    system: Option<pw::node::Node>,
    microphone: Option<pw::node::Node>,
    monitor: Option<pw::node::Node>,
    stream: Option<pw::node::Node>,
    links: Vec<pw::link::Link>,
    teardown: TeardownState,
    endpoints: Vec<EndpointPlan>,
    additional_nodes: HashMap<librewave_core::SourceId, InputAdapter>,
    additional_links: HashMap<librewave_core::SourceId, Vec<pw::link::Link>>,
    input_layout: Option<InputLayout>,
    port_mode: AdapterPortMode,
    activation: Arc<InputActivation>,
    quantum: NonZeroU32,
    _context: pw::context::ContextRc,
}

pub(super) struct ActiveGraph<P: GraphProcessor> {
    application_nodes: HashMap<u32, (pw::node::NodeListener, pw::node::Node)>,
    application_clients: HashMap<u32, (pw::client::ClientListener, pw::client::Client)>,
    checked_assignments_at: Option<u64>,
    default_metadata: Option<MetadataBinding>,
    settings_metadata: Option<MetadataBinding>,
    inner: InactiveGraph<P>,
    prepared_inputs: Option<input_edit::PreparedInputs>,
    #[cfg(test)]
    fail_input_preparation: bool,
}

#[derive(Clone, Copy)]
pub(super) enum AdapterPortMode {
    SelfConfigured,
    WirePlumber,
}

impl<P: GraphProcessor> InactiveGraph<P> {
    #[allow(clippy::too_many_lines)]
    pub(super) fn construct(
        remote_name: &str,
        endpoints: &[EndpointPlan],
        quantum: NonZeroU32,
        port_mode: AdapterPortMode,
        processor: P,
    ) -> Result<Self, GraphError> {
        Self::construct_with_layout(remote_name, endpoints, quantum, port_mode, processor, None)
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn construct_with_layout(
        remote_name: &str,
        endpoints: &[EndpointPlan],
        requested_quantum: NonZeroU32,
        port_mode: AdapterPortMode,
        processor: P,
        input_layout: Option<InputLayout>,
    ) -> Result<Self, GraphError> {
        validate_endpoints(endpoints)?;
        let filter_sources = if input_layout.is_some() {
            (2..=12).map(librewave_core::SourceId::new).collect()
        } else {
            software_sources(endpoints)
        };
        let activation = Arc::new(InputActivation::new(
            input_layout.as_ref().map_or((1 << filter_sources.len()) - 1, InputLayout::active_mask),
        ));
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(pipewire_error)?;
        let context = pw::context::ContextRc::new(&main_loop, None).map_err(pipewire_error)?;
        let core = context
            .connect_rc(Some(pw::properties::properties! {
                *pw::keys::REMOTE_NAME => remote_name
            }))
            .map_err(pipewire_error)?;
        let peer_disconnected = Rc::new(Cell::new(false));
        let disconnected = Rc::clone(&peer_disconnected);
        let core_listener = core
            .add_listener_local()
            .error(move |id, _, result, _| {
                if id == pw::core::PW_ID_CORE && result == -libc::EPIPE {
                    disconnected.set(true);
                }
            })
            .register();
        let registry = core.get_registry_rc().map_err(pipewire_error)?;
        let input_link_words = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let registry_state =
            Rc::new(RefCell::new(RegistryState::new(Arc::clone(&input_link_words))));
        let observed = Rc::clone(&registry_state);
        let removed = Rc::clone(&registry_state);
        let registry_listener = registry
            .add_listener_local()
            .global(move |global| observed.borrow_mut().observe(global))
            .global_remove(move |id| removed.borrow_mut().remove(id))
            .register();
        roundtrip(&main_loop, &core)?;
        let session_quantum =
            watch_quantum(&main_loop, &core, &registry, &registry_state, requested_quantum)?;
        let quantum = session_quantum
            .as_ref()
            .map_or(Some(requested_quantum), |session| session.frames.get())
            .ok_or_else(|| {
                GraphError::PipeWire(format!(
                    "clock.force-quantum must be 0 or 32 to {MAX_GRAPH_QUANTUM} frames"
                ))
            })?;
        let system = create_adapter(&core, &endpoints[0], true, requested_quantum, port_mode)?;
        let microphone = create_adapter(&core, &endpoints[1], false, quantum, port_mode)?;
        let monitor = create_adapter(&core, &endpoints[2], false, quantum, port_mode)?;
        let stream = create_adapter(&core, &endpoints[3], false, quantum, port_mode)?;
        let mut additional_nodes = HashMap::new();
        for plan in endpoints.iter().skip(4) {
            let librewave_core::EndpointId::Input { source } = plan.endpoint else {
                return Err(GraphError::InvalidEndpointContract);
            };
            additional_nodes.insert(source, InputAdapter::new(&core, plan, quantum, port_mode)?);
        }
        roundtrip(&main_loop, &core)?;
        roundtrip(&main_loop, &core)?;
        let port_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let Err(error) = expected_adapter_ports(&registry_state.borrow(), endpoints) else {
                break;
            };
            if Instant::now() >= port_deadline {
                return Err(error);
            }
            main_loop.loop_().iterate(Timeout::Finite(Duration::from_millis(10)));
        }

        let system_id = registry_state.borrow().node_id(&endpoints[0].node_name)?;
        let mut filter = FilterHandle::new(
            &core,
            "LibreWave mixer",
            pw::properties::properties! {
                *pw::keys::NODE_NAME => FILTER_NODE_NAME,
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Filter",
                *pw::keys::MEDIA_ROLE => "DSP",
                *pw::keys::NODE_GROUP => "librewave.mixer",
                "node.sync-group" => "librewave.graph",
                *pw::keys::NODE_DRIVER => "false",
                "node.want-driver" => "true",
                *pw::keys::NODE_PAUSE_ON_IDLE => "false",
                "node.suspend-on-idle" => "false"
            },
            system_id,
            quantum,
            processor,
            SoftwareLayout {
                links: Arc::clone(&input_link_words),
                sources: filter_sources.clone(),
                active: Arc::clone(&activation),
            },
        )
        .map_err(GraphError::PipeWire)?;
        for (index, output, name, channel) in filter_ports(&filter_sources) {
            filter
                .add_port(
                    index,
                    output,
                    pw::properties::properties! {
                        *pw::keys::FORMAT_DSP => "32 bit float mono audio",
                        *pw::keys::PORT_NAME => name.as_str(),
                        *pw::keys::AUDIO_CHANNEL => channel
                    },
                )
                .map_err(GraphError::PipeWire)?;
        }
        filter.connect_inactive().map_err(GraphError::PipeWire)?;
        roundtrip(&main_loop, &core)?;
        roundtrip(&main_loop, &core)?;

        let filter_id = registry_state.borrow().node_id(FILTER_NODE_NAME)?;
        if filter.node_id() != Some(filter_id) {
            return Err(GraphError::MissingNode(FILTER_NODE_NAME.to_owned()));
        }
        validate_filter_ports(&registry_state.borrow(), filter_id, &filter_sources)?;
        let ids = [
            system_id,
            registry_state.borrow().node_id(&endpoints[1].node_name)?,
            registry_state.borrow().node_id(&endpoints[2].node_name)?,
            registry_state.borrow().node_id(&endpoints[3].node_name)?,
            filter_id,
        ];
        let ports = internal_ports(&registry_state.borrow(), ids)?;
        let mut additional_links = HashMap::new();
        let system_playback_ports = [
            registry_state.borrow().port_id(system_id, "in", "playback_FL")?,
            registry_state.borrow().port_id(system_id, "in", "playback_FR")?,
        ];
        let mut playback_ports = vec![[u32::MAX; 2]; filter_sources.len()];
        playback_ports[0] = system_playback_ports;
        for plan in endpoints.iter().skip(4) {
            let librewave_core::EndpointId::Input { source } = plan.endpoint else {
                return Err(GraphError::InvalidEndpointContract);
            };
            let state = registry_state.borrow();
            let id = state.node_id(&plan.node_name)?;
            let slot =
                input_layout.as_ref().and_then(|layout| layout.slot(source)).unwrap_or(source);
            let index = filter_sources
                .iter()
                .position(|id| *id == slot)
                .ok_or(GraphError::InvalidEndpointContract)?;
            playback_ports[index] =
                [state.port_id(id, "in", "playback_FL")?, state.port_id(id, "in", "playback_FR")?];
            let mut input_links = Vec::new();
            for channel in ["FL", "FR"] {
                input_links.push(create_link(
                    &core,
                    state.port_id(id, "out", &format!("monitor_{channel}"))?,
                    state.port_id(filter_id, "in", &format!("input_{slot}_{channel}"))?,
                )?);
            }
            additional_links.insert(source, input_links);
        }
        registry_state.borrow_mut().set_input_playback_ports(playback_ports);
        let mut links = Vec::with_capacity(8);
        for (output, input) in ports {
            links.push(create_link(&core, output, input)?);
        }
        roundtrip(&main_loop, &core)?;
        roundtrip(&main_loop, &core)?;
        validate_endpoint_count(&registry_state.borrow(), endpoints.len())?;

        Ok(Self {
            main_loop,
            core,
            session_quantum,
            _core_listener: core_listener,
            peer_disconnected,
            registry,
            registry_listener: Some(registry_listener),
            registry_state,
            filter,
            system: Some(system),
            microphone: Some(microphone),
            monitor: Some(monitor),
            stream: Some(stream),
            links,
            teardown: TeardownState::default(),
            endpoints: endpoints.to_vec(),
            additional_nodes,
            additional_links,
            input_layout,
            port_mode,
            activation,
            quantum,
            _context: context,
        })
    }

    pub(super) fn activate(mut self) -> Result<ActiveGraph<P>, GraphError> {
        self.filter.set_active(true).map_err(GraphError::PipeWire)?;
        let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
        while self.filter.diagnostics().filter_state != FILTER_STATE_STREAMING {
            let diagnostics = self.filter.diagnostics();
            if diagnostics.failed {
                let fault = diagnostics
                    .faults
                    .into_iter()
                    .flatten()
                    .next()
                    .map_or(ProcessFault::Processor, |record| record.fault);
                return Err(GraphError::AttemptFault(fault));
            }
            if Instant::now() >= deadline {
                return Err(GraphError::RoundtripTimeout);
            }
            self.main_loop.loop_().iterate(Timeout::Finite(LOOP_ITERATION));
        }
        let ids = {
            let state = self.registry_state.borrow();
            [
                state.node_id(&self.endpoints[0].node_name)?,
                state.node_id(&self.endpoints[1].node_name)?,
                state.node_id(&self.endpoints[2].node_name)?,
                state.node_id(&self.endpoints[3].node_name)?,
                state.node_id(FILTER_NODE_NAME)?,
            ]
        };
        let driver_deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
        loop {
            match validate_drivers(
                &self.main_loop,
                &self.core,
                &self.registry,
                &self.registry_state,
                &ids,
                &self.endpoints,
            ) {
                Ok(()) => break,
                Err(error @ GraphError::DriverMismatch { .. }) => {
                    if Instant::now() >= driver_deadline {
                        return Err(error);
                    }
                    self.main_loop.loop_().iterate(Timeout::Finite(LOOP_ITERATION));
                }
                Err(error) => return Err(error),
            }
        }
        {
            let mut state = self.registry_state.borrow_mut();
            state.publish_single_channels();
            let (_, _, sinks) = state.application_view(&self.endpoints);
            state.owned_application_sinks = Some(
                sinks.into_iter().map(|(source, node, serial)| (source, (node, serial))).collect(),
            );
        }
        Ok(ActiveGraph {
            inner: self,
            prepared_inputs: None,
            #[cfg(test)]
            fail_input_preparation: false,
            application_nodes: HashMap::new(),
            application_clients: HashMap::new(),
            checked_assignments_at: None,
            default_metadata: None,
            settings_metadata: None,
        })
    }

    fn teardown(&mut self) -> Result<(), GraphError> {
        if let Some(terminal) = self.teardown.terminal() {
            return terminal;
        }
        let mut first_error = self.filter.set_active(false).err().map(GraphError::PipeWire);
        if !self.peer_disconnected.get()
            && let Err(error) = teardown_roundtrip(&self.main_loop, &self.core)
            && !self.peer_disconnected.get()
        {
            first_error.get_or_insert(error);
        }
        let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
        while self.filter.callbacks_in_flight() != 0 {
            if Instant::now() >= deadline {
                first_error.get_or_insert(GraphError::CallbackDidNotQuiesce);
                break;
            }
            self.main_loop.loop_().iterate(Timeout::Finite(LOOP_ITERATION));
        }
        self.links.clear();
        self.additional_links.clear();
        self.additional_nodes.clear();
        if let Err(error) = self.filter.destroy() {
            first_error.get_or_insert(GraphError::PipeWire(error));
        }
        for node in
            [self.stream.take(), self.monitor.take(), self.microphone.take(), self.system.take()]
                .into_iter()
                .flatten()
        {
            drop(node);
        }
        if !self.peer_disconnected.get()
            && let Err(error) = teardown_roundtrip(&self.main_loop, &self.core)
            && !self.peer_disconnected.get()
        {
            first_error.get_or_insert(error);
        }
        self.registry_listener.take();
        self.teardown.finish(first_error.map_or(Ok(()), Err))
    }
}

impl<P: GraphProcessor> ActiveGraph<P> {
    pub(super) fn changed_quantum(&self) -> Option<(u32, u32)> {
        let current = self.inner.quantum.get();
        let requested = self.inner.session_quantum.as_ref()?.frames.get()?.get();
        (current != requested && !self.inner.peer_disconnected.get())
            .then_some((current, requested))
    }

    pub(super) fn usable(&self) -> bool {
        let d = self.diagnostics();
        !self.inner.peer_disconnected.get()
            && self.prepared_inputs.is_none()
            && d.filter_state == FILTER_STATE_STREAMING
            && d.faults.iter().flatten().all(|f| {
                matches!(f.fault, ProcessFault::Processor | ProcessFault::PositionDiscontinuity)
            })
            && self.node_ids().is_ok()
    }

    pub(super) fn park(&mut self) -> Result<(), GraphError> {
        if !self.inner.filter.park() {
            return Err(GraphError::CallbackDidNotQuiesce);
        }
        Ok(())
    }

    pub(super) fn resume(&mut self, processor: P) -> Result<(), GraphError> {
        self.inner.filter.resume(processor).map_err(GraphError::PipeWire)
    }

    pub(super) fn loop_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.inner.main_loop.loop_().fd()
    }

    pub(super) fn iterate(&mut self, timeout: Duration) {
        self.inner.main_loop.loop_().iterate(Timeout::Finite(timeout));
        self.observe_applications();
        let writes = {
            let mut state = self.inner.registry_state.borrow_mut();
            state.publish_single_channels();
            if !state.router.move_in_progress() {
                return;
            }
            let writes = state.advance_application_move(&self.inner.endpoints, Instant::now());
            if !state.router.move_in_progress() {
                self.checked_assignments_at = None;
            }
            writes
        };
        self.write_targets(writes);
    }

    pub(super) fn diagnostics(&self) -> FilterDiagnostics {
        self.inner.filter.diagnostics()
    }

    pub(super) fn node_ids(&self) -> Result<[u32; 5], GraphError> {
        let state = self.inner.registry_state.borrow();
        Ok([
            state.node_id("librewave.system")?,
            state.node_id("librewave.microphone")?,
            state.node_id("librewave.monitor-mix")?,
            state.node_id("librewave.stream-mix")?,
            state.node_id(FILTER_NODE_NAME)?,
        ])
    }

    pub(super) fn teardown(&mut self) -> Result<(), GraphError> {
        self.prepared_inputs.take();
        let writes = {
            let mut state = self.inner.registry_state.borrow_mut();
            let (streams, _, _) = state.application_view(&self.inner.endpoints);
            state.router.cancel(&streams, "The audio graph stopped.")
        };
        self.write_targets(writes);
        self.inner.teardown()
    }
}

fn validate_endpoints(endpoints: &[EndpointPlan]) -> Result<(), GraphError> {
    if !(4..=librewave_core::MAX_MIXER_SOURCES + 2).contains(&endpoints.len())
        || endpoints
            .iter()
            .take(4)
            .map(|plan| plan.endpoint)
            .ne(DELIBERATE_ENDPOINTS.iter().copied())
        || endpoints[0].direction != PipeWireEndpointDirection::Input
        || endpoints[1..4].iter().any(|plan| plan.direction != PipeWireEndpointDirection::Output)
    {
        return Err(GraphError::InvalidEndpointContract);
    }
    let mut identities = std::collections::HashSet::new();
    for plan in endpoints.iter().skip(4) {
        let librewave_core::EndpointId::Input { source } = plan.endpoint else {
            return Err(GraphError::InvalidEndpointContract);
        };
        if source.get() < 3
            || !identities.insert(source)
            || plan.direction != PipeWireEndpointDirection::Input
            || plan.node_name != format!("librewave.input.{source}")
        {
            return Err(GraphError::InvalidEndpointContract);
        }
    }
    Ok(())
}

struct SessionQuantum {
    frames: Rc<Cell<Option<NonZeroU32>>>,
    _listener: pw::metadata::MetadataListener,
    _settings: pw::metadata::Metadata,
}

fn watch_quantum(
    main_loop: &pw::main_loop::MainLoop,
    core: &pw::core::Core,
    registry: &pw::registry::Registry,
    state: &RefCell<RegistryState>,
    requested: NonZeroU32,
) -> Result<Option<SessionQuantum>, GraphError> {
    let settings = {
        let state = state.borrow();
        let mut candidates = state.objects.values().filter(|object| {
            object.type_ == ObjectType::Metadata
                && object.props.as_ref().is_some_and(|p| p.get("metadata.name") == Some("settings"))
        });
        let Some(global) = candidates.next() else { return Ok(None) };
        if candidates.next().is_some() {
            return Err(GraphError::PipeWire("ambiguous PipeWire settings".to_owned()));
        }
        registry.bind::<pw::metadata::Metadata, _>(global).map_err(pipewire_error)?
    };
    let frames = Rc::new(Cell::new(Some(requested)));
    let observed = Rc::clone(&frames);
    let listener = settings
        .add_listener_local()
        .property(move |subject, key, _, value| {
            if subject == 0 && (key.is_none() || key == Some("clock.force-quantum")) {
                observed.set(match value.unwrap_or("0").parse::<u32>() {
                    Ok(0) => Some(requested),
                    Ok(n @ 32..=MAX_GRAPH_QUANTUM) => NonZeroU32::new(n),
                    _ => None,
                });
            }
            0
        })
        .register();
    roundtrip(main_loop, core)?;
    Ok(Some(SessionQuantum { frames, _listener: listener, _settings: settings }))
}

fn create_adapter(
    core: &pw::core::Core,
    plan: &EndpointPlan,
    driver: bool,
    quantum: NonZeroU32,
    port_mode: AdapterPortMode,
) -> Result<pw::node::Node, GraphError> {
    let properties = adapter_properties(plan, driver, quantum, port_mode);
    core.create_object::<pw::node::Node>("adapter", &properties).map_err(pipewire_error)
}

fn adapter_properties(
    plan: &EndpointPlan,
    driver: bool,
    quantum: NonZeroU32,
    port_mode: AdapterPortMode,
) -> pw::properties::PropertiesBox {
    let mut properties = pw::properties::properties! {
        *pw::keys::FACTORY_NAME => "support.null-audio-sink",
        *pw::keys::NODE_NAME => plan.node_name.as_str(),
        *pw::keys::NODE_DESCRIPTION => plan.node_description.as_str(),
        *pw::keys::MEDIA_CLASS => plan.media_class,
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Duplex",
        *pw::keys::MEDIA_ROLE => "Production",
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::NODE_GROUP => "librewave.adapters",
        "node.sync-group" => "librewave.graph",
        *pw::keys::NODE_DRIVER => if driver { "true" } else { "false" },
        "node.want-driver" => "true",
        *pw::keys::NODE_ALWAYS_PROCESS => "true",
        *pw::keys::NODE_PAUSE_ON_IDLE => "false",
        "node.suspend-on-idle" => "false",
        "audio.rate" => "48000",
        *pw::keys::AUDIO_CHANNELS => "2",
        "audio.position" => "[ FL FR ]",
        "monitor.passthrough" => "true",
        "monitor.channel-volumes" => "true"
    };
    if matches!(port_mode, AdapterPortMode::SelfConfigured) {
        properties.insert("adapter.auto-port-config", "{ mode = dsp monitor = true }");
    }
    if matches!(plan.endpoint, librewave_core::EndpointId::Input { .. }) {
        properties.insert("node.async", "true");
    }
    if driver {
        properties.insert(*pw::keys::PRIORITY_DRIVER, "200001");
        properties.insert("node.force-quantum", quantum.get().to_string());
    }
    properties
}

fn software_sources(endpoints: &[EndpointPlan]) -> Vec<librewave_core::SourceId> {
    std::iter::once(librewave_core::SYSTEM_SOURCE_ID)
        .chain(endpoints.iter().skip(4).filter_map(|plan| match plan.endpoint {
            librewave_core::EndpointId::Input { source } => Some(source),
            _ => None,
        }))
        .collect()
}

fn filter_ports(sources: &[librewave_core::SourceId]) -> Vec<(usize, bool, String, &'static str)> {
    let mut ports = Vec::with_capacity(sources.len() * 2 + 6);
    for (index, source) in sources.iter().enumerate() {
        for (channel_index, channel) in ["FL", "FR"].into_iter().enumerate() {
            let name = if *source == librewave_core::SYSTEM_SOURCE_ID {
                format!("system_{channel}")
            } else {
                format!("input_{source}_{channel}")
            };
            ports.push((index * 2 + channel_index, false, name, channel));
        }
    }
    for (index, name) in ["microphone", "monitor", "stream"].into_iter().enumerate() {
        for (channel_index, channel) in ["FL", "FR"].into_iter().enumerate() {
            ports.push((
                sources.len() * 2 + index * 2 + channel_index,
                true,
                format!("{name}_{channel}"),
                channel,
            ));
        }
    }
    ports
}

fn validate_filter_ports(
    state: &RegistryState,
    filter_id: u32,
    sources: &[librewave_core::SourceId],
) -> Result<(), GraphError> {
    for (_, output, name, channel) in filter_ports(sources) {
        let direction = if output { "out" } else { "in" };
        let port = state
            .ports
            .iter()
            .find(|port| {
                port.node_id == filter_id && port.direction == direction && port.name == name
            })
            .ok_or_else(|| GraphError::InvalidFilterPort(name.clone()))?;
        if port.channel.as_deref() != Some(channel)
            || port.format_dsp.as_deref() != Some("32 bit float mono audio")
        {
            return Err(GraphError::InvalidFilterPort(name.clone()));
        }
    }
    if state.ports.iter().filter(|port| port.node_id == filter_id).count() != sources.len() * 2 + 6
    {
        return Err(GraphError::InvalidFilterPort("port-count".to_owned()));
    }
    Ok(())
}

const SOURCE_PORT_NAMES: [&str; 4] = ["input_FL", "input_FR", "capture_FL", "capture_FR"];

fn expected_adapter_ports(
    state: &RegistryState,
    endpoints: &[EndpointPlan],
) -> Result<(), GraphError> {
    for endpoint in endpoints {
        let node = state.node_id(&endpoint.node_name)?;
        let names: &[&str] = if endpoint.direction == PipeWireEndpointDirection::Input {
            &["playback_FL", "playback_FR", "monitor_FL", "monitor_FR"]
        } else {
            &SOURCE_PORT_NAMES
        };
        for name in names {
            state.port_id(
                node,
                if name.starts_with("playback") || name.starts_with("input") {
                    "in"
                } else {
                    "out"
                },
                name,
            )?;
        }
    }
    Ok(())
}

fn internal_ports(state: &RegistryState, ids: [u32; 5]) -> Result<[(u32, u32); 8], GraphError> {
    let [system, microphone, monitor, stream, filter] = ids;
    let [left, right, _, _] = SOURCE_PORT_NAMES;
    Ok([
        (state.port_id(system, "out", "monitor_FL")?, state.port_id(filter, "in", "system_FL")?),
        (state.port_id(system, "out", "monitor_FR")?, state.port_id(filter, "in", "system_FR")?),
        (state.port_id(filter, "out", "microphone_FL")?, state.port_id(microphone, "in", left)?),
        (state.port_id(filter, "out", "microphone_FR")?, state.port_id(microphone, "in", right)?),
        (state.port_id(filter, "out", "monitor_FL")?, state.port_id(monitor, "in", left)?),
        (state.port_id(filter, "out", "monitor_FR")?, state.port_id(monitor, "in", right)?),
        (state.port_id(filter, "out", "stream_FL")?, state.port_id(stream, "in", left)?),
        (state.port_id(filter, "out", "stream_FR")?, state.port_id(stream, "in", right)?),
    ])
}

fn create_link(
    core: &pw::core::Core,
    output: u32,
    input: u32,
) -> Result<pw::link::Link, GraphError> {
    core.create_object::<pw::link::Link>(
        "link-factory",
        &pw::properties::properties! {
            *pw::keys::LINK_OUTPUT_PORT => output.to_string(),
            *pw::keys::LINK_INPUT_PORT => input.to_string(),
            *pw::keys::OBJECT_LINGER => "false",
            *pw::keys::LINK_PASSIVE => "false"
        },
    )
    .map_err(pipewire_error)
}

fn validate_endpoint_count(state: &RegistryState, expected: usize) -> Result<(), GraphError> {
    let count = state
        .node_names
        .iter()
        .filter(|(name, id)| {
            name.starts_with("librewave.")
                && matches!(state.node_class(**id), Some("Audio/Sink" | "Audio/Source/Virtual"))
        })
        .count();
    if count == expected { Ok(()) } else { Err(GraphError::EndpointCount(count)) }
}

fn validate_drivers(
    main_loop: &pw::main_loop::MainLoop,
    core: &pw::core::Core,
    registry: &pw::registry::Registry,
    state: &Rc<RefCell<RegistryState>>,
    ids: &[u32; 5],
    endpoints: &[EndpointPlan],
) -> Result<(), GraphError> {
    let observed = Rc::new(RefCell::new(HashMap::<String, Option<u32>>::new()));
    let mut nodes = Vec::new();
    let mut listeners = Vec::new();
    let mut targets: Vec<(String, u32)> = {
        let state = state.borrow();
        endpoints
            .iter()
            .map(|plan| state.node_id(&plan.node_name).map(|id| (plan.node_name.clone(), id)))
            .collect::<Result<_, _>>()?
    };
    targets.push((FILTER_NODE_NAME.to_owned(), ids[4]));
    for (name, id) in targets {
        let node = {
            let state = state.borrow();
            let object =
                state.objects.get(&id).ok_or_else(|| GraphError::MissingNode(name.clone()))?;
            registry.bind::<pw::node::Node, _>(object).map_err(pipewire_error)?
        };
        let target = Rc::clone(&observed);
        let listener = node
            .add_listener_local()
            .info(move |info| {
                let driver = info
                    .props()
                    .and_then(|props| props.get("node.driver-id"))
                    .and_then(|value| value.parse().ok());
                target.borrow_mut().insert(name.clone(), driver);
            })
            .register();
        nodes.push(node);
        listeners.push(listener);
    }
    roundtrip(main_loop, core)?;
    let expected = ids[0];
    for name in
        endpoints.iter().skip(1).map(|plan| plan.node_name.as_str()).chain([FILTER_NODE_NAME])
    {
        let actual = observed.borrow().get(name).copied().flatten();
        if actual != Some(expected) {
            return Err(GraphError::DriverMismatch { node: name.to_owned(), expected, actual });
        }
    }
    drop(listeners);
    drop(nodes);
    Ok(())
}

fn roundtrip(main_loop: &pw::main_loop::MainLoop, core: &pw::core::Core) -> Result<(), GraphError> {
    sync_core(main_loop, core, false)
}

fn teardown_roundtrip(
    main_loop: &pw::main_loop::MainLoop,
    core: &pw::core::Core,
) -> Result<(), GraphError> {
    sync_core(main_loop, core, true)
}

fn sync_core(
    main_loop: &pw::main_loop::MainLoop,
    core: &pw::core::Core,
    allow_missing: bool,
) -> Result<(), GraphError> {
    const ENOENT: i32 = 2;
    let done = Rc::new(Cell::new(false));
    let completed = Rc::clone(&done);
    let error = Rc::new(RefCell::new(None));
    let failed = Rc::clone(&error);
    let pending = core.sync(0).map_err(pipewire_error)?;
    let listener = core
        .add_listener_local()
        .done(move |id, sequence| {
            if id == pw::core::PW_ID_CORE && sequence == pending {
                completed.set(true);
            }
        })
        .error(move |_id, _sequence, result, message| {
            if !(allow_missing && result == -ENOENT) {
                *failed.borrow_mut() = Some(format!("{message} ({result})"));
            }
        })
        .register();
    let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
    while !done.get() && error.borrow().is_none() {
        if Instant::now() >= deadline {
            drop(listener);
            return Err(GraphError::RoundtripTimeout);
        }
        main_loop.loop_().iterate(Timeout::Finite(LOOP_ITERATION));
    }
    drop(listener);
    if let Some(error) = error.take() { Err(GraphError::PipeWire(error)) } else { Ok(()) }
}

#[allow(clippy::needless_pass_by_value)]
fn pipewire_error(error: pw::Error) -> GraphError {
    GraphError::PipeWire(error.to_string())
}

impl<P: GraphProcessor> Drop for InactiveGraph<P> {
    fn drop(&mut self) {
        let _ = self.teardown();
    }
}

impl<P: GraphProcessor> Drop for ActiveGraph<P> {
    fn drop(&mut self) {
        let _ = self.teardown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_host::endpoint_plans;
    use librewave_core::EndpointId;

    impl<P: GraphProcessor> ActiveGraph<P> {
        pub(in crate::audio_host) fn check_input_name(
            &self,
            name: &str,
            expected: &str,
        ) -> (u32, Vec<u32>) {
            let (id, node) = {
                let state = self.inner.registry_state.borrow();
                let id = state.node_id(name).expect("input");
                let node = self
                    .inner
                    .registry
                    .bind::<pw::node::Node, _>(&state.objects[&id])
                    .expect("observe input");
                (id, node)
            };
            let label = Rc::new(RefCell::new(String::new()));
            let observed = Rc::clone(&label);
            let _listener = node
                .add_listener_local()
                .info(move |info| {
                    if let Some(name) = info.props().and_then(|props| props.get("node.description"))
                    {
                        name.clone_into(&mut observed.borrow_mut());
                    }
                })
                .register();
            roundtrip(&self.inner.main_loop, &self.inner.core).expect("observe description");
            assert_eq!(*label.borrow(), expected);
            let state = self.inner.registry_state.borrow();
            let mut links: Vec<_> = state
                .links
                .iter()
                .filter_map(|(&link, entry)| {
                    (entry.output_node == Some(id) || entry.input_node == Some(id)).then_some(link)
                })
                .collect();
            links.sort_unstable();
            assert!(links.len() >= 2);
            (id, links)
        }

        pub(in crate::audio_host) fn callback_counter(&self) -> &std::sync::atomic::AtomicU32 {
            self.inner.filter.callback_counter()
        }

        pub(in crate::audio_host) fn assert_published_nodes(&self, endpoints: &[EndpointId]) {
            let state = self.inner.registry_state.borrow();
            validate_endpoint_count(&state, endpoints.len()).expect("public endpoint count");
            for plan in endpoint_plans(endpoints).expect("expected endpoints") {
                let id = state.node_id(&plan.node_name).expect("published adapter");
                assert_eq!(state.node_class(id), Some(plan.media_class));
            }
        }
    }

    #[test]
    fn exact_endpoint_contract_is_required() {
        let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
        assert!(validate_endpoints(&plans).is_ok());
        assert!(matches!(
            validate_endpoints(&plans[..3]),
            Err(GraphError::InvalidEndpointContract)
        ));
    }

    #[test]
    fn permanent_filter_port_contract_is_exact() {
        assert_eq!(filter_ports(&[librewave_core::SYSTEM_SOURCE_ID]).len(), 8);
        assert_eq!(
            filter_ports(&[librewave_core::SYSTEM_SOURCE_ID])[0],
            (0, false, "system_FL".to_owned(), "FL")
        );
        assert_eq!(
            filter_ports(&[librewave_core::SYSTEM_SOURCE_ID])[7],
            (7, true, "stream_FR".to_owned(), "FR")
        );
    }

    #[test]
    fn failed_teardown_result_is_terminal() {
        let mut state = TeardownState::default();
        let failure = Err(GraphError::CallbackDidNotQuiesce);

        assert_eq!(state.finish(failure.clone()), failure);
        assert_eq!(state.terminal(), Some(failure.clone()));
        assert_eq!(state.finish(Ok(())), failure);
    }

    mod integration {
        use super::*;
        use crate::audio_host::pipewire_filter_ffi::{
            ProcessBlock, ProcessFault, SystemCycleState, TestPeer, TestPeerMode,
        };
        use librewave_core::{
            MICROPHONE_SOURCE_ID, MIXER_OUTPUT_ENDPOINTS, MixerProfile, SYSTEM_SOURCE_ID,
        };
        use librewave_engine::{InputBuffer, MixerConfig, MixerEngine, OutputBuffer};
        use std::fs;
        use std::path::PathBuf;
        use std::process::{Child, Command, Stdio};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        const REMOTE: &str = "librewave-pipewire-integration";

        #[derive(Default)]
        struct ProcessorProof {
            fail_next: std::sync::atomic::AtomicBool,
            idle: AtomicU64,
            priming: AtomicU64,
            active: AtomicU64,
            aligned_system: AtomicU64,
            draining: AtomicU64,
            vector_errors: AtomicU64,
        }

        struct EngineProcessor {
            engine: MixerEngine,
            proof: Arc<ProcessorProof>,
            microphone: Vec<f32>,
            system: Vec<f32>,
            microphone_output: Vec<f32>,
            monitor_output: Vec<f32>,
            stream_output: Vec<f32>,
            system_aligned: bool,
            system_warmup_cycles: u32,
        }

        impl EngineProcessor {
            fn new(maximum_frames: usize, proof: Arc<ProcessorProof>) -> Self {
                let profile = MixerProfile::default();
                let config = MixerConfig::try_new(
                    maximum_frames,
                    MICROPHONE_SOURCE_ID,
                    &[MICROPHONE_SOURCE_ID, SYSTEM_SOURCE_ID],
                )
                .expect("integration mixer config");
                let controls = [profile.sources[0].controls, profile.sources[1].controls];
                let (engine, _control) =
                    MixerEngine::new(config, &controls, librewave_core::OutputControls::default())
                        .expect("integration mixer controls");
                let samples = maximum_frames * 2;
                Self {
                    engine,
                    proof,
                    microphone: vec![0.0; samples],
                    system: vec![0.0; samples],
                    microphone_output: vec![0.0; samples],
                    monitor_output: vec![0.0; samples],
                    stream_output: vec![0.0; samples],
                    system_aligned: false,
                    system_warmup_cycles: 0,
                }
            }
        }

        impl GraphProcessor for EngineProcessor {
            fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
                if self.proof.fail_next.swap(false, Ordering::Relaxed) {
                    return Err(ProcessFault::Processor);
                }
                let frames = block.timing.quantum as usize;
                let samples = frames * 2;
                for index in 0..frames {
                    let position = block.timing.position + index as u64;
                    let left_code =
                        u16::try_from(position % 997).map_err(|_| ProcessFault::Processor)?;
                    let right_code =
                        u16::try_from(position % 991).map_err(|_| ProcessFault::Processor)?;
                    self.microphone[index * 2] = 0.125 + f32::from(left_code) / 8192.0;
                    self.microphone[index * 2 + 1] = 0.1875 + f32::from(right_code) / 8192.0;
                    self.system[index * 2] = block.system.left[index];
                    self.system[index * 2 + 1] = block.system.right[index];
                }
                let system_active = self.system[..samples].iter().any(|sample| *sample != 0.0);
                match block.system_state {
                    SystemCycleState::Idle => {
                        self.proof.idle.fetch_add(1, Ordering::Relaxed);
                        if system_active {
                            return Err(ProcessFault::Processor);
                        }
                    }
                    SystemCycleState::Priming => {
                        self.proof.priming.fetch_add(1, Ordering::Relaxed);
                        self.system_aligned = false;
                        self.system_warmup_cycles = 0;
                        if system_active {
                            return Err(ProcessFault::SystemPriming);
                        }
                    }
                    SystemCycleState::Active => {
                        self.proof.active.fetch_add(1, Ordering::Relaxed);
                        if system_active {
                            let latency = stereo_latency(
                                block.timing.position,
                                block.timing.quantum,
                                block.system.left,
                                block.system.right,
                            );
                            if latency.is_some() {
                                self.system_aligned = true;
                                self.proof.aligned_system.fetch_add(1, Ordering::Relaxed);
                            } else if self.system_aligned || self.system_warmup_cycles >= 16 {
                                self.proof.vector_errors.fetch_add(1, Ordering::Relaxed);
                                return Err(ProcessFault::SystemLatency);
                            } else {
                                self.system_warmup_cycles += 1;
                            }
                        }
                    }
                    SystemCycleState::Draining => {
                        self.proof.draining.fetch_add(1, Ordering::Relaxed);
                        self.system[..samples].fill(0.0);
                    }
                }
                let inputs = [
                    InputBuffer::new(MICROPHONE_SOURCE_ID, &self.microphone[..samples]),
                    InputBuffer::new(SYSTEM_SOURCE_ID, &self.system[..samples]),
                ];
                let mut outputs = [
                    OutputBuffer::new(
                        MIXER_OUTPUT_ENDPOINTS[0],
                        &mut self.microphone_output[..samples],
                    ),
                    OutputBuffer::new(
                        MIXER_OUTPUT_ENDPOINTS[1],
                        &mut self.monitor_output[..samples],
                    ),
                    OutputBuffer::new(
                        MIXER_OUTPUT_ENDPOINTS[2],
                        &mut self.stream_output[..samples],
                    ),
                ];
                self.engine
                    .process(frames, &inputs, &mut outputs)
                    .map_err(|_| ProcessFault::Processor)?;
                for index in 0..frames {
                    block.microphone.left[index] = self.microphone_output[index * 2];
                    block.microphone.right[index] = self.microphone_output[index * 2 + 1];
                    block.monitor.left[index] = self.monitor_output[index * 2];
                    block.monitor.right[index] = self.monitor_output[index * 2 + 1];
                    block.stream.left[index] = self.stream_output[index * 2];
                    block.stream.right[index] = self.stream_output[index * 2 + 1];
                }
                Ok(())
            }
        }

        #[allow(clippy::cast_possible_truncation)]
        fn stereo_latency(position: u64, quantum: u32, left: &[f32], right: &[f32]) -> Option<u32> {
            let mut first_latency = None;
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                let left_code = ((*left - 0.25) * 16_384.0).round() as i32;
                let right_code = ((*right - 0.375) * 16_384.0).round() as i32;
                let filter = position + index as u64;
                let left_code = u32::try_from(left_code).ok().filter(|code| *code < 4093)?;
                let right_code = u32::try_from(right_code).ok().filter(|code| *code < 4091)?;
                let left_latency = ((filter % 4093) as u32 + 4093 - left_code) % 4093;
                let right_latency = ((filter % 4091) as u32 + 4091 - right_code) % 4091;
                if left_latency != right_latency
                    || left_latency > 2 * quantum
                    || first_latency.is_some_and(|prior| prior != left_latency)
                {
                    return None;
                }
                first_latency = Some(left_latency);
            }
            first_latency
        }

        struct LayoutProbe {
            sources: usize,
            cycles: Arc<AtomicU64>,
        }
        impl GraphProcessor for LayoutProbe {
            fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
                if block.additional.len() + 1 != self.sources {
                    return Err(ProcessFault::Processor);
                }
                block.microphone.left.fill(0.0);
                block.microphone.right.fill(0.0);
                block.monitor.left.fill(0.0);
                block.monitor.right.fill(0.0);
                block.stream.left.fill(0.0);
                block.stream.right.fill(0.0);
                self.cycles.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; uses only a private software graph without USB, ALSA, or desktop services"]
        fn private_twelve_source_layout_owns_and_removes_all_software_inputs() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 29);
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            endpoints.extend((3..=12).map(|id| librewave_core::EndpointId::Input {
                source: librewave_core::SourceId::new(id),
            }));
            let plans = endpoint_plans(&endpoints).expect("bounded endpoint plans");
            let cycles = Arc::new(AtomicU64::new(0));
            let processor = LayoutProbe { sources: 11, cycles: Arc::clone(&cycles) };
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                NonZeroU32::new(128).expect("quantum"),
                AdapterPortMode::SelfConfigured,
                processor,
            )
            .expect("all input adapters and ports")
            .activate()
            .expect("activate private graph");
            run_cycles(&mut graph, 8);
            let observed = graph.applications();
            graph.observe_applications();
            assert_eq!(graph.applications(), observed, "no policy or stream changed");
            assert!(!graph.diagnostics().failed, "maximum layout faulted");
            assert!(cycles.load(Ordering::Relaxed) >= 8);
            validate_endpoint_count(&graph.inner.registry_state.borrow(), 14)
                .expect("all public nodes");
            assert_driver_stable(&graph, &plans);
            graph.teardown().expect("remove complete graph");
            graph.teardown().expect("idempotent teardown");
            let nodes = server
                .command("pw-cli")
                .args(["-r", REMOTE, "ls", "Node"])
                .output()
                .expect("residual nodes");
            assert!(nodes.status.success());
            assert!(
                !String::from_utf8_lossy(&nodes.stdout).contains("librewave."),
                "owned input node survived teardown"
            );
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private software graph only"]
        fn private_live_input_transactions_preserve_graph_and_cancel_prepared_nodes() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 29);
            let mut profile = MixerProfile::default();
            let mut layout = InputLayout::new(&profile);
            let cycles = Arc::new(AtomicU64::new(0));
            let mut graph = InactiveGraph::construct_with_layout(
                REMOTE,
                &endpoint_plans(DELIBERATE_ENDPOINTS).expect("plans"),
                NonZeroU32::new(128).expect("quantum"),
                AdapterPortMode::SelfConfigured,
                LayoutProbe { sources: 11, cycles: Arc::clone(&cycles) },
                Some(layout.clone()),
            )
            .expect("reserved graph")
            .activate()
            .expect("activate");
            let original = graph.node_ids().expect("original nodes");
            for _ in 0..12 {
                let next = profile
                    .with_input(librewave_core::InputName::try_new("Test").expect("name"))
                    .expect("add");
                let updated = layout.updated(&next);
                let source = next.sources.last().expect("added source").controls.source();
                let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
                endpoints.push(EndpointId::Input { source });
                let plans = endpoint_plans(&endpoints).expect("plans");
                graph.fail_input_preparation = true;
                assert!(graph.prepare_inputs(&plans, &updated).is_err());
                validate_endpoint_count(&graph.inner.registry_state.borrow(), 4)
                    .expect("failed preparation removed its endpoint");
                assert_eq!(graph.node_ids().expect("nodes after failure"), original);
                graph.prepare_inputs(&plans, &updated).expect("prepare");
                graph.cancel_inputs().expect("cancel");
                assert_eq!(graph.node_ids().expect("nodes after cancel"), original);
                validate_endpoint_count(&graph.inner.registry_state.borrow(), 4)
                    .expect("canceled endpoint removed");
                graph.prepare_inputs(&plans, &updated).expect("prepare again");
                graph.commit_inputs(|| {}).expect("commit add");
                run_cycles(&mut graph, 4);
                assert_eq!(graph.node_ids().expect("nodes after add"), original);
                validate_endpoint_count(&graph.inner.registry_state.borrow(), 5)
                    .expect("added endpoint");
                profile = next.without_input(source).expect("remove");
                layout = updated.updated(&profile);
                graph
                    .prepare_inputs(&endpoint_plans(DELIBERATE_ENDPOINTS).expect("plans"), &layout)
                    .expect("prepare remove");
                graph.commit_inputs(|| {}).expect("commit remove");
                run_cycles(&mut graph, 4);
                assert_eq!(graph.node_ids().expect("nodes after remove"), original);
                assert!(!graph.diagnostics().failed);
            }
            graph.teardown().expect("teardown");
            let nodes = server
                .command("pw-cli")
                .args(["-r", REMOTE, "ls", "Node"])
                .output()
                .expect("inspect cleanup");
            assert!(!String::from_utf8_lossy(&nodes.stdout).contains("librewave."));
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and private PipeWire"]
        fn private_replacing_occupied_inputs_keeps_the_live_graph() {
            use crate::audio_host::attempt::profile_plans;
            use librewave_core::InputName;
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let _server = PrivatePipeWire::start(128, 29);
            let name = InputName::try_new("Private").expect("name");
            let mut profile = MixerProfile::default();
            for _ in 0..10 {
                profile = profile.with_input(name).expect("fill all slots");
            }
            let layout = InputLayout::new(&profile);
            let previous = profile_plans(&profile).expect("initial endpoints");
            let mut graph = InactiveGraph::construct_with_layout(
                REMOTE,
                &previous,
                NonZeroU32::new(128).expect("quantum"),
                AdapterPortMode::SelfConfigured,
                LayoutProbe { sources: 11, cycles: Arc::new(AtomicU64::new(0)) },
                Some(layout.clone()),
            )
            .expect("full graph")
            .activate()
            .expect("activate");
            let original = graph.node_ids().expect("original nodes");
            let defaults = profile.reset(&[]).expect("default mixer layout");
            let updated = layout.updated(&defaults);
            let next = profile_plans(&defaults).expect("replacement endpoints");
            graph.prepare_inputs(&next, &updated).expect("stage replacement");
            graph.cancel_inputs().expect("cancel");
            expected_adapter_ports(&graph.inner.registry_state.borrow(), &previous)
                .expect("old ports intact");
            graph.prepare_inputs(&next, &updated).expect("prepare again");
            let activation = Arc::clone(&graph.inner.activation);
            graph
                .commit_inputs(|| {
                    assert_eq!(activation.applied.load(Ordering::Acquire) & u64::from(u32::MAX), 1);
                })
                .expect("replace");
            run_cycles(&mut graph, 8);
            assert!(!graph.diagnostics().failed);
            assert_eq!(graph.node_ids().expect("original endpoints"), original);
            let state = graph.inner.registry_state.borrow();
            validate_endpoint_count(&state, 8).expect("only replacement inputs");
            expected_adapter_ports(&state, &next).expect("new ports");
            let filter = state.node_id(FILTER_NODE_NAME).expect("filter");
            for slot in 3..=6 {
                for channel in ["FL", "FR"] {
                    let port = state
                        .port_id(filter, "in", &format!("input_{slot}_{channel}"))
                        .expect("port");
                    assert_eq!(
                        state.links.values().filter(|link| link.input_port == Some(port)).count(),
                        1
                    );
                }
            }
            drop(state);
            graph.teardown().expect("teardown");
        }

        struct PrivatePipeWire {
            child: Child,
            root: PathBuf,
            prior_environment: Vec<(&'static str, Option<std::ffi::OsString>)>,
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; pauses a private server"]
        fn private_service_probe_requires_a_responsive_core() {
            use crate::{ServiceAvailability, ServiceFailure, services::probe_pipewire};
            use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
            use std::sync::atomic::AtomicBool;
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let mut server = PrivatePipeWire::start(256, 86);
            let cancel = AtomicBool::new(false);
            assert_eq!(probe_pipewire(&cancel), ServiceAvailability::Available);
            let pid = Pid::from_child(&server.child);
            kill_process(pid, Signal::STOP).expect("pause private server");
            let status = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::STOPPED | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .expect("wait for private server")
            .expect("stop status");
            assert!(status.stopped());
            let start = Instant::now();
            assert_eq!(
                probe_pipewire(&cancel),
                ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed)
            );
            assert!(start.elapsed() < Duration::from_secs(1));
            kill_process(pid, Signal::CONT).expect("resume private server");
            assert_eq!(probe_pipewire(&cancel), ServiceAvailability::Available);
            server.child.kill().expect("stop private server");
            server.child.wait().expect("private server exited");
            assert_eq!(
                probe_pipewire(&cancel),
                ServiceAvailability::Unavailable(ServiceFailure::NotRunning)
            );
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; pauses a private player"]
        fn private_stalled_player_leaves_the_mixer_running() {
            use librewave_core::{EndpointId, SourceId};
            use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            require_program("pw-loopback");
            let server = PrivatePipeWire::start(128, 79);
            let _policy = server.start_wireplumber();
            let source = SourceId::new(3);
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            endpoints.push(EndpointId::Input { source });
            let mut graph = application_graph(&endpoint_plans(&endpoints).expect("input plans"));
            let player = TestChild(
                server
                    .command("pw-loopback")
                    .args([
                        "--capture-props",
                        "node.autoconnect=false node.always-process=true",
                        "--playback",
                        "librewave.input.3",
                        "--playback-props",
                        "application.id=org.librewave.TestPlayer application.name=TestPlayer",
                    ])
                    .spawn()
                    .expect("start private loopback"),
            );
            wait_application(&mut graph, Some(source));
            run_cycles(&mut graph, 16);
            let pid = Pid::from_child(&player.0);
            kill_process(pid, Signal::STOP).expect("pause the private player");
            let status = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::STOPPED | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .expect("wait for player")
            .expect("stop status");
            assert!(status.stopped());
            run_cycles(&mut graph, 64);
            assert!(!graph.diagnostics().failed);
            kill_process(pid, Signal::CONT).expect("resume the private player");
            run_cycles(&mut graph, 16);
            assert!(!graph.diagnostics().failed);
            wait_application(&mut graph, Some(source));
            graph.teardown().expect("remove test graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; moves silent applications only on a private PipeWire/WirePlumber session"]
        fn private_application_groups_move_through_wireplumber_and_verify_links() {
            use librewave_core::{
                ApplicationMovement, ApplicationRoute, ApplicationSnapshot, SourceId,
            };
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 30);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            endpoints.push(librewave_core::EndpointId::Input { source: SourceId::new(3) });
            let plans = endpoint_plans(&endpoints).expect("application input plans");
            let processor = LayoutProbe { sources: 2, cycles: Arc::new(AtomicU64::new(0)) };
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                NonZeroU32::new(128).expect("quantum"),
                AdapterPortMode::WirePlumber,
                processor,
            )
            .expect("private software graph")
            .activate()
            .expect("active graph");
            let players: Vec<_> = (0..2).map(|_| TestChild(server.command("pw-play").args([
                "--target", "librewave.system", "--raw", "--rate", "48000", "--channels", "2", "--format", "s16",
                "--properties", "application.id=org.librewave.TestPlayer application.name=TestPlayer", "/dev/zero",
            ]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("silent private playback stream"))).collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            let (generation, application) = loop {
                graph.iterate(Duration::from_millis(10));
                if let ApplicationSnapshot::Ready {
                    generation,
                    applications,
                    movement: ApplicationMovement::Allowed,
                    ..
                } = graph.applications()
                    && let [application] = applications.as_slice()
                    && application.streams == 2
                    && application.source == Some(librewave_core::SYSTEM_SOURCE_ID)
                {
                    break (generation, application.id);
                }
                assert!(
                    Instant::now() < deadline,
                    "private application observation: {:?}",
                    graph.applications()
                );
            };
            let ((), allocations) = crate::audio_host::worker::tests::count_allocations(|| {
                graph.observe_applications();
            });
            assert_eq!(allocations, 0, "idle application observation allocated");
            graph
                .route_application(generation.revision, application, SourceId::new(3))
                .expect("move grouped streams");
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                graph.iterate(Duration::from_millis(10));
                let observed = graph.applications();
                if let ApplicationSnapshot::Ready {
                    applications,
                    route: Some(ApplicationRoute::Verified { source, .. }),
                    ..
                } = &observed
                {
                    assert_eq!(*source, SourceId::new(3));
                    assert_eq!(applications[0].source, Some(SourceId::new(3)));
                    assert_eq!(applications[0].streams, 2);
                    break;
                }
                assert!(Instant::now() < deadline, "private move failed: {observed:?}");
            }
            assert!(!graph.diagnostics().failed, "routing interrupted the mixer callback");
            server.disable_stream_moves();
            let deadline = Instant::now() + Duration::from_secs(2);
            let revision = loop {
                graph.iterate(Duration::from_millis(10));
                if let ApplicationSnapshot::Ready {
                    generation,
                    movement: ApplicationMovement::Disabled,
                    ..
                } = graph.applications()
                {
                    break generation.revision;
                }
                assert!(Instant::now() < deadline, "private policy setting did not arrive");
            };
            assert!(
                graph
                    .route_application(revision, application, librewave_core::SYSTEM_SOURCE_ID)
                    .is_err()
            );
            drop(players);
            graph.teardown().expect("remove private graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; tests saved targets only in a private PipeWire/WirePlumber session"]
        fn private_application_target_survives_stream_graph_and_policy_restart() {
            use librewave_core::{ApplicationRoute, ApplicationSnapshot, SourceId};
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 31);
            let mut policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            endpoints.push(EndpointId::Input { source: SourceId::new(3) });
            let plans = endpoint_plans(&endpoints).expect("input plans");
            let mut graph = application_graph(&plans);
            let player = application_player(&server, Some("librewave.system"));
            let (revision, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            graph.route_application(revision, application, SourceId::new(3)).expect("move");
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                graph.iterate(Duration::from_millis(10));
                if matches!(graph.applications(), ApplicationSnapshot::Ready { route: Some(ApplicationRoute::Verified { source, .. }), .. } if source == SourceId::new(3))
                {
                    break;
                }
                assert!(Instant::now() < deadline, "move not verified: {:?}", graph.applications());
            }
            let state_file = server.root.join("state/wireplumber/stream-properties");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                graph.iterate(Duration::from_millis(10));
                if fs::read_to_string(&state_file).is_ok_and(|s| {
                    s.contains("org.librewave.PersistencePlayer") && s.contains("librewave.input.3")
                }) {
                    break;
                }
                assert!(Instant::now() < deadline, "WirePlumber did not save the assigned target");
            }
            drop(player);
            wait_no_applications(&mut graph);
            let player = application_player(&server, None);
            wait_application(&mut graph, Some(SourceId::new(3)));
            drop(player);
            wait_no_applications(&mut graph);
            let old_serial = graph
                .inner
                .registry_state
                .borrow()
                .application_view(&plans)
                .2
                .into_iter()
                .find(|s| s.0 == SourceId::new(3))
                .expect("old input")
                .2;
            graph.teardown().expect("release graph");
            drop(graph);
            drop(policy);
            policy = server.start_wireplumber();
            let mut graph = application_graph(&plans);
            let player = application_player(&server, None);
            wait_application(&mut graph, Some(SourceId::new(3)));
            let new_serial = graph
                .inner
                .registry_state
                .borrow()
                .application_view(&plans)
                .2
                .into_iter()
                .find(|s| s.0 == SourceId::new(3))
                .expect("new input")
                .2;
            assert_ne!(
                old_serial, new_serial,
                "restoration must resolve the new incarnation by name"
            );
            assert!(!graph.diagnostics().failed);
            drop(player);
            wait_no_applications(&mut graph);
            graph.teardown().expect("release rebuilt graph");
            drop(policy);
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; relaunches a silent player in a private policy session"]
        fn private_application_relaunch_between_graph_polls_is_observed() {
            use librewave_core::SourceId;
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 32);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            endpoints.push(EndpointId::Input { source: SourceId::new(3) });
            let plans = endpoint_plans(&endpoints).expect("input plans");
            let mut graph = application_graph(&plans);
            let player = application_player(&server, Some("librewave.system"));
            let (revision, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            let wait_stream = |present| {
                let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
                loop {
                    graph.inner.main_loop.loop_().iterate(Timeout::Finite(LOOP_ITERATION));
                    let state = graph.inner.registry_state.borrow();
                    if state
                        .nodes
                        .values()
                        .any(|node| node.media_class.as_deref() == Some("Stream/Output/Audio"))
                        == present
                    {
                        return;
                    }
                    assert!(Instant::now() < deadline, "player registry change timed out");
                }
            };
            drop(player);
            wait_stream(false);
            let player = application_player(&server, Some("librewave.system"));
            wait_stream(true);
            let (next, relaunched) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            assert_eq!(relaunched, application);
            assert!(graph.route_application(revision, application, SourceId::new(3)).is_err());
            graph.route_application(next, relaunched, SourceId::new(3)).expect("route new stream");
            wait_application(&mut graph, Some(SourceId::new(3)));
            drop(player);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; routes a silent player in a private policy session"]
        fn private_assignment_updates_reach_an_idle_player() {
            use librewave_core::{
                ApplicationAssignment, ApplicationRoute, ApplicationSnapshot, SourceId,
            };
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 33);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            let input = SourceId::new(3);
            endpoints.push(EndpointId::Input { source: input });
            let plans = endpoint_plans(&endpoints).expect("input plans");
            let mut graph = application_graph(&plans);
            let player = application_player(&server, Some("librewave.system"));
            let (_, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            for target in [input, SYSTEM_SOURCE_ID] {
                let rules = [ApplicationAssignment { application, source: target }];
                graph.assignments_changed(&rules);
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    graph.reconcile_assignments(&rules);
                    let ((), allocations) =
                        crate::audio_host::worker::tests::count_allocations(|| {
                            graph.reconcile_assignments(&rules);
                        });
                    assert_eq!(allocations, 0, "pending assignment allocated");
                    graph.iterate(LOOP_ITERATION);
                    if matches!(graph.applications(), ApplicationSnapshot::Ready {
                        route: Some(ApplicationRoute::Verified { source, .. }), ..
                    } if source == target)
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "route unverified: {:?}",
                        graph.applications()
                    );
                }
                graph.reconcile_assignments(&rules);
                let ((), allocations) = crate::audio_host::worker::tests::count_allocations(|| {
                    graph.reconcile_assignments(&rules);
                });
                assert_eq!(allocations, 0, "idle routing allocated");
            }
            drop(player);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private policy session"]
        fn private_first_selection_survives_player_startup() {
            use librewave_core::SourceId;
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 43);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            let input = SourceId::new(3);
            endpoints.push(EndpointId::Input { source: input });
            let mut graph = application_graph(&endpoint_plans(&endpoints).expect("input plans"));
            let player = application_player(&server, Some("librewave.system"));
            let (revision, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            run_cycles(&mut graph, 8);
            graph.route_application(revision, application, input).expect("move active player");
            wait_application(&mut graph, Some(input));
            drop(player);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private policy session"]
        fn private_observer_does_not_interrupt_a_player_move() {
            use librewave_core::SourceId;
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 42);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            let input = SourceId::new(3);
            endpoints.push(EndpointId::Input { source: input });
            let mut graph = application_graph(&endpoint_plans(&endpoints).expect("input plans"));
            let player = application_player(&server, Some("librewave.system"));
            wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            run_cycles(&mut graph, 8);
            let (revision, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            assert!(
                server
                    .command("pw-cli")
                    .args(["ls", "Node"])
                    .stdout(Stdio::null())
                    .status()
                    .expect("inspect private nodes")
                    .success()
            );
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("observe client exit");
            graph.route_application(revision, application, input).expect("move active player");
            wait_application(&mut graph, Some(input));
            drop(player);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private policy session"]
        fn private_player_parameter_change_keeps_a_move_valid() {
            use librewave_core::SourceId;
            use pw::spa::{
                param::ParamType,
                pod::{Pod, Property, Value, serialize::PodSerializer},
            };
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 41);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            let input = SourceId::new(3);
            endpoints.push(EndpointId::Input { source: input });
            let mut graph = application_graph(&endpoint_plans(&endpoints).expect("input plans"));
            let player = application_player(&server, Some("librewave.system"));
            wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            roundtrip(&graph.inner.main_loop, &graph.inner.core)
                .expect("observe initial stream properties");
            let (revision, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            let (_, node) = graph.application_nodes.values().next().expect("bound player");
            let changed = Rc::new(Cell::new(false));
            let seen = Rc::clone(&changed);
            let listener = node
                .add_listener_local()
                .info(move |info| {
                    if info.change_mask().contains(pw::node::NodeChangeMask::PARAMS) {
                        seen.set(true);
                    }
                })
                .register();
            let mute = pw::spa::pod::object!(
                pw::spa::utils::SpaTypes::ObjectParamProps,
                ParamType::Props,
                Property::new(pw::spa::sys::SPA_PROP_mute, Value::Bool(true))
            );
            let bytes =
                PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(mute))
                    .expect("serialize mute")
                    .0
                    .into_inner();
            node.set_param(ParamType::Props, 0, Pod::from_bytes(&bytes).expect("mute"));
            let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
            while !changed.get() {
                graph.iterate(LOOP_ITERATION);
                assert!(Instant::now() < deadline, "player parameter update");
            }
            drop(listener);
            graph.route_application(revision, application, input).expect("move muted player");
            wait_application(&mut graph, Some(input));
            drop(player);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; uses a private policy session"]
        fn private_assignment_waits_until_the_whole_group_can_be_observed() {
            use librewave_core::{ApplicationAssignment, ApplicationSnapshot, SourceId};
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 34);
            let _policy = server.start_wireplumber();
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            let input = SourceId::new(3);
            endpoints.push(EndpointId::Input { source: input });
            let plans = endpoint_plans(&endpoints).expect("input plans");
            let mut graph = application_graph(&plans);
            let player = application_player(&server, Some("librewave.system"));
            let (_, application) = wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            let rules = [ApplicationAssignment { application, source: input }];
            let mut peers =
                extra_streams(&graph, "org.librewave.PersistencePlayer", applications::MAX_STREAMS);
            let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
            let revision = loop {
                graph.iterate(LOOP_ITERATION);
                if let ApplicationSnapshot::Ready {
                    generation,
                    applications,
                    unidentified_streams: 1,
                    ..
                } = graph.applications()
                    && let [group] = applications.as_slice()
                    && group.id == application
                    && group.streams == applications::MAX_STREAMS
                {
                    break generation.revision;
                }
                assert!(Instant::now() < deadline, "stream group did not reach the limit");
            };
            let error = graph
                .route_application(revision, application, input)
                .expect_err("partial manual move");
            assert!(error.contains("limit"));
            graph.reconcile_assignments(&rules);
            assert!(matches!(graph.applications(), ApplicationSnapshot::Ready { route: None, .. }));
            assert_eq!(graph.application_nodes.len(), applications::MAX_STREAMS);
            let waiting = peers
                .iter()
                .find(|peer| !graph.application_nodes.contains_key(&peer.node_id()))
                .expect("unbound peer")
                .node_id();
            let observed = peers
                .iter()
                .position(|peer| graph.application_nodes.contains_key(&peer.node_id()))
                .expect("observed peer");
            drop(peers.swap_remove(observed));
            let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
            while !graph.application_nodes.contains_key(&waiting) {
                graph.iterate(LOOP_ITERATION);
                assert!(Instant::now() < deadline, "waiting stream was never bound");
            }
            graph.reconcile_assignments(&rules);
            let ApplicationSnapshot::Ready { generation, route, .. } = graph.applications() else {
                panic!("application snapshot")
            };
            assert_eq!(route, None);
            let error = graph
                .route_application(generation.revision, application, input)
                .expect_err("move before initial stream info");
            assert!(error.contains("observed"));
            drop(peers);
            wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            graph.reconcile_assignments(&rules);
            let (revision, _) = wait_application(&mut graph, Some(input));
            graph.route_application(revision, application, SYSTEM_SOURCE_ID).expect("manual move");
            wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));

            let others = extra_streams(&graph, "org.librewave.Other", applications::MAX_STREAMS);
            let wait_for_stream_count = |graph: &mut ActiveGraph<LayoutProbe>, count| {
                let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
                loop {
                    graph.iterate(LOOP_ITERATION);
                    if graph
                        .inner
                        .registry_state
                        .borrow()
                        .nodes
                        .values()
                        .filter(|node| node.media_class.as_deref() == Some("Stream/Output/Audio"))
                        .count()
                        == count
                    {
                        return;
                    }
                    assert!(Instant::now() < deadline, "expected {count} playback streams");
                }
            };
            wait_for_stream_count(&mut graph, applications::MAX_STREAMS + 1);
            graph.assignments_changed(&[]);
            graph.reconcile_assignments(&[]);
            graph.assignments_changed(&rules);
            graph.reconcile_assignments(&rules);
            drop(others);
            wait_for_stream_count(&mut graph, 1);
            wait_application(&mut graph, Some(SYSTEM_SOURCE_ID));
            graph.reconcile_assignments(&rules);
            wait_application(&mut graph, Some(input));
            drop(player);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private policy session"]
        fn private_idle_client_changes_leave_routing_observations_valid() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(128, 40);
            let _policy = server.start_wireplumber();
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoint plans");
            let mut graph = application_graph(&plans);
            let peers = extra_streams(&graph, "org.librewave.Ephemeral", 1);
            wait_application(&mut graph, None);
            let idle_client = {
                let id = graph.application_clients.keys().next().expect("observed client");
                let state = graph.inner.registry_state.borrow();
                graph
                    .inner
                    .registry
                    .bind::<pw::client::Client, _>(&state.objects[id])
                    .expect("bind private stream owner")
            };
            drop(peers);
            wait_no_applications(&mut graph);

            let after_close = graph.applications();
            idle_client.update_properties(
                pw::properties::properties! { "application.name" => "Inactive" }.as_ref(),
            );
            roundtrip(&graph.inner.main_loop, &graph.inner.core)
                .expect("publish inactive client change");
            assert_eq!(graph.applications(), after_close);
            graph.teardown().expect("release private graph");
        }

        fn extra_streams(
            graph: &ActiveGraph<LayoutProbe>,
            application: &str,
            count: usize,
        ) -> Vec<TestPeer> {
            let driver = graph.node_ids().expect("graph nodes")[0];
            let mut peers = Vec::new();
            for i in 0..count {
                let mut properties = producer_properties("private.peer");
                properties.insert("node.name", format!("private.peer.{i}"));
                properties.insert("media.class", "Stream/Output/Audio");
                properties.insert("application.id", application);
                properties.insert("node.autoconnect", "false");
                let mut peer = TestPeer::new(
                    &graph.inner.core,
                    "private peer",
                    properties,
                    TestPeerMode::Producer,
                    driver,
                    graph.inner.quantum,
                )
                .expect("create stream");
                peer.add_port(0, true, "test_system_FL", "FL").expect("left");
                peer.add_port(1, true, "test_system_FR", "FR").expect("right");
                peer.connect_inactive().expect("connect stream");
                peers.push(peer);
            }
            peers
        }

        fn application_graph(plans: &[EndpointPlan]) -> ActiveGraph<LayoutProbe> {
            InactiveGraph::construct(
                REMOTE,
                plans,
                NonZeroU32::new(128).expect("quantum"),
                AdapterPortMode::WirePlumber,
                LayoutProbe { sources: 2, cycles: Arc::new(AtomicU64::new(0)) },
            )
            .expect("private graph")
            .activate()
            .expect("activate private graph")
        }

        fn application_player(server: &PrivatePipeWire, target: Option<&str>) -> TestChild {
            let mut command = server.command("pw-play");
            command.args([
                "--raw",
                "--rate",
                "48000",
                "--channels",
                "2",
                "--format",
                "s16",
                "--properties",
                "application.id=org.librewave.PersistencePlayer application.name=PersistencePlayer",
            ]);
            if let Some(target) = target {
                command.args(["--target", target]);
            }
            TestChild(
                command
                    .arg("/dev/zero")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("silent private stream"),
            )
        }

        fn wait_application(
            graph: &mut ActiveGraph<LayoutProbe>,
            source: Option<librewave_core::SourceId>,
        ) -> (u64, librewave_core::ApplicationId) {
            use librewave_core::{ApplicationMovement, ApplicationSnapshot};
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                graph.iterate(Duration::from_millis(10));
                if let ApplicationSnapshot::Ready {
                    generation,
                    applications,
                    movement: ApplicationMovement::Allowed,
                    ..
                } = graph.applications()
                    && let [application] = applications.as_slice()
                    && application.source == source
                    && application.streams == 1
                {
                    return (generation.revision, application.id);
                }
                assert!(
                    Instant::now() < deadline,
                    "application did not reach target: {:?}",
                    graph.applications()
                );
            }
        }

        fn wait_no_applications(graph: &mut ActiveGraph<LayoutProbe>) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                graph.iterate(Duration::from_millis(10));
                if matches!(graph.applications(), librewave_core::ApplicationSnapshot::Ready { applications, .. } if applications.is_empty())
                {
                    break;
                }
                assert!(Instant::now() < deadline, "private stream remained");
            }
        }

        struct TestChild(Child);

        impl Drop for TestChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        impl PrivatePipeWire {
            fn start(quantum: u32, cycle: u32) -> Self {
                Self::start_with_metadata(quantum, cycle, false)
            }
            fn start_with_metadata(quantum: u32, cycle: u32, metadata: bool) -> Self {
                require_program("pipewire");
                require_program("pw-cli");
                require_program("pw-metadata");
                let root = std::env::temp_dir().join(format!(
                    "librewave-pipewire-integration-{}-{quantum}-{cycle}",
                    std::process::id()
                ));
                if root.exists() {
                    fs::remove_dir_all(&root)
                        .expect("remove stale private PipeWire test directory");
                }
                let config = root.join("config/pipewire");
                let runtime = root.join("runtime");
                fs::create_dir_all(&config).expect("create private PipeWire config directory");
                fs::create_dir_all(&runtime).expect("create private PipeWire runtime directory");
                let mut config_text = server_config(quantum);
                if metadata {
                    config_text.push_str("\ncontext.objects = [ { factory = metadata args = { metadata.name = default } } ]\n");
                }
                fs::write(config.join("proof-server.conf"), config_text)
                    .expect("write private PipeWire server config");
                fs::write(config.join("proof-client.conf"), client_config())
                    .expect("write private PipeWire client config");
                let log = fs::File::create(root.join("pipewire.log"))
                    .expect("create private PipeWire log");
                let mut child = Command::new("pipewire")
                    .arg("-c")
                    .arg("proof-server.conf")
                    .env("XDG_CONFIG_HOME", root.join("config"))
                    .env("XDG_RUNTIME_DIR", &runtime)
                    .env("PIPEWIRE_RUNTIME_DIR", &runtime)
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(log))
                    .spawn()
                    .expect("start private PipeWire daemon");
                let socket = runtime.join(REMOTE);
                let deadline = Instant::now() + Duration::from_secs(3);
                while !socket.exists() {
                    if let Some(status) = child.try_wait().expect("inspect private PipeWire daemon")
                    {
                        panic!("private PipeWire daemon exited before startup: {status}");
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("private PipeWire socket did not appear");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let variables = [
                    ("XDG_CONFIG_HOME", root.join("config").into_os_string()),
                    ("XDG_RUNTIME_DIR", runtime.clone().into_os_string()),
                    ("PIPEWIRE_RUNTIME_DIR", runtime.into_os_string()),
                    ("PIPEWIRE_CONFIG_NAME", "proof-client.conf".into()),
                    ("PIPEWIRE_REMOTE", REMOTE.into()),
                ];
                let prior_environment =
                    variables.iter().map(|(name, _)| (*name, std::env::var_os(name))).collect();
                for (name, value) in variables {
                    // SAFETY: this ignored integration test is required to run
                    // alone. It changes the environment before it creates any
                    // PipeWire client or helper thread.
                    unsafe { std::env::set_var(name, value) };
                }
                Self { child, root, prior_environment }
            }

            fn force_quantum(&self, frames: u32) {
                let status = self
                    .command("pw-metadata")
                    .args([
                        "--remote",
                        REMOTE,
                        "--name",
                        "settings",
                        "0",
                        "clock.force-quantum",
                        &frames.to_string(),
                    ])
                    .status()
                    .expect("request forced quantum change");
                assert!(status.success(), "pw-metadata rejected forced quantum change");
            }

            fn disable_stream_moves(&self) {
                let status = self
                    .command("pw-metadata")
                    .args([
                        "-n",
                        "sm-settings",
                        "0",
                        "linking.allow-moving-streams",
                        "false",
                        "Spa:String:JSON",
                    ])
                    .stdout(Stdio::null())
                    .status()
                    .expect("disable private movement");
                assert!(status.success());
            }

            fn command(&self, program: &str) -> Command {
                let mut command = Command::new(program);
                command
                    .env("XDG_CONFIG_HOME", self.root.join("config"))
                    .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
                    .env("PIPEWIRE_RUNTIME_DIR", self.root.join("runtime"))
                    .env("PIPEWIRE_CONFIG_NAME", "proof-client.conf")
                    .env("PIPEWIRE_REMOTE", REMOTE);
                command
            }

            fn start_wireplumber(&self) -> TestChild {
                require_program("wireplumber");
                let log = fs::File::create(self.root.join("wireplumber.log"))
                    .expect("create private WirePlumber log");
                TestChild(
                    self.command("wireplumber")
                        .args(["-p", "policy"])
                        .env("XDG_DATA_HOME", self.root.join("data"))
                        .env("XDG_STATE_HOME", self.root.join("state"))
                        .env("XDG_CACHE_HOME", self.root.join("cache"))
                        .stdout(Stdio::null())
                        .stderr(Stdio::from(log))
                        .spawn()
                        .expect("start private WirePlumber"),
                )
            }
        }

        impl Drop for PrivatePipeWire {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                for (name, value) in self.prior_environment.drain(..) {
                    // SAFETY: the integration test still runs alone and all
                    // PipeWire clients have already been destroyed.
                    unsafe {
                        if let Some(value) = value {
                            std::env::set_var(name, value);
                        } else {
                            std::env::remove_var(name);
                        }
                    }
                }
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        fn require_program(program: &str) {
            assert!(
                Command::new(program)
                    .arg("--version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok(),
                "{program} is required for the explicit PipeWire integration test"
            );
        }

        fn server_config(quantum: u32) -> String {
            format!(
                r"context.properties = {{
    core.daemon = true
    core.name = {REMOTE}
    default.clock.rate = 48000
    default.clock.allowed-rates = [ 48000 ]
    default.clock.quantum = {quantum}
    default.clock.min-quantum = 32
    default.clock.max-quantum = 1024
    default.clock.quantum-limit = 1024
    settings.check-quantum = true
    settings.check-rate = true
}}
context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}}
context.modules = [
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-metadata }}
    {{ name = libpipewire-module-spa-node-factory }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-client-device }}
    {{ name = libpipewire-module-access args = {{ access.socket = {{ {REMOTE} = unrestricted }} }} }}
    {{ name = libpipewire-module-adapter }}
    {{ name = libpipewire-module-link-factory }}
    {{ name = libpipewire-module-session-manager }}
]
"
            )
        }

        fn client_config() -> &'static str {
            r"context.properties = {}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
]
"
        }

        fn producer_properties(name: &'static str) -> pw::properties::PropertiesBox {
            pw::properties::properties! {
                *pw::keys::NODE_NAME => name,
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Test",
                *pw::keys::MEDIA_ROLE => "Test",
                *pw::keys::NODE_GROUP => "librewave.integration.peers",
                "node.sync-group" => "librewave.graph",
                *pw::keys::NODE_DRIVER => "false",
                "node.want-driver" => "true",
                *pw::keys::NODE_PAUSE_ON_IDLE => "false",
                "node.suspend-on-idle" => "false"
            }
        }

        fn run_cycles<P: GraphProcessor>(graph: &mut ActiveGraph<P>, count: u64) {
            let target = graph.diagnostics().process_cycles + count;
            let deadline = Instant::now() + Duration::from_secs(3);
            while graph.diagnostics().process_cycles < target && !graph.diagnostics().failed {
                assert!(Instant::now() < deadline, "PipeWire graph did not process {count} cycles");
                graph.iterate(Duration::from_millis(10));
            }
        }

        struct SystemLevels(Arc<[std::sync::atomic::AtomicU32; 2]>);

        impl GraphProcessor for SystemLevels {
            fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
                for (peak, samples) in self.0.iter().zip([block.system.left, block.system.right]) {
                    let value =
                        samples.iter().fold(0.0_f32, |value, sample| value.max(sample.abs()));
                    peak.store(value.to_bits(), Ordering::Relaxed);
                }
                block.microphone.left.fill(0.0);
                block.microphone.right.fill(0.0);
                block.monitor.left.fill(0.0);
                block.monitor.right.fill(0.0);
                block.stream.left.fill(0.0);
                block.stream.right.fill(0.0);
                Ok(())
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; uses a private policy session without USB, ALSA, or desktop services"]
        fn private_desktop_defaults_wait_for_the_policy_session() {
            use crate::desktop_defaults::{DesktopDefaultStore, PipeWireDesktopDefaults};
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 8);
            std::thread::scope(|scope| {
                let policy = scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(150));
                    server.start_wireplumber()
                });
                let mut store = PipeWireDesktopDefaults;
                let defaults = store.read().expect("wait for policy metadata publication");
                assert_eq!(defaults, librewave_core::DesktopDefaults::default());
                let _policy = policy.join().expect("policy helper completed");
                assert!(store.read().is_ok());
            });
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; delays only a private WirePlumber process without USB or ALSA"]
        fn private_desktop_defaults_wait_for_policy_acknowledgement() {
            use crate::desktop_defaults::{DesktopDefaultStore, PipeWireDesktopDefaults};
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 11);
            let policy = server.start_wireplumber();
            let mut store = PipeWireDesktopDefaults;
            let original = store.read().expect("private policy defaults");
            for selecting in [true, false] {
                let pid = policy.0.id().to_string();
                assert!(
                    Command::new("kill")
                        .args(["-STOP", &pid])
                        .status()
                        .expect("pause private policy")
                        .success()
                );
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(150));
                        assert!(
                            Command::new("kill")
                                .args(["-CONT", &pid])
                                .status()
                                .expect("resume private policy")
                                .success()
                        );
                    });
                    if selecting {
                        let selected = store.select().expect("wait for selection acknowledgement");
                        assert_eq!(selected.configured_sink.as_deref(), Some("librewave.system"));
                        assert_eq!(
                            selected.configured_source.as_deref(),
                            Some("librewave.microphone")
                        );
                    } else {
                        let restored =
                            store.restore(&original).expect("wait for restoration acknowledgement");
                        assert_eq!(restored.configured_sink, original.configured_sink);
                        assert_eq!(restored.configured_source, original.configured_source);
                    }
                });
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private policy session without USB or ALSA"]
        fn private_desktop_defaults_reject_a_retired_policy() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 19);
            let policy = server.start_wireplumber();
            crate::desktop_defaults::tests::check_retired_defaults(|| drop(policy));
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; private policy session without USB or ALSA"]
        fn private_desktop_defaults_reject_a_second_provider() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let _server = PrivatePipeWire::start_with_metadata(256, 20, true);
            crate::desktop_defaults::tests::check_ambiguous_defaults();
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; uses a private metadata server without USB, ALSA, or desktop services"]
        fn private_desktop_defaults_are_selected_and_restored() {
            use crate::desktop_defaults::{DesktopDefaultStore, PipeWireDesktopDefaults};
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start_with_metadata(256, 7, true);
            let mut store = PipeWireDesktopDefaults;
            let original = store.read().expect("read automatic defaults");
            assert_eq!(original.configured_sink, None);
            assert_eq!(original.configured_source, None);
            let selected = store.select().expect("select software endpoints");
            assert_eq!(selected.configured_sink.as_deref(), Some("librewave.system"));
            assert_eq!(selected.configured_source.as_deref(), Some("librewave.microphone"));
            let status = server
                .command("pw-metadata")
                .args([
                    "-n",
                    "default",
                    "0",
                    "default.configured.audio.source",
                    r#"{"name":"new-user-choice"}"#,
                    "Spa:String:JSON",
                ])
                .stdout(Stdio::null())
                .status()
                .expect("private user choice");
            assert!(status.success());
            let restored = store.restore(&original).expect("restore automatic selection");
            assert_eq!(restored.configured_sink, None);
            assert_eq!(restored.configured_source.as_deref(), Some("new-user-choice"));
            assert_eq!(store.restore(&original).expect("repeat restoration"), restored);
            let recovered = store.recover().expect("recover missing defaults");
            assert_eq!(recovered.configured_sink.as_deref(), Some("librewave.system"));
            assert_eq!(recovered.configured_source.as_deref(), Some("new-user-choice"));
            assert_eq!(store.restore(&original).expect("restore recovered defaults"), restored);
            assert_eq!(
                crate::desktop_defaults::audio_endpoints().expect("inspect private nodes"),
                [] as [String; 0]
            );
        }

        fn connect_stereo_producer<P: GraphProcessor>(
            graph: &ActiveGraph<P>,
            target: u32,
        ) -> (TestPeer, Vec<pw::link::Link>) {
            let mut producer = TestPeer::new(
                &graph.inner.core,
                "Stereo producer",
                producer_properties("librewave.integration.producer"),
                TestPeerMode::Producer,
                graph.node_ids().expect("driver")[0],
                graph.inner.quantum,
            )
            .expect("create stereo producer");
            producer.add_port(0, true, "test_system_FL", "FL").expect("producer FL");
            producer.add_port(1, true, "test_system_FR", "FR").expect("producer FR");
            producer.connect_inactive().expect("connect producer");
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("observe producer");
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("observe producer ports");
            let links: Vec<_> = ["FL", "FR"]
                .into_iter()
                .map(|channel| {
                    let state = graph.inner.registry_state.borrow();
                    create_link(
                        &graph.inner.core,
                        state
                            .port_id(producer.node_id(), "out", &format!("test_system_{channel}"))
                            .expect("producer port"),
                        state
                            .port_id(target, "in", &format!("playback_{channel}"))
                            .expect("input port"),
                    )
                    .expect("link stereo producer")
                })
                .collect();
            producer.set_active(true).expect("activate producer");
            (producer, links)
        }

        fn disconnect_stereo_producer<P: GraphProcessor>(
            graph: &ActiveGraph<P>,
            mut producer: TestPeer,
            links: Vec<pw::link::Link>,
        ) {
            producer.set_active(false).expect("deactivate producer");
            drop(links);
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("detach producer");
        }

        struct NamedInputLatency(Arc<std::sync::atomic::AtomicU32>);

        impl GraphProcessor for NamedInputLatency {
            fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
                let input = block.additional[0].signal;
                let latency = stereo_latency(
                    block.timing.position,
                    block.timing.quantum,
                    input.left,
                    input.right,
                );
                let previous = self.0.load(Ordering::Relaxed);
                if previous != u32::MAX && latency != Some(previous) {
                    return Err(ProcessFault::SystemLatency);
                }
                if let Some(frames) = latency {
                    self.0.store(frames, Ordering::Relaxed);
                }
                for output in [block.microphone, block.monitor, block.stream] {
                    output.left.fill(0.0);
                    output.right.fill(0.0);
                }
                Ok(())
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and a private graph"]
        fn private_named_input_keeps_stereo_timing_across_renames() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let _server = PrivatePipeWire::start(256, 82);
            let source = librewave_core::SourceId::new(3);
            let mut endpoints = DELIBERATE_ENDPOINTS.to_vec();
            endpoints.push(EndpointId::Input { source });
            let latency = Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &endpoint_plans(&endpoints).expect("plans"),
                NonZeroU32::new(256).expect("quantum"),
                AdapterPortMode::SelfConfigured,
                NamedInputLatency(Arc::clone(&latency)),
            )
            .expect("graph")
            .activate()
            .expect("activate");
            let name = "librewave.input.3";
            let id = graph.inner.registry_state.borrow().node_id(name).expect("named sink");
            let (producer, links) = connect_stereo_producer(&graph, id);
            let deadline = Instant::now() + Duration::from_secs(3);
            while latency.load(Ordering::Relaxed) == u32::MAX {
                assert!(
                    !graph.diagnostics().failed && Instant::now() < deadline,
                    "no stereo input: {:?}",
                    producer.diagnostics()
                );
                graph.iterate(Duration::from_millis(10));
            }
            run_cycles(&mut graph, 16);
            assert!(!graph.diagnostics().failed, "initial timing fault");
            let frames = graph.inner.quantum.get();
            let delay = latency.load(Ordering::Relaxed);
            assert!(delay == frames || delay == 2 * frames, "initial stereo delay: {delay} frames");
            let original = graph.check_input_name(name, "LibreWave Input 3");
            assert_eq!(original.1.len(), 4);

            for n in 0..16 {
                let label = format!("LibreWave Game {n}");
                graph.rename_input(source, label.clone()).expect("rename");
                assert_eq!(graph.check_input_name(name, &label), original);

                run_cycles(&mut graph, 8);
                assert!(
                    !graph.diagnostics().failed,
                    "cycle {n} dropped stereo data or shifted timing"
                );
            }
            disconnect_stereo_producer(&graph, producer, links);
            graph.teardown().expect("release graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and PipeWire runtime tools"]
        fn private_system_volume_and_mute_reach_mixer() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 10);
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let peaks = Arc::new(std::array::from_fn(|_| std::sync::atomic::AtomicU32::new(0)));
            let quantum = NonZeroU32::new(256).expect("fixed quantum");
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                quantum,
                AdapterPortMode::SelfConfigured,
                SystemLevels(Arc::clone(&peaks)),
            )
            .expect("construct volume graph")
            .activate()
            .expect("activate volume graph");
            let system = graph.node_ids().expect("graph ids")[0];
            let (producer, links) = connect_stereo_producer(&graph, system);
            for (props, bounds) in [
                ("{ channelVolumes = [ 1.0 1.0 ] mute = false }", [(0.25, 0.5), (0.375, 0.625)]),
                (
                    "{ channelVolumes = [ 0.25 0.5 ] mute = false }",
                    [(0.0625, 0.125), (0.1875, 0.3125)],
                ),
                ("{ mute = true }", [(0.0, 0.0), (0.0, 0.0)]),
                ("{ mute = false }", [(0.0625, 0.125), (0.1875, 0.3125)]),
            ] {
                let status = server
                    .command("pw-cli")
                    .args(["set-param", &system.to_string(), "Props", props])
                    .output()
                    .expect("set System software controls");
                assert!(status.status.success(), "software control rejected: {status:?}");
                run_cycles(&mut graph, 32);
                assert!(!graph.diagnostics().failed, "volume change faulted graph");
                for (peak, (minimum, maximum)) in peaks.iter().zip(bounds) {
                    let observed = f32::from_bits(peak.load(Ordering::Relaxed));
                    assert!(
                        (minimum..=maximum).contains(&observed),
                        "{props}: expected {minimum}..={maximum}, observed {observed}"
                    );
                }
            }
            disconnect_stereo_producer(&graph, producer, links);
            graph.teardown().expect("tear down volume graph");
        }

        struct ConstantSources;

        impl GraphProcessor for ConstantSources {
            fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
                for output in [block.microphone, block.monitor, block.stream] {
                    output.left.fill(0.25);
                    output.right.fill(-0.5);
                }
                Ok(())
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and a private policy session"]
        fn private_source_levels_reach_recording_clients() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            require_program("pw-record");
            let server = PrivatePipeWire::start(256, 42);
            let _policy = server.start_wireplumber();
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                NonZeroU32::new(256).expect("fixed quantum"),
                AdapterPortMode::WirePlumber,
                ConstantSources,
            )
            .expect("construct graph")
            .activate()
            .expect("activate graph");
            let ids = graph.node_ids().expect("graph ids");
            let path = server.root.join("source-levels.raw");
            let recorded_frames = || fs::metadata(&path).expect("signal size").len() / 8;
            for (plan, id) in plans[1..4].iter().zip(&ids[1..4]) {
                let _recorder = TestChild(
                    server
                        .command("pw-record")
                        .args([
                            "--target",
                            &plan.node_name,
                            "--raw",
                            "--rate",
                            "48000",
                            "--channels",
                            "2",
                            "--format",
                            "f32",
                            "-",
                        ])
                        .stdout(fs::File::create(&path).expect("private signal"))
                        .spawn()
                        .expect("record virtual source"),
                );
                for (props, expected) in [
                    ("{ channelVolumes = [ 1.0 1.0 ] mute = false }", [0.25, -0.5]),
                    ("{ channelVolumes = [ 0.25 0.5 ] }", [0.0625, -0.25]),
                    ("{ mute = true }", [0.0, 0.0]),
                    ("{ mute = false }", [0.0625, -0.25]),
                ] {
                    let changed = server
                        .command("pw-cli")
                        .args(["set-param", &id.to_string(), "Props", props])
                        .output()
                        .expect("source properties");
                    assert!(changed.status.success());
                    let target_frames = recorded_frames() + 8_192;
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while recorded_frames() < target_frames {
                        graph.iterate(Duration::from_millis(10));
                        assert!(
                            !graph.diagnostics().failed && Instant::now() < deadline,
                            "no source signal"
                        );
                    }
                    let data = fs::read(&path).expect("generated stereo samples");
                    for frame in data.as_chunks::<8>().0.iter().rev().take(1_024) {
                        let observed = frame.as_chunks::<4>().0;
                        for (channel, sample) in observed.iter().zip(expected) {
                            let actual = f32::from_ne_bytes(*channel);
                            assert!(
                                (actual - sample).abs() < 1e-5,
                                "{} {props} expected {sample}, got {actual}",
                                plan.node_name
                            );
                        }
                    }
                }
            }
            graph.teardown().expect("tear down source graph");
        }

        fn assert_driver_stable<P: GraphProcessor>(graph: &ActiveGraph<P>, plans: &[EndpointPlan]) {
            let ids = graph.node_ids().expect("stable graph node ids");
            validate_drivers(
                &graph.inner.main_loop,
                &graph.inner.core,
                &graph.inner.registry,
                &graph.inner.registry_state,
                &ids,
                plans,
            )
            .expect("System remains the driver for all five nodes");
        }

        fn create_peer_links<P: GraphProcessor>(
            graph: &mut ActiveGraph<P>,
            producer: &TestPeer,
            consumer: &TestPeer,
        ) -> Vec<pw::link::Link> {
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("observe test peer ports");
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("observe test peer ports");
            let [system, microphone, monitor, stream, _filter] =
                graph.node_ids().expect("integration graph node ids");
            let state = graph.inner.registry_state.borrow();
            let links = [
                (
                    state.port_id(producer.node_id(), "out", "test_system_FL"),
                    state.port_id(system, "in", "playback_FL"),
                ),
                (
                    state.port_id(producer.node_id(), "out", "test_system_FR"),
                    state.port_id(system, "in", "playback_FR"),
                ),
                (
                    state.port_id(microphone, "out", "capture_FL"),
                    state.port_id(consumer.node_id(), "in", "test_microphone_FL"),
                ),
                (
                    state.port_id(microphone, "out", "capture_FR"),
                    state.port_id(consumer.node_id(), "in", "test_microphone_FR"),
                ),
                (
                    state.port_id(monitor, "out", "capture_FL"),
                    state.port_id(consumer.node_id(), "in", "test_monitor_FL"),
                ),
                (
                    state.port_id(monitor, "out", "capture_FR"),
                    state.port_id(consumer.node_id(), "in", "test_monitor_FR"),
                ),
                (
                    state.port_id(stream, "out", "capture_FL"),
                    state.port_id(consumer.node_id(), "in", "test_stream_FL"),
                ),
                (
                    state.port_id(stream, "out", "capture_FR"),
                    state.port_id(consumer.node_id(), "in", "test_stream_FR"),
                ),
            ];
            drop(state);
            links
                .into_iter()
                .map(|(output, input)| {
                    create_link(
                        &graph.inner.core,
                        output.expect("peer output port"),
                        input.expect("peer input port"),
                    )
                    .expect("create peer link")
                })
                .collect()
        }

        #[allow(clippy::too_many_lines)]
        fn run_fixed_quantum(quantum: u32, cycle: u32) {
            let server = PrivatePipeWire::start(quantum, cycle);
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let proof = Arc::new(ProcessorProof::default());
            let processor = EngineProcessor::new(1024, Arc::clone(&proof));
            let quantum = NonZeroU32::new(quantum).expect("fixed quantum");
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                quantum,
                AdapterPortMode::SelfConfigured,
                processor,
            )
            .expect("construct inactive PipeWire graph")
            .activate()
            .expect("activate PipeWire graph once");
            run_cycles(&mut graph, 8);
            assert!(!graph.diagnostics().failed, "idle graph faulted");
            assert_eq!(graph.diagnostics().dropped_faults, 0);
            assert_eq!(
                graph.diagnostics().startup_incomplete_cycles,
                0,
                "the mixer ran before its internal links supplied all buffers"
            );
            assert!(proof.idle.load(Ordering::Relaxed) >= 8);
            let plans: [EndpointPlan; 4] = plans.try_into().expect("four endpoint plans");
            assert_driver_stable(&graph, &plans);
            {
                let ids = graph.node_ids().expect("endpoint ids");
                let state = graph.inner.registry_state.borrow();
                assert_eq!(state.node_class(ids[0]), Some("Audio/Sink"));
                for id in &ids[1..4] {
                    assert_eq!(state.node_class(*id), Some("Audio/Source/Virtual"));
                }
                assert_eq!(state.node_class(ids[4]), None);
            }

            let driver = graph.node_ids().expect("graph ids")[0];
            let mut producer = TestPeer::new(
                &graph.inner.core,
                "Integration producer",
                producer_properties("librewave.integration.producer"),
                TestPeerMode::Producer,
                driver,
                quantum,
            )
            .expect("create producer");
            producer.add_port(0, true, "test_system_FL", "FL").expect("producer FL");
            producer.add_port(1, true, "test_system_FR", "FR").expect("producer FR");
            producer.connect_inactive().expect("connect producer");
            let mut consumer = TestPeer::new(
                &graph.inner.core,
                "Integration consumer",
                pw::properties::properties! {
                    *pw::keys::NODE_NAME => "librewave.integration.consumer",
                    "node.sync-group" => "librewave.graph",
                    *pw::keys::MEDIA_TYPE => "Audio",
                    *pw::keys::MEDIA_CATEGORY => "Capture",
                    *pw::keys::MEDIA_ROLE => "Test"
                },
                TestPeerMode::Consumer,
                driver,
                quantum,
            )
            .expect("create consumer");
            for (index, name, channel) in [
                (0, "test_microphone_FL", "FL"),
                (1, "test_microphone_FR", "FR"),
                (2, "test_monitor_FL", "FL"),
                (3, "test_monitor_FR", "FR"),
                (4, "test_stream_FL", "FL"),
                (5, "test_stream_FR", "FR"),
            ] {
                consumer.add_port(index, false, name, channel).expect("consumer port");
            }
            consumer.connect_inactive().expect("connect consumer");
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("bind test peers");
            let mut peer_links = create_peer_links(&mut graph, &producer, &consumer);
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("create peer links");
            producer.set_active(true).expect("activate producer");
            let producer_deadline = graph.diagnostics().process_cycles + 64;
            let startup_deadline = Instant::now() + Duration::from_secs(3);
            while proof.aligned_system.load(Ordering::Relaxed) == 0
                && graph.diagnostics().process_cycles < producer_deadline
                && !graph.diagnostics().failed
                && Instant::now() < startup_deadline
            {
                graph.iterate(Duration::from_millis(10));
            }
            assert!(
                !graph.diagnostics().failed && proof.aligned_system.load(Ordering::Relaxed) > 0,
                "producer did not reach steady graph input: {:?}; producer {:?}",
                graph.diagnostics().faults,
                producer.diagnostics(),
            );
            consumer.set_active(true).expect("activate consumer");
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("activate consumer links");
            run_cycles(&mut graph, 24);
            assert!(
                !graph.diagnostics().failed,
                "attached graph faulted: {:?}",
                graph.diagnostics().faults
            );
            let producer_diagnostics = producer.diagnostics();
            let consumer_diagnostics = consumer.diagnostics();
            assert!(producer_diagnostics.cycles > 0);
            assert!(consumer_diagnostics.cycles > 0);
            assert!(
                producer_diagnostics.startup_missing < 64,
                "producer ports did not map promptly: {producer_diagnostics:?}"
            );
            assert!(
                consumer_diagnostics.startup_missing < 64,
                "consumer ports did not map promptly: {consumer_diagnostics:?}"
            );
            assert_eq!(producer_diagnostics.missing, 0, "{producer_diagnostics:?}");
            assert_eq!(consumer_diagnostics.missing, 0, "{consumer_diagnostics:?}");
            assert_eq!(consumer_diagnostics.timing_errors, 0);
            assert_eq!(consumer_diagnostics.vector_errors, 0);
            assert_eq!(consumer_diagnostics.route_errors, 0);
            assert!(!consumer_diagnostics.panic);
            assert_eq!(consumer_diagnostics.output_latency_min, 0);
            assert_eq!(consumer_diagnostics.output_latency_max, 0);
            assert!(
                consumer_diagnostics.system_latency_min <= consumer_diagnostics.system_latency_max
            );
            assert!(consumer_diagnostics.system_latency_max <= 2 * quantum.get());
            assert!(consumer_diagnostics.active_system_cycles > 0);
            assert!(proof.aligned_system.load(Ordering::Relaxed) > 0);
            assert_eq!(
                consumer_diagnostics.silent_system_cycles
                    + consumer_diagnostics.active_system_cycles,
                consumer_diagnostics.cycles
            );
            assert_driver_stable(&graph, &plans);

            if quantum.get() == 256 {
                let ids = graph.node_ids().expect("original nodes");
                let links = graph.inner.registry_state.borrow().links.clone();
                proof.fail_next.store(true, Ordering::Relaxed);
                run_cycles(&mut graph, 4);
                assert!(graph.diagnostics().failed && graph.usable());
                graph.park().expect("park with connected clients");
                let before = consumer.diagnostics().cycles;
                for _ in 0..10 {
                    graph.iterate(Duration::from_millis(5));
                }
                assert!(consumer.diagnostics().cycles > before);
                graph
                    .resume(EngineProcessor::new(1024, Arc::clone(&proof)))
                    .expect("replace processor");
                let active = consumer.diagnostics().active_system_cycles;
                run_cycles(&mut graph, 32);
                assert!(consumer.diagnostics().active_system_cycles > active);
                assert_eq!(graph.node_ids().expect("resumed nodes"), ids);
                assert_eq!(graph.inner.registry_state.borrow().links, links);
            }

            for link in peer_links.drain(2..) {
                drop(link);
            }
            consumer.set_active(false).expect("deactivate consumer");
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("detach consumer");
            run_cycles(&mut graph, 6);
            assert!(!graph.diagnostics().failed, "consumer detach faulted graph");

            for link in peer_links.drain(..) {
                drop(link);
            }
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("detach producer");
            run_cycles(&mut graph, 6);
            producer.set_active(false).expect("deactivate producer");
            assert!(
                !graph.diagnostics().failed,
                "producer detach faulted graph: {:?}",
                graph.diagnostics().faults
            );
            assert_eq!(proof.priming.load(Ordering::Relaxed), 1);
            assert_eq!(proof.draining.load(Ordering::Relaxed), 1);
            assert_driver_stable(&graph, &plans);

            consumer.destroy();
            producer.destroy();
            roundtrip(&graph.inner.main_loop, &graph.inner.core).expect("remove test peers");
            graph.teardown().expect("tear down integration graph");
            graph.teardown().expect("repeat successful graph teardown");
            let nodes = server
                .command("pw-cli")
                .args(["-r", REMOTE, "ls", "Node"])
                .output()
                .expect("list residual nodes");
            assert!(nodes.status.success(), "pw-cli node listing failed");
            assert!(
                !String::from_utf8_lossy(&nodes.stdout).contains("librewave."),
                "LibreWave node survived teardown"
            );
            let links = server
                .command("pw-cli")
                .args(["-r", REMOTE, "ls", "Link"])
                .output()
                .expect("list residual links");
            assert!(links.status.success(), "pw-cli link listing failed");
            assert!(
                !String::from_utf8_lossy(&links.stdout).contains("PipeWire:Interface:Link"),
                "link survived teardown"
            );
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and a private PipeWire server"]
        fn private_graph_starts_at_the_session_forced_quantum() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 95);
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoint plans");
            for (frames, expected) in [(128, 128), (512, 512), (0, 256)] {
                server.force_quantum(frames);
                let cycles = Arc::new(AtomicU64::new(0));
                let mut graph = InactiveGraph::construct(
                    REMOTE,
                    &plans,
                    NonZeroU32::new(256).expect("requested quantum"),
                    AdapterPortMode::SelfConfigured,
                    LayoutProbe { sources: 1, cycles: Arc::clone(&cycles) },
                )
                .expect("construct graph")
                .activate()
                .expect("activate graph");
                run_cycles(&mut graph, 8);
                assert!(!graph.diagnostics().failed, "forced {frames} frames");
                assert_eq!(graph.inner.quantum.get(), expected);
                assert!(cycles.load(Ordering::Relaxed) >= 8);
                graph.teardown().expect("remove graph");
            }
        }

        fn run_forced_quantum_fault(cycle: u32) {
            let server = PrivatePipeWire::start(128, cycle);
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let proof = Arc::new(ProcessorProof::default());
            let processor = EngineProcessor::new(1024, proof);
            let quantum = NonZeroU32::new(128).expect("fixed quantum");
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                quantum,
                AdapterPortMode::SelfConfigured,
                processor,
            )
            .expect("construct forced-change graph")
            .activate()
            .expect("activate forced-change graph");
            run_cycles(&mut graph, 8);
            assert_eq!(graph.changed_quantum(), None);
            server.force_quantum(64);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !graph.diagnostics().failed {
                assert!(
                    Instant::now() < deadline,
                    "forced quantum change did not fault the attempt"
                );
                graph.iterate(Duration::from_millis(10));
            }
            let diagnostics = graph.diagnostics();
            assert_eq!(
                diagnostics.faults[0].map(|record| record.fault),
                Some(ProcessFault::Pause),
                "the observed forced-change pause must fault before invalid delivery"
            );
            assert_eq!(graph.changed_quantum(), Some((128, 64)));
            graph.teardown().expect("tear down forced-change graph");
            graph.teardown().expect("repeat successful forced-change teardown");
            let nodes = server
                .command("pw-cli")
                .args(["-r", REMOTE, "ls", "Node"])
                .output()
                .expect("list nodes after forced fault");
            assert!(!String::from_utf8_lossy(&nodes.stdout).contains("librewave."));
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and PipeWire runtime tools"]
        fn private_pipewire_graph() {
            assert_eq!(
                std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(),
                Ok("1"),
                "set LIBREWAVE_PIPEWIRE_INTEGRATION=1 to run the explicit private-daemon proof"
            );
            for (cycle, quantum) in [(0, 64), (1, 128), (2, 256), (3, 512)] {
                run_fixed_quantum(quantum, cycle);
            }
            run_forced_quantum_fault(4);
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; stops only the private PipeWire server without USB or ALSA"]
        fn private_graph_teardown_after_server_disconnect() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            for dispatch_first in [true, false] {
                let mut server = PrivatePipeWire::start(256, if dispatch_first { 12 } else { 13 });
                let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoints");
                let processor = EngineProcessor::new(1024, Arc::new(ProcessorProof::default()));
                let mut graph = InactiveGraph::construct(
                    REMOTE,
                    &plans,
                    NonZeroU32::new(256).expect("quantum"),
                    AdapterPortMode::SelfConfigured,
                    processor,
                )
                .expect("construct private graph")
                .activate()
                .expect("activate private graph");
                run_cycles(&mut graph, 64);
                server.child.kill().expect("stop only private server");
                server.child.wait().expect("private server exited");
                if dispatch_first {
                    graph.iterate(Duration::from_millis(100));
                }
                graph.teardown().expect("release local graph after peer disconnected");
                assert_eq!(graph.inner.filter.callbacks_in_flight(), 0);
                assert_eq!(graph.inner.filter.node_id(), None);
                graph.teardown().expect("repeat disconnected teardown");
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; restarts only private PipeWire, no USB or ALSA"]
        fn private_graph_rebuilds_after_repeated_server_loss() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            for cycle in 20..25 {
                let mut server = PrivatePipeWire::start(256, cycle);
                let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoints");
                let proof = Arc::new(ProcessorProof::default());
                let processor = EngineProcessor::new(1024, Arc::clone(&proof));
                let mut graph = InactiveGraph::construct(
                    REMOTE,
                    &plans,
                    NonZeroU32::new(256).expect("quantum"),
                    AdapterPortMode::SelfConfigured,
                    processor,
                )
                .expect("construct replacement graph")
                .activate()
                .expect("activate replacement graph");
                run_cycles(&mut graph, 64);
                assert!(!graph.diagnostics().failed, "cycle {cycle} faulted before recovery proof");
                assert!(graph.diagnostics().process_cycles >= 64);
                assert!(proof.idle.load(Ordering::Relaxed) > 0);
                assert_eq!(proof.vector_errors.load(Ordering::Relaxed), 0);
                let nodes = server
                    .command("pw-cli")
                    .args(["-r", REMOTE, "ls", "Node"])
                    .output()
                    .expect("inspect private graph");
                assert!(nodes.status.success());
                let nodes = String::from_utf8_lossy(&nodes.stdout);
                for name in [
                    "librewave.system",
                    "librewave.microphone",
                    "librewave.monitor-mix",
                    "librewave.stream-mix",
                    "librewave.internal.mixer",
                ] {
                    assert_eq!(
                        nodes.matches(&format!("node.name = \"{name}\"")).count(),
                        1,
                        "cycle {cycle}: {name}"
                    );
                }
                server.child.kill().expect("stop only private server");
                server.child.wait().expect("private server exited");
                graph.teardown().expect("release disconnected graph");
                graph.teardown().expect("idempotent release");
                assert_eq!(graph.inner.filter.callbacks_in_flight(), 0);
                assert_eq!(graph.inner.filter.node_id(), None);
                drop(graph);
                drop(server);
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; pauses only the private PipeWire server without USB or ALSA"]
        fn private_graph_teardown_keeps_unconfirmed_timeout_terminal() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 14);
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoints");
            let processor = EngineProcessor::new(1024, Arc::new(ProcessorProof::default()));
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                NonZeroU32::new(256).expect("quantum"),
                AdapterPortMode::SelfConfigured,
                processor,
            )
            .expect("construct private graph")
            .activate()
            .expect("activate private graph");
            run_cycles(&mut graph, 64);
            let pid = server.child.id().to_string();
            assert!(
                Command::new("kill")
                    .args(["-STOP", &pid])
                    .status()
                    .expect("pause private server")
                    .success()
            );
            let result = graph.teardown();
            assert!(
                Command::new("kill")
                    .args(["-CONT", &pid])
                    .status()
                    .expect("resume private server")
                    .success()
            );
            assert_eq!(result, Err(GraphError::RoundtripTimeout));
            assert!(!graph.inner.peer_disconnected.get());
            assert_eq!(graph.teardown(), result);
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; uses private policy and software clients without USB or ALSA"]
        fn private_wireplumber_starts_with_waiting_clients() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            require_program("pw-play");
            require_program("pw-record");
            for (cycle, rate) in [(9, "48000"), (10, "44100")] {
                let server = PrivatePipeWire::start(256, cycle);
                let policy = server.start_wireplumber();
                let player = TestChild(
                    server
                        .command("pw-play")
                        .args([
                            "--target",
                            "librewave.system",
                            "--raw",
                            "--rate",
                            rate,
                            "--channels",
                            "2",
                            "--format",
                            "s16",
                            "/dev/zero",
                        ])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("waiting private player"),
                );
                let recorder = TestChild(
                    server
                        .command("pw-record")
                        .args([
                            "--target",
                            "librewave.microphone",
                            "--raw",
                            "--rate",
                            rate,
                            "--channels",
                            "2",
                            "--format",
                            "s16",
                            "/dev/null",
                        ])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("waiting private recorder"),
                );
                let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoints");
                let processor = EngineProcessor::new(1024, Arc::new(ProcessorProof::default()));
                let mut graph = InactiveGraph::construct(
                    REMOTE,
                    &plans,
                    NonZeroU32::new(256).expect("quantum"),
                    AdapterPortMode::WirePlumber,
                    processor,
                )
                .expect("construct graph with waiting clients")
                .activate()
                .expect("activate graph with waiting clients");
                run_cycles(&mut graph, 128);
                let links =
                    server.command("pw-link").arg("-l").output().expect("private startup links");
                assert!(links.status.success());
                let links = String::from_utf8(links.stdout).expect("UTF-8 links");
                for expected in [
                    "pw-play:output_FL\n  |-> librewave.system:playback_FL",
                    "pw-play:output_FR\n  |-> librewave.system:playback_FR",
                    "librewave.microphone:capture_FL\n  |-> pw-record:input_FL",
                    "librewave.microphone:capture_FR\n  |-> pw-record:input_FR",
                ] {
                    assert!(
                        links.contains(expected),
                        "waiting client did not connect at {rate} Hz: {links}"
                    );
                }
                assert!(!graph.diagnostics().failed);
                assert!(graph.diagnostics().process_cycles >= 128);
                assert_eq!(graph.diagnostics().system_link_word & 0b11, 0b11);
                drop(player);
                drop(recorder);
                graph.teardown().expect("startup cleanup");
                assert_eq!(
                    crate::desktop_defaults::audio_endpoints().expect("private cleanup nodes"),
                    [] as [String; 0]
                );
                drop(graph);
                drop(policy);
            }
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1; delayed private policy only"]
        fn private_wireplumber_configures_ports_before_filter_activation() {
            assert_eq!(std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(), Ok("1"));
            let server = PrivatePipeWire::start(256, 37);
            std::thread::scope(|scope| {
                let policy = scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(350));
                    server.start_wireplumber()
                });
                let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("endpoint plans");
                let mut graph = InactiveGraph::construct(
                    REMOTE,
                    &plans,
                    NonZeroU32::new(256).expect("quantum"),
                    AdapterPortMode::WirePlumber,
                    EngineProcessor::new(1024, Arc::new(ProcessorProof::default())),
                )
                .expect("wait for policy ports")
                .activate()
                .expect("activate once");
                assert!(policy.is_finished(), "filter started before policy");
                let _policy = policy.join().expect("private policy");
                run_cycles(&mut graph, 128);
                assert!(!graph.diagnostics().failed, "{:?}", graph.diagnostics().faults);
                graph.teardown().expect("cleanup");
            });
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and private PipeWire/WirePlumber runtime tools"]
        #[allow(
            clippy::too_many_lines,
            reason = "the isolated runtime and both client links are one regression"
        )]
        fn private_wireplumber_routes_a_named_player_to_system() {
            assert_eq!(
                std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(),
                Ok("1"),
                "set LIBREWAVE_PIPEWIRE_INTEGRATION=1 for the private routing proof"
            );
            require_program("pw-play");
            require_program("pw-record");
            require_program("pw-link");
            let server = PrivatePipeWire::start(256, 5);
            let mut wireplumber = server.start_wireplumber();
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let processor = EngineProcessor::new(1024, Arc::new(ProcessorProof::default()));
            let quantum = NonZeroU32::new(256).expect("fixed quantum");
            let mut graph = InactiveGraph::construct(
                REMOTE,
                &plans,
                quantum,
                AdapterPortMode::WirePlumber,
                processor,
            )
            .expect("construct private graph")
            .activate()
            .expect("activate private graph");
            let mut player = TestChild(
                server
                    .command("pw-play")
                    .args([
                        "--target",
                        "librewave.system",
                        "--raw",
                        "--rate",
                        "48000",
                        "--channels",
                        "2",
                        "--format",
                        "s16",
                        "/dev/zero",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(
                        fs::File::create(server.root.join("pw-play.log"))
                            .expect("create private player log"),
                    ))
                    .spawn()
                    .expect("start silent targeted player"),
            );
            let mut recorder = TestChild(
                server
                    .command("pw-record")
                    .args([
                        "--target",
                        "librewave.monitor-mix",
                        "--raw",
                        "--rate",
                        "48000",
                        "--channels",
                        "2",
                        "--format",
                        "s16",
                        "/dev/null",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(
                        fs::File::create(server.root.join("pw-record.log"))
                            .expect("create private recorder log"),
                    ))
                    .spawn()
                    .expect("start targeted recorder"),
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut links = String::new();
            while Instant::now() < deadline && !graph.diagnostics().failed {
                graph.iterate(Duration::from_millis(10));
                let output =
                    server.command("pw-link").arg("-l").output().expect("inspect private links");
                assert!(output.status.success(), "pw-link failed");
                links = String::from_utf8_lossy(&output.stdout).into_owned();
                if links.contains("pw-play:output_FL\n  |-> librewave.system:playback_FL")
                    && links.contains("pw-play:output_FR\n  |-> librewave.system:playback_FR")
                    && links.contains("librewave.monitor-mix:capture_FL\n  |-> pw-record:input_FL")
                    && links.contains("librewave.monitor-mix:capture_FR\n  |-> pw-record:input_FR")
                {
                    break;
                }
            }
            let player_status = player.0.try_wait().expect("inspect private player");
            let recorder_status = recorder.0.try_wait().expect("inspect private recorder");
            let wireplumber_status = wireplumber.0.try_wait().expect("inspect private WirePlumber");
            let player_log = fs::read_to_string(server.root.join("pw-play.log"))
                .expect("read private player log");
            let wireplumber_log = fs::read_to_string(server.root.join("wireplumber.log"))
                .expect("read private WirePlumber log");
            let recorder_log = fs::read_to_string(server.root.join("pw-record.log"))
                .expect("read private recorder log");
            drop(player);
            drop(recorder);
            assert!(
                links.contains("pw-play:output_FL\n  |-> librewave.system:playback_FL")
                    && links.contains("pw-play:output_FR\n  |-> librewave.system:playback_FR")
                    && links.contains("librewave.monitor-mix:capture_FL\n  |-> pw-record:input_FL")
                    && links.contains("librewave.monitor-mix:capture_FR\n  |-> pw-record:input_FR"),
                "named streams did not link to LibreWave endpoints: graph_failed={} graph_faults={:?} player={player_status:?} player_log={player_log} recorder={recorder_status:?} recorder_log={recorder_log} wireplumber={wireplumber_status:?} wireplumber_log={wireplumber_log} links={links}",
                graph.diagnostics().failed,
                graph.diagnostics().faults,
            );
            assert!(!graph.diagnostics().failed, "private graph faulted");
            graph.teardown().expect("tear down private graph");
            drop(wireplumber);
        }

        #[test]
        #[ignore = "requires LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION=1 and the desktop PipeWire session"]
        fn desktop_pipewire_keeps_all_filter_buffers_mapped() {
            assert_eq!(
                std::env::var("LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION").as_deref(),
                Ok("1"),
                "set LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION=1 for the desktop graph proof",
            );
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let proof = Arc::new(ProcessorProof::default());
            let processor = EngineProcessor::new(1024, proof);
            let quantum = NonZeroU32::new(256).expect("fixed quantum");
            let mut graph = InactiveGraph::construct(
                "pipewire-0",
                &plans,
                quantum,
                AdapterPortMode::WirePlumber,
                processor,
            )
            .expect("construct desktop graph")
            .activate()
            .expect("activate desktop graph");
            let deadline = Instant::now() + Duration::from_millis(750);
            while Instant::now() < deadline && !graph.diagnostics().failed {
                graph.iterate(Duration::from_millis(10));
            }
            let diagnostics = graph.diagnostics();
            assert!(
                !diagnostics.failed && diagnostics.process_cycles >= 64,
                "desktop graph: cycles={} incomplete={} mask={:#x} quantum={} driver={} faults={:?}",
                diagnostics.process_cycles,
                diagnostics.startup_incomplete_cycles,
                diagnostics.startup_missing_mask,
                diagnostics.startup_quantum,
                diagnostics.startup_driver,
                diagnostics.faults,
            );
            let status = Command::new("wpctl")
                .args(["status", "--name"])
                .output()
                .expect("inspect desktop endpoints");
            assert!(status.status.success(), "wpctl status failed");
            let visible = String::from_utf8_lossy(&status.stdout);
            for plan in &plans {
                assert!(
                    visible.contains(plan.node_name.as_str()),
                    "{} is not in wpctl status",
                    plan.node_name
                );
            }
            assert!(!visible.contains(FILTER_NODE_NAME), "internal mixer appears in wpctl status");
            let microphone = graph.node_ids().expect("graph node ids")[1].to_string();
            let original = Command::new("wpctl")
                .args(["get-volume", &microphone])
                .output()
                .expect("read original source volume");
            assert!(original.status.success());
            let original = String::from_utf8_lossy(&original.stdout);
            let original = original.split_whitespace().nth(1).expect("source volume value");
            let volume = Command::new("wpctl")
                .args(["set-volume", &microphone, "0.5"])
                .status()
                .expect("set temporary source volume");
            assert!(volume.success(), "wpctl could not set source volume");
            let volume = Command::new("wpctl")
                .args(["get-volume", &microphone])
                .output()
                .expect("read temporary source volume");
            assert!(volume.status.success());
            assert!(
                String::from_utf8_lossy(&volume.stdout).contains("0.50"),
                "temporary source volume did not read back",
            );
            let restored = Command::new("wpctl")
                .args(["set-volume", &microphone, original])
                .status()
                .expect("restore source volume");
            assert!(restored.success(), "wpctl could not restore source volume");
            graph.teardown().expect("tear down desktop graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION=1 and the desktop PipeWire session"]
        fn desktop_pipewire_routes_named_streams_without_manual_links() {
            assert_eq!(
                std::env::var("LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION").as_deref(),
                Ok("1"),
                "set LIBREWAVE_DESKTOP_PIPEWIRE_INTEGRATION=1 for the desktop routing proof",
            );
            require_program("pw-play");
            require_program("pw-record");
            require_program("pw-link");
            let plans = endpoint_plans(DELIBERATE_ENDPOINTS).expect("deliberate endpoints");
            let processor = EngineProcessor::new(1024, Arc::new(ProcessorProof::default()));
            let quantum = NonZeroU32::new(256).expect("fixed quantum");
            let mut graph = InactiveGraph::construct(
                "pipewire-0",
                &plans,
                quantum,
                AdapterPortMode::WirePlumber,
                processor,
            )
            .expect("construct desktop graph")
            .activate()
            .expect("activate desktop graph");
            let player = TestChild(
                Command::new("pw-play")
                    .args([
                        "--target",
                        "librewave.system",
                        "--raw",
                        "--rate",
                        "48000",
                        "--channels",
                        "2",
                        "--format",
                        "s16",
                        "/dev/zero",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("start silent desktop player"),
            );
            let recorder = TestChild(
                Command::new("pw-record")
                    .args([
                        "--target",
                        "librewave.monitor-mix",
                        "--raw",
                        "--rate",
                        "48000",
                        "--channels",
                        "2",
                        "--format",
                        "s16",
                        "/dev/null",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("start desktop recorder"),
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut links = String::new();
            while Instant::now() < deadline && !graph.diagnostics().failed {
                graph.iterate(Duration::from_millis(10));
                let output = Command::new("pw-link").arg("-l").output().expect("inspect links");
                assert!(output.status.success(), "pw-link failed");
                links = String::from_utf8_lossy(&output.stdout).into_owned();
                if links.contains("pw-play:output_FL\n  |-> librewave.system:playback_FL")
                    && links.contains("pw-play:output_FR\n  |-> librewave.system:playback_FR")
                    && links.contains("librewave.monitor-mix:capture_FL\n  |-> pw-record:input_FL")
                    && links.contains("librewave.monitor-mix:capture_FR\n  |-> pw-record:input_FR")
                {
                    break;
                }
            }
            drop(recorder);
            drop(player);
            assert!(
                !graph.diagnostics().failed
                    && links.contains("pw-play:output_FL\n  |-> librewave.system:playback_FL")
                    && links.contains("pw-play:output_FR\n  |-> librewave.system:playback_FR")
                    && links.contains("librewave.monitor-mix:capture_FL\n  |-> pw-record:input_FL")
                    && links.contains("librewave.monitor-mix:capture_FR\n  |-> pw-record:input_FR"),
                "desktop streams did not link to LibreWave: graph_failed={} faults={:?} links={links}",
                graph.diagnostics().failed,
                graph.diagnostics().faults,
            );
            graph.teardown().expect("tear down desktop graph");
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and PipeWire runtime tools"]
        fn private_composed_audio_attempt() {
            assert_eq!(
                std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(),
                Ok("1"),
                "set LIBREWAVE_PIPEWIRE_INTEGRATION=1 for the private audio attempt",
            );
            let server = PrivatePipeWire::start(256, 5);
            pw::init();
            let main_loop = pw::main_loop::MainLoopRc::new(None).expect("test loop");
            let context = pw::context::ContextRc::new(&main_loop, None).expect("test context");
            let core = context.connect_rc(None).expect("test connection");
            let desktop_driver = core
                .create_object::<pw::node::Node>(
                    "adapter",
                    &pw::properties::properties! {
                        *pw::keys::FACTORY_NAME => "support.null-audio-sink",
                        *pw::keys::NODE_NAME => "integration.desktop-driver",
                        *pw::keys::NODE_DRIVER => "true",
                        *pw::keys::PRIORITY_DRIVER => "200000",
                        *pw::keys::NODE_ALWAYS_PROCESS => "true",
                        *pw::keys::NODE_PAUSE_ON_IDLE => "false",
                        "audio.rate" => "48000",
                        *pw::keys::AUDIO_CHANNELS => "2",
                        "audio.position" => "[ FL FR ]",
                    },
                )
                .expect("create competing private driver");
            roundtrip(&main_loop, &core).expect("publish competing private driver");
            let _policy = server.start_wireplumber();
            crate::audio_host::attempt::tests::private_composed_attempt(REMOTE);
            drop(desktop_driver);
            roundtrip(&main_loop, &core).expect("remove competing private driver");
            let nodes = server
                .command("pw-cli")
                .args(["-r", REMOTE, "ls", "Node"])
                .output()
                .expect("list nodes after composed teardown");
            assert!(nodes.status.success());
            assert!(!String::from_utf8_lossy(&nodes.stdout).contains("librewave."));
        }

        #[test]
        #[ignore = "requires LIBREWAVE_PIPEWIRE_INTEGRATION=1 and PipeWire runtime tools"]
        fn private_existing_physical_node_blocks_ownership() {
            use crate::audio_host::PipeWireFacade;

            assert_eq!(
                std::env::var("LIBREWAVE_PIPEWIRE_INTEGRATION").as_deref(),
                Ok("1"),
                "set LIBREWAVE_PIPEWIRE_INTEGRATION=1 for the private ownership proof",
            );
            let mut server = PrivatePipeWire::start(256, 6);
            pw::init();
            let main_loop = pw::main_loop::MainLoopRc::new(None).expect("test loop");
            let context = pw::context::ContextRc::new(&main_loop, None).expect("test context");
            let core = context.connect_rc(None).expect("test connection");
            let create_physical = || {
                core.create_object::<pw::node::Node>(
                    "adapter",
                    &pw::properties::properties! {
                        *pw::keys::FACTORY_NAME => "support.null-audio-sink",
                        *pw::keys::NODE_NAME => "librewave.test-physical",
                        *pw::keys::MEDIA_CLASS => "Audio/Sink",
                        "api.alsa.path" => "hw:7",
                        *pw::keys::AUDIO_CHANNELS => "2",
                        "audio.position" => "FL,FR",
                    },
                )
                .expect("test physical node")
            };
            let physical = create_physical();
            roundtrip(&main_loop, &core).expect("publish test node");
            let candidate = crate::UsbDeviceCandidate {
                identity: crate::DeviceIdentity::wave3(),
                topology: crate::UsbTopology::new("1-8.3"),
                alsa_cards: vec![crate::AlsaCardInfo {
                    number: 7,
                    id: Some("Wave3".to_owned()),
                    name: Some("Wave:3".to_owned()),
                }],
            };
            let registry = core.get_registry_rc().expect("observe clients");
            let clients = Rc::new(Cell::new(0));
            let observed = Rc::clone(&clients);
            let _listener = registry
                .add_listener_local()
                .global(move |object| {
                    if object.type_ == ObjectType::Client {
                        observed.set(observed.get() + 1);
                    }
                })
                .register();
            roundtrip(&main_loop, &core).expect("observe initial clients");
            clients.set(0);
            let mut facade = crate::audio_host::pipewire::RealPipeWireFacade::default();
            for _ in 0..32 {
                assert_eq!(
                    facade.verify_physical_nodes_hidden(&candidate),
                    Err(crate::audio_host::LinuxAudioError::PhysicalNodeExposed),
                );
            }
            drop(physical);
            roundtrip(&main_loop, &core).expect("remove test node");
            for _ in 0..32 {
                assert_eq!(facade.verify_physical_nodes_hidden(&candidate), Ok(()));
            }
            let physical = create_physical();
            roundtrip(&main_loop, &core).expect("republish physical node");
            assert_eq!(
                facade.verify_physical_nodes_hidden(&candidate),
                Err(crate::audio_host::LinuxAudioError::PhysicalNodeExposed),
            );
            drop(physical);
            roundtrip(&main_loop, &core).expect("observe ownership checks");
            assert_eq!(clients.get(), 1);
            server.child.kill().expect("stop private server");
            server.child.wait().expect("private server exited");
            assert!(matches!(
                facade.verify_physical_nodes_hidden(&candidate),
                Err(crate::audio_host::LinuxAudioError::PipeWire(_))
            ));
            assert!(!facade.owns_connection());
        }
    }
}

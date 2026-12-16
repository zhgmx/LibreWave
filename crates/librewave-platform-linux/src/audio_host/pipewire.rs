use super::{LinuxAudioError, PipeWireFacade};
use crate::{UsbDeviceCandidate, WAVE3_USB};
use pipewire as pw;
use pw::loop_::Timeout;
use pw::types::ObjectType;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

const PIPEWIRE_ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REGISTRY_ROUNDTRIPS: usize = 4;
const PIPEWIRE_ITERATION: Duration = Duration::from_millis(50);
const API_ALSA_CARD: &str = "api.alsa.card";
const API_ALSA_PATH: &str = "api.alsa.path";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PhysicalObjectKind {
    Device,
    Node,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct PhysicalObjectProperties<'a> {
    pub(super) vendor_id: Option<&'a str>,
    pub(super) product_id: Option<&'a str>,
    pub(super) alsa_card: Option<&'a str>,
    pub(super) alsa_path: Option<&'a str>,
}

pub(super) fn is_candidate_physical_object(
    kind: PhysicalObjectKind,
    properties: PhysicalObjectProperties<'_>,
    expected_card: u32,
) -> bool {
    match kind {
        PhysicalObjectKind::Device => {
            properties.vendor_id == Some("0x0fd9")
                && properties.product_id == Some("0x0070")
                && properties.alsa_card.and_then(parse_canonical_number) == Some(expected_card)
        }
        PhysicalObjectKind::Node => {
            properties.alsa_path.and_then(parse_hw_card) == Some(expected_card)
        }
    }
}

fn parse_hw_card(path: &str) -> Option<u32> {
    let mut components = path.strip_prefix("hw:")?.split(',');
    let card = parse_canonical_number(components.next()?)?;
    for _ in 0..2 {
        let Some(component) = components.next() else {
            return Some(card);
        };
        parse_canonical_number(component)?;
    }
    components.next().is_none().then_some(card)
}

fn parse_canonical_number(value: &str) -> Option<u32> {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return None;
    }
    value.parse().ok()
}

#[derive(Clone, Debug)]
struct PhysicalObjectSnapshot {
    kind: PhysicalObjectKind,
    vendor_id: Option<String>,
    product_id: Option<String>,
    alsa_card: Option<String>,
    alsa_path: Option<String>,
}

impl PhysicalObjectSnapshot {
    fn from_properties(
        kind: PhysicalObjectKind,
        properties: &pw::spa::utils::dict::DictRef,
    ) -> Self {
        Self {
            kind,
            vendor_id: properties.get(*pw::keys::DEVICE_VENDOR_ID).map(str::to_owned),
            product_id: properties.get(*pw::keys::DEVICE_PRODUCT_ID).map(str::to_owned),
            alsa_card: properties.get(API_ALSA_CARD).map(str::to_owned),
            alsa_path: properties.get(API_ALSA_PATH).map(str::to_owned),
        }
    }

    fn matches(&self, expected_card: u32) -> bool {
        is_candidate_physical_object(
            self.kind,
            PhysicalObjectProperties {
                vendor_id: self.vendor_id.as_deref(),
                product_id: self.product_id.as_deref(),
                alsa_card: self.alsa_card.as_deref(),
                alsa_path: self.alsa_path.as_deref(),
            },
            expected_card,
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct RealPipeWireFacade {
    client: Option<PipeWireClient>,
}

impl PipeWireFacade for RealPipeWireFacade {
    fn verify_physical_nodes_hidden(
        &mut self,
        candidate: &UsbDeviceCandidate,
    ) -> Result<(), LinuxAudioError> {
        if candidate.identity.usb() != WAVE3_USB {
            return Err(LinuxAudioError::AlsaCardChanged);
        }
        let [card] = candidate.alsa_cards.as_slice() else {
            return Err(LinuxAudioError::AmbiguousAlsaCard);
        };
        let client = match self.client.as_ref() {
            Some(client) => client,
            None => self.client.insert(PipeWireClient::connect()?),
        };
        match client.physical_object_visible(card.number) {
            Ok(true) => Err(LinuxAudioError::PhysicalNodeExposed),
            Ok(false) => Ok(()),
            Err(error) => {
                self.client = None;
                Err(error)
            }
        }
    }

    fn disconnect(&mut self) -> Result<(), LinuxAudioError> {
        self.client = None;
        Ok(())
    }

    fn owns_connection(&self) -> bool {
        self.client.is_some()
    }
}

enum Binding {
    Device { _listener: pw::device::DeviceListener, _device: pw::device::Device },
    Node { _listener: pw::node::NodeListener, _node: pw::node::Node },
}

struct PhysicalObject {
    global: pw::registry::GlobalObject<pw::properties::PropertiesBox>,
    binding: Option<Binding>,
    snapshot: Rc<RefCell<Option<PhysicalObjectSnapshot>>>,
}

impl PhysicalObject {
    fn bind(&mut self, registry: &pw::registry::Registry) -> Result<(), LinuxAudioError> {
        let snapshot = Rc::clone(&self.snapshot);
        self.binding = Some(match self.global.type_ {
            ObjectType::Device => {
                let device = registry
                    .bind::<pw::device::Device, _>(&self.global)
                    .map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
                let listener = device
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(properties) = info.props() {
                            snapshot.replace(Some(PhysicalObjectSnapshot::from_properties(
                                PhysicalObjectKind::Device,
                                properties,
                            )));
                        }
                    })
                    .register();
                Binding::Device { _listener: listener, _device: device }
            }
            ObjectType::Node => {
                let node = registry
                    .bind::<pw::node::Node, _>(&self.global)
                    .map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(properties) = info.props() {
                            snapshot.replace(Some(PhysicalObjectSnapshot::from_properties(
                                PhysicalObjectKind::Node,
                                properties,
                            )));
                        }
                    })
                    .register();
                Binding::Node { _listener: listener, _node: node }
            }
            _ => unreachable!("only devices and nodes are tracked"),
        });
        Ok(())
    }
}

struct PipeWireClient {
    _registry_listener: pw::registry::Listener,
    registry: pw::registry::RegistryRc,
    objects: Rc<RefCell<HashMap<u32, PhysicalObject>>>,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    main_loop: pw::main_loop::MainLoopRc,
}

impl std::fmt::Debug for PipeWireClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("PipeWireClient").finish_non_exhaustive()
    }
}

impl PipeWireClient {
    fn connect() -> Result<Self, LinuxAudioError> {
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None)
            .map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
        let context = pw::context::ContextRc::new(&main_loop, None)
            .map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
        let core = context
            .connect_rc(None)
            .map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
        let registry =
            core.get_registry_rc().map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
        let objects = Rc::new(RefCell::new(HashMap::new()));
        let observed = Rc::clone(&objects);
        let removed = Rc::clone(&objects);
        let registry_listener = registry
            .add_listener_local()
            .global(move |global| {
                if matches!(global.type_, ObjectType::Device | ObjectType::Node) {
                    observed.borrow_mut().insert(
                        global.id,
                        PhysicalObject {
                            global: global.to_owned(),
                            binding: None,
                            snapshot: Rc::default(),
                        },
                    );
                }
            })
            .global_remove(move |id| {
                removed.borrow_mut().remove(&id);
            })
            .register();
        Ok(Self {
            _registry_listener: registry_listener,
            registry,
            objects,
            core,
            _context: context,
            main_loop,
        })
    }

    fn physical_object_visible(&self, expected_card: u32) -> Result<bool, LinuxAudioError> {
        let deadline = Instant::now() + PIPEWIRE_ROUNDTRIP_TIMEOUT;
        for _ in 0..MAX_REGISTRY_ROUNDTRIPS {
            let mut complete = self.roundtrip(deadline)?;
            for object in self.objects.borrow_mut().values_mut() {
                if object.binding.is_none() {
                    object.bind(&self.registry)?;
                    complete = false;
                } else if let Some(snapshot) = object.snapshot.borrow().as_ref() {
                    if snapshot.matches(expected_card) {
                        return Ok(true);
                    }
                } else {
                    return Err(LinuxAudioError::PipeWire(
                        "missing device or node properties".to_owned(),
                    ));
                }
            }
            if complete {
                return Ok(false);
            }
        }
        Err(LinuxAudioError::PipeWire("device registry did not settle".to_owned()))
    }

    fn roundtrip(&self, deadline: Instant) -> Result<bool, LinuxAudioError> {
        let missing = Rc::new(Cell::new(false));
        let missing_callback = Rc::clone(&missing);
        let done = Rc::new(Cell::new(false));
        let done_callback = Rc::clone(&done);
        let fatal_error = Rc::new(RefCell::new(None));
        let error_callback = Rc::clone(&fatal_error);
        let pending =
            self.core.sync(0).map_err(|error| LinuxAudioError::PipeWire(error.to_string()))?;
        let core_listener = self
            .core
            .add_listener_local()
            .done(move |id, sequence| {
                if id == pw::core::PW_ID_CORE && sequence == pending {
                    done_callback.set(true);
                }
            })
            .error(move |_id, _sequence, result, message| {
                if result == -libc::ENOENT {
                    missing_callback.set(true);
                } else {
                    *error_callback.borrow_mut() = Some(format!("{message} ({result})"));
                }
            })
            .register();

        while !done.get() && fatal_error.borrow().is_none() && Instant::now() < deadline {
            self.main_loop.loop_().iterate(Timeout::Finite(PIPEWIRE_ITERATION));
        }
        drop(core_listener);
        if let Some(error) = fatal_error.take() {
            return Err(LinuxAudioError::PipeWire(error));
        }
        if !done.get() {
            return Err(LinuxAudioError::PipeWire("registry roundtrip timed out".to_owned()));
        }
        Ok(!missing.get())
    }
}

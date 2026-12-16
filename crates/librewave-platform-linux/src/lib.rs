use std::io;
use std::path::PathBuf;

/// # Errors
/// Returns the operating-system error if random bytes cannot be read.
pub fn new_daemon_epoch() -> io::Result<[u8; 16]> {
    use std::io::Read;
    let mut epoch = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut epoch)?;
    Ok(epoch)
}

pub use librewave_device::{DeviceIdentity, DeviceModel, UsbIdentity};

pub mod alsa_levels;
pub mod audio_host;
pub mod audio_lifecycle;
pub mod audio_policy;
pub mod desktop_defaults;
pub mod desktop_entries;
mod discovery;
mod services;
pub use services::{
    HostServiceObservation, ServiceProbe, SessionOperation, failed_observation, session_operation,
};
pub mod operation_lock;
pub mod shutdown;
mod usb;
pub mod usb_access;

pub use usb::{
    DescriptorError, TopologyError, UsbProbeError, Wave3SnapshotError, Wave3UsbConnection,
    admission_error, validate_usb_topology, wave3_config_snapshot,
};

pub mod ipc;

pub const WAVE3_USB: UsbIdentity = DeviceIdentity::wave3().usb();

#[derive(Clone, Debug)]
pub struct DiscoveryPaths {
    pub usb_devices: PathBuf,
    pub sound_cards: PathBuf,
    pub asound_cards: PathBuf,
    pub asound_root: PathBuf,
}

impl Default for DiscoveryPaths {
    fn default() -> Self {
        Self {
            usb_devices: PathBuf::from("/sys/bus/usb/devices"),
            sound_cards: PathBuf::from("/sys/class/sound"),
            asound_cards: PathBuf::from("/proc/asound/cards"),
            asound_root: PathBuf::from("/proc/asound"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DeviceDefinition {
    identity: DeviceIdentity,
}

impl DeviceDefinition {
    #[must_use]
    pub const fn wave3() -> Self {
        Self { identity: DeviceIdentity::wave3() }
    }

    #[must_use]
    pub const fn identity(&self) -> DeviceIdentity {
        self.identity
    }
}

#[derive(Clone, Debug)]
pub struct DeviceRegistry {
    definitions: Vec<DeviceDefinition>,
}

impl Default for DeviceRegistry {
    fn default() -> Self {
        Self { definitions: vec![DeviceDefinition::wave3()] }
    }
}

impl DeviceRegistry {
    #[must_use]
    pub fn new(definitions: impl IntoIterator<Item = DeviceDefinition>) -> Self {
        Self { definitions: definitions.into_iter().collect() }
    }

    pub fn register(&mut self, definition: DeviceDefinition) {
        if !self.definitions.iter().any(|known| known == &definition) {
            self.definitions.push(definition);
        }
    }

    fn find(&self, usb: UsbIdentity) -> Option<DeviceDefinition> {
        self.definitions.iter().copied().find(|definition| definition.identity().usb() == usb)
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UsbTopology {
    name: String,
}

impl UsbTopology {
    pub(crate) fn new(name: &str) -> Self {
        Self { name: name.to_owned() }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.name
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AlsaCardInfo {
    pub number: u32,
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsbDeviceCandidate {
    pub identity: DeviceIdentity,
    pub topology: UsbTopology,
    pub alsa_cards: Vec<AlsaCardInfo>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoverySource {
    UsbSysfs,
    AlsaSysfs,
    AlsaProcfs,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveryFailure {
    pub source: DiscoverySource,
    pub path: String,
    pub kind: DiscoveryFailureKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiscoveryFailureKind {
    PermissionDenied,
    NotFound,
    Io { kind: io::ErrorKind },
    InvalidValue { field: &'static str },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DiscoveryReport {
    pub devices: Vec<UsbDeviceCandidate>,
    pub failures: Vec<DiscoveryFailure>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceAvailability {
    Available,
    Unavailable(ServiceFailure),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceFailure {
    NotInstalled,
    PermissionDenied,
    NotRunning,
    ProbeFailed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostAudioServices {
    pub pipewire: ServiceAvailability,
    pub wireplumber: ServiceAvailability,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostServiceInvocations {
    pub pipewire: Option<String>,
    pub wireplumber: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostAudioInventory {
    pub discovery: DiscoveryReport,
    pub services: HostAudioServices,
}

#[derive(Clone, Debug, Default)]
pub struct LinuxInventory {
    registry: DeviceRegistry,
}

impl LinuxInventory {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_registry(registry: DeviceRegistry) -> Self {
        Self { registry }
    }

    #[must_use]
    pub fn discover(&self, paths: &DiscoveryPaths) -> DiscoveryReport {
        discovery::discover_devices(&self.registry, paths)
    }

    #[must_use]
    pub fn services(&self) -> HostAudioServices {
        services::probe_services()
    }

    #[must_use]
    pub fn service_invocations(&self) -> HostServiceInvocations {
        services::probe_invocations()
    }

    #[must_use]
    pub fn inspect(&self, paths: &DiscoveryPaths) -> HostAudioInventory {
        HostAudioInventory { discovery: self.discover(paths), services: self.services() }
    }
}

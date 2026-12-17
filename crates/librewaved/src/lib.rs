mod audio;
mod audio_session;
mod control;
mod levels;
mod persistence;

pub use persistence::PersistenceError;
mod manager;

use librewave_core::{
    AudioCardSnapshot, DeviceAdmissionSnapshot, DeviceConnection, DeviceId, DeviceSnapshot,
    ServiceFailureReason, ServiceState,
};
use librewave_platform_linux::{ServiceAvailability, UsbDeviceCandidate};
pub use manager::Daemon;
use std::path::PathBuf;

fn device_snapshot(
    id: DeviceId,
    candidate: &UsbDeviceCandidate,
    previous: Option<&DeviceSnapshot>,
) -> DeviceSnapshot {
    DeviceSnapshot {
        id,
        model: candidate.identity.model(),
        connection: DeviceConnection::Connected,
        audio_cards: candidate
            .alsa_cards
            .iter()
            .map(|card| AudioCardSnapshot {
                number: card.number,
                id: card.id.clone(),
                name: card.name.clone(),
            })
            .collect(),
        admission: previous
            .map_or_else(DeviceAdmissionSnapshot::not_inspected, |device| device.admission.clone()),
    }
}

fn service_state(availability: ServiceAvailability) -> ServiceState {
    match availability {
        ServiceAvailability::Available => ServiceState::Available,
        ServiceAvailability::Unavailable(failure) => ServiceState::Unavailable {
            reason: match failure {
                librewave_platform_linux::ServiceFailure::NotInstalled => {
                    ServiceFailureReason::NotInstalled
                }
                librewave_platform_linux::ServiceFailure::PermissionDenied => {
                    ServiceFailureReason::PermissionDenied
                }
                librewave_platform_linux::ServiceFailure::NotRunning => {
                    ServiceFailureReason::NotRunning
                }
                librewave_platform_linux::ServiceFailure::ProbeFailed => {
                    ServiceFailureReason::ProbeFailed
                }
            },
        },
    }
}

/// # Errors
/// Returns the operating-system error when the daemon socket cannot be created or accepted.
pub fn run(socket_path: impl Into<PathBuf>) -> std::io::Result<()> {
    let socket_path = socket_path.into();
    let signals = librewave_platform_linux::shutdown::ShutdownSignals::install()?;
    let daemon = Daemon::new().map_err(std::io::Error::other)?;
    let daemon = std::cell::RefCell::new(daemon);
    let serving = librewave_platform_linux::ipc::serve_with_idle_deadline(
        &socket_path,
        |command| daemon.borrow_mut().handle(command, librewave_core::Origin::Client),
        || daemon.borrow_mut().control_tick(),
        || daemon.borrow_mut().audio_maintenance_tick(),
        || daemon.borrow().audio_wakeup_fd(),
        |error| eprintln!("librewaved: connection error: {error}"),
        || signals.requested(),
    );
    let cleanup = daemon.borrow_mut().quiesce_for_shutdown();
    match (serving, cleanup) {
        (Err(error), Err(cleanup)) => Err(std::io::Error::other(format!(
            "IPC stopped: {error}; audio cleanup also failed: {cleanup}"
        ))),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[must_use]
pub fn socket_path() -> PathBuf {
    librewave_platform_linux::ipc::configured_socket_path()
}

/// # Errors
/// Returns the exact profile path and validation error. Pending writes are preserved.
pub fn check_config() -> Result<(), PersistenceError> {
    let mut root = manager::profile_state_path("mixer-state.json")?;
    root.pop();
    persistence::check_profiles(&root)
}

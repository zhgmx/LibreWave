use super::{HostAudioServices, HostServiceInvocations, ServiceAvailability, ServiceFailure};
use std::fmt;
use std::io;
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::Poll;
use std::thread::JoinHandle;
mod command;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionOperation {
    ReloadUnits,
    StartDaemon,
    StopDaemon,
    RestartWirePlumber,
}

/// # Errors
/// Returns a command, timeout, or unsuccessful service operation error.
pub fn session_operation(operation: SessionOperation) -> io::Result<()> {
    let arguments: &[&str] = match operation {
        SessionOperation::ReloadUnits => &["--user", "daemon-reload"],
        SessionOperation::StartDaemon => &["--user", "start", "librewaved.service"],
        SessionOperation::StopDaemon => &["--user", "stop", "librewaved.service"],
        SessionOperation::RestartWirePlumber => &["--user", "restart", "wireplumber.service"],
    };
    let result = command::run_with_timeout(
        Command::new("systemctl").args(arguments),
        &AtomicBool::new(false),
        std::time::Duration::from_secs(10),
    )?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "user service operation {operation:?} failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(())
}

#[derive(Debug)]
pub struct HostServiceObservation {
    pub services: HostAudioServices,
    pub invocations: HostServiceInvocations,
}

#[derive(Default)]
pub struct ServiceProbe {
    job: Option<JoinHandle<HostServiceObservation>>,
    cancel: Arc<AtomicBool>,
}

impl ServiceProbe {
    /// # Errors
    /// Returns an error if the operating system cannot start the worker.
    pub fn request(&mut self) -> io::Result<()> {
        if self.job.is_some() {
            return Ok(());
        }
        self.start(|cancel| {
            let (services, wireplumber) = probe_services_with(&cancel);
            HostServiceObservation {
                services,
                invocations: probe_invocations_with(&cancel, wireplumber),
            }
        })
    }

    fn start(
        &mut self,
        work: impl FnOnce(Arc<AtomicBool>) -> HostServiceObservation + Send + 'static,
    ) -> io::Result<()> {
        let cancel = Arc::clone(&self.cancel);
        self.job = Some(
            std::thread::Builder::new()
                .name("librewave-services".to_owned())
                .spawn(move || work(cancel))?,
        );
        Ok(())
    }

    pub fn poll(&mut self) -> Poll<Option<HostServiceObservation>> {
        if self.job.as_ref().is_some_and(|job| !job.is_finished()) {
            return Poll::Pending;
        }
        Poll::Ready(self.job.take().map(|job| job.join().unwrap_or_else(|_| failed_observation())))
    }
}

impl Drop for ServiceProbe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(job) = self.job.take() {
            let _ = job.join();
        }
    }
}

#[must_use]
pub fn failed_observation() -> HostServiceObservation {
    HostServiceObservation {
        services: HostAudioServices {
            pipewire: ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed),
            wireplumber: ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed),
        },
        invocations: HostServiceInvocations::default(),
    }
}

const WIREPLUMBER: &str = "wireplumber.service";

struct UnitObservation {
    availability: ServiceAvailability,
    invocation: Option<String>,
}

pub(super) fn probe_services() -> HostAudioServices {
    probe_services_with(&AtomicBool::new(false)).0
}

pub(super) fn probe_invocations() -> HostServiceInvocations {
    let cancel = AtomicBool::new(false);
    probe_invocations_with(&cancel, probe_unit(WIREPLUMBER, &cancel).invocation)
}

fn probe_services_with(cancel: &AtomicBool) -> (HostAudioServices, Option<String>) {
    let pipewire = probe_pipewire(cancel);
    let wireplumber = probe_unit(WIREPLUMBER, cancel);
    (HostAudioServices { pipewire, wireplumber: wireplumber.availability }, wireplumber.invocation)
}

fn probe_invocations_with(
    cancel: &AtomicBool,
    wireplumber: Option<String>,
) -> HostServiceInvocations {
    HostServiceInvocations {
        pipewire: probe_unit("pipewire.service", cancel).invocation,
        wireplumber,
    }
}

fn probe_unit(unit: &str, cancel: &AtomicBool) -> UnitObservation {
    let availability = match command::run(
        Command::new("systemctl").args([
            "--user",
            "show",
            "--property=ActiveState,InvocationID",
            unit,
        ]),
        cancel,
    ) {
        Ok(output) if output.status.success() => return unit_properties(&output.stdout),
        Ok(output) => failed_unit_query(unit, &output.stderr),
        Err(error) => classify_spawn_error(&error),
    };
    UnitObservation { availability, invocation: None }
}

fn failed_unit_query(unit: &str, stderr: &[u8]) -> ServiceAvailability {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let failure = if permission_denied(&message) {
        ServiceFailure::PermissionDenied
    } else if message.lines().any(|line| {
        line.contains(unit) && (line.contains("not found") || line.contains("could not be found"))
    }) {
        ServiceFailure::NotInstalled
    } else {
        ServiceFailure::ProbeFailed
    };
    ServiceAvailability::Unavailable(failure)
}

fn unit_properties(stdout: &[u8]) -> UnitObservation {
    fn unique_property<'a>(stdout: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
        let mut values =
            stdout.split(|byte| *byte == b'\n').filter_map(|line| line.strip_prefix(key));
        let value = values.next()?;
        values.next().is_none().then_some(value)
    }

    let state = unique_property(stdout, b"ActiveState=").unwrap_or_default();
    UnitObservation {
        availability: classify_probe(state == b"active", state, b""),
        invocation: unique_property(stdout, b"InvocationID=").and_then(parse_invocation),
    }
}

fn parse_invocation(bytes: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(bytes).ok()?.trim();
    (value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn probe_pipewire(cancel: &AtomicBool) -> ServiceAvailability {
    match command::run(Command::new("pw-cli").args(["info", "0"]), cancel) {
        Ok(output) => classify_probe(output.status.success(), &output.stdout, &output.stderr),
        Err(error) => classify_spawn_error(&error),
    }
}

fn permission_denied(message: &str) -> bool {
    message.contains("permission denied")
        || message.contains("operation not permitted")
        || message.contains("access denied")
}

fn classify_probe(success: bool, stdout: &[u8], stderr: &[u8]) -> ServiceAvailability {
    if success {
        return ServiceAvailability::Available;
    }
    let output = format!("{} {}", String::from_utf8_lossy(stdout), String::from_utf8_lossy(stderr))
        .to_ascii_lowercase();
    let failure = if permission_denied(&output) {
        ServiceFailure::PermissionDenied
    } else if output.contains("not found") || output.contains("no such file") {
        ServiceFailure::NotInstalled
    } else if output.contains("could not connect")
        || output.contains("failed to connect")
        || output.contains("inactive")
        || output.contains("failed")
    {
        ServiceFailure::NotRunning
    } else {
        ServiceFailure::ProbeFailed
    };
    ServiceAvailability::Unavailable(failure)
}

fn classify_spawn_error(error: &io::Error) -> ServiceAvailability {
    let failure = match error.kind() {
        io::ErrorKind::NotFound => ServiceFailure::NotInstalled,
        io::ErrorKind::PermissionDenied => ServiceFailure::PermissionDenied,
        _ => ServiceFailure::ProbeFailed,
    };
    ServiceAvailability::Unavailable(failure)
}

impl fmt::Display for ServiceFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            ServiceFailure::NotInstalled => "not installed",
            ServiceFailure::PermissionDenied => "permission denied",
            ServiceFailure::NotRunning => "not running",
            ServiceFailure::ProbeFailed => "probe failed",
        };
        formatter.write_str(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_service_worker_never_blocks_polling() {
        let (release, wait) = std::sync::mpsc::channel();
        let mut probe = ServiceProbe::default();
        assert!(matches!(probe.poll(), Poll::Ready(None)));
        probe
            .start(move |_| {
                wait.recv().expect("release worker");
                failed_observation()
            })
            .expect("start");
        let stayed_pending = (0..100).all(|_| probe.poll().is_pending());
        release.send(()).expect("release");
        assert!(stayed_pending);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Poll::Ready(Some(observed)) = probe.poll() {
                assert_eq!(
                    observed.services.pipewire,
                    ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed)
                );
                break;
            }
            assert!(std::time::Instant::now() < deadline, "worker completion");
            std::thread::yield_now();
        }
        assert!(matches!(probe.poll(), Poll::Ready(None)));
    }

    const FIXTURE_PIPEWIRE_FAILURE: &str =
        include_str!("../tests/fixtures/services/pipewire-not-running.txt");
    const FIXTURE_WIREPLUMBER_ACTIVE: &str =
        include_str!("../tests/fixtures/services/wireplumber-active.txt");

    #[test]
    fn classifies_status_probe_failures() {
        assert_eq!(
            classify_probe(false, b"", b"Operation not permitted"),
            ServiceAvailability::Unavailable(ServiceFailure::PermissionDenied)
        );
        assert_eq!(
            classify_probe(false, b"", b"Could not connect to PipeWire"),
            ServiceAvailability::Unavailable(ServiceFailure::NotRunning)
        );
        assert_eq!(
            classify_probe(false, b"", b"No such file or directory"),
            ServiceAvailability::Unavailable(ServiceFailure::NotInstalled)
        );
        assert_eq!(classify_probe(true, b"object", b""), ServiceAvailability::Available);
    }

    #[test]
    fn classifies_service_fixtures() {
        assert_eq!(
            classify_probe(false, b"", FIXTURE_PIPEWIRE_FAILURE.as_bytes()),
            ServiceAvailability::Unavailable(ServiceFailure::NotRunning)
        );
        let unit = unit_properties(FIXTURE_WIREPLUMBER_ACTIVE.as_bytes());
        assert_eq!(unit.availability, ServiceAvailability::Available);
        assert_eq!(unit.invocation.as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    }

    #[test]
    fn failed_queries_do_not_report_a_stopped_or_missing_service() {
        for error in [
            b"Failed to connect to user scope bus via local transport: No such file or directory"
                .as_slice(),
            b"Failed to connect to bus: Connection refused",
            b"Failed to get properties of wireplumber.service: Connection timed out",
        ] {
            assert_eq!(
                failed_unit_query(WIREPLUMBER, error),
                ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed),
            );
        }
        assert_eq!(
            failed_unit_query(WIREPLUMBER, b"Unit wireplumber.service could not be found."),
            ServiceAvailability::Unavailable(ServiceFailure::NotInstalled),
        );
        assert_eq!(
            failed_unit_query(WIREPLUMBER, b"Access denied"),
            ServiceAvailability::Unavailable(ServiceFailure::PermissionDenied),
        );
        assert_eq!(
            unit_properties(b"ActiveState=failed").availability,
            ServiceAvailability::Unavailable(ServiceFailure::NotRunning),
        );
    }

    #[test]
    fn service_state_and_restart_identity_are_independent() {
        let inactive = unit_properties(
            b"InvocationID=0123456789abcdef0123456789ABCDEF\nActiveState=inactive\n",
        );
        assert_eq!(
            inactive.availability,
            ServiceAvailability::Unavailable(ServiceFailure::NotRunning)
        );
        assert_eq!(inactive.invocation.as_deref(), Some("0123456789abcdef0123456789abcdef"));
        for output in
            [b"ActiveState=active\n".as_slice(), b"ActiveState=active\nInvocationID=bad\n"]
        {
            let unit = unit_properties(output);
            assert_eq!(unit.availability, ServiceAvailability::Available);
            assert_eq!(unit.invocation, None);
        }
        for output in
            [b"InvocationID=active\n".as_slice(), b"ActiveState=active\nActiveState=inactive\n"]
        {
            let unit = unit_properties(output);
            assert_eq!(
                unit.availability,
                ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed)
            );
        }
    }

    #[test]
    fn invocation_probe_accepts_only_a_complete_hex_token() {
        assert_eq!(
            parse_invocation(b"0123456789abcdef0123456789ABCDEF\n"),
            Some("0123456789abcdef0123456789abcdef".to_owned())
        );
        for invalid in [b"".as_slice(), b"0\n", b"0123456789abcdef0123456789abcdeg\n"] {
            assert_eq!(parse_invocation(invalid), None);
        }
    }
}

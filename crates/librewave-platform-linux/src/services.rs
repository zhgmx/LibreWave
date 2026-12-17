use super::{HostAudioServices, HostServiceInvocations, ServiceAvailability, ServiceFailure};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, pidfd_open};
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::process::{Command, Output};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::Poll;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
mod command;
mod manager;
mod pipewire;

pub(super) use pipewire::probe as probe_pipewire;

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

struct ServiceWatch {
    pids: [Pid; 2],
    handles: [OwnedFd; 2],
    confirmed: Option<Instant>,
    events: Option<manager::UnitEvents>,
}

impl ServiceWatch {
    fn observe(
        previous: Option<Self>,
        pids: [Pid; 2],
        events: Option<manager::UnitEvents>,
    ) -> Option<Self> {
        if let Some(mut watch) = previous
            && watch.pids == pids
            && watch.running()
        {
            watch.events = events;
            watch.confirmed = Some(Instant::now());
            return Some(watch);
        }
        let [pipewire, wireplumber] = pids;
        let open = |pid| pidfd_open(pid, PidfdFlags::empty()).ok();
        Some(Self { pids, handles: [open(pipewire)?, open(wireplumber)?], confirmed: None, events })
    }

    fn running(&self) -> bool {
        let mut handles = self.handles.each_ref().map(|fd| PollFd::new(fd, PollFlags::IN));
        matches!(poll(&mut handles, Some(&Timespec::default())), Ok(0))
    }
}

type ServiceCheck = (HostServiceObservation, Option<ServiceWatch>);

#[derive(Default)]
pub struct ServiceProbe {
    job: Option<JoinHandle<ServiceCheck>>,
    watch: Option<ServiceWatch>,
    cancel: Arc<AtomicBool>,
}

impl ServiceProbe {
    /// # Errors
    /// Returns an error if the operating system cannot start the worker.
    pub fn request(&mut self) -> io::Result<()> {
        if self.job.is_some() {
            return Ok(());
        }
        let previous = self.watch.take();
        self.start(move |cancel| probe_services_with(&cancel, previous))
    }

    #[must_use]
    pub fn services_running(&mut self, now: Instant) -> bool {
        self.watch.as_mut().is_some_and(|watch| {
            if watch.events.as_mut().is_some_and(manager::UnitEvents::changed) {
                watch.confirmed = None;
            }
            watch.confirmed.is_some_and(|at| now.duration_since(at) < Duration::from_secs(30))
                && watch.running()
        })
    }

    fn start(
        &mut self,
        work: impl FnOnce(Arc<AtomicBool>) -> ServiceCheck + Send + 'static,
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
        Poll::Ready(self.job.take().map(|job| {
            let (observation, watch) = job.join().unwrap_or_else(|_| (failed_observation(), None));
            self.watch = watch;
            observation
        }))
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

const PIPEWIRE: &str = "pipewire.service";
const WIREPLUMBER: &str = "wireplumber.service";

struct UnitObservation {
    availability: ServiceAvailability,
    invocation: Option<String>,
    main_pid: Option<Pid>,
}

impl UnitObservation {
    fn running_pid(&self) -> Option<Pid> {
        self.invocation.as_ref()?;
        if self.availability != ServiceAvailability::Available {
            return None;
        }
        self.main_pid
    }
}

pub(super) fn probe_services() -> HostAudioServices {
    probe_services_with(&AtomicBool::new(false), None).0.services
}

pub(super) fn probe_invocations() -> HostServiceInvocations {
    probe_units(&AtomicBool::new(false)).invocations
}

fn probe_services_with(cancel: &AtomicBool, previous: Option<ServiceWatch>) -> ServiceCheck {
    let pipewire = probe_pipewire(cancel);
    let UnitCheck { wireplumber, invocations, pids, events } = probe_units(cancel);
    let watch = pids
        .filter(|_| pipewire == ServiceAvailability::Available)
        .and_then(|pids| ServiceWatch::observe(previous, pids, events));
    (
        HostServiceObservation {
            services: HostAudioServices { pipewire, wireplumber },
            invocations,
        },
        watch,
    )
}

struct UnitCheck {
    wireplumber: ServiceAvailability,
    invocations: HostServiceInvocations,
    pids: Option<[Pid; 2]>,
    events: Option<manager::UnitEvents>,
}

impl UnitCheck {
    fn unavailable(status: ServiceAvailability) -> Self {
        Self {
            wireplumber: status,
            invocations: HostServiceInvocations::default(),
            pids: None,
            events: None,
        }
    }
}

fn probe_units(cancel: &AtomicBool) -> UnitCheck {
    let start = Instant::now();
    if !cancel.load(Ordering::Acquire)
        && let Ok(units) = manager::observe(start + command::PROBE_TIMEOUT / 2, cancel)
    {
        return units;
    }
    match command::run_until(
        Command::new("systemctl").args([
            "--user",
            "show",
            "--property=Names,ActiveState,InvocationID,MainPID",
            WIREPLUMBER,
            PIPEWIRE,
        ]),
        cancel,
        start + command::PROBE_TIMEOUT,
    ) {
        Ok(output) => audio_units(&output),
        Err(error) => UnitCheck::unavailable(classify_spawn_error(&error)),
    }
}

fn unique<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn audio_unit_name(record: &str) -> Option<&str> {
    let names = unique(record.lines().filter_map(|line| line.strip_prefix("Names=")))?;
    unique(names.split_ascii_whitespace().filter(|&name| matches!(name, WIREPLUMBER | PIPEWIRE)))
}

fn audio_units(output: &Output) -> UnitCheck {
    let records = String::from_utf8_lossy(&output.stdout);
    let observe = |unit| {
        unique(records.split("\n\n").filter(|block| audio_unit_name(block) == Some(unit)))
            .map(|block| unit_properties(block.as_bytes()))
    };
    let wireplumber = observe(WIREPLUMBER).unwrap_or_else(|| UnitObservation {
        availability: if output.status.success() {
            ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed)
        } else {
            failed_wireplumber_query(&output.stderr)
        },
        invocation: None,
        main_pid: None,
    });
    unit_check(wireplumber, observe(PIPEWIRE))
}

fn unit_check(wireplumber: UnitObservation, pipewire: Option<UnitObservation>) -> UnitCheck {
    let pids = pipewire
        .as_ref()
        .and_then(UnitObservation::running_pid)
        .zip(wireplumber.running_pid())
        .filter(|(a, b)| a != b)
        .map(|(pw, wp)| [pw, wp]);
    UnitCheck {
        wireplumber: wireplumber.availability,
        invocations: HostServiceInvocations {
            pipewire: pipewire.and_then(|unit| unit.invocation),
            wireplumber: wireplumber.invocation,
        },
        pids,
        events: None,
    }
}

fn failed_wireplumber_query(stderr: &[u8]) -> ServiceAvailability {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let mut relevant =
        message.lines().filter(|line| !line.contains(PIPEWIRE) || line.contains(WIREPLUMBER));
    let failure = if relevant.clone().any(permission_denied) {
        ServiceFailure::PermissionDenied
    } else if relevant.any(|line| {
        line.contains(WIREPLUMBER)
            && (line.contains("not found") || line.contains("could not be found"))
    }) {
        ServiceFailure::NotInstalled
    } else {
        ServiceFailure::ProbeFailed
    };
    ServiceAvailability::Unavailable(failure)
}

fn unit_properties(stdout: &[u8]) -> UnitObservation {
    fn unique_property<'a>(stdout: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
        unique(stdout.split(|byte| *byte == b'\n').filter_map(|line| line.strip_prefix(key)))
    }

    let state = unique_property(stdout, b"ActiveState=").unwrap_or_default();
    UnitObservation {
        availability: classify_probe(state == b"active", state, b""),
        invocation: unique_property(stdout, b"InvocationID=").and_then(parse_invocation),
        main_pid: unique_property(stdout, b"MainPID=")
            .and_then(|value| std::str::from_utf8(value).ok()?.parse::<i32>().ok())
            .filter(|&pid| pid > 0)
            .and_then(Pid::from_raw),
    }
}

fn parse_invocation(bytes: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(bytes).ok()?.trim();
    (value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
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
                (failed_observation(), None)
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

    fn unit_reply(records: &str) -> Output {
        Output {
            status: std::process::ExitStatus::default(),
            stdout: records.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    const PIPEWIRE_RECORD: &str = "Names=pipewire.service\nActiveState=inactive\n\
        InvocationID=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
    const WIREPLUMBER_RECORD: &str = "ActiveState=active\n\
        Names=pipewire-session-manager.service wireplumber.service\n\
        InvocationID=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n";

    #[test]
    fn service_queries_match_aliases_without_relying_on_output_order() {
        let reply = format!("{PIPEWIRE_RECORD}\n{WIREPLUMBER_RECORD}");
        let UnitCheck { wireplumber: status, invocations: ids, .. } =
            audio_units(&unit_reply(&reply));
        assert_eq!(status, ServiceAvailability::Available);
        assert_eq!(ids.pipewire.as_deref(), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert_eq!(ids.wireplumber.as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    }

    #[test]
    fn only_confirmed_live_services_defer_queries_until_the_next_audit() {
        use std::process::Stdio;
        for watch_pipewire in [true, false] {
            let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().expect("hold child");
            let (a, b) = (child.id(), std::process::id());
            let (pw, wp) = if watch_pipewire { (a, b) } else { (b, a) };
            let reply = format!(
                "{}MainPID={pw}\n\n{WIREPLUMBER_RECORD}MainPID={wp}\n",
                PIPEWIRE_RECORD.replace("inactive", "active")
            );
            let UnitCheck { pids, .. } = audio_units(&unit_reply(&reply));
            let pids = pids.expect("both active");
            let mut probe = ServiceProbe::default();
            probe.watch = ServiceWatch::observe(None, pids, None);
            assert!(!probe.services_running(Instant::now()));
            probe.watch = ServiceWatch::observe(probe.watch.take(), pids, None);
            let now = Instant::now();
            assert!(probe.services_running(now));
            assert!(!probe.services_running(now + Duration::from_secs(30)));
            assert!(child.wait().expect("exit").success());
            assert!(!probe.services_running(now));
        }
    }

    #[test]
    fn unreliable_service_process_ids_require_a_fresh_check() {
        let records = format!(
            "{}MainPID=23\n\n{WIREPLUMBER_RECORD}MainPID=42\n",
            PIPEWIRE_RECORD.replace("inactive", "active")
        );
        for invalid in ["0", "-1", "42", "2147483648", "23\nMainPID=23"] {
            assert!(audio_units(&unit_reply(&records.replace("23", invalid))).pids.is_none());
        }
        assert!(audio_units(&unit_reply(&records.replace("active", "inactive"))).pids.is_none());
        assert!(audio_units(&unit_reply(&records.replace("InvocationID=", ""))).pids.is_none());
    }

    #[test]
    fn a_failed_unit_query_preserves_the_other_service_record() {
        use std::os::unix::process::ExitStatusExt;
        let partial = |record, denied| Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stderr: format!("Failed to get properties of {denied}: Access denied").into_bytes(),
            ..unit_reply(record)
        };
        let UnitCheck { wireplumber: status, invocations: ids, .. } =
            audio_units(&partial(WIREPLUMBER_RECORD, PIPEWIRE));
        assert_eq!(status, ServiceAvailability::Available);
        assert_eq!(ids.wireplumber.as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert_eq!(ids.pipewire, None);

        let UnitCheck { wireplumber: status, invocations: ids, .. } =
            audio_units(&partial(PIPEWIRE_RECORD, WIREPLUMBER));
        assert_eq!(status, ServiceAvailability::Unavailable(ServiceFailure::PermissionDenied));
        assert_eq!(ids.wireplumber, None);
        assert_eq!(ids.pipewire.as_deref(), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn missing_or_ambiguous_services_do_not_borrow_another_restart_id() {
        for other in [
            "",
            &format!("{WIREPLUMBER_RECORD}\n{WIREPLUMBER_RECORD}"),
            "Names=wireplumber.service.other\nActiveState=active\n",
            "Names=pipewire.service wireplumber.service\nActiveState=active\n",
        ] {
            let UnitCheck { wireplumber: status, invocations: ids, .. } =
                audio_units(&unit_reply(&format!("{PIPEWIRE_RECORD}\n{other}")));
            assert_eq!(status, ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed));
            assert_eq!(ids.wireplumber, None);
            assert_eq!(ids.pipewire.as_deref(), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        }
        let UnitCheck { wireplumber: status, invocations: ids, .. } =
            audio_units(&unit_reply(WIREPLUMBER_RECORD));
        assert_eq!(status, ServiceAvailability::Available);
        assert_eq!(ids.pipewire, None);
        assert_eq!(ids.wireplumber.as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    }

    #[test]
    fn failed_queries_do_not_report_a_stopped_or_missing_service() {
        for error in [
            b"Failed to connect to user scope bus via local transport: No such file or directory"
                .as_slice(),
            b"Failed to connect to bus: Connection refused",
            b"Failed to get properties of wireplumber.service: Connection timed out",
            b"Failed to get properties of pipewire.service: Access denied",
        ] {
            assert_eq!(
                failed_wireplumber_query(error),
                ServiceAvailability::Unavailable(ServiceFailure::ProbeFailed),
            );
        }
        assert_eq!(
            failed_wireplumber_query(b"Unit wireplumber.service could not be found."),
            ServiceAvailability::Unavailable(ServiceFailure::NotInstalled),
        );
        assert_eq!(
            failed_wireplumber_query(b"Access denied"),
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

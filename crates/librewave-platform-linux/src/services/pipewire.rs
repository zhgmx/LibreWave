use super::{ServiceAvailability, ServiceFailure, command};
use ::pipewire as pw;
use pw::loop_::Timeout;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(crate) fn probe(cancel: &AtomicBool) -> ServiceAvailability {
    match check_core(cancel) {
        Ok(()) => ServiceAvailability::Available,
        Err(error) => ServiceAvailability::Unavailable(error),
    }
}

fn connection_error(errno: i32) -> ServiceFailure {
    match errno {
        libc::EPERM | libc::EACCES => ServiceFailure::PermissionDenied,
        libc::EHOSTDOWN | libc::EPIPE | libc::ECONNREFUSED | libc::ECONNRESET | libc::ENOENT => {
            ServiceFailure::NotRunning
        }
        _ => ServiceFailure::ProbeFailed,
    }
}

fn check_core(cancel: &AtomicBool) -> Result<(), ServiceFailure> {
    let deadline = Instant::now() + command::PROBE_TIMEOUT;
    if cancel.load(Ordering::Relaxed) {
        return Err(ServiceFailure::ProbeFailed);
    }
    pw::init();
    let main_loop =
        pw::main_loop::MainLoopRc::new(None).map_err(|_| ServiceFailure::ProbeFailed)?;
    let context =
        pw::context::ContextRc::new(&main_loop, None).map_err(|_| ServiceFailure::ProbeFailed)?;
    let core = context.connect_rc(None).map_err(|_| {
        connection_error(std::io::Error::last_os_error().raw_os_error().unwrap_or_default())
    })?;
    let info = Rc::new(Cell::new(false));
    let error = Rc::new(Cell::new(None));
    let received = Rc::clone(&info);
    let failed = Rc::clone(&error);
    let _listener = core
        .add_listener_local()
        .info(move |_| received.set(true))
        .error(move |_, _, errno, _| failed.set(Some(connection_error(errno.saturating_neg()))))
        .register();
    while !cancel.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        main_loop.loop_().iterate(Timeout::Finite(remaining.min(Duration::from_millis(5))));
        if let Some(failure) = error.take() {
            return Err(failure);
        }
        if info.get() {
            return Ok(());
        }
    }
    Err(ServiceFailure::ProbeFailed)
}

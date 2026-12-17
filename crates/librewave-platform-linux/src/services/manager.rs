use super::{
    PIPEWIRE, ServiceAvailability, ServiceFailure, UnitCheck, UnitObservation, WIREPLUMBER,
    classify_probe, command, unit_check,
};
use async_io::Timer;
use futures_lite::{Stream, future};
use rustix::process::Pid;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Waker};
use std::time::{Duration, Instant};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, MessageStream};

const DESTINATION: &str = "org.freedesktop.systemd1";
const ROOT: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
const SERVICE: &str = "org.freedesktop.systemd1.Service";

pub(super) struct UnitEvents([MessageStream; 3]);

impl UnitEvents {
    pub(super) fn changed(&mut self) -> bool {
        let mut cx = Context::from_waker(Waker::noop());
        self.0.iter_mut().any(|stream| Pin::new(stream).poll_next(&mut cx).is_ready())
    }
}

pub(super) fn observe(deadline: Instant, cancel: &AtomicBool) -> zbus::Result<UnitCheck> {
    let timeout = async {
        while Instant::now() < deadline && !cancel.load(Ordering::Acquire) {
            Timer::at(deadline.min(Instant::now() + Duration::from_millis(5))).await;
        }
        Err(zbus::Error::Failure("service probe cancelled or expired".into()))
    };
    async_io::block_on(future::or(
        async {
            let conn = zbus::connection::Builder::session()?
                .method_timeout(command::PROBE_TIMEOUT)
                .build()
                .await?;
            read_units(&conn).await
        },
        timeout,
    ))
}

async fn read_units(conn: &Connection) -> zbus::Result<UnitCheck> {
    let owner_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, DESTINATION)?
        .build();
    let owner = MessageStream::for_match_rule(owner_rule, conn, Some(4)).await?;
    conn.call_method(Some(DESTINATION), ROOT, Some(MANAGER), "Subscribe", &()).await?;
    let pw = unit_path(conn, PIPEWIRE).await?;
    let wp = unit_path(conn, WIREPLUMBER).await?;
    let mut events = match (&pw, &wp) {
        (Some(a), Some(b)) if a == b => {
            return Err(zbus::Error::Failure("ambiguous audio units".into()));
        }
        (Some(a), Some(b)) => {
            Some(UnitEvents([owner, changes(conn, a).await?, changes(conn, b).await?]))
        }
        _ => None,
    };
    let pipewire = match pw {
        Some(path) => Some(properties(conn, &path).await?),
        None => None,
    };
    let wireplumber = match wp {
        Some(path) => properties(conn, &path).await?,
        None => UnitObservation {
            availability: ServiceAvailability::Unavailable(ServiceFailure::NotRunning),
            invocation: None,
            main_pid: None,
        },
    };
    if events.as_mut().is_some_and(UnitEvents::changed) {
        return Err(zbus::Error::Failure("audio units changed during query".into()));
    }
    let mut units = unit_check(wireplumber, pipewire);
    units.events = events;
    Ok(units)
}

async fn unit_path(conn: &Connection, unit: &str) -> zbus::Result<Option<OwnedObjectPath>> {
    match conn.call_method(Some(DESTINATION), ROOT, Some(MANAGER), "GetUnit", &(unit,)).await {
        Ok(message) => message.body().deserialize().map(Some),
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.systemd1.NoSuchUnit" =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn changes(conn: &Connection, path: &OwnedObjectPath) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(DESTINATION)?
        .path(path.as_str())?
        .interface(PROPERTIES)?
        .member("PropertiesChanged")?
        .build();
    MessageStream::for_match_rule(rule, conn, Some(4)).await
}

async fn properties(conn: &Connection, path: &OwnedObjectPath) -> zbus::Result<UnitObservation> {
    let get = |interface: &'static str, key: &'static str| async move {
        conn.call_method(
            Some(DESTINATION),
            path.as_str(),
            Some(PROPERTIES),
            "Get",
            &(interface, key),
        )
        .await?
        .body()
        .deserialize::<OwnedValue>()
    };
    let state = String::try_from(get(UNIT, "ActiveState").await?)?;
    let identity = Vec::<u8>::try_from(get(UNIT, "InvocationID").await?)?;
    let pid = u32::try_from(get(SERVICE, "MainPID").await?)?;
    let invocation = <[u8; 16]>::try_from(identity)
        .ok()
        .filter(|id| *id != [0; 16])
        .map(|bytes| format!("{:032x}", u128::from_be_bytes(bytes)));
    let main_pid = i32::try_from(pid).ok().and_then(Pid::from_raw);
    Ok(UnitObservation {
        availability: classify_probe(state == "active", state.as_bytes(), b""),
        invocation,
        main_pid,
    })
}

#[cfg(test)]
mod tests;

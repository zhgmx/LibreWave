use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use zbus::connection::Builder;
use zbus::zvariant::Value;

const PW: &str = "/org/freedesktop/systemd1/unit/pipewire_2eservice";
const WP: &str = "/org/freedesktop/systemd1/unit/wireplumber_2eservice";

struct Bus(Child);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Manager {
    subscribed: bool,
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    fn subscribe(&mut self) {
        self.subscribed = true;
    }

    fn get_unit(&self, name: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        if !self.subscribed {
            return Err(zbus::fdo::Error::Failed("missing subscription".into()));
        }
        let path = match name {
            "pipewire.service" => PW,
            "wireplumber.service" => WP,
            _ => return Err(zbus::fdo::Error::InvalidArgs(name.into())),
        };
        Ok(OwnedObjectPath::try_from(path).expect("unit object path"))
    }
}

struct Unit {
    state: &'static str,
    identity: u8,
}

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn active_state(&self) -> &'static str {
        self.state
    }

    #[zbus(property, name = "InvocationID")]
    fn invocation_id(&self) -> Vec<u8> {
        vec![self.identity; 16]
    }
}

struct Service(u32);

#[zbus::interface(name = "org.freedesktop.systemd1.Service")]
impl Service {
    #[zbus(property, name = "MainPID")]
    fn main_pid(&self) -> u32 {
        self.0
    }
}

async fn wait_for_change(mut events: UnitEvents) {
    while !events.changed() {
        Timer::after(Duration::from_millis(2)).await;
    }
}

#[test]
#[ignore = "requires dbus-daemon"]
fn service_notifications_and_disconnect_invalidate_a_live_snapshot() {
    let mut bus = Bus(Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("private bus"));
    let mut address = String::new();
    BufReader::new(bus.0.stdout.take().expect("address pipe"))
        .read_line(&mut address)
        .expect("bus address");
    let connection = || Builder::address(address.trim()).expect("private address");
    async_io::block_on(future::or(
        async {
            let manager = connection()
                .name(DESTINATION)?
                .serve_at(ROOT, Manager { subscribed: false })?
                .serve_at(PW, Unit { state: "active", identity: 0xab })?
                .serve_at(PW, Service(123))?
                .serve_at(WP, Unit { state: "active", identity: 0xcd })?
                .serve_at(WP, Service(456))?
                .build()
                .await?;
            for path in [PW, WP] {
                let snapshot = read_units(&connection().build().await?).await?;
                assert_eq!(snapshot.wireplumber, ServiceAvailability::Available);
                assert_eq!(snapshot.invocations.pipewire, Some("ab".repeat(16)));
                assert_eq!(snapshot.invocations.wireplumber, Some("cd".repeat(16)));
                assert_eq!(snapshot.pids.expect("active pair").map(Pid::as_raw_pid), [123, 456]);
                let mut events = snapshot.events.expect("event subscriptions");
                assert!(!events.changed());
                let changes = (UNIT, HashMap::<&str, Value>::new(), vec!["ActiveState"]);
                manager
                    .emit_signal(None::<&str>, path, PROPERTIES, "PropertiesChanged", &changes)
                    .await?;
                wait_for_change(events).await;
            }
            let owner = read_units(&connection().build().await?)
                .await?
                .events
                .expect("event subscriptions");
            manager.release_name(DESTINATION).await?;
            wait_for_change(owner).await;
            manager.request_name(DESTINATION).await?;
            let disconnected = read_units(&connection().build().await?)
                .await?
                .events
                .expect("event subscriptions");
            drop(bus);
            wait_for_change(disconnected).await;
            Ok::<_, zbus::Error>(())
        },
        async {
            Timer::after(Duration::from_secs(5)).await;
            panic!("missed service notification or disconnect")
        },
    ))
    .expect("service check");
}

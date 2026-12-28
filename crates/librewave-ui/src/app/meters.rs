use super::{
    Shell,
    controls::tip,
    theme::{DANGER, LINE},
};
use gpui::{Bounds, Context, Div, Stateful, canvas, div, fill, point, prelude::*, px, rgb, size};
use librewave_core::{Command, MeterFrame, MeterSnapshot, MixerRuntimeState, StereoLevels};
use librewave_ipc::Response;
use librewave_platform_linux::ipc::{Client, ClientError};

pub(super) struct MetersChanged;

impl gpui::EventEmitter<MetersChanged> for Shell {}

impl Shell {
    pub(super) fn audio_active(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| s.mixer.runtime == MixerRuntimeState::Active)
    }

    pub(super) fn poll_meters(&mut self, cx: &mut Context<Self>) {
        if self.window_visibility == gpui::WindowVisibility::Hidden {
            return;
        }
        if self.expire_meters(std::time::Instant::now()) {
            cx.emit(MetersChanged);
        }
        if self.pending || self.meter_request_epoch.is_some() || !self.audio_active() {
            return;
        }
        let epoch = self.request_epoch;
        self.meter_request_epoch = Some(epoch);
        let socket = self.socket.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Client::new(socket).request(Command::GetMeters) })
                .await;
            let _ = this.update(cx, |this, cx| this.receive_meters(epoch, result, cx));
        })
        .detach();
    }

    fn receive_meters(
        &mut self,
        epoch: u64,
        result: Result<Response, ClientError>,
        cx: &mut Context<Self>,
    ) {
        if self.apply_meter_result(epoch, result) {
            cx.emit(MetersChanged);
        }
    }

    fn apply_meter_result(&mut self, epoch: u64, result: Result<Response, ClientError>) -> bool {
        self.meter_request_epoch = None;
        if epoch != self.request_epoch {
            return false;
        }
        let (next, error): (Option<MeterFrame>, Option<String>) = if self.audio_active() {
            match result {
                Ok(Response::Meters { meters: MeterSnapshot::Live { frame } }) => {
                    (Some(frame), None)
                }
                Ok(Response::Meters { meters: MeterSnapshot::Waiting }) => {
                    (None, Some("No recent audio block.".to_owned()))
                }
                Ok(Response::Meters { meters: MeterSnapshot::Unavailable { reason } }) => {
                    (None, Some(reason.to_string()))
                }
                Ok(_) => {
                    (None, Some("The daemon returned an unexpected meter response.".to_owned()))
                }
                Err(error) => (None, Some(error.to_string())),
            }
        } else {
            (None, None)
        };
        let changed = self.meter_error != error
            || match (&self.meters, &next) {
                (Some(old), Some(new)) => !same_peaks(old, new),
                (None, None) => false,
                _ => true,
            };
        self.meter_error = error;
        self.meters_received = next.as_ref().map(|_| std::time::Instant::now());
        self.meters = next;
        changed
    }

    fn expire_meters(&mut self, now: std::time::Instant) -> bool {
        if self.meters_received.is_some_and(|received| {
            now.saturating_duration_since(received) > std::time::Duration::from_millis(350)
        }) {
            self.meters_received = None;
            self.meter_error = Some("Meter reading expired.".to_owned());
            return self.meters.take().is_some();
        }
        false
    }
}

const FULL_SCALE: u32 = 1_000_000;
const METER_FLOOR: u32 = FULL_SCALE / 1000;

fn displayed_peaks(levels: StereoLevels) -> [u32; 2] {
    [levels.peak_left, levels.peak_right].map(|p| p.clamp(METER_FLOOR, FULL_SCALE + 1))
}

fn same_peaks(old: &MeterFrame, new: &MeterFrame) -> bool {
    let source_peaks = |s: &librewave_core::SourceLevels| (s.source, displayed_peaks(s.levels));
    let mix_peaks = |frame: &MeterFrame| {
        let [_microphone, monitor, stream] = frame.outputs;
        [monitor, stream].map(displayed_peaks)
    };
    mix_peaks(old) == mix_peaks(new)
        && old.sources.iter().map(source_peaks).eq(new.sources.iter().map(source_peaks))
}

pub(super) fn bar(
    key: &str,
    levels: Option<StereoLevels>,
    color: u32,
    error: Option<&str>,
) -> Stateful<Div> {
    let hint = match levels {
        Some(_) => "Stereo peak level, −60 to 0 dBFS",
        None => error.unwrap_or("Meter unavailable"),
    };
    let peaks = levels.map_or([0; 2], displayed_peaks);
    div()
        .id(format!("meter-{key}"))
        .w_full()
        .h(px(9.))
        .flex_shrink_0()
        .when(levels.is_none(), |view| view.opacity(0.4))
        .tooltip(tip(hint.to_owned()))
        .child(
            canvas(
                |_, _, _| (),
                move |area, (), window, _| {
                    for (peak, y) in peaks.into_iter().zip([area.top(), area.top() + px(6.)]) {
                        let mut track =
                            Bounds::new(point(area.left(), y), size(area.size.width, px(3.)));
                        window.paint_quad(fill(track, rgb(LINE)).corner_radii(px(1.5)));
                        if peak > METER_FLOOR {
                            track.size.width *= fraction(peak);
                            let ink = if peak > FULL_SCALE { DANGER } else { color };
                            window.paint_quad(fill(track, rgb(ink)).corner_radii(px(1.5)));
                        }
                    }
                },
            )
            .size_full(),
        )
}

#[allow(clippy::cast_possible_truncation)]
fn fraction(peak: u32) -> f32 {
    if peak == 0 {
        return 0.;
    }
    ((20. * (f64::from(peak) / f64::from(FULL_SCALE)).log10() + 60.) / 60.).clamp(0., 1.) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_scale_distinguishes_silence_and_measured_signal() {
        assert!(fraction(0).abs() < f32::EPSILON);
        assert!((fraction(1_000_000) - 1.).abs() < f32::EPSILON);
        assert!((fraction(10_000) - 1. / 3.).abs() < 0.0001);
        assert!((fraction(u32::MAX) - 1.).abs() < f32::EPSILON);
    }

    #[test]
    fn fresh_blocks_only_redraw_on_visible_peak_or_availability_changes() {
        let mut snapshot = librewave_core::Snapshot::empty();
        snapshot.mixer.runtime = MixerRuntimeState::Active;
        let mut shell = super::super::tests::shell_with(snapshot);
        let mut frame = MeterFrame {
            sequence: 1,
            sources: vec![librewave_core::SourceLevels {
                source: librewave_core::SYSTEM_SOURCE_ID,
                levels: StereoLevels::default(),
            }],
            outputs: [StereoLevels::default(); 3],
        };
        let live = |frame: &MeterFrame| {
            Ok(Response::Meters { meters: MeterSnapshot::Live { frame: frame.clone() } })
        };
        assert!(shell.apply_meter_result(0, live(&frame)));
        let now = std::time::Instant::now();
        shell.meters_received = now.checked_sub(std::time::Duration::from_millis(300));
        frame.sequence += 1;
        frame.sources[0].levels.peak_left = 500;
        frame.sources[0].levels.rms_left = 12;
        frame.outputs[0].peak_left = 25_000;
        frame.outputs[1].peak_right = 50;
        frame.outputs[1].rms_right = 12;
        assert!(!shell.apply_meter_result(0, live(&frame)));
        assert!(!shell.expire_meters(now + std::time::Duration::from_millis(100)));
        frame.sources[0].levels.peak_right = 12_000;
        assert!(shell.apply_meter_result(0, live(&frame)));
        frame.sources[0].source = librewave_core::MICROPHONE_SOURCE_ID;
        assert!(shell.apply_meter_result(0, live(&frame)));
        frame.outputs[1].peak_left = 1_000_000;
        assert!(shell.apply_meter_result(0, live(&frame)));
        frame.outputs[1].peak_left += 1;
        assert!(shell.apply_meter_result(0, live(&frame)), "clip color changed");
        frame.outputs[1].peak_left += 10_000;
        assert!(!shell.apply_meter_result(0, live(&frame)));
        frame.outputs[2].peak_right = 50_000;
        assert!(shell.apply_meter_result(0, live(&frame)));
        assert!(
            shell.apply_meter_result(0, Ok(Response::Meters { meters: MeterSnapshot::Waiting }))
        );
        assert!(shell.meters.is_none());
        assert!(shell.apply_meter_result(0, live(&frame)));
    }

    #[cfg(feature = "gpui-tests")]
    fn live_picker(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<Shell>, &mut gpui::VisualTestContext) {
        use super::super::tests::{shell_with, snapshot_with_controls};
        use librewave_core::{DeviceWriteAccess, SYSTEM_SOURCE_ID};

        let mut snapshot = snapshot_with_controls(DeviceWriteAccess::Ready);
        snapshot.mixer.runtime = MixerRuntimeState::Active;
        let (shell, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_channel(SYSTEM_SOURCE_ID, window, cx);
                cx.notify();
            });
        });
        (shell, cx)
    }

    #[cfg(feature = "gpui-tests")]
    fn monitor_peak(
        shell: &gpui::Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        sequence: u64,
        peak: u32,
    ) {
        use librewave_core::{SYSTEM_SOURCE_ID, SourceLevels};

        let mut frame = MeterFrame {
            sequence,
            sources: vec![SourceLevels {
                source: SYSTEM_SOURCE_ID,
                levels: StereoLevels::default(),
            }],
            outputs: [StereoLevels::default(); 3],
        };
        frame.outputs[1].peak_left = peak;
        let result = Ok(Response::Meters { meters: MeterSnapshot::Live { frame } });
        shell.update(cx, |shell, cx| shell.receive_meters(0, result, cx));
        cx.run_until_parked();
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn moving_peaks_repaint_while_the_picker_accepts_input(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = live_picker(cx);
        let row = cx.debug_bounds("app-installed-0").expect("application");
        for (sequence, peak, clipped) in
            [(1, 1_100_000, true), (2, 1_000_000, false), (3, 1_100_000, true)]
        {
            monitor_peak(&shell, cx, sequence, peak);
            let clips = cx.update(|window, _| {
                window.painted_quads().into_iter().any(|quad| {
                    quad.background == gpui::Background::from(rgb(DANGER))
                        && quad.bounds.size.height == px(3.).scale(window.scale_factor())
                })
            });
            assert_eq!(clips, clipped);
            assert_eq!(cx.debug_bounds("app-installed-0"), Some(row));
        }
        cx.simulate_input("z");
        assert!(cx.debug_bounds("app-installed-0").is_none());
        cx.simulate_keystrokes("backspace down enter");
        shell.read_with(cx, |shell, _| assert_eq!(shell.request_epoch, 1));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn screen_reader_actions_survive_meter_updates(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = live_picker(cx);
        let track = cx.debug_bounds("fader-1-monitor").expect("input fader");
        cx.simulate_accessibility_activation();
        for (sequence, peak) in [(1, 20_000), (2, 100_000)] {
            monitor_peak(&shell, cx, sequence, peak);
            assert_eq!(cx.debug_bounds("fader-1-monitor"), Some(track));
            let json =
                cx.update(|window, _| window.debug_a11y_tree_json().expect("accessibility tree"));
            let tree: serde_json::Value = serde_json::from_str(&json).expect("tree JSON");
            let nodes = tree["nodes"].as_object().expect("nodes");
            for label in ["Microphone gain", "Microphone Monitor level", "System Stream level"] {
                let slider = nodes
                    .values()
                    .map(|node| &node["aria"])
                    .find(|aria| aria["label"] == label)
                    .expect("slider");
                assert_eq!(slider["role"], "Slider");
                let actions = slider["on_action"].as_array().expect("slider actions");
                for action in ["Increment", "Decrement"] {
                    assert!(actions.iter().any(|value| value == action), "{action} on {label}");
                }
            }
            for identity in ["App ID · org.test.Player", "Executable · player"] {
                assert!(
                    nodes.values().any(|node| {
                        let aria = &node["aria"];
                        aria["role"] == "Button"
                            && aria["label"].as_str().is_some_and(|label| {
                                label.contains(identity) && label.ends_with("Test Player")
                            })
                    }),
                    "{identity}"
                );
            }
        }
    }

    #[test]
    fn late_meter_result_cannot_repopulate_a_stopped_session_or_change_fader_intent() {
        let mut snapshot = librewave_core::Snapshot::empty();
        snapshot.mixer = librewave_core::MixerSnapshot::active(snapshot.mixer.profile.clone());
        let mut shell = super::super::tests::shell_with(snapshot.clone());
        let frame = MeterFrame {
            sequence: 1,
            sources: vec![librewave_core::SourceLevels {
                source: librewave_core::MICROPHONE_SOURCE_ID,
                levels: StereoLevels::default(),
            }],
            outputs: [StereoLevels::default(); 3],
        };
        let response = Response::Meters { meters: MeterSnapshot::Live { frame } };
        let edit = super::super::mixer::FaderEdit {
            source: librewave_core::SYSTEM_SOURCE_ID,
            target: librewave_core::MixTarget::Stream,
            fader: librewave_core::FaderGain::MIN,
        };
        shell.queue_level(edit.into(), super::super::CommitKind::Adjustment);
        shell.request_epoch = 1;
        assert!(!shell.apply_meter_result(0, Ok(response.clone())));
        assert!(shell.meters.is_none());
        assert!(shell.apply_meter_result(1, Ok(response.clone())));
        assert_eq!(shell.snapshot, Some(snapshot));
        assert_eq!(shell.shown_edits().next(), Some(edit.into()));
        let received = shell.meters_received.expect("meter receipt");
        assert!(!shell.expire_meters(received + std::time::Duration::from_millis(350)));
        assert!(shell.expire_meters(received + std::time::Duration::from_millis(351)));
        assert!(shell.meters.is_none());
        assert!(shell.apply_meter_result(1, Ok(response.clone())));
        shell.snapshot = Some(librewave_core::Snapshot::empty());
        assert!(shell.apply_meter_result(1, Ok(response)));
        assert!(shell.meters.is_none());
    }

    #[test]
    fn unexpected_meter_responses_clear_values_and_keep_an_explicit_error() {
        let mut snapshot = librewave_core::Snapshot::empty();
        snapshot.mixer = librewave_core::MixerSnapshot::active(snapshot.mixer.profile.clone());
        let mut shell = super::super::tests::shell_with(snapshot.clone());
        assert!(shell.apply_meter_result(0, Ok(Response::Status { snapshot })));
        assert!(shell.meters.is_none());
        assert_eq!(
            shell.meter_error.as_deref(),
            Some("The daemon returned an unexpected meter response.")
        );
    }
}

#[cfg(all(test, feature = "gpui-tests"))]
#[test]
#[ignore = "manual release benchmark of GPUI update and draw time"]
fn mixer_frame_cost() {
    use super::{
        applications::Installed,
        tests::{shell_with, snapshot_with_controls},
    };
    use librewave_core::{DeviceWriteAccess, SYSTEM_SOURCE_ID, SourceLevels};
    use librewave_platform_linux::desktop_entries::{InstalledApplication, MAX_ENTRIES};
    use std::time::Instant;

    let mut cx = gpui::HeadlessAppContext::with_asset_source(
        gpui_platform::current_platform(true).text_system(),
        std::sync::Arc::new(crate::assets::Assets),
    );
    cx.text_system().add_fonts(crate::assets::fonts()).expect("fonts");
    let mut snapshot = snapshot_with_controls(DeviceWriteAccess::Ready);
    snapshot.mixer.runtime = MixerRuntimeState::Active;
    let window = cx
        .open_window(gpui::size(px(1280.), px(840.)), |_, cx| cx.new(|_| shell_with(snapshot)))
        .expect("test window");
    let mut sequence = 0;
    for count in [0, 250, 1000, MAX_ENTRIES] {
        if count > 0 {
            window
                .update(&mut cx, |shell, window, cx| {
                    shell.installed_applications = Installed::Ready(
                        (0..count)
                            .map(|i| InstalledApplication {
                                id: format!("org.example.Player{i}"),
                                name: format!("Music player {i}"),
                                executable: None,
                                icon: None,
                                categories: Vec::new(),
                            })
                            .collect(),
                    );
                    if shell.channel.is_none() {
                        shell.open_channel(SYSTEM_SOURCE_ID, window, cx);
                    }
                    cx.notify();
                })
                .expect("open picker");
        }
        for moving in [true, false] {
            let mut samples = Vec::new();
            for i in 0..105 {
                sequence += 1;
                let peak = if moving && i % 2 == 0 { 100_000 } else { 10_000 };
                let levels =
                    StereoLevels { peak_left: peak, peak_right: peak, ..Default::default() };
                let frame = MeterFrame {
                    sequence,
                    sources: vec![SourceLevels { source: SYSTEM_SOURCE_ID, levels }],
                    outputs: [levels; 3],
                };
                let response = Response::Meters { meters: MeterSnapshot::Live { frame } };
                let start = Instant::now();
                window
                    .update(&mut cx, |shell, _, cx| shell.receive_meters(0, Ok(response), cx))
                    .expect("update mixer");
                cx.run_until_parked();
                if i >= 5 {
                    samples.push(start.elapsed());
                }
            }
            samples.sort_unstable();
            println!("apps={count} moving={moving} median={:?} p95={:?}", samples[49], samples[94]);
        }
    }
}

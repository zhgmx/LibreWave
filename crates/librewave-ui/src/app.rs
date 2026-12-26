mod applications;
mod chrome;
mod confirm;
mod controls;
mod device_art;
mod gesture;
mod hardware;
mod meters;
mod mixer;
mod panels;
mod scrollbar;
mod settings;
mod stage;
mod text_field;
mod theme;

#[cfg(test)]
use mixer::FaderEdit;
use mixer::MixerEdit;
use settings::SettingsPane;

#[cfg(test)]
use hardware::stepped;
#[cfg(test)]
use mixer::{
    fader_fraction, route_key_command, route_position_command, route_step_command,
    route_toggle_command,
};

use gpui::{App, Bounds, Context, Window, WindowBounds, WindowOptions, prelude::*, px, size};
use librewave_core::{Command, Snapshot};
use librewave_ipc::{IpcErrorKind, Response};
use librewave_platform_linux::ipc::{Client, ClientError, configured_socket_path};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

const STATUS_INTERVAL: Duration = Duration::from_millis(500);
const TITLEBAR: f32 = 52.;

/// # Errors
/// Returns an error if no display is available, or if the fonts or window cannot load.
pub fn run(view: LaunchView) -> Result<(), String> {
    let startup_error = Rc::new(Cell::new(None));
    let launch_error = Rc::clone(&startup_error);
    gpui_platform::application().with_assets(crate::assets::Assets).run(move |cx: &mut App| {
        cx.spawn(async move |cx| {
            let opening = cx.update(|cx| {
                // GPUI can create invisible windows in headless mode. This client needs a display.
                if cx.displays().is_empty() {
                    return Err("LibreWave requires a Wayland or X11 display".to_owned());
                }
                cx.text_system()
                    .add_fonts(crate::assets::fonts())
                    .map_err(|error| format!("could not load embedded Geist fonts: {error:#}"))?;
                let bounds = Bounds::centered(None, size(px(1280.), px(840.)), cx);
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(850.), px(650.))),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("LibreWave".into()),
                        ..Default::default()
                    }),
                    app_id: Some("com.zhgmx.LibreWave".to_owned()),
                    ..WindowOptions::default()
                };

                Ok(cx.open_window(options, move |window, cx| {
                    cx.new(|cx| {
                        let mut shell = Shell::new(cx);
                        shell.window_visibility = if window.is_visible() {
                            gpui::WindowVisibility::Visible
                        } else {
                            gpui::WindowVisibility::Hidden
                        };
                        shell.visibility_subscription = Some(cx.observe_window_visibility(
                            window,
                            |this, visibility, _, cx| {
                                this.window_visibility = visibility;
                                this.poll_meters(cx);
                            },
                        ));
                        if view == LaunchView::Settings {
                            shell.open_settings(window, cx);
                        }
                        shell
                    })
                }))
            });

            let result = match opening {
                Ok(opening) => opening
                    .await
                    .map(|_| ())
                    .map_err(|error| format!("could not open the LibreWave window: {error:#}")),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                launch_error.set(Some(error));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
    startup_error.take().map_or(Ok(()), Err)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchView {
    Mixer,
    Settings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionExpectation {
    Connect,
    Stopped,
}

struct Preview {
    edit: MixerEdit,
    dirty: bool,
    sent: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum CommitKind {
    Adjustment,
    Release,
    PreviewedRelease,
}

#[derive(Clone, Copy)]
struct LevelCommit {
    edit: MixerEdit,
    kind: CommitKind,
}

const PREVIEW_REPEAT: Duration = Duration::from_secs(1);

struct SettingsModal {
    focus: gpui::FocusHandle,
    close_focus: gpui::FocusHandle,
    restore_focus: Option<gpui::FocusHandle>,
}

struct Shell {
    snapshot: Option<Snapshot>,
    applications: Option<librewave_core::ApplicationSnapshot>,
    applications_received: Option<std::time::Instant>,
    application_error: Option<String>,
    application_request_epoch: Option<u64>,
    channel: Option<applications::ChannelMenu>,
    picked_rule: Option<(String, applications::RuleKind)>,
    installed_applications: applications::Installed,
    meters: Option<librewave_core::MeterFrame>,
    meter_error: Option<String>,
    meter_request_epoch: Option<u64>,
    meters_received: Option<std::time::Instant>,
    pending: bool,
    lifecycle_pending: Option<&'static str>,
    in_flight_fader: Option<MixerEdit>,
    level_commits: std::collections::VecDeque<LevelCommit>,
    linked_faders: std::collections::BTreeSet<librewave_core::SourceId>,
    level_gesture: Option<gesture::LevelDrag>,
    wheel_control: Option<gesture::LevelControl>,
    wheel_travel: f32,
    wheel_at: Option<std::time::Instant>,
    scrolled_at: Option<std::time::Instant>,
    input_scroll: gpui::ScrollHandle,
    scrollbar_grab: Option<gpui::Pixels>,
    glow_area: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    window_visibility: gpui::WindowVisibility,
    visibility_subscription: Option<gpui::Subscription>,
    wake_subscription: Option<gpui::Subscription>,
    socket: std::path::PathBuf,
    poll_in_flight: bool,
    request_epoch: u64,
    action_error: Option<String>,
    connection_error: Option<String>,
    hardware_state_stale: bool,
    suspend_config: Option<std::path::PathBuf>,
    lifecycle_message: Option<String>,
    session_expectation: SessionExpectation,
    settings_modal: Option<SettingsModal>,
    settings_pane: SettingsPane,
    settings_trigger_focus: Option<gpui::FocusHandle>,
    confirmation: Option<confirm::Confirmation>,
    preview: Option<Preview>,
    preview_in_flight: Option<std::time::Instant>,
}

impl Shell {
    fn linked_command(&self, command: Command) -> Command {
        if let Command::SetMixerRoute { expected_generation, source, target, route } = command
            && self.linked_faders.contains(&source)
            && self
                .snapshot
                .as_ref()
                .and_then(|s| s.mixer.profile.source(source))
                .is_some_and(|s| s.controls.route(target).fader() != route.fader())
        {
            return Command::SetMixerFaders {
                expected_generation,
                source,
                monitor: route.fader(),
                stream: route.fader(),
            };
        }
        command
    }
    fn with_socket(socket: std::path::PathBuf) -> Self {
        Self {
            snapshot: None,
            applications: None,
            applications_received: None,
            application_error: None,
            application_request_epoch: None,
            channel: None,
            picked_rule: None,
            installed_applications: applications::Installed::NotRead,
            meters: None,
            meter_error: None,
            meter_request_epoch: None,
            meters_received: None,
            pending: false,
            lifecycle_pending: None,
            in_flight_fader: None,
            level_commits: std::collections::VecDeque::new(),
            linked_faders: std::collections::BTreeSet::new(),
            level_gesture: None,
            wheel_control: None,
            wheel_travel: 0.,
            wheel_at: None,
            scrolled_at: None,
            input_scroll: gpui::ScrollHandle::new(),
            scrollbar_grab: None,
            glow_area: std::rc::Rc::default(),
            window_visibility: gpui::WindowVisibility::Visible,
            visibility_subscription: None,
            wake_subscription: None,
            socket,
            poll_in_flight: false,
            request_epoch: 0,
            action_error: None,
            connection_error: None,
            hardware_state_stale: false,
            suspend_config: None,
            lifecycle_message: None,
            session_expectation: SessionExpectation::Connect,
            settings_modal: None,
            settings_pane: SettingsPane::Audio,
            settings_trigger_focus: None,
            confirmation: None,
            preview: None,
            preview_in_flight: None,
        }
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let mut shell = Self::with_socket(configured_socket_path());
        shell.send(Command::GetStatus, cx);
        let woken = cx.weak_entity();
        shell.wake_subscription = Some(cx.on_system_wake(move |cx| {
            let _ = woken.update(cx, |this, cx| {
                this.poll_status(cx);
                this.poll_meters(cx);
            });
        }));
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                if this.update(cx, Shell::poll_meters).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STATUS_INTERVAL).await;
                if this
                    .update(cx, |this, cx| {
                        this.poll_status(cx);
                        this.poll_applications(cx);
                        this.pump_preview(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        shell
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_modal.is_some() {
            return;
        }
        self.close_channel(window, cx);
        let modal = SettingsModal {
            focus: cx.focus_handle(),
            close_focus: cx.focus_handle(),
            restore_focus: window.focused(cx).or_else(|| self.settings_trigger_focus.clone()),
        };
        self.level_commits.retain(|commit| commit.kind != CommitKind::Adjustment);
        self.cancel_level_gesture(cx);
        self.scrollbar_grab = None;
        cx.stop_active_drag(window);
        modal.close_focus.focus(window, cx);
        self.settings_modal = Some(modal);
        cx.notify();
    }

    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = self.settings_modal.take() {
            let restore = if self.snapshot.is_some() { modal.restore_focus } else { None };
            if let Some(focus) = restore.or_else(|| self.settings_trigger_focus.clone()) {
                focus.focus(window, cx);
            }
            self.pump_preview(cx);
            cx.notify();
        }
    }

    fn busy(&self) -> bool {
        self.lifecycle_pending.is_some()
    }

    fn refuse_while_pending(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.pending && self.preview_in_flight.is_none() {
            return false;
        }
        self.action_error = Some("Wait for the current request to finish, then try again.".into());
        cx.notify();
        true
    }

    fn send(&mut self, command: Command, cx: &mut Context<Self>) {
        self.try_send(command, cx);
    }

    fn try_send(&mut self, command: Command, cx: &mut Context<Self>) -> bool {
        let command = self.linked_command(command);
        if self.refuse_while_pending(cx)
            || (self.settings_modal.is_some()
                && matches!(
                    command,
                    Command::SetMixerRoute { .. }
                        | Command::SetMixerLowLatency { .. }
                        | Command::SetMixerFaders { .. }
                        | Command::SetMixerOutput { .. }
                        | Command::AddMixerInput { .. }
                        | Command::RemoveMixerInput { .. }
                        | Command::InspectDevice { .. }
                        | Command::SetWave3Control { .. }
                ))
        {
            return false;
        }
        self.action_error = None;
        self.dispatch(command, cx);
        true
    }

    fn dispatch(&mut self, command: Command, cx: &mut Context<Self>) {
        self.pending = true;
        self.request_epoch = self.request_epoch.wrapping_add(1);
        cx.notify();
        let socket = self.socket.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Client::new(socket).request(command) })
                .await;
            let _ = this.update(cx, |this, cx| this.finish_command(command, result, cx));
        })
        .detach();
    }

    fn finish_command(
        &mut self,
        command: Command,
        result: Result<Response, ClientError>,
        cx: &mut Context<Self>,
    ) {
        self.pending = false;
        self.in_flight_fader = None;
        let accepted = match result {
            Ok(response) => self.apply_response(command, response),
            Err(error) => {
                if self.apply_error(&error) {
                    self.poll_status(cx);
                }
                false
            }
        };
        if !accepted || matches!(command, Command::ResetMixer { .. }) {
            self.discard_level_edits();
        } else {
            self.pump_preview(cx);
        }
        cx.notify();
    }

    fn discard_level_edits(&mut self) {
        self.level_commits.clear();
        self.wheel_control = None;
        self.level_gesture = None;
        self.preview = None;
    }

    fn edit_command(&self, edit: MixerEdit) -> Option<Command> {
        let snapshot = self.snapshot.as_ref()?;
        if matches!(edit, MixerEdit::Hardware { .. }) && self.hardware_state_stale {
            return None;
        }
        if let MixerEdit::Input(input) = edit
            && self.linked_faders.contains(&input.source)
        {
            let controls = snapshot.mixer.profile.source(input.source)?.controls;
            return (controls.monitor().fader() != input.fader
                || controls.stream().fader() != input.fader)
                .then_some(Command::SetMixerFaders {
                    expected_generation: snapshot.mixer.generation(),
                    source: input.source,
                    monitor: input.fader,
                    stream: input.fader,
                });
        }
        edit.command(snapshot)
    }

    fn send_fader(&mut self, edit: impl Into<MixerEdit>, cx: &mut Context<Self>) {
        if self.settings_modal.is_some()
            || self.level_gesture.is_some()
            || (self.pending && self.in_flight_fader.is_none() && self.refuse_while_pending(cx))
        {
            return;
        }
        self.queue_level(edit.into(), CommitKind::Adjustment);
        self.pump_preview(cx);
        cx.notify();
    }

    fn queue_level(&mut self, edit: MixerEdit, mut kind: CommitKind) {
        let control = gesture::edit_control(edit);
        self.level_commits.retain(|earlier| {
            if !control.is_some_and(|key| key.matches(earlier.edit, &self.linked_faders)) {
                return true;
            }
            kind = kind.max(earlier.kind);
            false
        });
        self.level_commits.push_back(LevelCommit { edit, kind });
    }

    fn shown_edits(&self) -> impl Iterator<Item = MixerEdit> + '_ {
        self.preview
            .iter()
            .map(|preview| preview.edit)
            .chain(self.level_commits.iter().rev().map(|commit| commit.edit))
            .chain(self.in_flight_fader)
    }

    fn shown_level(&self, control: gesture::LevelControl) -> Option<MixerEdit> {
        self.shown_edits().find(|edit| control.matches(*edit, &self.linked_faders))
    }

    fn preview_fader(&mut self, edit: impl Into<MixerEdit>, cx: &mut Context<Self>) {
        let edit = edit.into();
        if self.settings_modal.is_some() {
            return;
        }
        if let Some(preview) = &mut self.preview {
            if preview.edit == edit {
                return;
            }
            preview.edit = edit;
            preview.dirty = true;
        } else {
            self.preview = Some(Preview { edit, dirty: true, sent: None });
        }
        cx.notify();
        self.pump_preview(cx);
    }

    fn release_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(preview) = self.preview.take() {
            let kind = if preview.sent.is_some() {
                CommitKind::PreviewedRelease
            } else {
                CommitKind::Release
            };
            self.queue_level(preview.edit, kind);
            self.pump_preview(cx);
        }
    }

    fn preview_command(&self, edit: MixerEdit) -> Option<Command> {
        let snapshot = self.snapshot.as_ref()?;
        let level = match edit {
            MixerEdit::Input(input) if self.linked_faders.contains(&input.source) => {
                librewave_core::MixerLevel::Faders {
                    source: input.source,
                    monitor: input.fader,
                    stream: input.fader,
                }
            }
            MixerEdit::Input(input) => librewave_core::MixerLevel::Route {
                source: input.source,
                target: input.target,
                fader: input.fader,
            },
            MixerEdit::Output { target, fader } => {
                librewave_core::MixerLevel::Output { target, fader }
            }
            MixerEdit::Hardware { .. } => return None,
        };
        Some(Command::PreviewMixer { expected_generation: snapshot.mixer.generation(), level })
    }

    fn pump_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_in_flight.is_some() || self.pending || self.settings_modal.is_some() {
            return;
        }
        while let Some(commit) = self.level_commits.pop_front() {
            cx.notify();
            if let Some(command) = self.edit_command(commit.edit) {
                self.in_flight_fader = Some(commit.edit);
                self.dispatch(command, cx);
                return;
            }
            if commit.kind == CommitKind::PreviewedRelease
                && let Some(command) = self.preview_command(commit.edit)
            {
                self.send_preview(command, cx);
                return;
            }
        }
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        let repeat = preview.sent.is_some_and(|sent| sent.elapsed() >= PREVIEW_REPEAT);
        if !preview.dirty && !repeat {
            return;
        }
        preview.dirty = false;
        preview.sent = Some(std::time::Instant::now());
        let edit = preview.edit;
        if let Some(command) = self.preview_command(edit) {
            self.send_preview(command, cx);
        }
    }

    fn send_preview(&mut self, command: Command, cx: &mut Context<Self>) {
        self.preview_in_flight = Some(std::time::Instant::now());
        let socket = self.socket.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Client::new(socket).request(command) })
                .await;
            let _ = this.update(cx, |this, cx| this.finish_preview(result, cx));
        })
        .detach();
    }

    fn finish_preview(&mut self, result: Result<Response, ClientError>, cx: &mut Context<Self>) {
        self.preview_in_flight = None;
        match result {
            Ok(Response::Mixer { .. }) => {
                self.pump_preview(cx);
                return;
            }
            Ok(_) => {
                self.action_error =
                    Some("The daemon returned an unexpected preview response.".into());
            }
            Err(error) => {
                self.apply_error(&error);
            }
        }
        self.discard_level_edits();
        cx.notify();
    }

    fn poll_status(&mut self, cx: &mut Context<Self>) {
        if self.pending || self.poll_in_flight {
            return;
        }
        self.poll_in_flight = true;
        let epoch = self.request_epoch;
        let socket = self.socket.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Client::new(socket).request(Command::GetStatus) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.apply_poll_result(epoch, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn clear_snapshot(&mut self) {
        self.discard_level_edits();
        self.snapshot = None;
        self.meters = None;
        self.meter_error = None;
        self.meters_received = None;
    }

    fn apply_poll_result(&mut self, epoch: u64, result: Result<Response, ClientError>) -> bool {
        self.poll_in_flight = false;
        if self.pending || self.request_epoch != epoch {
            return false;
        }
        match result {
            Ok(Response::Status { snapshot }) => {
                let meters_cleared = snapshot.mixer.runtime
                    != librewave_core::MixerRuntimeState::Active
                    && self.meters.take().is_some();
                let changed = self.snapshot.as_ref() != Some(&snapshot)
                    || self.connection_error.is_some()
                    || self.hardware_state_stale
                    || meters_cleared;
                self.snapshot = Some(snapshot);
                self.session_expectation = SessionExpectation::Connect;
                self.connection_error = None;
                self.hardware_state_stale = false;
                self.reconcile_hardware_edits(None);
                return changed;
            }
            Ok(_) => {
                self.clear_snapshot();
                self.connection_error =
                    Some("The daemon returned an unexpected status response.".to_owned());
            }
            Err(error) => {
                self.clear_snapshot();
                self.connection_error = if self.session_expectation == SessionExpectation::Stopped {
                    None
                } else {
                    Some(error.to_string())
                };
            }
        }
        true
    }

    fn apply_response(&mut self, command: Command, response: Response) -> bool {
        match (command, response) {
            (Command::GetStatus, Response::Status { snapshot }) => {
                self.snapshot = Some(snapshot);
                self.hardware_state_stale = false;
            }
            (Command::InspectDevice { id }, Response::DeviceInspection { device })
            | (Command::SetWave3Control { id, .. }, Response::ControlChanged { device })
                if device.id == id =>
            {
                if let Some(snapshot) = &mut self.snapshot
                    && let Some(current) =
                        snapshot.devices.iter_mut().find(|current| current.id == device.id)
                {
                    *current = device;
                }
                self.hardware_state_stale = false;
            }
            (
                Command::SetMixerRoute { .. }
                | Command::SetMixerLowLatency { .. }
                | Command::SetMixerFaders { .. }
                | Command::SetMixerOutput { .. }
                | Command::AddMixerInput { .. }
                | Command::RemoveMixerInput { .. }
                | Command::RenameMixerInput { .. }
                | Command::MoveMixerInput { .. }
                | Command::ResetMixer { .. }
                | Command::SetApplicationAssignment { .. },
                Response::MixerChanged { mixer },
            ) => {
                if let Some(snapshot) = &mut self.snapshot {
                    snapshot.mixer = mixer;
                }
            }
            _ => {
                self.action_error = Some("The daemon returned an unexpected response.".to_owned());
                return false;
            }
        }
        self.reconcile_hardware_edits(match command {
            Command::SetWave3Control { id, expected_generation, .. } => {
                Some(hardware::DeviceSession::new(id, expected_generation))
            }
            _ => None,
        });
        if let Some(snapshot) = &self.snapshot {
            self.linked_faders.retain(|id| snapshot.mixer.profile.source(*id).is_some());
        }
        self.connection_error = None;
        true
    }

    fn apply_error(&mut self, error: &ClientError) -> bool {
        if let ClientError::Remote(remote) = error {
            self.action_error = Some(error.to_string());
            if matches!(
                remote.kind,
                IpcErrorKind::StaleDeviceGeneration { .. }
                    | IpcErrorKind::StaleDeviceBaseline
                    | IpcErrorKind::DeviceDisconnected { .. }
                    | IpcErrorKind::DeviceWriteLocked { .. }
                    | IpcErrorKind::PersistenceAmbiguous
                    | IpcErrorKind::TransactionFailed
            ) {
                self.hardware_state_stale = true;
                return true;
            }
        } else {
            self.clear_snapshot();
            self.action_error = None;
            self.connection_error = if self.session_expectation == SessionExpectation::Stopped {
                None
            } else {
                Some(error.to_string())
            };
            self.hardware_state_stale = false;
        }
        false
    }
}

impl Shell {
    fn drop_stale_input_state(&mut self) {
        let exists = |shell: &Self, source| {
            shell.snapshot.as_ref().is_some_and(|s| s.mixer.profile.source(source).is_some())
        };
        if self.channel.as_ref().is_some_and(|menu| !exists(self, menu.source)) {
            self.channel = None;
        }
        if let Some(Command::RemoveMixerInput { source, .. }) =
            self.confirmation.as_ref().map(|confirmation| confirmation.command)
            && !exists(self, source)
        {
            self.confirmation = None;
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drop_stale_input_state();
        if self.settings_trigger_focus.is_none() {
            let focus = cx.focus_handle();
            if window.focused(cx).is_none() {
                focus.focus(window, cx);
            }
            self.settings_trigger_focus = Some(focus);
        }
        panels::Panel::Frame.view(cx)
    }
}

impl Shell {
    fn run_lifecycle(&mut self, action: librewavectl::SessionAction, cx: &mut Context<Self>) {
        if self.refuse_while_pending(cx) {
            return;
        }
        self.lifecycle_pending = Some(match &action {
            librewavectl::SessionAction::Start { .. } => "Starting mixer…",
            librewavectl::SessionAction::Stop => "Stopping mixer…",
            librewavectl::SessionAction::SetupPlan => "Reading setup plan…",
        });
        self.pending = true;
        self.request_epoch = self.request_epoch.wrapping_add(1);
        self.action_error = None;
        self.lifecycle_message = None;
        self.connection_error = None;
        let stopped = matches!(action, librewavectl::SessionAction::Stop);
        let starting = matches!(action, librewavectl::SessionAction::Start { .. });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { librewavectl::session_action(action) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pending = false;
                this.lifecycle_pending = None;
                if this.apply_lifecycle_result(stopped, starting, result) {
                    this.poll_status(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_lifecycle_result(
        &mut self,
        stopped: bool,
        starting: bool,
        result: std::io::Result<String>,
    ) -> bool {
        match result {
            Ok(message) => {
                self.lifecycle_message = Some(message);
                if stopped {
                    self.session_expectation = SessionExpectation::Stopped;
                    self.clear_snapshot();
                    self.connection_error = None;
                } else if starting {
                    self.session_expectation = SessionExpectation::Connect;
                    return true;
                }
            }
            Err(error) => self.action_error = Some(error.to_string()),
        }
        false
    }

    fn choose_fragment(&mut self, cx: &mut Context<Self>) {
        if self.refuse_while_pending(cx) {
            return;
        }
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select the WirePlumber .conf fragment to suspend temporarily".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = selection.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(paths))) => this.suspend_config = paths.into_iter().next(),
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => this.action_error = Some(error.to_string()),
                    Err(error) => this.action_error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librewave_core::{DeviceGeneration, DeviceId, DeviceWriteAccess, FixedPointValue};
    use librewave_core::{
        FaderGain, MixRoute, MixTarget, MixerGeneration, MixerRuntimeState, SourceId,
    };
    use librewave_core::{MixerProfile, MixerSnapshot, SYSTEM_SOURCE_ID};
    use librewave_ipc::IpcError;
    use std::path::PathBuf;

    pub(super) fn shell_with(snapshot: Snapshot) -> Shell {
        Shell {
            snapshot: Some(snapshot),
            installed_applications: applications::Installed::Ready(vec![
                librewave_platform_linux::desktop_entries::InstalledApplication {
                    id: "org.test.Player".to_owned(),
                    name: "Test Player".to_owned(),
                    executable: Some("player".to_owned()),
                    icon: None,
                    categories: Vec::new(),
                },
            ]),
            ..Shell::with_socket(PathBuf::from("/dev/null/librewave-test.sock"))
        }
    }

    pub(super) fn snapshot_with_controls(write_access: DeviceWriteAccess) -> Snapshot {
        use librewave_core::{
            ApiVersion, DeviceAdmissionSnapshot, DeviceConnection, DeviceModel, DeviceSnapshot,
            VolumeSelection, Wave3ConfigSnapshot,
        };
        let value = |raw| FixedPointValue { raw, fractional_bits: 8 };
        let mut snapshot = Snapshot::empty();
        snapshot.devices.push(DeviceSnapshot {
            id: DeviceId(1),
            model: DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::Admitted {
                api: ApiVersion::new(5, 4),
                generation: DeviceGeneration::new([1; 16], 7),
                write_access,
                config: Some(Wave3ConfigSnapshot {
                    input_gain: value(4_726),
                    input_mute: false,
                    clipguard_enable: true,
                    lowcut_enable: false,
                    headphone_volume: value(-3_072),
                    headphone_mute: true,
                    direct_monitor: value(0),
                    volume_select: VolumeSelection::Microphone,
                    all_leds_off: false,
                    leds_flip: false,
                    gain_lock: false,
                }),
            },
        });
        snapshot
    }

    #[cfg(feature = "gpui-tests")]
    const DOTS: [&str; 7] = [
        "device-level-0",
        "device-level-1",
        "device-level-2",
        "device-level-3",
        "device-level-4",
        "device-level-5",
        "device-level-6",
    ];

    #[cfg(feature = "gpui-tests")]
    fn fixture_config(snapshot: &mut Snapshot) -> &mut librewave_core::Wave3ConfigSnapshot {
        let librewave_core::DeviceAdmissionSnapshot::Admitted { config: Some(config), .. } =
            &mut snapshot.devices[0].admission
        else {
            panic!("loaded fixture")
        };
        config
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn microphone_dots_follow_snapshots_and_the_knob_face_is_centered_in_the_ring(
        cx: &mut gpui::TestAppContext,
    ) {
        use librewave_core::VolumeSelection;
        let (view, cx) =
            cx.add_window_view(|_, _| shell_with(snapshot_with_controls(DeviceWriteAccess::Ready)));
        for selector in &DOTS[..3] {
            assert!(cx.debug_bounds(selector).is_some());
        }
        assert!(cx.debug_bounds("device-level-3").is_none());
        let ring = cx.debug_bounds("knob-ring").expect("observed ring");
        let cap = cx.debug_bounds("knob-face").expect("foreground cap");
        assert!(cap.top() > ring.top() && cap.bottom() < ring.bottom());
        assert!(cap.left() > ring.left() && cap.right() < ring.right());
        assert!((cap.center().x - ring.center().x).abs() < px(0.5));
        assert!((cap.center().y - ring.center().y).abs() < px(0.5));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                let mut snapshot = snapshot_with_controls(DeviceWriteAccess::Ready);
                fixture_config(&mut snapshot).input_gain.raw = 10240;
                view.snapshot = Some(snapshot);
                cx.notify();
            });
        });
        for selector in DOTS {
            assert!(cx.debug_bounds(selector).is_some());
        }
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                fixture_config(view.snapshot.as_mut().expect("snapshot")).volume_select =
                    VolumeSelection::Headphone;
                cx.notify();
            });
        });
        for selector in DOTS {
            assert!(cx.debug_bounds(selector).is_none());
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn hardware_led_positions_follow_observed_headphone_mix_and_mute_snapshots(
        cx: &mut gpui::TestAppContext,
    ) {
        use librewave_core::VolumeSelection;
        let (view, cx) =
            cx.add_window_view(|_, _| shell_with(snapshot_with_controls(DeviceWriteAccess::Ready)));
        for (target, microphone_mute, blend_raw, expected) in [
            (VolumeSelection::Microphone, true, 0, vec![0, 1, 2]),
            (VolumeSelection::Headphone, false, 0, vec![0, 1, 2, 3, 4]),
            (VolumeSelection::Mix, false, 0, vec![6]),
            (VolumeSelection::Mix, false, 12800, vec![3]),
            (VolumeSelection::Mix, false, 25600, vec![0]),
        ] {
            cx.update(|_, cx| {
                view.update(cx, |view, cx| {
                    let mut snapshot = snapshot_with_controls(DeviceWriteAccess::Ready);
                    let config = fixture_config(&mut snapshot);
                    config.volume_select = target;
                    config.input_gain.raw = 4096;
                    config.input_mute = microphone_mute;
                    config.headphone_volume.raw = -1152;
                    config.headphone_mute = false;
                    config.direct_monitor.raw = blend_raw;
                    view.snapshot = Some(snapshot);
                    cx.notify();
                });
            });
            for (index, selector) in DOTS.into_iter().enumerate() {
                assert_eq!(
                    cx.debug_bounds(selector).is_some(),
                    expected.contains(&index),
                    "{target:?}, blend {blend_raw}, LED {index}"
                );
            }
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn loaded_controls_fit_the_short_window_and_settings_remains_modal(
        cx: &mut gpui::TestAppContext,
    ) {
        use librewave_core::DeviceWriteLockReason;
        for access in [
            DeviceWriteAccess::Ready,
            DeviceWriteAccess::Locked { reason: DeviceWriteLockReason::NoOwnedConnection },
        ] {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut shell = shell_with(snapshot_with_controls(access));
                shell.action_error = Some("Restoration pending: retry Stop.".to_owned());
                shell
            });
            for (scale, width) in [1., 1.25, 1.5]
                .into_iter()
                .flat_map(|scale| [1200., 850.].into_iter().map(move |width| (scale, width)))
            {
                cx.simulate_scale_factor_change(scale);
                cx.simulate_resize(gpui::size(px(width), px(650.)));
                let stage = cx.debug_bounds("device-stage").expect("stage");
                for key in [
                    "gain-down",
                    "gain-up",
                    "headphone-down",
                    "headphone-up",
                    "mute-microphone",
                    "mute-headphones",
                    "clipguard",
                    "low-cut",
                    "gain-lock",
                ] {
                    let control = cx.debug_bounds(key).expect(key);
                    assert!(
                        control.top() >= stage.top() && control.bottom() <= stage.bottom(),
                        "{key} is outside the stage: {control:?} versus {stage:?}"
                    );
                }
            }
            cx.simulate_keystrokes("ctrl-,");
            for page in ["pane-setup", "pane-connection", "pane-audio"] {
                let bounds = cx.debug_bounds(page).expect(page);
                cx.simulate_click(bounds.center(), gpui::Modifiers::none());
                assert!(cx.debug_bounds("action-error").is_some(), "error hidden on {page}");
                cx.simulate_keystrokes("tab");
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| {
                        assert!(
                            view.settings_modal
                                .as_ref()
                                .expect("modal")
                                .focus
                                .contains_focused(window, cx)
                        );
                        assert!(!view.hardware_writable(DeviceWriteAccess::Ready));
                    });
                });
            }
            cx.simulate_keystrokes("escape");
            assert!(view.read_with(cx, |view, _| view.settings_modal.is_none()));
        }
    }

    #[test]
    fn drags_preview_software_levels_and_keep_hardware_levels_in_the_window() {
        let shell = shell_with(Snapshot::empty());
        let edit = FaderEdit {
            source: SYSTEM_SOURCE_ID,
            target: MixTarget::Monitor,
            fader: FaderGain::MIN,
        };
        assert_eq!(
            shell.preview_command(edit.into()),
            Some(Command::PreviewMixer {
                expected_generation: MixerGeneration(0),
                level: librewave_core::MixerLevel::Route {
                    source: SYSTEM_SOURCE_ID,
                    target: MixTarget::Monitor,
                    fader: FaderGain::MIN,
                },
            })
        );
        let mut linked = shell_with(Snapshot::empty());
        linked.linked_faders.insert(SYSTEM_SOURCE_ID);
        assert!(matches!(
            linked.preview_command(edit.into()),
            Some(Command::PreviewMixer {
                level: librewave_core::MixerLevel::Faders { monitor, stream, .. },
                ..
            }) if monitor == FaderGain::MIN && stream == FaderGain::MIN
        ));
        let hardware = MixerEdit::Hardware {
            session: hardware::DeviceSession::new(DeviceId(1), DeviceGeneration::new([1; 16], 7)),
            control: librewave_core::Wave3Control::LowCut(true),
        };
        assert!(shell.preview_command(hardware).is_none());
        let mut dragging = shell_with(Snapshot::empty());
        dragging.preview = Some(Preview { edit: hardware, dirty: false, sent: None });
        dragging.queue_level(edit.into(), CommitKind::Adjustment);
        assert_eq!(dragging.shown_edits().next(), Some(hardware), "the dragged value wins");
    }

    #[test]
    fn lifecycle_stop_clears_active_status_and_expected_disconnect_keeps_the_result() {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer = MixerSnapshot::active(MixerProfile::default());
        let mut shell = shell_with(snapshot);
        assert!(!shell.apply_lifecycle_result(true, false, Ok("Restored".into())));
        assert!(shell.snapshot.is_none());
        assert!(shell.apply_poll_result(
            0,
            Err(ClientError::Connection {
                path: PathBuf::from("/tmp/stopped.sock"),
                message: "stopped".into()
            })
        ));
        assert!(shell.connection_error.is_none());
        assert_eq!(shell.lifecycle_message.as_deref(), Some("Restored"));
        assert!(shell.apply_lifecycle_result(false, true, Ok("Ready".into())));
        assert_eq!(shell.session_expectation, SessionExpectation::Connect);
    }
    #[test]
    fn lifecycle_restoration_errors_survive_status_polling() {
        let mut shell = shell_with(Snapshot::empty());
        assert!(!shell.apply_lifecycle_result(
            false,
            true,
            Err(std::io::Error::other("restoration pending; retry stop"))
        ));
        shell.apply_poll_result(
            0,
            Err(ClientError::Connection {
                path: PathBuf::from("/tmp/failed.sock"),
                message: "unreachable".into(),
            }),
        );
        assert_eq!(shell.action_error.as_deref(), Some("restoration pending; retry stop"));
    }
    #[test]
    fn hardware_steps_stop_at_reviewed_boundaries() {
        let gain = FixedPointValue { raw: 0, fractional_bits: 8 };
        assert_eq!(stepped(gain, -128, 0, 40 * 256), None);
        assert_eq!(stepped(gain, 128, 0, 40 * 256).map(|value| value.raw), Some(128));
        let headphone = FixedPointValue { raw: -60 * 256, fractional_bits: 8 };
        assert_eq!(stepped(headphone, -128, -60 * 256, 0), None);
    }

    #[test]
    fn hardware_steps_round_physical_gain_to_reviewed_write_values() {
        let physical_gain = FixedPointValue { raw: 4_726, fractional_bits: 8 };
        assert_eq!(stepped(physical_gain, 128, 0, 40 * 256).map(|value| value.raw), Some(4_864));
        assert_eq!(stepped(physical_gain, -128, 0, 40 * 256).map(|value| value.raw), Some(4_608));
        let physical_headphone = FixedPointValue { raw: -1_153, fractional_bits: 8 };
        assert_eq!(
            stepped(physical_headphone, 128, -60 * 256, 0).map(|value| value.raw),
            Some(-1_024)
        );
        assert_eq!(
            stepped(physical_headphone, -128, -60 * 256, 0).map(|value| value.raw),
            Some(-1_280)
        );
    }

    #[test]
    fn software_route_commands_keep_source_target_and_other_route_values() {
        let source = SYSTEM_SOURCE_ID;
        let route = MixRoute::new(false, FaderGain::from_decibels(-3.5).expect("test level"));
        let generation = MixerGeneration(9);
        assert_eq!(
            route_toggle_command(source, MixTarget::Monitor, route, generation),
            Command::SetMixerRoute {
                expected_generation: generation,
                source,
                target: MixTarget::Monitor,
                route: MixRoute::new(true, route.fader()),
            }
        );
        assert_eq!(
            route_step_command(source, MixTarget::Stream, route, generation, 1),
            Some(Command::SetMixerRoute {
                expected_generation: generation,
                source,
                target: MixTarget::Stream,
                route: MixRoute::new(false, FaderGain::from_decibels(-3.0).expect("next level")),
            })
        );
        assert!(
            route_step_command(
                source,
                MixTarget::Stream,
                MixRoute::new(true, FaderGain::MAX),
                generation,
                1,
            )
            .is_none()
        );
    }

    #[test]
    fn fader_positions_round_trip_every_step_and_preserve_muted_route_identity() {
        let source = SYSTEM_SOURCE_ID;
        let generation = MixerGeneration(25);
        for target in [MixTarget::Monitor, MixTarget::Stream] {
            let old = MixRoute::new(false, FaderGain::MIN);
            for steps in -120..=24 {
                let fader = FaderGain::from_half_decibel_steps(steps).expect("valid step");
                let command =
                    route_position_command(source, target, old, generation, fader_fraction(fader));
                if fader == old.fader() {
                    assert!(command.is_none());
                } else {
                    assert_eq!(
                        command,
                        Some(Command::SetMixerRoute {
                            expected_generation: generation,
                            source,
                            target,
                            route: MixRoute::new(false, fader)
                        })
                    );
                }
            }
            for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                assert!(route_position_command(source, target, old, generation, invalid).is_none());
            }
            assert_eq!(
                route_position_command(source, target, old, generation, 2.),
                Some(Command::SetMixerRoute {
                    expected_generation: generation,
                    source,
                    target,
                    route: MixRoute::new(false, FaderGain::MAX)
                })
            );
            assert!(route_position_command(source, target, old, generation, -1.).is_none());
        }
    }

    #[test]
    fn keyboard_fader_changes_use_checked_levels_without_enabling_muted_audio() {
        let source = SYSTEM_SOURCE_ID;
        let generation = MixerGeneration(8);
        let route = MixRoute::new(false, FaderGain::MIN);
        for (key, steps) in [("up", -119), ("right", -119), ("end", 24), ("enter", 0)] {
            assert_eq!(
                route_key_command(source, MixTarget::Stream, route, generation, key),
                Some(Command::SetMixerRoute {
                    expected_generation: generation,
                    source,
                    target: MixTarget::Stream,
                    route: MixRoute::new(
                        false,
                        FaderGain::from_half_decibel_steps(steps).expect("checked level")
                    ),
                })
            );
        }
        for key in ["down", "left", "home", "unknown"] {
            assert!(route_key_command(source, MixTarget::Stream, route, generation, key).is_none());
        }
    }

    #[test]
    fn linked_level_edits_align_both_faders_and_output_edits_show_the_latest_value() {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer.profile = snapshot
            .mixer
            .profile
            .with_route(SYSTEM_SOURCE_ID, MixTarget::Stream, MixRoute::new(false, FaderGain::MAX))
            .expect("different muted stream");
        let mut shell = shell_with(snapshot);
        shell.linked_faders.insert(SYSTEM_SOURCE_ID);
        let input = FaderEdit {
            source: SYSTEM_SOURCE_ID,
            target: MixTarget::Monitor,
            fader: FaderGain::UNITY,
        };
        assert_eq!(
            shell.edit_command(input.into()),
            Some(Command::SetMixerFaders {
                expected_generation: MixerGeneration(1),
                source: SYSTEM_SOURCE_ID,
                monitor: FaderGain::UNITY,
                stream: FaderGain::UNITY
            })
        );
        let mute = route_toggle_command(
            SYSTEM_SOURCE_ID,
            MixTarget::Monitor,
            MixRoute::new(true, FaderGain::UNITY),
            MixerGeneration(1),
        );
        assert_eq!(shell.linked_command(mute), mute, "linking does not couple mute states");
        shell.pending = true;
        shell.in_flight_fader = Some(input.into());
        let output = MixerEdit::Output { target: MixTarget::Monitor, fader: FaderGain::MIN };
        shell.queue_level(output, CommitKind::Adjustment);
        assert_eq!(shell.shown_edits().next(), Some(output));
        assert!(
            matches!(shell.edit_command(output),Some(Command::SetMixerOutput {route,..}) if route.enabled() && route.fader()==FaderGain::MIN)
        );
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn repeated_adjustments_keep_one_intent_and_cancel_it_on_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        view.update(cx, |shell, cx| {
            let before = shell.snapshot.clone();
            let edit = FaderEdit {
                source: SYSTEM_SOURCE_ID,
                target: MixTarget::Stream,
                fader: FaderGain::MIN,
            };
            shell.pending = true;
            shell.send_fader(edit, cx);
            assert!(shell.level_commits.is_empty());
            assert!(shell.action_error.take().is_some());
            shell.in_flight_fader = Some(edit.into());
            for step in -120..=24 {
                shell.send_fader(
                    FaderEdit {
                        fader: FaderGain::from_half_decibel_steps(step).expect("step"),
                        ..edit
                    },
                    cx,
                );
            }
            assert_eq!(shell.level_commits.len(), 1);
            assert_eq!(
                shell.shown_edits().next(),
                Some(FaderEdit { fader: FaderGain::MAX, ..edit }.into())
            );
            assert_eq!(shell.snapshot, before, "pointer intent cannot replace daemon state");
            let command = shell.edit_command(edit.into()).expect("first change");
            shell.finish_command(command, Err(ClientError::PermissionDenied), cx);
            assert!(shell.level_commits.is_empty() && shell.in_flight_fader.is_none());
            assert_eq!(shell.request_epoch, 0);
        });
    }

    #[test]
    fn queued_drag_uses_acknowledged_generation_and_preserves_both_mix_mute_states() {
        let mut snapshot = Snapshot::empty();
        let edited = snapshot
            .mixer
            .profile
            .with_route(SYSTEM_SOURCE_ID, MixTarget::Stream, MixRoute::new(false, FaderGain::MIN))
            .expect("route");
        snapshot.mixer = MixerSnapshot::inactive(edited);
        let edit = FaderEdit {
            source: SYSTEM_SOURCE_ID,
            target: MixTarget::Stream,
            fader: FaderGain::MAX,
        };
        let command = edit.command(&snapshot).expect("latest intent");
        assert_eq!(
            command,
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(1),
                source: SYSTEM_SOURCE_ID,
                target: MixTarget::Stream,
                route: MixRoute::new(false, FaderGain::MAX),
            }
        );
        let applied = snapshot
            .mixer
            .profile
            .with_route(SYSTEM_SOURCE_ID, MixTarget::Stream, MixRoute::new(false, FaderGain::MAX))
            .expect("acknowledged route");
        assert_eq!(
            applied.source(SYSTEM_SOURCE_ID).expect("source").controls.monitor(),
            snapshot.mixer.profile.source(SYSTEM_SOURCE_ID).expect("source").controls.monitor()
        );
        snapshot.mixer = MixerSnapshot::inactive(applied);
        assert!(
            edit.command(&snapshot).is_none(),
            "acknowledged final position is not written twice"
        );
        assert!(
            FaderEdit { source: librewave_core::SourceId::new(999), ..edit }
                .command(&snapshot)
                .is_none()
        );
    }

    #[test]
    fn connection_loss_removes_stale_active_status_until_reconnect() {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer = MixerSnapshot::active(MixerProfile::default());
        let mut shell = shell_with(snapshot);
        shell.apply_error(&ClientError::Connection {
            path: PathBuf::from("/tmp/librewave-test.sock"),
            message: "daemon stopped".to_owned(),
        });
        assert!(shell.snapshot.is_none());
        assert!(shell.connection_error.is_some());
        shell.apply_response(Command::GetStatus, Response::Status { snapshot: Snapshot::empty() });
        assert_eq!(
            shell.snapshot.as_ref().map(|snapshot| snapshot.mixer.runtime),
            Some(MixerRuntimeState::Inactive {
                reason: librewave_core::MixerInactiveReason::AudioHostEngineNotConnected,
            })
        );
        assert!(shell.connection_error.is_none());
    }

    #[test]
    fn status_poll_recovers_after_restart_and_cannot_overwrite_a_newer_action() {
        let mut active = Snapshot::empty();
        active.mixer = MixerSnapshot::active(MixerProfile::default());
        let mut shell = shell_with(active);
        shell.poll_in_flight = true;
        assert!(shell.apply_poll_result(
            0,
            Err(ClientError::Connection {
                path: PathBuf::from("/tmp/librewave-test.sock"),
                message: "daemon stopped".to_owned(),
            }),
        ));
        assert!(!shell.poll_in_flight);
        assert!(shell.snapshot.is_none());
        assert!(shell.connection_error.is_some());

        shell.poll_in_flight = true;
        shell.request_epoch = 1;
        assert!(!shell.apply_poll_result(0, Ok(Response::Status { snapshot: Snapshot::empty() }),));
        assert!(!shell.poll_in_flight);
        assert!(shell.snapshot.is_none());

        shell.poll_in_flight = true;
        assert!(shell.apply_poll_result(1, Ok(Response::Status { snapshot: Snapshot::empty() }),));
        assert!(!shell.poll_in_flight);
        assert!(shell.snapshot.is_some());
        assert!(shell.connection_error.is_none());
    }

    #[test]
    fn unchanged_status_does_not_redraw_and_changed_status_does() {
        let snapshot = Snapshot::empty();
        let mut shell = shell_with(snapshot.clone());
        shell.poll_in_flight = true;
        assert!(!shell.apply_poll_result(0, Ok(Response::Status { snapshot: snapshot.clone() })));
        assert!(!shell.poll_in_flight);
        let mut changed = snapshot;
        changed.generation = 1;
        shell.poll_in_flight = true;
        assert!(shell.apply_poll_result(0, Ok(Response::Status { snapshot: changed.clone() })));
        assert_eq!(shell.snapshot, Some(changed));
        assert!(!shell.poll_in_flight);
    }

    #[test]
    fn stale_hardware_error_blocks_old_controls_until_fresh_status() {
        let mut shell = shell_with(Snapshot::empty());
        assert!(shell.hardware_writable(DeviceWriteAccess::Ready));
        assert!(shell.apply_error(&ClientError::Remote(IpcError {
            kind: IpcErrorKind::StaleDeviceGeneration {
                expected: DeviceGeneration::new([0; 16], 1),
                actual: DeviceGeneration::new([0; 16], 2),
            },
            message: "device generation is stale".to_owned(),
        })));
        assert!(shell.hardware_state_stale);
        assert!(!shell.hardware_writable(DeviceWriteAccess::Ready));
        assert!(shell.action_error.is_some());

        shell.poll_in_flight = true;
        assert!(shell.apply_poll_result(0, Ok(Response::Status { snapshot: Snapshot::empty() }),));
        assert!(!shell.hardware_state_stale);
        assert!(shell.hardware_writable(DeviceWriteAccess::Ready));
        assert!(shell.action_error.is_some());

        assert!(shell.apply_error(&ClientError::Remote(IpcError {
            kind: IpcErrorKind::DeviceDisconnected { id: DeviceId(1) },
            message: "device disconnected".to_owned(),
        })));
        assert!(shell.hardware_state_stale);
        assert!(!shell.hardware_writable(DeviceWriteAccess::Ready));
    }

    #[test]
    fn accepted_route_response_replaces_desired_mixer_state() {
        let mut shell = shell_with(Snapshot::empty());
        let profile = MixerProfile::default()
            .with_route(
                SYSTEM_SOURCE_ID,
                MixTarget::Monitor,
                MixRoute::new(true, FaderGain::from_decibels(-0.5).expect("route level")),
            )
            .expect("valid route");
        let mixer = MixerSnapshot::inactive(profile);
        shell.apply_response(
            Command::SetMixerRoute {
                expected_generation: MixerGeneration(0),
                source: SYSTEM_SOURCE_ID,
                target: MixTarget::Monitor,
                route: MixRoute::new(true, FaderGain::from_decibels(-0.5).expect("route level")),
            },
            Response::MixerChanged { mixer: mixer.clone() },
        );
        assert_eq!(shell.snapshot.as_ref().map(|snapshot| &snapshot.mixer), Some(&mixer));
    }

    #[cfg(feature = "gpui-tests")]
    fn observed_controls(epoch: u8, revision: u64) -> Snapshot {
        let mut snapshot = snapshot_with_controls(DeviceWriteAccess::Ready);
        let librewave_core::DeviceAdmissionSnapshot::Admitted { generation, .. } =
            &mut snapshot.devices[0].admission
        else {
            panic!("loaded fixture");
        };
        *generation = DeviceGeneration::new([epoch; 16], revision);
        snapshot
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_held_gain_does_not_follow_a_new_session_or_device(cx: &mut gpui::TestAppContext) {
        use librewave_core::{DeviceConnection, DeviceWriteLockReason};
        let ready = || snapshot_with_controls(DeviceWriteAccess::Ready);
        let restarted = observed_controls(2, 7);
        let changed = observed_controls(1, 8);
        let mut replaced = ready();
        replaced.devices[0].id = DeviceId(2);
        let mut unplugged = ready();
        unplugged.devices[0].connection = DeviceConnection::Disconnected;
        let locked = snapshot_with_controls(DeviceWriteAccess::Locked {
            reason: DeviceWriteLockReason::NoOwnedConnection,
        });
        for snapshot in [restarted, changed, replaced, unplugged, locked, Snapshot::empty()] {
            let (view, cx) = cx.add_window_view(|_, _| shell_with(ready()));
            let gain = cx.debug_bounds("gain-slider").expect("gain");
            let start = gpui::point(gain.right() - px(2.), gain.center().y);
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
            view.update(cx, |view, cx| {
                let edit = view.preview.as_ref().expect("gain preview").edit;
                assert!(view.level_gesture.is_some() && view.edit_command(edit).is_some());
                assert!(view.apply_poll_result(0, Ok(Response::Status { snapshot })));
                assert!(
                    view.edit_command(edit).is_none(),
                    "a previous gain cannot be sent to a new target"
                );
                cx.notify();
            });
            cx.simulate_mouse_move(gain.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_up(gain.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
            view.read_with(cx, |view, _| {
                assert_eq!(view.request_epoch, 0);
                assert!(view.preview.is_none() && view.level_gesture.is_none());
                assert!(view.level_commits.is_empty());
            });
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn held_and_queued_gain_only_follow_acknowledged_writes(cx: &mut gpui::TestAppContext) {
        use librewave_core::Wave3Control;
        for (epoch, held) in [(1, false), (2, false), (1, true), (2, true)] {
            let mut next = observed_controls(epoch, 8);
            fixture_config(&mut next).input_mute = true;
            let mut shell = shell_with(snapshot_with_controls(DeviceWriteAccess::Ready));
            shell.pending = true;
            let server = (epoch == 1).then(|| {
                let mut applied = observed_controls(1, 9);
                let changed = FixedPointValue { raw: 20 * 256, fractional_bits: 8 };
                fixture_config(&mut applied).input_gain = changed;
                fixture_config(&mut applied).input_mute = true;
                respond_to_levels(&mut shell, 1, move |command| {
                    assert_eq!(
                        command,
                        Command::SetWave3Control {
                            id: DeviceId(1),
                            expected_generation: DeviceGeneration::new([1; 16], 8),
                            control: Wave3Control::InputGain(changed)
                        }
                    );
                    Ok(Response::ControlChanged { device: applied.devices[0].clone() })
                })
            });
            let (view, cx) = cx.add_window_view(|_, _| shell);
            let slider = cx.debug_bounds("gain-slider").expect("gain");
            if held {
                let start = gpui::point(slider.right() - px(2.), slider.center().y);
                cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
            } else {
                press_and_release(cx, "gain-slider");
            }
            view.update(cx, |view, cx| {
                assert_eq!(view.level_gesture.is_some(), held);
                assert_eq!(view.level_commits.len(), usize::from(!held));
                assert_eq!(view.request_epoch, 0);
                view.finish_command(
                    Command::SetWave3Control {
                        id: DeviceId(1),
                        expected_generation: DeviceGeneration::new([1; 16], 7),
                        control: Wave3Control::MicrophoneMute(true),
                    },
                    Ok(Response::ControlChanged { device: next.devices.remove(0) }),
                    cx,
                );
                if held {
                    assert_eq!(view.level_gesture.is_some(), epoch == 1);
                    assert_eq!(
                        view.preview
                            .as_ref()
                            .and_then(|preview| view.edit_command(preview.edit))
                            .is_some(),
                        epoch == 1
                    );
                }
            });
            if held {
                cx.simulate_mouse_move(
                    slider.center(),
                    gpui::MouseButton::Left,
                    gpui::Modifiers::none(),
                );
                cx.simulate_mouse_up(
                    slider.center(),
                    gpui::MouseButton::Left,
                    gpui::Modifiers::none(),
                );
            }
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(view.level_commits.is_empty() && !view.pending);
                assert!(view.action_error.is_none());
                assert_eq!(view.request_epoch, u64::from(epoch == 1));
                let device = &view.snapshot.as_ref().expect("connected").devices[0];
                assert_eq!(
                    device.admission.config().expect("observed").input_gain.raw,
                    if epoch == 1 { 20 * 256 } else { 4_726 }
                );
            });
            if let Some(server) = server {
                server.join().expect("server");
            }
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn hardware_preview_and_release_respect_write_access(cx: &mut gpui::TestAppContext) {
        use librewave_core::DeviceWriteLockReason;
        let locked = DeviceWriteAccess::Locked { reason: DeviceWriteLockReason::NoOwnedConnection };
        for (access, stale) in
            [(locked, false), (DeviceWriteAccess::Ready, true), (DeviceWriteAccess::Ready, false)]
        {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut shell = shell_with(snapshot_with_controls(access));
                shell.hardware_state_stale = stale;
                shell.pending = true;
                shell
            });
            let slider = cx.debug_bounds("headphone-slider").expect("headphone");
            cx.simulate_mouse_down(
                slider.center(),
                gpui::MouseButton::Left,
                gpui::Modifiers::none(),
            );
            let allowed = !stale && access == DeviceWriteAccess::Ready;
            view.read_with(cx, |view, _| {
                assert_eq!(view.level_gesture.is_some(), allowed);
                assert_eq!(view.preview.is_some(), allowed);
            });
            cx.simulate_mouse_up(slider.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
            view.read_with(cx, |view, _| {
                assert_eq!(view.level_commits.len(), usize::from(allowed));
                assert_eq!(view.request_epoch, 0);
            });
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn grabbing_the_thumb_preserves_the_level_and_tracks_from_the_grab_point(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(snapshot_with_controls(DeviceWriteAccess::Ready));
            shell.pending = true;
            shell
        });
        let gain = cx.debug_bounds("gain-slider").expect("gain slider");
        let at = gpui::point(
            gain.left() + px(8.) + (gain.size.width - px(16.)) * (18.46 / 40.) + px(5.),
            gain.center().y,
        );
        cx.simulate_click(at, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.level_commits.is_empty(), "a click must not round a physical reading");
        });
        let track = cx.debug_bounds("fader-1-monitor").expect("monitor fader");
        let travel = track.size.height - px(16.);
        let grab = gpui::point(track.center().x, track.top() + px(8.) + travel / 6. + px(6.));
        cx.simulate_mouse_down(grab, gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| assert!(view.preview.is_none()));
        let moved = gpui::point(grab.x, grab.y + travel / 6.);
        cx.simulate_mouse_move(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.level_commits.front().expect("queued").edit,
                MixerEdit::Input(FaderEdit {
                    source: librewave_core::MICROPHONE_SOURCE_ID,
                    target: MixTarget::Monitor,
                    fader: FaderGain::from_decibels(-12.).expect("valid gain"),
                })
            );
        });
    }

    #[cfg(feature = "gpui-tests")]
    fn stalled_preview() -> Shell {
        let mut shell = shell_with(Snapshot::empty());
        shell.preview_in_flight = Some(std::time::Instant::now());
        shell
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_level_drag_follows_the_pointer_and_ends_on_release(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| stalled_preview());
        let fader = cx.debug_bounds("fader-1-monitor").expect("Microphone Monitor fader");
        let top = gpui::point(fader.center().x, fader.top() + gpui::px(1.));
        let control =
            gesture::LevelControl::Fader(librewave_core::SourceId::new(1), MixTarget::Monitor);
        cx.simulate_mouse_down(top, gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.level_gesture.map(|drag| drag.control), Some(control));
        });
        let below = gpui::point(fader.center().x, fader.bottom() + gpui::px(200.));
        cx.simulate_mouse_move(below, gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.level_gesture.map(|drag| drag.control), Some(control));
            let edit = view.preview.as_ref().expect("preview").edit;
            assert!(matches!(
                edit,
                MixerEdit::Input(FaderEdit { fader, .. }) if fader == FaderGain::MIN
            ));
        });
        cx.simulate_mouse_up(below, gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.level_gesture, None);
            assert!(view.preview.is_none());
            let release = view.level_commits.front().expect("the release waits for the preview");
            assert!(matches!(
                release.edit,
                MixerEdit::Input(FaderEdit { fader, .. }) if fader == FaderGain::MIN
            ));
        });
    }

    #[cfg(feature = "gpui-tests")]
    fn crowded_mixer(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<Shell>, &mut gpui::VisualTestContext) {
        let mut snapshot = Snapshot::empty();
        let mut profile = snapshot.mixer.profile.clone();
        for index in 0..10 {
            let name = librewave_core::InputName::try_new(&format!("Input {index}"))
                .expect("valid input name");
            profile = profile.with_input(name).expect("room for the input");
        }
        snapshot.mixer = MixerSnapshot::active(profile);
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        cx.simulate_resize(gpui::size(px(1200.), px(650.)));
        (view, cx)
    }

    #[cfg(feature = "gpui-tests")]
    fn wheel(cx: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>, x: f32, y: f32) {
        cx.simulate_event(gpui::ScrollEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(x), px(y))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn the_wheel_scrolls_hidden_strips_without_scrolling_the_page(cx: &mut gpui::TestAppContext) {
        let (view, cx) = crowded_mixer(cx);
        let page = cx.debug_bounds("mixer").expect("mixer");
        let edit = cx.debug_bounds("edit-input-3").expect("third strip heading");
        wheel(cx, edit.center(), 0., -120.);
        let moved = cx.debug_bounds("edit-input-3").expect("third strip heading");
        assert_eq!(moved.left(), edit.left() - px(120.), "the strips scroll sideways");
        assert_eq!(cx.debug_bounds("mixer").expect("mixer").top(), page.top(), "the page stays");
        view.read_with(cx, |view, _| assert_eq!(view.input_scroll.offset().x, px(-120.)));

        let output = cx.debug_bounds("output-monitor-level").expect("output level");
        wheel(cx, gpui::point(output.left() - px(40.), output.center().y), -80., 0.);
        assert_eq!(cx.debug_bounds("mixer").expect("mixer").top(), page.top());
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_scroll_that_reaches_a_fader_keeps_scrolling(cx: &mut gpui::TestAppContext) {
        let (view, cx) = crowded_mixer(cx);
        let heading = cx.debug_bounds("edit-input-3").expect("strip heading");
        let requests = view.read_with(cx, |view, _| view.request_epoch);
        wheel(cx, heading.center(), 0., -48.);
        let fader = cx.debug_bounds("fader-3-monitor").expect("fader");
        wheel(cx, fader.center(), 0., -48.);
        view.read_with(cx, |view, _| {
            assert_eq!(view.input_scroll.offset().x, px(-96.));
            assert_eq!(view.request_epoch, requests, "no level request");
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn the_wheel_over_a_fader_changes_its_level_instead_of_scrolling(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = crowded_mixer(cx);
        let fader = cx.debug_bounds("fader-1-monitor").expect("fader");
        let requests = view.read_with(cx, |view, _| view.request_epoch);
        wheel(cx, fader.center(), 0., 24.);
        view.read_with(cx, |view, _| {
            assert_eq!(view.input_scroll.offset().x, px(0.), "the strips stay");
            assert_eq!(view.request_epoch, requests.wrapping_add(1), "one level request");
        });
        wheel(cx, fader.center(), 0., 10.);
        view.read_with(cx, |view, _| {
            assert_eq!(view.request_epoch, requests.wrapping_add(1));
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_hidden_window_reads_no_meters(cx: &mut gpui::TestAppContext) {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer = MixerSnapshot::active(MixerProfile::default());
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        view.update(cx, |view, cx| {
            view.window_visibility = gpui::WindowVisibility::Hidden;
            view.poll_meters(cx);
            assert!(view.meter_request_epoch.is_none(), "hidden: no meter read");
            view.window_visibility = gpui::WindowVisibility::Visible;
            view.poll_meters(cx);
            assert!(view.meter_request_epoch.is_some(), "visible: one meter read");
        });
    }

    #[cfg(feature = "gpui-tests")]
    fn press_and_release(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_mouse_down(bounds.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(bounds.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
    }

    #[cfg(feature = "gpui-tests")]
    fn respond_to_levels(
        shell: &mut Shell,
        count: usize,
        mut respond: impl FnMut(Command) -> Result<Response, IpcError> + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        use librewave_platform_linux::ipc::{PeerCredentialPolicy, handle_connection};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let socket = std::env::temp_dir().join(format!(
            "librewave-levels-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&socket).expect("test socket");
        shell.socket = socket.clone();
        std::thread::spawn(move || {
            for _ in 0..count {
                let (stream, _) = listener.accept().expect("accept level");
                handle_connection(stream, PeerCredentialPolicy::current_user(), &mut respond)
                    .expect("reply");
            }
            std::fs::remove_file(socket).expect("remove socket");
        })
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn two_releases_during_a_preview_save_both_faders_in_order(cx: &mut gpui::TestAppContext) {
        let mut shell = stalled_preview();
        let mut mixer = Snapshot::empty().mixer;
        let mut expected = [(1, MixTarget::Monitor), (2, MixTarget::Stream)].into_iter();
        let server = respond_to_levels(&mut shell, 2, move |command| {
            let Command::SetMixerRoute { source, target, expected_generation, route } = command
            else {
                panic!("expected a route change, got {command:?}");
            };
            assert_eq!(Some((source.get(), target)), expected.next());
            assert_eq!(expected_generation, mixer.generation());
            mixer.profile = mixer.profile.with_route(source, target, route).expect("save");
            Ok(Response::MixerChanged { mixer: mixer.clone() })
        });
        let (view, cx) = cx.add_window_view(|_, _| shell);
        press_and_release(cx, "fader-1-monitor");
        let fader = cx.debug_bounds("fader-2-stream").expect("second fader");
        cx.simulate_mouse_down(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            let release = view.level_commits.front().expect("the first commit still waits");
            assert!(matches!(
                release.edit,
                MixerEdit::Input(FaderEdit { source, .. }) if source == SourceId::new(1)
            ));
            let preview = view.preview.as_ref().expect("the second drag");
            assert!(matches!(
                preview.edit,
                MixerEdit::Input(FaderEdit { source, .. }) if source == SourceId::new(2)
            ));
        });
        cx.simulate_mouse_up(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        view.update(cx, |view, cx| {
            assert_eq!(view.level_commits.len(), 2);
            view.finish_preview(Ok(Response::Mixer { mixer: Snapshot::empty().mixer }), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let profile = &view.snapshot.as_ref().expect("saved").mixer.profile;
            assert_eq!(profile.generation, MixerGeneration(2));
            for (id, lane) in [(1, MixTarget::Monitor), (2, MixTarget::Stream)] {
                let route = profile.source(SourceId::new(id)).expect("source").controls.route(lane);
                assert_eq!(route.fader(), FaderGain::from_decibels(-24.).expect("middle"));
            }
            assert!(view.level_commits.is_empty() && view.in_flight_fader.is_none());
            assert!(view.action_error.is_none());
        });
        server.join().expect("server");
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_link_change_cannot_retarget_pending_releases(cx: &mut gpui::TestAppContext) {
        for linked in [false, true] {
            let mut shell = stalled_preview();
            if linked {
                shell.linked_faders.insert(SYSTEM_SOURCE_ID);
            }
            let mut mixer = Snapshot::empty().mixer;
            let server =
                respond_to_levels(&mut shell, if linked { 1 } else { 2 }, move |command| {
                    mixer.profile = match command {
                        Command::SetMixerRoute { source, target, route, .. } if !linked => {
                            mixer.profile.with_route(source, target, route)
                        }
                        Command::SetMixerFaders { source, monitor, stream, .. } if linked => {
                            mixer.profile.with_faders(source, monitor, stream)
                        }
                        _ => panic!("unexpected change: {command:?}"),
                    }
                    .expect("save levels");
                    Ok(Response::MixerChanged { mixer: mixer.clone() })
                });
            let (view, cx) = cx.add_window_view(|_, _| shell);
            press_and_release(cx, "fader-2-monitor");
            let stream = cx.debug_bounds("fader-2-stream").expect("stream");
            cx.simulate_click(
                gpui::point(stream.center().x, stream.bottom() - px(1.)),
                gpui::Modifiers::none(),
            );
            let toggle = |cx: &mut gpui::VisualTestContext, selector| {
                let link = cx.debug_bounds(selector).expect("link");
                cx.simulate_click(link.center(), gpui::Modifiers::none());
            };
            toggle(cx, "linked-faders-2");
            toggle(cx, "linked-faders-1");
            view.update(cx, |view, cx| {
                assert_eq!(view.linked_faders.contains(&SYSTEM_SOURCE_ID), linked);
                assert!(view.linked_faders.contains(&SourceId::new(1)));
                assert_eq!(view.level_commits.len(), if linked { 1 } else { 2 });
                view.finish_preview(Ok(Response::Mixer { mixer: Snapshot::empty().mixer }), cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                let profile = &view.snapshot.as_ref().expect("saved").mixer.profile;
                let controls = profile.source(SYSTEM_SOURCE_ID).expect("system").controls;
                assert_eq!(controls.stream().fader(), FaderGain::MIN);
                let monitor = if linked {
                    FaderGain::MIN
                } else {
                    FaderGain::from_decibels(-24.).expect("middle")
                };
                assert_eq!(controls.monitor().fader(), monitor);
                assert!(view.action_error.is_none() && view.level_commits.is_empty());
            });
            server.join().expect("server");
            toggle(cx, "linked-faders-2");
            view.read_with(cx, |view, _| {
                assert_ne!(view.linked_faders.contains(&SYSTEM_SOURCE_ID), linked);
            });
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_cancelled_drag_is_never_committed_later(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| stalled_preview());
        let fader = cx.debug_bounds("fader-1-monitor").expect("fader");
        cx.simulate_mouse_down(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.update(|window, cx| view.update(cx, |view, cx| view.open_settings(window, cx)));
        cx.simulate_mouse_up(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.update(|window, cx| view.update(cx, |view, cx| view.close_settings(window, cx)));
        cx.simulate_mouse_up(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.level_gesture.is_none());
            assert!(view.preview.is_none());
            assert!(view.level_commits.is_empty(), "nothing waits to commit");
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_drag_sends_nothing_while_another_request_runs(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(Snapshot::empty());
            shell.pending = true;
            shell
        });
        let requests = view.read_with(cx, |view, _| view.request_epoch);
        let fader = cx.debug_bounds("fader-1-monitor").expect("fader");
        cx.simulate_mouse_down(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.preview.is_some(), "the drag follows the pointer");
            assert!(view.preview_in_flight.is_none(), "but sends no preview yet");
            assert_eq!(view.request_epoch, requests);
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_newer_edit_of_the_same_level_replaces_a_waiting_commit(cx: &mut gpui::TestAppContext) {
        let edit = |source, fader| {
            MixerEdit::Input(FaderEdit {
                source: SourceId::new(source),
                target: MixTarget::Monitor,
                fader,
            })
        };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(Snapshot::empty());
            shell.pending = true;
            shell.in_flight_fader = Some(edit(2, FaderGain::UNITY));
            shell
        });
        view.update(cx, |view, cx| {
            view.queue_level(edit(1, FaderGain::MIN), CommitKind::PreviewedRelease);
            view.send_fader(edit(2, FaderGain::MAX), cx);
            assert_eq!(view.level_commits.len(), 2);
            view.send_fader(edit(1, FaderGain::MAX), cx);
            assert_eq!(view.level_commits.len(), 2);
            assert_eq!(view.level_commits[0].edit, edit(2, FaderGain::MAX));
            assert_eq!(view.level_commits[1].edit, edit(1, FaderGain::MAX));
            assert!(view.level_commits[1].kind == CommitKind::PreviewedRelease);
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_failed_preview_ends_the_level_drag(cx: &mut gpui::TestAppContext) {
        let mut shell = stalled_preview();
        let server = respond_to_levels(&mut shell, 1, |command| {
            assert!(matches!(command, Command::PreviewMixer { .. }));
            Err(IpcError { kind: IpcErrorKind::InvalidRequest, message: "preview rejected".into() })
        });
        let (view, cx) = cx.add_window_view(|_, _| shell);
        let fader = cx.debug_bounds("fader-1-monitor").expect("Microphone Monitor fader");
        cx.simulate_mouse_down(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        view.update(cx, |view, cx| {
            assert!(view.level_gesture.is_some());
            assert!(view.preview.is_some() && view.preview_in_flight.is_some());
            view.finish_preview(Ok(Response::Mixer { mixer: Snapshot::empty().mixer }), cx);
            assert!(view.preview_in_flight.is_some());
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(
                view.action_error.as_deref().is_some_and(|text| text.contains("preview rejected"))
            );
            assert!(view.level_gesture.is_none());
            assert!(view.preview.is_none() && view.preview_in_flight.is_none());
        });
        cx.simulate_mouse_up(fader.center(), gpui::MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| assert_eq!(view.request_epoch, 0));
        server.join().expect("server");
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn mismatched_replies_never_acknowledge_queued_levels(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| stalled_preview());
        press_and_release(cx, "fader-1-monitor");
        view.update(cx, |view, cx| {
            assert_eq!(view.level_commits.len(), 1);
            view.finish_preview(Ok(Response::AudioAccessChecked), cx);
            assert!(view.action_error.take().is_some());
            assert!(view.level_commits.is_empty());
            assert_eq!(view.request_epoch, 0);

            let edit = MixerEdit::Output { target: MixTarget::Stream, fader: FaderGain::MIN };
            let command = view.edit_command(edit).expect("output");
            view.pending = true;
            view.in_flight_fader = Some(edit);
            view.send_fader(
                MixerEdit::Output { target: MixTarget::Monitor, fader: FaderGain::MIN },
                cx,
            );
            assert_eq!(view.level_commits.len(), 1);
            view.finish_command(command, Ok(Response::AudioAccessChecked), cx);
            assert!(view.action_error.is_some());
            assert!(view.level_commits.is_empty() && view.in_flight_fader.is_none());
            assert_eq!(view.request_epoch, 0);
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn pending_clicks_show_why_mutes_and_assignments_did_not_run(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(snapshot_with_controls(DeviceWriteAccess::Ready));
            shell.pending = true;
            shell
        });
        let toggle = "fader-1-monitor-toggle";
        for control in [toggle, "mute-microphone", "app-installed-0"] {
            if control == "app-installed-0" {
                let edit = cx.debug_bounds("edit-input-2").expect("system settings");
                cx.simulate_click(edit.center(), gpui::Modifiers::none());
            }
            let bounds = cx.debug_bounds(control).expect(control);
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            let feedback = cx.debug_bounds("action-error").expect("feedback");
            assert!(feedback.top() >= px(TITLEBAR), "{control}");
            if let Some(menu) = cx.debug_bounds("channel-menu") {
                assert!(feedback.bottom() <= menu.top(), "{feedback:?} is behind {menu:?}");
            }
            view.update(cx, |view, cx| {
                assert!(view.pending && view.lifecycle_pending.is_none());
                assert_eq!(view.request_epoch, 0);
                assert!(view.action_error.take().is_some());
                cx.notify();
            });
        }
        cx.simulate_keystrokes("escape");
        view.update(cx, |view, cx| {
            view.pending = false;
            cx.notify();
        });
        let mute = cx.debug_bounds(toggle).expect("available mute");
        cx.simulate_click(mute.center(), gpui::Modifiers::none());
        view.read_with(cx, |view, _| assert_eq!(view.request_epoch, 1));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_refused_mute_stays_visible_when_the_page_is_scrolled(cx: &mut gpui::TestAppContext) {
        for (width, previous) in [(850., true), (850., false), (920., true)] {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut shell = shell_with(Snapshot::empty());
                shell.pending = true;
                shell.action_error = previous.then(|| "Previous error".into());
                shell
            });
            cx.simulate_resize(gpui::size(px(width), px(650.)));
            let initial = cx.debug_bounds("mixer").expect("mixer");
            wheel(cx, gpui::point(px(width - 10.), px(350.)), 0., -2000.);
            assert!(cx.debug_bounds("mixer").expect("mixer").top() < initial.top());
            let mute = cx.debug_bounds("output-stream-mute").expect("mute");
            assert!(mute.top() >= px(TITLEBAR) && mute.bottom() <= px(650.));
            cx.simulate_click(mute.center(), gpui::Modifiers::none());
            view.read_with(cx, |view, _| {
                assert_eq!(view.request_epoch, 0);
                assert!(view.action_error.as_deref().is_some_and(|s| s.contains("try again")));
            });
            let banner = cx.debug_bounds("action-error").expect("feedback");
            assert!(
                banner.top() >= px(TITLEBAR) && banner.bottom() <= px(650.),
                "hidden feedback at {width}: {banner:?}"
            );
            let dismiss = cx.debug_bounds("dismiss-error").expect("dismiss");
            cx.simulate_click(dismiss.center(), gpui::Modifiers::none());
            assert!(cx.debug_bounds("action-error").is_none());
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_banner_cannot_move_the_track_under_a_held_fader(cx: &mut gpui::TestAppContext) {
        for existing in [false, true] {
            let (view, cx) = cx.add_window_view(|_, _| stalled_preview());
            cx.simulate_resize(gpui::size(px(1280.), px(840.)));
            if existing {
                let mute = cx.debug_bounds("fader-2-monitor-toggle").expect("mute");
                cx.simulate_click(mute.center(), gpui::Modifiers::none());
                assert!(cx.debug_bounds("action-error").is_some());
            }
            let track = cx.debug_bounds("fader-1-monitor").expect("track");
            let start = track.center();
            let moved = gpui::point(start.x + px(1.), start.y);
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_keystrokes("up");
            cx.simulate_mouse_move(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_up(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
            view.read_with(cx, |view, _| {
                let release = view.level_commits.front().expect("held then released");
                let MixerEdit::Input(edit) = release.edit else { panic!("input fader") };
                assert_eq!(edit.fader, FaderGain::from_decibels(-24.).expect("middle"));
            });
            assert_eq!(cx.debug_bounds("action-error").is_some(), existing);
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn alternating_linked_wheel_steps_start_from_the_displayed_level(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(Snapshot::empty());
            shell.pending = true;
            shell.linked_faders.insert(SYSTEM_SOURCE_ID);
            shell.in_flight_fader = Some(
                FaderEdit {
                    source: SYSTEM_SOURCE_ID,
                    target: MixTarget::Monitor,
                    fader: FaderGain::from_decibels(-10.).expect("initial level"),
                }
                .into(),
            );
            shell
        });
        for (key, expected) in [("fader-2-stream", -9.), ("fader-2-monitor", -8.)] {
            let at = cx.debug_bounds(key).expect("linked fader").center();
            wheel(cx, at, 0., 24.);
            view.read_with(cx, |view, _| {
                let Some(MixerEdit::Input(input)) = view.shown_edits().next() else {
                    panic!("expected input level");
                };
                assert_eq!(input.fader, FaderGain::from_decibels(expected).expect("next level"));
            });
        }
        view.read_with(cx, |view, _| assert_eq!(view.level_commits.len(), 1));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn an_automatic_save_keeps_a_refused_mute_visible(cx: &mut gpui::TestAppContext) {
        let mut shell = stalled_preview();
        let server = respond_to_levels(&mut shell, 1, |command| {
            let Command::SetMixerRoute { source, target, route, .. } = command else {
                panic!("expected a level change");
            };
            assert!(route.enabled());
            let profile = MixerProfile::default().with_route(source, target, route).expect("save");
            Ok(Response::MixerChanged { mixer: MixerSnapshot::inactive(profile) })
        });
        let (view, cx) = cx.add_window_view(|_, _| shell);
        press_and_release(cx, "fader-1-monitor");
        let mute = cx.debug_bounds("fader-2-monitor-toggle").expect("mute");
        cx.simulate_click(mute.center(), gpui::Modifiers::none());
        view.update(cx, |view, cx| {
            assert_eq!(view.request_epoch, 0);
            assert!(view.action_error.is_some());
            view.finish_preview(Ok(Response::Mixer { mixer: Snapshot::empty().mixer }), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.request_epoch, 1);
            assert!(view.level_commits.is_empty() && !view.pending);
            assert!(view.action_error.is_some());
        });
        assert!(cx.debug_bounds("action-error").is_some());
        server.join().expect("server");
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn resetting_the_mixer_in_settings_discards_prior_releases(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| stalled_preview());
        press_and_release(cx, "fader-1-monitor");
        let at = cx.debug_bounds("fader-1-monitor").expect("fader").center();
        wheel(cx, at, 0., 24.);
        cx.simulate_keystrokes("ctrl-,");
        view.update(cx, |view, cx| {
            assert!(view.settings_modal.is_some());
            view.finish_preview(Ok(Response::Mixer { mixer: Snapshot::empty().mixer }), cx);
            assert_eq!(view.level_commits.len(), 1);
            view.finish_command(
                Command::ResetMixer { expected_generation: MixerGeneration(0) },
                Ok(Response::MixerChanged { mixer: Snapshot::empty().mixer }),
                cx,
            );
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| {
            assert!(view.settings_modal.is_none() && view.level_commits.is_empty());
            assert_eq!(view.request_epoch, 0);
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn one_key_press_activates_a_button_once(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let link = cx.debug_bounds("linked-faders-1").expect("link button");
        cx.simulate_click(link.center(), gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.linked_faders.contains(&librewave_core::SourceId::new(1)));
        });
        let enter = gpui::Keystroke::parse("enter").expect("keystroke");
        let linked = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.linked_faders.contains(&librewave_core::SourceId::new(1))
            })
        };
        let press = |cx: &mut gpui::VisualTestContext, is_held| {
            cx.simulate_event(gpui::KeyDownEvent {
                keystroke: enter.clone(),
                is_held,
                prefer_character_input: false,
            });
        };
        press(cx, false);
        cx.simulate_event(gpui::KeyUpEvent { keystroke: enter.clone() });
        assert!(!linked(cx), "a press and release toggles once");
        press(cx, false);
        assert!(linked(cx));
        press(cx, true);
        assert!(linked(cx), "the first held event must not toggle");
        press(cx, true);
        assert!(linked(cx), "held repeats do not toggle again");
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn modal_keyboard_focus_is_contained_and_restored(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let trigger =
            view.read_with(cx, |view, _| view.settings_trigger_focus.clone().expect("trigger"));
        cx.update(|window, cx| trigger.focus(window, cx));
        cx.simulate_keystrokes("ctrl-,");
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                let modal = view.settings_modal.as_ref().expect("opened");
                assert!(modal.close_focus.is_focused(window));
                assert!(modal.focus.contains_focused(window, cx));
                assert!(!view.hardware_writable(DeviceWriteAccess::Ready));
            });
        });
        for key in ["tab", "shift-tab"] {
            for _ in 0..30 {
                cx.simulate_keystrokes(key);
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| {
                        assert!(
                            view.settings_modal
                                .as_ref()
                                .expect("still open")
                                .focus
                                .contains_focused(window, cx)
                        );
                    });
                });
            }
        }
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            view.update(cx, |view, _| {
                assert!(view.settings_modal.is_none());
                assert!(trigger.is_focused(window));
                assert!(view.hardware_writable(DeviceWriteAccess::Ready));
            });
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn connected_view_shows_the_stage_hardware_and_both_mixes(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let stage = cx.debug_bounds("device-stage").expect("stage bounds");
        let mixer = cx.debug_bounds("mixer").expect("mixer bounds");
        assert!(stage.size.width > px(0.) && stage.size.height > px(0.));
        assert!(cx.debug_bounds("device-panel").is_some());
        assert!(mixer.left() >= stage.right() || mixer.top() >= stage.bottom());
        let handle = cx.debug_bounds("drag-channel-1").expect("drag handle");
        let fader = cx.debug_bounds("fader-1-monitor").expect("fader");
        assert!(handle.size.height <= px(16.) && handle.size.width <= px(48.));
        assert!(handle.bottom() < fader.top());
        assert!(cx.debug_bounds("add-input").is_some());
        for fader in ["fader-1-monitor", "fader-1-stream", "fader-2-monitor", "fader-2-stream"] {
            assert!(cx.debug_bounds(fader).is_some(), "{fader} is missing");
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn settings_copy_commands_survive_repeated_open_and_close(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        for _ in 0..2 {
            cx.simulate_keystrokes("ctrl-,");
            let setup = cx.debug_bounds("pane-setup").expect("Setup page");
            cx.simulate_click(setup.center(), gpui::Modifiers::none());
            for (command, selector) in [
                ("setup", "copy-setup"),
                ("doctor", "copy-doctor"),
                ("uninstall", "copy-uninstall"),
            ] {
                let copy = cx.debug_bounds(selector).expect("copy button");
                let panel = cx.debug_bounds("settings-panel").expect("Settings panel");
                assert!(copy.left() >= panel.left() && copy.right() <= panel.right());
                cx.simulate_click(copy.center(), gpui::Modifiers::none());
                cx.update(|_, cx| {
                    assert_eq!(
                        cx.read_from_clipboard().and_then(|item| item.text()),
                        Some(format!("librewavectl {command}"))
                    );
                });
            }
            cx.simulate_keystrokes("escape");
            assert!(view.read_with(cx, |view, _| view.settings_modal.is_none()));
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn opening_settings_cancels_queued_fader_intent(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(Snapshot::empty());
            let edit = MixerEdit::Output { target: MixTarget::Monitor, fader: FaderGain::MIN };
            shell.pending = true;
            shell.in_flight_fader = Some(edit);
            shell.queue_level(edit, CommitKind::Adjustment);
            shell
        });
        cx.simulate_keystrokes("ctrl-,");
        cx.update(|_, cx| {
            view.update(cx, |view, _| {
                assert!(view.level_commits.is_empty());
                assert_eq!(view.request_epoch, 0);
            });
        });
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.level_commits.is_empty()));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn mixer_output_controls_stay_inside_the_resized_work_area(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        for (width, height) in
            [(850., 650.), (920., 650.), (928., 700.), (1000., 700.), (1280., 840.), (1920., 1080.)]
        {
            cx.simulate_resize(gpui::size(px(width), px(height)));
            let mixer = cx.debug_bounds("mixer").expect("mixer");
            for key in [
                "output-monitor-destination",
                "output-stream-destination",
                "output-monitor-level",
                "output-monitor-mute",
                "output-monitor-reset",
                "output-stream-level",
                "output-stream-mute",
                "output-stream-reset",
            ] {
                let control = cx.debug_bounds(key).expect(key);
                assert!(control.bottom() <= mixer.bottom(), "{key} below mixer at {width}");
                if width >= 920. {
                    assert!(control.bottom() <= px(height), "{key} below the window at {width}");
                }
                assert!(
                    control.left() >= mixer.left() && control.right() <= mixer.right(),
                    "{key} exceeds the mixer at {width}px: {control:?} versus {mixer:?}"
                );
            }
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn offline_view_offers_settings_instead_of_invented_state(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(Snapshot::empty());
            shell.snapshot = None;
            shell
        });
        assert!(cx.debug_bounds("mixer").is_none());
        assert!(cx.debug_bounds("fader-1-monitor").is_none());
        let open = cx.debug_bounds("offline-settings").expect("settings action");
        cx.simulate_click(open.center(), gpui::Modifiers::none());
        assert!(view.read_with(cx, |view, _| view.settings_modal.is_some()));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn modal_backdrop_click_dismisses_without_activating_background(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let before = view.read_with(cx, |view, _| view.snapshot.clone());
        let settings = cx.debug_bounds("settings").expect("settings bounds");
        cx.simulate_click(settings.center(), gpui::Modifiers::none());
        assert!(view.read_with(cx, |view, _| view.settings_modal.is_some()));
        cx.simulate_click(gpui::point(px(70.), px(180.)), gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.settings_modal.is_none());
            assert_eq!(view.snapshot, before);
            assert!(!view.pending);
            assert!(view.in_flight_fader.is_none() && view.level_commits.is_empty());
        });
    }
}

use super::chrome::error_banner;
use super::controls::{
    Tone, action_button, activate, button_face, caption, dot, icon, icon_button, label,
    labeled_icon_button,
};
use super::theme::{
    BACKGROUND, CAPTION, CAPTION_LINE, DANGER, FAINT, GROUP, HEADING, HEADING_LINE, ICON_SMALL,
    INK, LINE, MONITOR, MONO, MUTED, PANEL, RADIUS, RADIUS_CARD, RAISED, SPACE_LG, SPACE_MD,
    SPACE_SM, SPACE_XL, SPACE_XS, TITLE, TITLE_LINE, WARNING,
};
use super::{SettingsModal, Shell};
use gpui::{
    AnyElement, BoxShadow, Context, Div, FontWeight, IntoElement, div, prelude::*, px, rgb, rgba,
};
use librewave_core::{Command, DefaultInput, MixerRuntimeState, ServiceState};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SettingsPane {
    Audio,
    Presets,
    Setup,
    Connection,
}

impl SettingsPane {
    const ALL: [Self; 4] = [Self::Audio, Self::Presets, Self::Setup, Self::Connection];

    const fn identity(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Audio => ("pane-audio", "speaker-high", "Audio"),
            Self::Presets => ("pane-presets", "arrow-clockwise", "Input presets"),
            Self::Setup => ("pane-setup", "wrench", "Setup"),
            Self::Connection => ("pane-connection", "plugs-connected", "Connection"),
        }
    }

    const fn summary(self) -> &'static str {
        match self {
            Self::Audio => "Start and stop the LibreWave audio engine.",
            Self::Presets => "Restore one input or assign matching installed apps.",
            Self::Setup => "Install, check, and remove LibreWave.",
            Self::Connection => "The daemon and the desktop audio services.",
        }
    }
}

impl Shell {
    pub(super) fn settings_overlay(
        &self,
        modal: &SettingsModal,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let close = icon_button(
            "close-settings",
            "x",
            "Close",
            Tone::Quiet,
            MUTED,
            true,
            cx,
            Shell::close_settings,
        )
        .track_focus(&modal.close_focus);
        let pane = match self.settings_pane {
            SettingsPane::Audio => self.audio_pane(cx),
            SettingsPane::Presets => self.presets_pane(modal, cx),
            SettingsPane::Setup => self.setup_pane(cx),
            SettingsPane::Connection => self.connection_pane(cx),
        };
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x0000_00B8))
            .p(px(SPACE_XL))
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("settings-panel")
                    .debug_selector(|| "settings-panel".to_owned())
                    .w(px(720.))
                    .h(px(520.))
                    .max_h_full()
                    .track_focus(&modal.focus)
                    .tab_group()
                    .tab_index(0)
                    .tab_stop(false)
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                        if this.confirmation.is_some() {
                            return;
                        }
                        this.close_settings(window, cx);
                        cx.stop_propagation();
                    }))
                    .rounded(px(RADIUS_CARD))
                    .overflow_hidden()
                    .bg(rgb(PANEL))
                    .shadow(vec![
                        BoxShadow::new(px(0.), px(24.), gpui::black().opacity(0.6))
                            .blur_radius(px(64.)),
                    ])
                    .flex()
                    .child(self.settings_navigation(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(pane_header(self.settings_pane, close))
                            .child(
                                div()
                                    .id("settings-pane")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .px(px(SPACE_XL))
                                    .pb(px(SPACE_XL))
                                    .flex()
                                    .flex_col()
                                    .gap(px(SPACE_XL))
                                    .when_some(self.action_error.clone(), |view, error| {
                                        view.child(error_banner(error, true, cx))
                                    })
                                    .child(pane),
                            ),
                    ),
            )
    }

    fn settings_navigation(&self, cx: &mut Context<Self>) -> Div {
        let mut navigation = div()
            .w(px(188.))
            .h_full()
            .flex_shrink_0()
            .px(px(SPACE_MD))
            .py(px(SPACE_LG))
            .bg(rgb(BACKGROUND))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .px(px(SPACE_MD))
                    .pb(px(SPACE_LG))
                    .text_size(px(HEADING))
                    .line_height(px(HEADING_LINE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Settings"),
            );
        for pane in SettingsPane::ALL {
            let (id, glyph, name) = pane.identity();
            let selected = pane == self.settings_pane;
            navigation = navigation.child(activate(
                button_face(id, Tone::Quiet)
                    .w_full()
                    .h(px(34.))
                    .px(px(SPACE_MD))
                    .justify_start()
                    .gap(px(SPACE_MD))
                    .when(selected, |view| view.bg(rgb(RAISED)).text_color(rgb(INK)))
                    .child(icon(glyph, if selected { INK } else { FAINT }, ICON_SMALL))
                    .child(name),
                true,
                cx,
                move |this, _, cx| {
                    this.settings_pane = pane;
                    cx.notify();
                },
            ));
        }
        navigation
    }

    fn audio_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled = !self.busy();
        let runtime = self.snapshot.as_ref().map(|snapshot| snapshot.mixer.runtime);
        let running = matches!(runtime, Some(MixerRuntimeState::Active));
        let (color, state, detail) = match runtime {
            Some(MixerRuntimeState::Active) => {
                (MONITOR, "Audio is running", "Closing the window keeps audio running.".to_owned())
            }
            Some(MixerRuntimeState::Inactive { reason }) => {
                (FAINT, "Audio is stopped", sentence(&reason.to_string()))
            }
            None => (
                FAINT,
                "Audio state is unavailable",
                "Connect to the daemon to check audio state.".to_owned(),
            ),
        };
        let start = labeled_icon_button(
            "session-start",
            "play",
            "Start audio",
            Tone::Primary,
            enabled,
            cx,
            Shell::start_audio,
        );
        let stop = labeled_icon_button(
            "session-stop",
            "stop",
            "Stop and restore",
            if running { Tone::Secondary } else { Tone::Quiet },
            enabled,
            cx,
            |this, _, cx| this.run_lifecycle(librewavectl::SessionAction::Stop, cx),
        );
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_XL))
            .child(section(
                "Engine",
                group().child(
                    status_row(color, state, detail)
                        .child(stop)
                        .when(!running, |view| view.child(start)),
                ),
            ))
            .child(section("Troubleshooting", group().child(self.conflict_row(cx))))
            .child(section("Configuration", group().child(self.reset_row(cx))))
            .children(self.outcome())
            .into_any_element()
    }

    fn presets_pane(&self, modal: &SettingsModal, cx: &mut Context<Self>) -> AnyElement {
        let Some(snapshot) = &self.snapshot else {
            return caption("Connect to the daemon to use input presets.").into_any_element();
        };
        let profile = &snapshot.mixer.profile;
        let ready = super::mixer::input_layout_available(snapshot.mixer.runtime);
        let enabled = ready && !self.busy() && !self.pending;
        let include_system = modal.include_system;
        let toggle = activate(
            button_face("include-system", Tone::Quiet)
                .px(px(SPACE_SM))
                .child(super::controls::switch(include_system)),
            enabled,
            cx,
            |this, _, cx| {
                if let Some(modal) = &mut this.settings_modal {
                    modal.include_system = !modal.include_system;
                    modal.last_scan = None;
                    cx.notify();
                }
            },
        )
        .role(gpui::Role::Switch)
        .aria_label("Move matching apps from System")
        .aria_toggled(include_system.into());
        let mut inputs = group();
        for (index, preset) in DefaultInput::ALL.into_iter().enumerate() {
            if index != 0 {
                inputs = inputs.child(separator());
            }
            let target = profile.preset_source(preset);
            let (action, detail, available) = match target {
                Err(error) => ("Assign apps", error.to_string(), false),
                Ok(None) if profile.available_input_id().is_err() => {
                    ("Restore", "No input slot available.".to_owned(), false)
                }
                Ok(None) => (
                    "Restore",
                    if preset == DefaultInput::Game {
                        "New input with low latency on".to_owned()
                    } else {
                        "New input with both levels at 0 dB".to_owned()
                    },
                    true,
                ),
                Ok(Some(source)) => {
                    let count =
                        profile.assignments.iter().filter(|rule| rule.source == source).count();
                    let scan = modal.last_scan.as_ref().filter(|scan| {
                        scan.preset == preset && scan.generation == profile.generation
                    });
                    ("Assign apps", assignment_summary(count, scan.map(|s| s.added)), true)
                }
            };
            let generation = profile.generation;
            let name = preset.name();
            let button = action_button(
                &format!("preset-{preset:?}"),
                action,
                Tone::Secondary,
                enabled && available,
                cx,
                move |this, _, cx| {
                    this.send(
                        Command::ApplyInputPreset {
                            expected_generation: generation,
                            preset,
                            include_system,
                        },
                        cx,
                    );
                },
            )
            .w(px(116.))
            .aria_label(format!("{action} {name}. {detail}"));
            inputs = inputs.child(row(name, detail).child(button));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_LG))
            .child(
                group().child(
                    row(
                        "Move matching apps from System",
                        "Includes apps you assigned to System yourself.".to_owned(),
                    )
                    .child(toggle),
                ),
            )
            .child(inputs)
            .child(caption(if ready {
                "Levels and other inputs stay unchanged. Run again after installing new apps."
            } else {
                "Wait for the mixer to be ready before scanning."
            }))
            .into_any_element()
    }

    fn reset_row(&self, cx: &mut Context<Self>) -> Div {
        let generation = self.snapshot.as_ref().map(|snapshot| snapshot.mixer.generation());
        let enabled = !self.busy()
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                super::mixer::input_layout_available(snapshot.mixer.runtime)
            });
        row(
            "Reset configuration",
            "Restores the default inputs, levels, and application assignments. \
             The microphone and headphone settings on the device do not change."
                .to_owned(),
        )
        .child(activate(
            button_face("reset-configuration", Tone::Secondary)
                .text_color(rgb(DANGER))
                .child("Reset…"),
            enabled,
            cx,
            move |this, window, cx| {
                if let Some(expected_generation) = generation {
                    this.ask(
                        "Reset LibreWave?",
                        "All inputs, levels, and application assignments return to their \
                         defaults. You cannot undo this.",
                        "Reset",
                        Command::ResetMixer { expected_generation },
                        window,
                        cx,
                    );
                }
            },
        ))
    }

    fn conflict_row(&self, cx: &mut Context<Self>) -> Div {
        let enabled = !self.busy();
        let chosen = self.suspend_config.as_ref().map(|path| path.display().to_string());
        row(
            "WirePlumber conflict",
            chosen.clone().unwrap_or_else(|| {
                "If start reports a conflicting file, choose it here. LibreWave backs it up \
                 and restores it when audio stops."
                    .to_owned()
            }),
        )
        .when(chosen.is_some(), |view| {
            view.child(icon_button(
                "clear-fragment",
                "x",
                "Clear the chosen file",
                Tone::Quiet,
                MUTED,
                enabled,
                cx,
                |this, _, cx| {
                    this.suspend_config = None;
                    cx.notify();
                },
            ))
        })
        .child(labeled_icon_button(
            "choose-fragment",
            "folder-open",
            "Choose file…",
            Tone::Secondary,
            enabled,
            cx,
            |this, _, cx| this.choose_fragment(cx),
        ))
    }

    fn setup_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut commands = group();
        for (index, (name, detail, command)) in [
            ("Install or repair", "Installs the daemon and the device access rule.", "setup"),
            ("Check the installation", "Reports each installed part and its state.", "doctor"),
            ("Remove", "Removes unmodified LibreWave files.", "uninstall"),
        ]
        .into_iter()
        .enumerate()
        {
            let text = format!("librewavectl {command}");
            commands = commands.when(index > 0, |view| view.child(separator())).child(
                row(name, detail.to_owned()).child(code(&text)).child(icon_button(
                    &format!("copy-{command}"),
                    "copy",
                    "Copy the command",
                    Tone::Quiet,
                    MUTED,
                    true,
                    cx,
                    move |_, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
                    },
                )),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_XL))
            .child(section(
                "Plan",
                group().child(
                    row(
                        "Setup plan",
                        "Lists the files and the access rule that setup installs. \
                         It makes no changes."
                            .to_owned(),
                    )
                    .child(action_button(
                        "setup-plan",
                        "Show plan",
                        Tone::Secondary,
                        !self.busy(),
                        cx,
                        |this, _, cx| {
                            this.run_lifecycle(librewavectl::SessionAction::SetupPlan, cx);
                        },
                    )),
                ),
            ))
            .children(self.outcome())
            .child(section("Terminal commands", commands))
            .into_any_element()
    }

    fn connection_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let service = |name: &'static str, state: Option<&ServiceState>| {
            let (color, text) = match state {
                Some(ServiceState::Available) => (MONITOR, "Available".to_owned()),
                Some(ServiceState::Unavailable { reason }) => {
                    (WARNING, sentence(&reason.to_string()))
                }
                None => (FAINT, "Unknown".to_owned()),
            };
            row(name, String::new()).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(SPACE_SM))
                    .child(dot(color))
                    .child(div().text_color(rgb(MUTED)).child(text)),
            )
        };
        let audio = self.snapshot.as_ref().map(|snapshot| &snapshot.audio);
        let (color, state) =
            if self.snapshot.is_some() { (MONITOR, "Connected") } else { (FAINT, "Not connected") };
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_XL))
            .child(section(
                "Daemon",
                group()
                    .child(status_row(color, state, "The LibreWave daemon.".to_owned()).child(
                        icon_button(
                            "refresh",
                            "arrow-clockwise",
                            "Check the connection again",
                            Tone::Quiet,
                            MUTED,
                            !self.busy(),
                            cx,
                            |this, _, cx| this.send(Command::GetStatus, cx),
                        ),
                    ))
                    .child(separator())
                    .child(
                        row("Socket", String::new())
                            .child(code(&self.socket.display().to_string())),
                    ),
            ))
            .child(section(
                "Audio services",
                group()
                    .child(service("PipeWire", audio.map(|audio| &audio.pipewire)))
                    .child(separator())
                    .child(service("WirePlumber", audio.map(|audio| &audio.wireplumber))),
            ))
            .when_some(self.connection_error.clone(), |view, error| {
                view.child(error_banner(error, false, cx))
            })
            .into_any_element()
    }

    fn outcome(&self) -> Option<Div> {
        self.lifecycle_message.clone().map(|message| {
            section(
                "Result",
                group()
                    .p(px(SPACE_LG))
                    .text_size(px(CAPTION))
                    .line_height(px(18.))
                    .text_color(rgb(MUTED))
                    .font_family(MONO)
                    .child(message),
            )
        })
    }
}

fn assignment_summary(count: usize, added: Option<usize>) -> String {
    match added {
        Some(0) => format!("No new apps · {count} assigned"),
        Some(added) => format!("{added} added · {count} assigned"),
        None if count == 1 => "1 app assigned".to_owned(),
        None => format!("{count} apps assigned"),
    }
}

fn pane_header(pane: SettingsPane, close: gpui::Stateful<Div>) -> Div {
    let (_, _, title) = pane.identity();
    div()
        .pl(px(SPACE_XL))
        .pr(px(SPACE_LG))
        .pt(px(SPACE_LG))
        .pb(px(SPACE_XL))
        .flex()
        .items_start()
        .justify_between()
        .child(
            div()
                .pt(px(SPACE_SM))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div().flex().items_center().gap(px(SPACE_MD)).child(
                        div()
                            .text_size(px(TITLE))
                            .line_height(px(TITLE_LINE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
                )
                .child(caption(pane.summary())),
        )
        .child(close)
}

fn section(name: &str, content: Div) -> Div {
    div().flex().flex_col().gap(px(SPACE_SM)).child(label(name).px(px(SPACE_XS))).child(content)
}

fn group() -> Div {
    div().w_full().rounded(px(RADIUS)).bg(rgb(GROUP)).flex().flex_col()
}

fn separator() -> Div {
    div().mx(px(SPACE_LG)).h(px(1.)).bg(rgb(LINE))
}

fn row_text(title: &str, detail: Option<String>) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(div().font_weight(FontWeight::MEDIUM).child(title.to_owned()))
        .when_some(detail, |view, detail| view.child(caption(detail)))
}

fn row(title: &str, detail: String) -> Div {
    div()
        .min_h(px(56.))
        .px(px(SPACE_LG))
        .py(px(SPACE_MD))
        .flex()
        .items_center()
        .gap(px(SPACE_SM))
        .child(row_text(title, (!detail.is_empty()).then_some(detail)))
}

fn status_row(color: u32, title: &str, detail: String) -> Div {
    div()
        .min_h(px(64.))
        .px(px(SPACE_LG))
        .py(px(SPACE_MD))
        .flex()
        .items_center()
        .gap(px(SPACE_SM))
        .child(div().w(px(20.)).flex().justify_center().child(dot(color)))
        .child(row_text(title, Some(detail)))
}

fn code(text: &str) -> Div {
    div()
        .flex_shrink_0()
        .px(px(SPACE_SM))
        .py(px(SPACE_XS))
        .rounded(px(6.))
        .bg(rgb(BACKGROUND))
        .font_family(MONO)
        .text_size(px(CAPTION))
        .line_height(px(CAPTION_LINE))
        .text_color(rgb(INK))
        .child(text.to_owned())
}

fn sentence(phrase: &str) -> String {
    let mut characters = phrase.chars();
    characters.next().map_or_else(String::new, |first| {
        let rest = characters.as_str();
        let end = if rest.ends_with('.') { "" } else { "." };
        format!("{}{rest}{end}", first.to_uppercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn presets_restore_then_rescan_the_same_input_from_the_mixer(cx: &mut gpui::TestAppContext) {
        use crate::app::tests::{click, respond_to_commands, shell_with};
        use librewave_core::{MixerGeneration, MixerSnapshot, Snapshot, SourceId};
        use librewave_ipc::Response;

        let mut shell = shell_with(Snapshot::empty());
        let mut expected = [(0, true), (1, false), (1, false)].into_iter();
        let mut profile = librewave_core::MixerProfile::default();
        let server = respond_to_commands(&mut shell, expected.len(), move |command| {
            let (generation, include_system) = expected.next().expect("request");
            assert_eq!(
                command,
                Command::ApplyInputPreset {
                    expected_generation: MixerGeneration(generation),
                    preset: DefaultInput::Game,
                    include_system,
                }
            );
            if expected.len() == 0 {
                return Err(librewave_ipc::IpcError {
                    kind: librewave_ipc::IpcErrorKind::InvalidRequest,
                    message: "Too many assignments".to_owned(),
                });
            }
            let player = librewave_core::ApplicationId::Desktop(
                librewave_core::InputName::try_new("org.test.Player").expect("app"),
            );
            profile = profile
                .with_input_preset(
                    DefaultInput::Game,
                    &[(player, DefaultInput::Game)],
                    include_system,
                )
                .expect("apply");
            Ok(Response::MixerChanged { mixer: MixerSnapshot::inactive(profile.clone()) })
        });
        let (view, cx) = cx.add_window_view(|_, _| shell);
        cx.simulate_resize(gpui::size(px(850.), px(650.)));
        click(cx, "input-presets");
        let panel = cx.debug_bounds("settings-panel").expect("panel");
        let restore = cx.debug_bounds("preset-Game").expect("restore");
        assert!(restore.bottom() < panel.bottom() && restore.right() < panel.right());
        click(cx, "preset-Game");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let profile = &view.snapshot.as_ref().expect("snapshot").mixer.profile;
            assert!(profile.source(SourceId::new(3)).expect("Game").controls.low_latency());
            let modal = view.settings_modal.as_ref().expect("presets");
            assert_eq!(modal.last_scan.as_ref().expect("restore result").added, 1);
        });
        click(cx, "include-system");
        click(cx, "preset-Game");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let profile = &view.snapshot.as_ref().expect("snapshot").mixer.profile;
            assert_eq!(profile.sources.len(), 3);
            assert_eq!(profile.generation, MixerGeneration(1));
            let modal = view.settings_modal.as_ref().expect("presets");
            assert_eq!(modal.last_scan.as_ref().expect("rescan result").added, 0);
        });
        click(cx, "preset-Game");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.action_error.is_some());
            assert!(view.settings_modal.as_ref().expect("presets").last_scan.is_none());
        });
        cx.simulate_keystrokes("escape");
        assert!(cx.debug_bounds("settings-panel").is_none());
        assert!(cx.debug_bounds("input-strip-3").is_some());
        server.join().expect("server");
    }

    #[test]
    fn status_phrases_become_sentences_without_changing_their_words() {
        assert_eq!(sentence("not running"), "Not running.");
        assert_eq!(sentence("PipeWire must be available."), "PipeWire must be available.");
        assert_eq!(sentence(""), "");
    }
}

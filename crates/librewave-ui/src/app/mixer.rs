use super::Shell;
use super::controls::{
    Tone, activate, button_face, caption, card, icon, icon_button, icon_tile, identified, label,
    tabular, tip,
};
use super::gesture::{
    LevelControl, LevelDescription, LevelDrag, LevelStep, Thumb, accessible_level, level_gesture,
};
use super::panels::Panel;
use super::scrollbar;
use super::theme::{
    CAPTION, DANGER, FAINT, FOCUS, HEADING, HEADING_LINE, ICON_SMALL, INK, LABEL_LINE, LINE,
    MONITOR, MUTED, PANEL, RADIUS, RADIUS_CARD, RAISED, SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XL,
    SPACE_XS, STREAM, alpha,
};
use gpui::{Bounds, Context, Div, FontWeight, Stateful, div, prelude::*, px, relative, rgb, rgba};
use librewave_core::{
    Command, FaderGain, MixRoute, MixTarget, MixerGeneration, MixerSourceSnapshot, Snapshot,
    SourceId, SourceRole,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FaderEdit {
    pub(super) source: SourceId,
    pub(super) target: MixTarget,
    pub(super) fader: FaderGain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MixerEdit {
    Input(FaderEdit),
    Output { target: MixTarget, fader: FaderGain },
    Hardware { session: super::hardware::DeviceSession, control: librewave_core::Wave3Control },
}
impl From<FaderEdit> for MixerEdit {
    fn from(edit: FaderEdit) -> Self {
        Self::Input(edit)
    }
}
impl MixerEdit {
    pub(super) fn command(self, snapshot: &Snapshot) -> Option<Command> {
        match self {
            Self::Input(edit) => edit.command(snapshot),
            Self::Output { target, fader } => {
                let route = snapshot.mixer.profile.outputs.route(target);
                (route.fader() != fader).then_some(Command::SetMixerOutput {
                    expected_generation: snapshot.mixer.generation(),
                    target,
                    route: MixRoute::new(route.enabled(), fader),
                })
            }
            Self::Hardware { session, control } => {
                super::hardware::level_command(snapshot, session, control)
            }
        }
    }
    fn input(self) -> Option<FaderEdit> {
        match self {
            Self::Input(edit) => Some(edit),
            Self::Output { .. } | Self::Hardware { .. } => None,
        }
    }
}

impl FaderEdit {
    fn from_key(source: SourceId, target: MixTarget, shown: FaderGain, key: &str) -> Option<Self> {
        let fader = if key == "enter" { FaderGain::UNITY } else { keyboard_fader(shown, key)? };
        Some(Self { source, target, fader })
    }

    pub(super) fn command(self, snapshot: &Snapshot) -> Option<Command> {
        let controls = snapshot.mixer.profile.source(self.source)?.controls;
        let route = controls.route(self.target);
        if self.fader == route.fader() {
            return None;
        }
        Some(Command::SetMixerRoute {
            expected_generation: snapshot.mixer.generation(),
            source: self.source,
            target: self.target,
            route: MixRoute::new(route.enabled(), self.fader),
        })
    }
}

#[derive(Clone)]
pub(super) struct ChannelDrag {
    source: SourceId,
    name: gpui::SharedString,
}

fn channel_move(snapshot: &Snapshot, source: SourceId, target: usize) -> Option<Command> {
    let sources = &snapshot.mixer.profile.sources;
    let current = sources.iter().position(|s| s.controls.source() == source)?;
    let target = target.min(sources.len().checked_sub(1)?);
    (target != current).then_some(Command::MoveMixerInput {
        expected_generation: snapshot.mixer.generation(),
        source,
        position: u16::try_from(target).ok()?,
    })
}

struct ChannelGhost {
    name: gpui::SharedString,
}

impl gpui::Render for ChannelGhost {
    fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(SPACE_MD))
            .h(px(36.))
            .rounded(px(RADIUS))
            .bg(rgb(RAISED))
            .opacity(0.9)
            .flex()
            .items_center()
            .gap(px(SPACE_SM))
            .font_family("Geist")
            .text_size(px(14.))
            .text_color(rgb(INK))
            .child(icon("dots-six", MUTED, ICON_SMALL))
            .child(self.name.clone())
    }
}

const STRIP_WIDTH: f32 = 212.;
const LANE_WIDTH: f32 = 52.;
const SCALE_WIDTH: f32 = 28.;
const FADER_WIDTH: f32 = 44.;
const CAP: f32 = 16.;
const FADER_MIN: f32 = 80.;
const LANE_FOOT: f32 = SPACE_MD + 24. + SPACE_MD + 32.;
const STRIP_TOP: f32 = SPACE_SM + 12. + SPACE_MD;
const INPUTS_MIN: f32 = 360.;
const INPUTS_COMPACT: f32 = 440.;
const OUTPUTS_HEIGHT: f32 = 16. + SPACE_MD + 2. * 60. + SPACE_SM;
pub(super) const MIXER_MIN_HEIGHT: f32 = INPUTS_MIN + SPACE_XL + OUTPUTS_HEIGHT;
const SCALE: [i16; 5] = [12, 0, -20, -40, -60];

pub(super) fn input_glyph(source: &MixerSourceSnapshot) -> &'static str {
    const NAMED: [(&[&str], &str); 8] = [
        (&["music", "song", "spotify"], "music-notes"),
        (&["browser", "web", "firefox", "chrome"], "globe-simple"),
        (&["chat", "voice", "discord", "call", "talk"], "chats-circle"),
        (&["game", "steam"], "game-controller"),
        (&["video", "movie", "film", "youtube", "twitch"], "film-strip"),
        (&["sfx", "effect", "sound", "alert", "notification"], "bell-simple"),
        (&["stream", "broadcast", "obs"], "broadcast"),
        (&["podcast", "radio"], "radio"),
    ];
    const SPARE: [&str; 4] = ["waveform", "sparkle", "megaphone-simple", "user-sound"];
    match source.role {
        SourceRole::Microphone => return "mic",
        SourceRole::System => return "system",
        SourceRole::Software => {}
    }
    let name = source.name.to_lowercase();
    NAMED.iter().find(|(words, _)| words.iter().any(|word| name.contains(word))).map_or_else(
        || SPARE[usize::from(source.controls.source().get()) % SPARE.len()],
        |(_, glyph)| glyph,
    )
}

pub(super) fn mixer_min_width() -> f32 {
    2. * STRIP_WIDTH + SPACE_MD
}

const fn mix_identity(target: MixTarget) -> (u32, &'static str, &'static str) {
    match target {
        MixTarget::Monitor => (MONITOR, "headphones", "Monitor"),
        MixTarget::Stream => (STREAM, "stream", "Stream"),
    }
}

impl Shell {
    pub(super) fn mixer_section(
        &self,
        snapshot: &Snapshot,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let scroll = self.input_scroll.clone();
        let mut strips = div()
            .id("input-strips")
            .size_full()
            .flex()
            .gap(px(SPACE_MD))
            .overflow_x_scroll()
            .track_scroll(&self.input_scroll)
            .on_scroll(cx.listener(move |this, _, _, cx| {
                if scroll.max_offset().x > px(0.) {
                    this.note_scroll();
                    cx.stop_propagation();
                }
            }));
        for (position, source) in snapshot.mixer.profile.sources.iter().enumerate() {
            strips = strips.child(self.channel_strip(source, position, cx));
        }
        let strips = strips.child(self.add_input(snapshot, cx));
        div()
            .id("mixer")
            .debug_selector(|| "mixer".to_owned())
            .w_full()
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(SPACE_XL))
            .child(
                div()
                    .when(compact, |view| view.h(px(INPUTS_COMPACT)))
                    .when(!compact, |view| view.flex_1().min_h(px(INPUTS_MIN)))
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_MD))
                    .child(self.inputs_header(cx))
                    .child(
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .relative()
                            .child(strips)
                            .child(
                                scrollbar::input_fades(
                                    self.input_scroll.clone(),
                                    self.stage_glow(),
                                    std::rc::Rc::clone(&self.glow_area),
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .child(
                                scrollbar::input_scrollbar(
                                    self.input_scroll.clone(),
                                    self.scrollbar_grab,
                                    cx.weak_entity(),
                                )
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom(px(-(SPACE_XL + 12.) / 2.))
                                .h(px(12.)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_MD))
                    .child(label("Outputs"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(SPACE_SM))
                            .child(self.output_row(MixTarget::Monitor, snapshot, cx))
                            .child(self.output_row(MixTarget::Stream, snapshot, cx)),
                    ),
            )
    }

    fn channel_strip(
        &self,
        source: &MixerSourceSnapshot,
        position: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = source.controls.source();
        card()
            .debug_selector(move || format!("input-strip-{id}"))
            .drag_over::<ChannelDrag>(|style, _, _, _| style.bg(rgb(RAISED)))
            .on_drop(cx.listener(move |this, drag: &ChannelDrag, _, cx| {
                this.move_channel(drag.source, position, cx);
            }))
            .child(self.drag_handle(source, position, cx))
            .w(px(STRIP_WIDTH))
            .flex_shrink_0()
            .relative()
            .p(px(SPACE_LG))
            .pt(px(STRIP_TOP))
            .flex()
            .flex_col()
            .gap(px(SPACE_LG))
            .child(self.source_heading(source, cx))
            .when_some(self.channel.as_ref().filter(|menu| menu.source == id), |view, menu| {
                view.child(
                    div()
                        .absolute()
                        .top(px(STRIP_TOP + 40. + SPACE_SM))
                        .left(px(SPACE_SM))
                        .child(Panel::PickerAnchor(menu.source).view(cx)),
                )
            })
            .child(super::meters::bar(
                &format!("input-{id}"),
                self.meters.as_ref().and_then(|frame| {
                    frame.sources.iter().find(|meter| meter.source == id).map(|meter| meter.levels)
                }),
                INK,
                self.meter_error.as_deref(),
            ))
            .child(Panel::Faders(id).view(cx))
    }

    pub(super) fn channel_faders(
        &self,
        source: &MixerSourceSnapshot,
        generation: MixerGeneration,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(SPACE_MD))
            .child(self.mix_header(source, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .justify_center()
                    .gap(px(SPACE_XS))
                    .child(self.lane(source, MixTarget::Monitor, generation, cx))
                    .child(scale())
                    .child(self.lane(source, MixTarget::Stream, generation, cx)),
            )
    }

    fn source_heading(&self, source: &MixerSourceSnapshot, cx: &mut Context<Self>) -> Div {
        let microphone = source.role == SourceRole::Microphone;
        let id = source.controls.source();
        div()
            .flex()
            .items_center()
            .gap(px(SPACE_SM))
            .child(icon_tile(input_glyph(source), INK, 36.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(HEADING))
                            .line_height(px(HEADING_LINE))
                            .font_weight(FontWeight::MEDIUM)
                            .child(source.name.clone()),
                    )
                    .child(
                        caption(if microphone {
                            "Wave:3"
                        } else if source.controls.low_latency() {
                            "Low latency"
                        } else if source.role == SourceRole::System {
                            "Desktop audio"
                        } else {
                            "Application audio"
                        })
                        .truncate(),
                    ),
            )
            .when(!microphone, |view| {
                view.child(
                    icon_button(
                        &format!("edit-input-{id}"),
                        "pencil-simple",
                        "Edit input",
                        Tone::Quiet,
                        FAINT,
                        !self.busy(),
                        cx,
                        move |this, window, cx| {
                            this.open_channel(id, window, cx);
                            this.poll_applications(cx);
                            cx.notify();
                        },
                    )
                    .size(px(28.)),
                )
            })
    }

    fn drag_handle(
        &self,
        source: &MixerSourceSnapshot,
        position: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = source.controls.source();
        let enabled = !self.busy() && self.settings_modal.is_none();
        let drag = ChannelDrag { source: id, name: source.name.as_str().to_owned().into() };
        let handle = identified(&format!("drag-channel-{}", id.get()))
            .absolute()
            .top(px(SPACE_SM))
            .left(px(STRIP_WIDTH / 2. - 24.))
            .w(px(48.))
            .h(px(12.))
            .rounded(px(4.))
            .border_1()
            .border_color(rgba(0))
            .flex()
            .items_center()
            .justify_center()
            .focusable()
            .tab_index(0)
            .tab_stop(enabled)
            .focus_visible(|style| style.border_color(rgb(FOCUS)))
            .child(icon("dots-six", FAINT, ICON_SMALL))
            .tooltip(tip("Drag to move this channel"));
        if !enabled {
            return handle;
        }
        handle
            .cursor_grab()
            .hover(|style| style.bg(rgb(RAISED)))
            .on_drag(drag, |drag, _, _, cx| cx.new(|_| ChannelGhost { name: drag.name.clone() }))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                let target = match event.keystroke.key.as_str() {
                    "left" => position.checked_sub(1),
                    "right" => Some(position + 1),
                    _ => return,
                };
                cx.stop_propagation();
                if let Some(target) = target {
                    this.move_channel(id, target, cx);
                }
            }))
    }

    pub(super) fn move_channel(&mut self, source: SourceId, target: usize, cx: &mut Context<Self>) {
        if let Some(command) =
            self.snapshot.as_ref().and_then(|snapshot| channel_move(snapshot, source, target))
        {
            self.send(command, cx);
        }
    }

    fn mix_header(&self, source: &MixerSourceSnapshot, cx: &mut Context<Self>) -> Div {
        let id = source.controls.source();
        let name = |target| {
            let (color, glyph, _) = mix_identity(target);
            let route = source.controls.route(target);
            let color = if route.enabled() { color } else { FAINT };
            identified(&format!("mix-{}-{target}", id.get()))
                .w(px(LANE_WIDTH))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child(icon(glyph, color, ICON_SMALL))
                .tooltip(tip(match target {
                    MixTarget::Monitor => "Monitor mix",
                    MixTarget::Stream => "Stream mix",
                }))
        };
        let editing = matches!(
            self.level_gesture.map(|drag| drag.control),
            Some(LevelControl::Fader(source, _)) if source == id
        ) || self
            .shown_edits()
            .any(|edit| edit.input().is_some_and(|input| input.source == id));
        let linked = self.linked_faders.contains(&id);
        let link = icon_button(
            &format!("linked-faders-{id}"),
            if linked { "plugs-connected" } else { "plugs" },
            if editing {
                "Finish adjusting this input before changing its link"
            } else if linked {
                "Unlink Monitor and Stream levels"
            } else {
                "Link Monitor and Stream levels"
            },
            Tone::Quiet,
            if linked { INK } else { FAINT },
            !editing && !self.busy() && self.settings_modal.is_none(),
            cx,
            move |this, _, cx| {
                if !this.linked_faders.remove(&id) {
                    this.linked_faders.insert(id);
                }
                cx.notify();
            },
        );
        div()
            .h(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(SPACE_XS))
            .child(name(MixTarget::Monitor))
            .child(div().w(px(SCALE_WIDTH)).flex().justify_center().child(link.size(px(28.))))
            .child(name(MixTarget::Stream))
    }

    fn lane(
        &self,
        source: &MixerSourceSnapshot,
        target: MixTarget,
        generation: MixerGeneration,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = source.controls.source();
        let route = source.controls.route(target);
        let (color, _, mix) = mix_identity(target);
        let key = format!("fader-{}-{target}", id.get());
        let label = format!("{} {mix} level", source.name);
        let shown = self
            .shown_level(LevelControl::Fader(id, target))
            .and_then(MixerEdit::input)
            .map_or(route.fader(), |edit| edit.fader);
        let open = self.settings_modal.is_none();
        let muted = !route.enabled();
        let toggle = route_toggle_command(id, target, route, generation);
        div()
            .w(px(LANE_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(SPACE_MD))
            .child(fader_track(
                &key,
                label,
                id,
                target,
                shown,
                if muted { FAINT } else { color },
                open && !self.busy(),
                self.level_gesture,
                cx,
            ))
            .child(activate(
                button_face(&format!("{key}-reset"), Tone::Quiet)
                    .h(px(24.))
                    .w_full()
                    .px_0()
                    .text_size(px(CAPTION))
                    .font_features(tabular())
                    .text_color(rgb(if muted { FAINT } else { INK }))
                    .child(level_text(shown))
                    .tooltip(tip("Reset to 0 dB")),
                open,
                cx,
                move |this, _, cx| {
                    this.send_fader(FaderEdit { source: id, target, fader: FaderGain::UNITY }, cx);
                },
            ))
            .child(
                icon_button(
                    &format!("{key}-toggle"),
                    if muted { "speaker-slash" } else { "speaker-high" },
                    match (target, muted) {
                        (MixTarget::Monitor, false) => "Mute in the Monitor mix",
                        (MixTarget::Monitor, true) => "Unmute in the Monitor mix",
                        (MixTarget::Stream, false) => "Mute in the Stream mix",
                        (MixTarget::Stream, true) => "Unmute in the Stream mix",
                    },
                    Tone::Secondary,
                    if muted { DANGER } else { MUTED },
                    open && !self.busy(),
                    cx,
                    move |this, _, cx| this.send(toggle, cx),
                )
                .w(px(48.))
                .when(muted, |view| view.bg(rgba(alpha(DANGER, 0x24)))),
            )
    }
}

impl Shell {
    fn inputs_header(&self, cx: &mut Context<Self>) -> Div {
        let presets = super::controls::labeled_icon_button(
            "input-presets",
            "arrow-clockwise",
            "Presets",
            Tone::Quiet,
            self.settings_modal.is_none(),
            cx,
            |this, window, cx| {
                this.settings_pane = super::SettingsPane::Presets;
                this.open_settings(window, cx);
            },
        )
        .h(px(28.))
        .px(px(SPACE_SM))
        .text_size(px(CAPTION))
        .aria_label("Open input presets")
        .tooltip(tip("Restore an input or find matching apps"));
        div()
            .h(px(LABEL_LINE))
            .flex()
            .items_center()
            .justify_between()
            .child(label("Inputs"))
            .child(presets)
    }

    fn add_input(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Stateful<Div> {
        let free = snapshot.mixer.profile.available_input_id().ok();
        let enabled = free.is_some()
            && !self.busy()
            && self.settings_modal.is_none()
            && input_layout_available(snapshot.mixer.runtime);
        let generation = snapshot.mixer.generation();
        let name =
            free.and_then(|id| librewave_core::InputName::try_new(&format!("Input {id}")).ok());
        activate(
            identified("add-input")
                .w(px(STRIP_WIDTH))
                .flex_shrink_0()
                .rounded(px(RADIUS_CARD))
                .border_1()
                .border_color(rgb(LINE))
                .bg(rgba(alpha(PANEL, 0x8C)))
                .when(enabled, |view| {
                    view.hover(|style| style.bg(rgb(PANEL)).border_color(rgb(FAINT)))
                })
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(SPACE_MD))
                .child(icon_tile("plus", MUTED, 40.))
                .child(div().text_color(rgb(FAINT)).child("Add input"))
                .tooltip(tip(if free.is_none() {
                    "All 12 input slots are in use"
                } else if !enabled {
                    "Wait for mixer readiness before adding an input"
                } else {
                    "Add a software input"
                })),
            enabled,
            cx,
            move |this, _, cx| {
                if let Some(name) = name {
                    this.send(Command::AddMixerInput { expected_generation: generation, name }, cx);
                }
            },
        )
    }
}

impl Shell {
    fn output_row(&self, target: MixTarget, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let (color, glyph, name) = mix_identity(target);
        let (output, destination) = match target {
            MixTarget::Monitor => (1, "Wave:3 headphones"),
            MixTarget::Stream => (2, "Source for applications"),
        };
        let key = name.to_lowercase();
        let route = snapshot.mixer.profile.outputs.route(target);
        let shown = self
            .shown_edits()
            .find_map(|edit| match edit {
                MixerEdit::Output { target: current, fader } if current == target => Some(fader),
                _ => None,
            })
            .unwrap_or(route.fader());
        let generation = snapshot.mixer.generation();
        let controls_open = self.settings_modal.is_none();
        let mutable = controls_open && !self.busy();
        let identity = div()
            .w(px(140.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(SPACE_SM))
                    .child(icon(glyph, color, ICON_SMALL))
                    .child(div().font_weight(FontWeight::MEDIUM).child(format!("{name} mix"))),
            )
            .child(identified(&format!("output-{key}-destination")).child(caption(destination)));
        let meter = div().flex_1().min_w(px(32.)).max_w(px(120.)).child(super::meters::bar(
            &format!("output-{key}"),
            self.meters.as_ref().map(|frame| frame.outputs[output]),
            color,
            self.meter_error.as_deref(),
        ));
        let controls = div()
            .flex_1()
            .min_w(px(200.))
            .flex()
            .items_center()
            .gap(px(SPACE_SM))
            .child(output_track(
                &format!("output-{key}-level"),
                target,
                shown,
                color,
                mutable,
                self.level_gesture,
                cx,
            ))
            .child(icon_button(
                &format!("output-{key}-mute"),
                if route.enabled() { "speaker-high" } else { "speaker-slash" },
                match (target, route.enabled()) {
                    (MixTarget::Monitor, true) => "Mute Monitor mix",
                    (MixTarget::Monitor, false) => "Unmute Monitor mix",
                    (MixTarget::Stream, true) => "Mute Stream mix",
                    (MixTarget::Stream, false) => "Unmute Stream mix",
                },
                Tone::Quiet,
                if route.enabled() { color } else { DANGER },
                mutable,
                cx,
                move |this, _, cx| {
                    this.send(
                        Command::SetMixerOutput {
                            expected_generation: generation,
                            target,
                            route: MixRoute::new(!route.enabled(), route.fader()),
                        },
                        cx,
                    );
                },
            ))
            .child(activate(
                button_face(&format!("output-{key}-reset"), Tone::Quiet)
                    .w(px(72.))
                    .px(px(SPACE_XS))
                    .justify_end()
                    .font_features(tabular())
                    .child(level_text(shown))
                    .tooltip(tip("Reset software output to 0 dB")),
                mutable,
                cx,
                move |this, _, cx| {
                    this.send_fader(MixerEdit::Output { target, fader: FaderGain::UNITY }, cx);
                },
            ));
        card()
            .w_full()
            .p(px(SPACE_MD))
            .flex()
            .items_center()
            .gap(px(SPACE_SM))
            .child(identity)
            .child(meter)
            .child(controls)
    }
}

fn level_text(shown: FaderGain) -> String {
    format!("{:.1} dB", shown.decibels()).replace('-', "−")
}

fn output_track(
    key: &str,
    target: MixTarget,
    shown: FaderGain,
    color: u32,
    enabled: bool,
    gesture: Option<LevelDrag>,
    cx: &mut Context<Shell>,
) -> Stateful<Div> {
    let control = LevelControl::Output(target);
    let at = move |position: gpui::Point<gpui::Pixels>, area: Bounds<gpui::Pixels>| {
        output_at_pixel(f32::from(position.x), f32::from(area.left()), f32::from(area.size.width))
            .map(|fader| MixerEdit::Output { target, fader })
    };
    let step = move |current: Option<MixerEdit>, notches: i32| {
        let base = match current {
            Some(MixerEdit::Output { fader, .. }) => fader,
            _ => shown,
        };
        Some(MixerEdit::Output { target, fader: wheel_fader(base, notches) })
    };
    let step: std::rc::Rc<LevelStep> = std::rc::Rc::new(step);
    let position = fader_fraction(shown);
    let mut track = identified(key)
        .flex_1()
        .min_w(px(80.))
        .h(px(32.))
        .relative()
        .rounded(px(RADIUS))
        .focusable()
        .when(enabled, |view| view.hover(|style| style.bg(rgb(RAISED))))
        .when(gesture.is_some_and(|drag| drag.control == control), |view| view.bg(rgb(RAISED)))
        .focus_visible(|style| style.bg(rgb(RAISED)))
        .tab_stop(enabled)
        .tab_index(0)
        .child(
            div()
                .absolute()
                .left(px(CAP / 2.))
                .right(px(CAP / 2.))
                .top(px(14.))
                .h(px(4.))
                .rounded_full()
                .bg(rgb(LINE))
                .child(div().h_full().w(relative(position)).rounded_full().bg(rgb(color))),
        )
        .child(
            div().absolute().left_0().right(px(CAP)).top(px(8.)).h(px(CAP)).child(
                div()
                    .absolute()
                    .left(relative(position))
                    .w(px(CAP))
                    .h(px(CAP))
                    .rounded_full()
                    .bg(rgb(color)),
            ),
        )
        .child(
            level_gesture(
                control,
                enabled,
                gesture,
                Thumb { position, extent: px(CAP) },
                cx.weak_entity(),
                at,
                std::rc::Rc::clone(&step),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
    let (_, _, mix) = mix_identity(target);
    track = accessible_level(
        track,
        control,
        fader_description(format!("{mix} mix level"), shown, gpui::Orientation::Horizontal),
        enabled,
        &step,
        &cx.weak_entity(),
    );
    if enabled {
        track = track.on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
            if let Some(fader) = keyboard_fader(shown, &event.keystroke.key) {
                cx.stop_propagation();
                this.send_fader(MixerEdit::Output { target, fader }, cx);
            }
        }));
    }
    track
}
fn fader_description(
    label: String,
    shown: FaderGain,
    orientation: gpui::Orientation,
) -> LevelDescription {
    let decibels = |fader: FaderGain| f64::from(fader.half_decibel_steps()) / 2.;
    LevelDescription {
        label: label.into(),
        decibels: decibels(shown),
        minimum: decibels(FaderGain::MIN),
        maximum: decibels(FaderGain::MAX),
        orientation,
    }
}

fn wheel_fader(base: FaderGain, notches: i32) -> FaderGain {
    let steps =
        i32::from(base.half_decibel_steps()).saturating_add(notches.saturating_mul(2)).clamp(
            i32::from(FaderGain::MIN.half_decibel_steps()),
            i32::from(FaderGain::MAX.half_decibel_steps()),
        );
    i16::try_from(steps)
        .ok()
        .and_then(|steps| FaderGain::from_half_decibel_steps(steps).ok())
        .unwrap_or(base)
}

fn output_at_pixel(x: f32, left: f32, width: f32) -> Option<FaderGain> {
    if !x.is_finite() || !left.is_finite() || !width.is_finite() || width <= CAP {
        return None;
    }
    fader_from_fraction((x - left - CAP / 2.) / (width - CAP))
}

fn scale() -> Div {
    let mut marks = div().size_full().relative();
    for level in SCALE {
        let fraction = FaderGain::from_decibels(f32::from(level)).map_or(0., fader_fraction);
        marks = marks.child(
            div()
                .absolute()
                .top(relative(1. - fraction))
                .mt(px(-7.))
                .left_0()
                .w(px(SCALE_WIDTH))
                .whitespace_nowrap()
                .text_center()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(rgb(FAINT))
                .child(level.to_string().replace('-', "−")),
        );
    }
    div()
        .w(px(SCALE_WIDTH))
        .flex_shrink_0()
        .h_full()
        .flex()
        .flex_col()
        .child(div().w_full().flex_1().min_h(px(FADER_MIN)).py(px(CAP / 2.)).child(marks))
        .child(div().h(px(LANE_FOOT)).flex_shrink_0())
}

#[allow(clippy::too_many_arguments)]
fn fader_track(
    key: &str,
    label: String,
    source: SourceId,
    target: MixTarget,
    shown: FaderGain,
    color: u32,
    enabled: bool,
    gesture: Option<LevelDrag>,
    cx: &mut Context<Shell>,
) -> Stateful<Div> {
    let control = LevelControl::Fader(source, target);
    let at = move |position: gpui::Point<gpui::Pixels>, area: Bounds<gpui::Pixels>| {
        fader_at_pixel(f32::from(position.y), f32::from(area.top()), f32::from(area.size.height))
            .map(|fader| MixerEdit::Input(FaderEdit { source, target, fader }))
    };
    let step = move |current: Option<MixerEdit>, notches: i32| {
        let base = match current {
            Some(MixerEdit::Input(edit)) => edit.fader,
            _ => shown,
        };
        Some(MixerEdit::Input(FaderEdit { source, target, fader: wheel_fader(base, notches) }))
    };
    let step: std::rc::Rc<LevelStep> = std::rc::Rc::new(step);
    let mut track = identified(key)
        .w(px(FADER_WIDTH))
        .flex_1()
        .min_h(px(FADER_MIN))
        .py(px(CAP / 2.))
        .rounded(px(RADIUS))
        .relative()
        .flex()
        .justify_center()
        .focusable()
        .tab_index(0)
        .tab_stop(enabled)
        .when(enabled, |view| view.hover(|style| style.bg(rgb(RAISED))))
        .when(gesture.is_some_and(|drag| drag.control == control), |view| view.bg(rgb(RAISED)))
        .focus_visible(|style| style.bg(rgb(RAISED)))
        .child(fader_rail(fader_fraction(shown), color))
        .child(
            level_gesture(
                control,
                enabled,
                gesture,
                Thumb { position: 1. - fader_fraction(shown), extent: px(CAP) },
                cx.weak_entity(),
                at,
                std::rc::Rc::clone(&step),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
    track = accessible_level(
        track,
        control,
        fader_description(label, shown, gpui::Orientation::Vertical),
        enabled,
        &step,
        &cx.weak_entity(),
    );
    if enabled {
        track = track.on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
            if let Some(edit) = FaderEdit::from_key(source, target, shown, &event.keystroke.key) {
                cx.stop_propagation();
                this.send_fader(edit, cx);
            }
        }));
    }
    track
}

fn fader_rail(position: f32, color: u32) -> Div {
    div()
        .relative()
        .w_full()
        .h_full()
        .child(
            div()
                .absolute()
                .left(px(FADER_WIDTH / 2. - 2.))
                .w(px(4.))
                .h_full()
                .rounded_full()
                .bg(rgb(LINE)),
        )
        .child(
            div()
                .absolute()
                .left(px(FADER_WIDTH / 2. - 2.))
                .bottom_0()
                .w(px(4.))
                .h(relative(position))
                .rounded_full()
                .bg(rgb(color)),
        )
        .child(
            div()
                .absolute()
                .top(relative(1. - fader_fraction(FaderGain::UNITY)))
                .left(px(FADER_WIDTH / 2. - 8.))
                .w(px(16.))
                .h(px(1.))
                .bg(rgb(FAINT)),
        )
        .child(
            div()
                .absolute()
                .top(relative(1. - position))
                .mt(px(-CAP / 2.))
                .left(px(4.))
                .w(px(FADER_WIDTH - 8.))
                .h(px(CAP))
                .rounded(px(5.))
                .bg(rgb(INK))
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(14.)).h(px(2.)).rounded_full().bg(rgb(PANEL))),
        )
}

fn fader_at_pixel(y: f32, top: f32, height: f32) -> Option<FaderGain> {
    if !y.is_finite() || !top.is_finite() || !height.is_finite() || height <= CAP {
        return None;
    }
    fader_from_fraction(1. - (y - top - CAP / 2.) / (height - CAP))
}

#[allow(clippy::cast_possible_truncation)]
fn fader_from_fraction(fraction: f32) -> Option<FaderGain> {
    if !fraction.is_finite() {
        return None;
    }
    let minimum = FaderGain::MIN.half_decibel_steps();
    let span = FaderGain::MAX.half_decibel_steps() - minimum;
    let steps = (fraction.clamp(0., 1.) * f32::from(span)).round() as i16 + minimum;
    FaderGain::from_half_decibel_steps(steps).ok()
}

fn fader_fraction(fader: FaderGain) -> f32 {
    f32::from(fader.half_decibel_steps() - FaderGain::MIN.half_decibel_steps())
        / f32::from(FaderGain::MAX.half_decibel_steps() - FaderGain::MIN.half_decibel_steps())
}

fn keyboard_fader(shown: FaderGain, key: &str) -> Option<FaderGain> {
    match key {
        "home" => Some(FaderGain::MIN),
        "end" => Some(FaderGain::MAX),
        "left" | "down" => FaderGain::from_half_decibel_steps(shown.half_decibel_steps() - 1).ok(),
        "right" | "up" => FaderGain::from_half_decibel_steps(shown.half_decibel_steps() + 1).ok(),
        _ => None,
    }
}

fn route_toggle_command(
    source: SourceId,
    target: MixTarget,
    route: MixRoute,
    expected_generation: MixerGeneration,
) -> Command {
    Command::SetMixerRoute {
        expected_generation,
        source,
        target,
        route: MixRoute::new(!route.enabled(), route.fader()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librewave_core::SYSTEM_SOURCE_ID;

    fn muted_route(target: MixTarget, gain: FaderGain) -> Snapshot {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer.profile = snapshot
            .mixer
            .profile
            .with_route(SYSTEM_SOURCE_ID, target, MixRoute::new(false, gain))
            .expect("mute");
        snapshot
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
        let snapshot = muted_route(MixTarget::Stream, route.fader());
        let up = FaderEdit::from_key(source, MixTarget::Stream, route.fader(), "up").expect("step");
        assert_eq!(
            up.command(&snapshot),
            Some(Command::SetMixerRoute {
                expected_generation: MixerGeneration(1),
                source,
                target: MixTarget::Stream,
                route: MixRoute::new(false, FaderGain::from_decibels(-3.).expect("next level")),
            })
        );
        assert!(FaderEdit::from_key(source, MixTarget::Stream, FaderGain::MAX, "up").is_none());
    }

    #[test]
    fn fader_positions_round_trip_every_step_and_preserve_muted_route_identity() {
        let source = SYSTEM_SOURCE_ID;
        for target in [MixTarget::Monitor, MixTarget::Stream] {
            let snapshot = muted_route(target, FaderGain::MIN);
            let command = |fraction| {
                let fader = fader_from_fraction(fraction)?;
                FaderEdit { source, target, fader }.command(&snapshot)
            };
            let expected = |fader| {
                Some(Command::SetMixerRoute {
                    expected_generation: MixerGeneration(1),
                    source,
                    target,
                    route: MixRoute::new(false, fader),
                })
            };
            assert_eq!(command(fader_fraction(FaderGain::MIN)), None);
            for steps in -119..=24 {
                let fader = FaderGain::from_half_decibel_steps(steps).expect("valid step");
                assert_eq!(command(fader_fraction(fader)), expected(fader));
            }
            for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                assert!(fader_from_fraction(invalid).is_none());
            }
            assert_eq!(command(2.), expected(FaderGain::MAX));
            assert_eq!(command(-1.), None);
        }
    }

    #[test]
    fn keyboard_fader_changes_use_checked_levels_without_enabling_muted_audio() {
        let source = SYSTEM_SOURCE_ID;
        let target = MixTarget::Stream;
        let snapshot = muted_route(target, FaderGain::MIN);
        let command =
            |key| FaderEdit::from_key(source, target, FaderGain::MIN, key)?.command(&snapshot);
        for (key, steps) in [("up", -119), ("right", -119), ("end", 24), ("enter", 0)] {
            assert_eq!(
                command(key),
                Some(Command::SetMixerRoute {
                    expected_generation: MixerGeneration(1),
                    source,
                    target,
                    route: MixRoute::new(
                        false,
                        FaderGain::from_half_decibel_steps(steps).expect("checked level")
                    ),
                })
            );
        }
        for key in ["down", "left", "home", "unknown"] {
            assert!(command(key).is_none());
        }
    }

    #[test]
    fn horizontal_output_pointer_positions_round_trip_every_step_and_reject_invalid_bounds() {
        let left = 24.0;
        let width = 160.0;
        for step in -120..=24 {
            let fader = FaderGain::from_half_decibel_steps(step).expect("step");
            let x = left + CAP / 2.0 + fader_fraction(fader) * (width - CAP);
            assert_eq!(output_at_pixel(x, left, width), Some(fader));
        }
        assert_eq!(output_at_pixel(-100.0, left, width), Some(FaderGain::MIN));
        assert_eq!(output_at_pixel(1000.0, left, width), Some(FaderGain::MAX));
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(output_at_pixel(invalid, left, width).is_none());
        }
        assert!(output_at_pixel(24.0, left, CAP).is_none());
    }

    #[test]
    fn pointer_geometry_covers_every_step_and_clamps_drag_beyond_the_track() {
        for step in -120..=24 {
            let fader = FaderGain::from_half_decibel_steps(step).expect("step");
            let y = 100. + CAP / 2. + (1. - fader_fraction(fader)) * (260. - CAP);
            assert_eq!(fader_at_pixel(y, 100., 260.), Some(fader));
        }
        assert_eq!(fader_at_pixel(-100., 100., 260.), Some(FaderGain::MAX));
        assert_eq!(fader_at_pixel(1000., 100., 260.), Some(FaderGain::MIN));
        for (y, top, height) in [
            (f32::NAN, 0., 260.),
            (1., f32::INFINITY, 260.),
            (1., 0., f32::NAN),
            (1., 0., CAP),
            (1., 0., -1.),
        ] {
            assert!(fader_at_pixel(y, top, height).is_none());
        }
    }

    #[test]
    fn inputs_show_their_role_or_named_kind_and_unnamed_inputs_differ() {
        let profile = librewave_core::MixerProfile::first_run(&[]);
        let glyphs: Vec<_> = profile.sources.iter().map(input_glyph).collect();
        assert_eq!(
            glyphs,
            ["mic", "system", "music-notes", "globe-simple", "chats-circle", "game-controller"]
        );
        let mut generic = profile.clone();
        for name in ["Input A", "Input B"] {
            generic = generic
                .with_input(librewave_core::InputName::try_new(name).expect("name"))
                .expect("add");
        }
        let count = generic.sources.len();
        assert_ne!(
            input_glyph(&generic.sources[count - 1]),
            input_glyph(&generic.sources[count - 2])
        );
    }

    #[test]
    fn dropping_a_channel_moves_it_once_and_ignores_its_own_place() {
        let snapshot = Snapshot::empty();
        let sources = &snapshot.mixer.profile.sources;
        let first = sources[0].controls.source();
        let last = sources.last().expect("built-in channels").controls.source();
        assert_eq!(
            channel_move(&snapshot, first, 1),
            Some(Command::MoveMixerInput {
                expected_generation: snapshot.mixer.generation(),
                source: first,
                position: 1,
            })
        );
        assert!(channel_move(&snapshot, first, 0).is_none());
        assert!(channel_move(&snapshot, last, 99).is_none());
        assert!(channel_move(&snapshot, SourceId::new(999), 0).is_none());
    }

    #[test]
    fn inputs_keep_room_for_a_usable_fader_and_the_scale_names_real_levels() {
        let chrome = LABEL_LINE
            + SPACE_MD
            + STRIP_TOP
            + SPACE_LG
            + 40.
            + 2. * SPACE_LG
            + 9.
            + 28.
            + SPACE_MD;
        assert!(chrome + FADER_MIN + LANE_FOOT <= INPUTS_MIN);
        for level in SCALE {
            assert!(FaderGain::from_decibels(f32::from(level)).is_ok());
        }
        assert!(mixer_min_width() > 2. * STRIP_WIDTH);
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn both_strips_fit_with_usable_faders_at_minimum_widths(cx: &mut gpui::TestAppContext) {
        use crate::app::stage::{INSET, STAGE_WIDTH};
        let (_, cx) = cx.add_window_view(|_, _| crate::app::tests::shell_with(Snapshot::empty()));
        for width in [850., STAGE_WIDTH + mixer_min_width() + 2. * INSET] {
            cx.simulate_resize(gpui::size(px(width), px(650.)));
            let mixer = cx.debug_bounds("mixer").expect("mixer");
            let left = cx.debug_bounds("input-strip-1").expect("microphone");
            let right = cx.debug_bounds("input-strip-2").expect("system");
            assert!(left.left() >= mixer.left() && right.right() <= mixer.right());
            assert!(right.left() - left.right() >= px(SPACE_MD));
            for (strip, monitor, stream, mute) in [
                (left, "fader-1-monitor", "fader-1-stream", "fader-1-stream-toggle"),
                (right, "fader-2-monitor", "fader-2-stream", "fader-2-stream-toggle"),
            ] {
                assert_eq!(strip.size.width, px(STRIP_WIDTH));
                let monitor = cx.debug_bounds(monitor).expect("monitor");
                let stream = cx.debug_bounds(stream).expect("stream");
                let mute = cx.debug_bounds(mute).expect("mute");
                assert!(monitor.right() < stream.left());
                for fader in [monitor, stream] {
                    assert_eq!(fader.size.width, px(FADER_WIDTH));
                    assert!(fader.size.height >= px(FADER_MIN));
                    assert!(fader.left() >= strip.left() && fader.right() <= strip.right());
                    assert!(fader.top() >= strip.top() && fader.bottom() < mute.top());
                }
                assert!(mute.bottom() <= strip.bottom());
            }
        }
    }
}

pub(super) fn input_layout_available(runtime: librewave_core::MixerRuntimeState) -> bool {
    matches!(
        runtime,
        librewave_core::MixerRuntimeState::Active
            | librewave_core::MixerRuntimeState::Inactive {
                reason: librewave_core::MixerInactiveReason::AudioHostEngineNotConnected
            }
    )
}

#[cfg(test)]
mod input_layout_tests {
    use super::*;
    use librewave_core::{MixerInactiveReason, MixerRuntimeState};
    #[test]
    fn live_edits_are_available_only_when_ready_or_cleanly_stopped() {
        assert!(input_layout_available(MixerRuntimeState::Active));
        assert!(input_layout_available(MixerRuntimeState::Inactive {
            reason: MixerInactiveReason::AudioHostEngineNotConnected
        }));
        for reason in [MixerInactiveReason::Starting, MixerInactiveReason::CleanupPending] {
            assert!(!input_layout_available(MixerRuntimeState::Inactive { reason }));
        }
    }
}

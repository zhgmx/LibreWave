use super::{
    Shell,
    controls::{Tone, activate, button_face, caption, icon, icon_button, identified, label, tip},
    text_field::{Submitted, TextField},
    theme::{
        BODY, BODY_LINE, CAPTION, CAPTION_LINE, DANGER, FAINT, FOCUS, GROUP, HEADING, HEADING_LINE,
        ICON_SMALL, INK, LINE, MONITOR, MUTED, RADIUS, RADIUS_CARD, RAISED, SPACE_LG, SPACE_MD,
        SPACE_SM, SPACE_XS, WARNING,
    },
};
use gpui::{
    Anchor, AnyElement, BoxShadow, Context, Div, Entity, FocusHandle, FontWeight, Stateful,
    UniformListScrollHandle, Window, anchored, deferred, div, prelude::*, px, rgb,
};
use librewave_core::{
    ApplicationId, ApplicationMovement, ApplicationRoute, ApplicationSnapshot, Command, InputName,
    Snapshot, SourceId, SourceRole,
};
use librewave_ipc::Response;
use librewave_platform_linux::desktop_entries::{self, InstalledApplication};
use librewave_platform_linux::ipc::{Client, ClientError};
use std::rc::Rc;
use std::time::{Duration, Instant};

const MENU_WIDTH: f32 = 380.;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Installed {
    #[default]
    NotRead,
    Reading,
    Ready(Vec<InstalledApplication>),
}

impl Installed {
    #[cfg(all(test, feature = "gpui-tests"))]
    pub(super) fn players(count: usize) -> Self {
        Self::Ready(
            (0..count)
                .map(|i| InstalledApplication {
                    id: format!("org.example.Player{i}"),
                    name: format!("Music player {i}"),
                    executable: None,
                    icon: None,
                    categories: Vec::new(),
                })
                .collect(),
        )
    }

    fn list(&self) -> &[InstalledApplication] {
        match self {
            Self::Ready(applications) => applications,
            Self::NotRead | Self::Reading => &[],
        }
    }

    fn find(
        &self,
        application: ApplicationId,
        accepts: impl Fn(&str) -> bool,
    ) -> Option<&InstalledApplication> {
        let list = self.list();
        match application {
            ApplicationId::Desktop(id) => list
                .iter()
                .find(|app| app.id == id.as_str())
                .or_else(|| list.iter().find(|app| app.id.eq_ignore_ascii_case(id.as_str())))
                .filter(|app| accepts(&app.name)),
            ApplicationId::Executable(name) => list
                .iter()
                .find(|app| app.executable.as_deref() == Some(name.as_str()) && accepts(&app.name)),
        }
    }
}

const ROW_HEIGHT: f32 = 48.;
const LIST_HEIGHT: f32 = ROW_HEIGHT * 6.;
const NOTE_HEIGHT: f32 = CAPTION_LINE + SPACE_MD;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RuleKind {
    Desktop,
    Executable,
}

impl RuleKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Desktop => "App ID",
            Self::Executable => "Executable",
        }
    }

    const fn glyph(self) -> &'static str {
        match self {
            Self::Desktop => "app-window",
            Self::Executable => "terminal-window",
        }
    }
}

fn kind_of(application: ApplicationId) -> (RuleKind, InputName) {
    match application {
        ApplicationId::Desktop(name) => (RuleKind::Desktop, name),
        ApplicationId::Executable(name) => (RuleKind::Executable, name),
    }
}

fn rule_detail(
    application: ApplicationId,
    streams: Option<usize>,
    elsewhere: Option<&str>,
) -> String {
    let (kind, id) = kind_of(application);
    let mut detail = format!("{} · {}", kind.label(), id.as_str());
    if let Some(count) = streams {
        detail.push_str(" · ");
        detail.push_str(&count.to_string());
        detail.push_str(if count == 1 { " stream" } else { " streams" });
    }
    if let Some(place) = elsewhere {
        detail.push_str(" · ");
        detail.push_str(place);
    }
    detail
}

enum AppRow {
    Heading(&'static str),
    Choice(Choice),
    Note(&'static str),
}

impl AppRow {
    fn enabled_choice(&self) -> Option<&Choice> {
        match self {
            Self::Choice(choice) if choice.enabled => Some(choice),
            _ => None,
        }
    }

    fn section(
        rows: &mut Vec<Self>,
        heading: &'static str,
        choices: impl IntoIterator<Item = Choice>,
    ) {
        let mut choices = choices.into_iter().peekable();
        if choices.peek().is_some() {
            rows.push(Self::Heading(heading));
            rows.extend(choices.map(Self::Choice));
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ChoiceId {
    application: ApplicationId,
    assigned_here: bool,
}

enum Listing {
    Assigned { name: String, detail: String },
    Active { name: String, detail: String, blocked: bool },
    Installed { elsewhere: Option<String> },
}

struct Choice {
    index: usize,
    application: ApplicationId,
    listing: Listing,
    enabled: bool,
}

impl Choice {
    fn identity(&self) -> ChoiceId {
        ChoiceId {
            application: self.application,
            assigned_here: matches!(self.listing, Listing::Assigned { .. }),
        }
    }
}

pub(super) struct ChannelMenu {
    pub(super) source: SourceId,
    pub(super) focus: FocusHandle,
    search: Entity<TextField>,
    name: Option<Entity<TextField>>,
    restore: Option<FocusHandle>,
    scroll: UniformListScrollHandle,
    selected: Option<ChoiceId>,
    result_focus: FocusHandle,
    results: FocusHandle,
    _focus_lost: gpui::Subscription,
}

#[derive(IntoElement)]
struct PickerShortcuts {
    search: Entity<TextField>,
    name: Option<Entity<TextField>>,
    results: FocusHandle,
    result_focus: FocusHandle,
    can_browse: bool,
}

impl gpui::RenderOnce for PickerShortcuts {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let search = self.search.read(cx);
        let hint = if search.focus.is_focused(window) {
            match (self.can_browse, search.value().trim().is_empty()) {
                (true, true) => "↓  Browse applications     Esc  Close",
                (true, false) => "↓  Browse results     Enter  Save typed rule     Esc  Close",
                (false, true) => "Esc  Close",
                (false, false) => "Enter  Save typed rule     Esc  Close",
            }
        } else if self.name.is_some_and(|field| field.read(cx).focus.is_focused(window)) {
            "Enter  Rename input     Esc  Close"
        } else if self.results.is_focused(window) {
            if self.can_browse {
                "↑  Search     ↓  Select result     Esc  Close"
            } else {
                "↑  Search     Esc  Close"
            }
        } else if self.result_focus.is_focused(window) || self.results.contains_focused(window, cx)
        {
            "↑ ↓  Navigate     Enter  Activate     Esc  Close"
        } else {
            "Enter  Activate     Esc  Close"
        };
        caption(hint).id("picker-shortcuts").role(gpui::Role::Label).aria_label(hint)
    }
}

impl ChannelMenu {
    pub(super) fn wrap_tab(&self, reverse: bool, window: &mut Window, cx: &mut Context<Shell>) {
        if reverse {
            self.results.focus(window, cx);
            window.focus_prev(cx);
        } else {
            self.focus.focus(window, cx);
            window.focus_next(cx);
        }
    }

    fn navigate(
        &mut self,
        rows: &[AppRow],
        from: Option<ChoiceId>,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let search = self.search.read(cx).focus.clone();
        if (from.is_none() && !search.is_focused(window) && !self.results.is_focused(window))
            || event.keystroke.modifiers != gpui::Modifiers::none()
        {
            return;
        }
        let down = match event.keystroke.key.as_str() {
            "down" => true,
            "up" => false,
            _ => return,
        };
        cx.stop_propagation();
        let mut choices = rows.iter().enumerate().filter_map(|(index, row)| {
            row.enabled_choice().map(|choice| (index, choice.identity()))
        });
        let current = from.and_then(|id| choices.clone().find(|(_, key)| *key == id));
        let next = if down {
            choices.find(|(i, _)| current.is_none_or(|(at, _)| *i > at))
        } else {
            choices.rev().find(|(i, _)| current.is_some_and(|(at, _)| *i < at))
        };
        if let Some((index, key)) = next {
            self.selected = Some(key);
            self.scroll.scroll_to_item(index, gpui::ScrollStrategy::Nearest);
            self.result_focus.focus(window, cx);
        } else if !down {
            self.selected = None;
            self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
            search.focus(window, cx);
        }
        cx.notify();
    }
}

impl Shell {
    pub(super) fn close_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.channel.take() {
            if let Some(restore) = menu.restore {
                restore.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn open_channel(
        &mut self,
        source: SourceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.snapshot.as_ref().and_then(|s| s.mixer.profile.source(source))
        else {
            return;
        };
        let name = (input.role == SourceRole::Software).then(|| {
            let field = cx.new(|cx| TextField::new(input.name.as_str(), cx));
            cx.subscribe(&field, |this, _, _: &Submitted, cx| this.save_channel_text(false, cx))
                .detach();
            field
        });
        let search =
            cx.new(|cx| TextField::new("", cx).with_placeholder("Search apps or enter an ID"));
        let mut last_query = String::new();
        cx.observe(&search, move |this, field, cx| {
            let query = field.read(cx).value().trim();
            if query != last_query
                && let Some(menu) = &mut this.channel
            {
                query.clone_into(&mut last_query);
                menu.selected = None;
                menu.scroll.scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&search, |this, _, _: &Submitted, cx| this.save_channel_text(true, cx))
            .detach();
        let restore = window.focused(cx);
        search.read(cx).focus.clone().focus(window, cx);
        self.picked_rule = None;
        self.channel = Some(ChannelMenu {
            source,
            focus: cx.focus_handle(),
            search,
            name,
            restore,
            scroll: UniformListScrollHandle::new(),
            selected: None,
            result_focus: cx.focus_handle().tab_stop(true),
            results: cx.focus_handle().tab_index(isize::MAX),
            _focus_lost: cx.on_focus_lost(window, |this, window, cx| {
                if let Some(menu) = &mut this.channel {
                    menu.selected = None;
                    menu.results.focus(window, cx);
                    cx.defer_in(window, |_, window, _| window.refresh());
                }
            }),
        });
        self.load_installed_applications(cx);
    }

    fn load_installed_applications(&mut self, cx: &mut Context<Self>) {
        if self.installed_applications != Installed::NotRead {
            return;
        }
        self.installed_applications = Installed::Reading;
        cx.spawn(async move |this, cx| {
            let applications = cx
                .background_executor()
                .spawn(async move { desktop_entries::installed_applications() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.installed_applications = Installed::Ready(applications);
                cx.notify();
            });
        })
        .detach();
    }

    fn save_channel_text(&mut self, assignment: bool, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else { return };
        let Some(menu) = &self.channel else { return };
        let source = menu.source;
        let field = if assignment { Some(&menu.search) } else { menu.name.as_ref() };
        let Some(field) = field else { return };
        let name = match InputName::try_new(field.read(cx).value().trim()) {
            Ok(name) => name,
            Err(error) => {
                self.action_error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let expected_generation = snapshot.mixer.generation();
        let command = if assignment {
            Command::SetApplicationAssignment {
                expected_generation,
                application: match self.rule_kind(name.as_str()) {
                    RuleKind::Desktop => ApplicationId::Desktop(name),
                    RuleKind::Executable => ApplicationId::Executable(name),
                },
                source: Some(source),
            }
        } else {
            Command::RenameMixerInput { expected_generation, source, name }
        };
        self.send(command, cx);
    }

    pub(super) fn rule_kind(&self, text: &str) -> RuleKind {
        let text = text.trim();
        if let Some((picked, kind)) = &self.picked_rule
            && picked == text
        {
            return *kind;
        }
        let installed = self.installed_applications.list();
        if installed.iter().any(|app| app.id == text) {
            return RuleKind::Desktop;
        }
        if installed.iter().any(|app| app.executable.as_deref() == Some(text)) {
            return RuleKind::Executable;
        }
        if let Some(ApplicationSnapshot::Ready { applications, .. }) = &self.applications
            && let Some(app) = applications.iter().find(|app| kind_of(app.id).1.as_str() == text)
        {
            return kind_of(app.id).0;
        }
        if text.contains('.') { RuleKind::Desktop } else { RuleKind::Executable }
    }

    fn choose_application_file(&self, cx: &mut Context<Self>) {
        let Some(search) = self.channel.as_ref().map(|menu| menu.search.entity_id()) else {
            return;
        };
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose an application or its desktop entry".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = selection.await;
            let _ = this.update(cx, |this, cx| {
                let Some(menu) =
                    this.channel.as_ref().filter(|menu| menu.search.entity_id() == search)
                else {
                    return;
                };
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            let (kind, text) = match desktop_entries::desktop_id(path) {
                                Some(id) => (RuleKind::Desktop, id),
                                None => (
                                    RuleKind::Executable,
                                    path.file_name()
                                        .map_or_default(|name| name.to_string_lossy().into_owned()),
                                ),
                            };
                            menu.search.update(cx, |field, cx| field.set_value(&text, cx));
                            this.picked_rule = Some((text, kind));
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => this.action_error = Some(error.to_string()),
                    Err(error) => this.action_error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn poll_applications(&mut self, cx: &mut Context<Self>) {
        if self.channel.is_none() || self.window_visibility == gpui::WindowVisibility::Hidden {
            return;
        }
        if !self.audio_active()
            || self.applications_received.is_some_and(|t| t.elapsed() > Duration::from_millis(1500))
        {
            if self.applications.take().is_some() {
                cx.notify();
            }
            self.applications_received = None;
        }
        if self.pending || !self.audio_active() || self.application_request_epoch.is_some() {
            return;
        }
        let epoch = self.request_epoch;
        self.application_request_epoch = Some(epoch);
        let socket = self.socket.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Client::new(socket).request(Command::GetApplications) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.apply_application_result(epoch, result) && this.channel.is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn apply_application_result(
        &mut self,
        epoch: u64,
        result: Result<Response, ClientError>,
    ) -> bool {
        self.application_request_epoch = None;
        if epoch != self.request_epoch || !self.audio_active() {
            return false;
        }
        let (next, error) = match result {
            Ok(Response::Applications { applications }) => (Some(applications), None),
            Ok(_) => {
                (None, Some("The daemon returned an unexpected application response.".to_owned()))
            }
            Err(error) => (None, Some(error.to_string())),
        };
        let changed = self.applications != next || self.application_error != error;
        self.applications = next;
        self.application_error = error;
        self.applications_received = self.applications.as_ref().map(|_| Instant::now());
        changed
    }
}

impl Shell {
    pub(super) fn channel_menu(
        &self,
        snapshot: &Snapshot,
        channel: &ChannelMenu,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let source = channel.source;
        let rows = Rc::new(self.application_rows(snapshot, channel, cx));
        let can_browse = rows.iter().any(|row| row.enabled_choice().is_some());
        let keyboard_rows = rows.clone();
        let menu = div()
            .id("channel-menu")
            .track_focus(&channel.focus)
            .capture_key_down(cx.listener(move |this, event, window, cx| {
                if let Some(menu) = &mut this.channel {
                    menu.navigate(&keyboard_rows, None, event, window, cx);
                }
            }))
            .tab_group()
            .tab_stop(false)
            .debug_selector(|| "channel-menu".to_owned())
            .occlude()
            .w(px(MENU_WIDTH))
            .rounded(px(RADIUS_CARD))
            .bg(rgb(GROUP))
            .shadow(vec![
                BoxShadow::new(px(0.), px(16.), gpui::black().opacity(0.55)).blur_radius(px(48.)),
            ])
            .flex()
            .flex_col()
            .child(self.menu_heading(snapshot, channel, cx))
            .child(div().h(px(1.)).bg(rgb(LINE)))
            .child(self.custom_entry(channel, cx))
            .child(Self::application_list(rows, snapshot.mixer.generation(), channel, cx))
            .child(div().h(px(NOTE_HEIGHT)).flex().items_center().child(
                self.routing_note(channel.source).unwrap_or_else(|| {
                    div().px(px(SPACE_LG)).child(PickerShortcuts {
                        search: channel.search.clone(),
                        name: channel.name.clone(),
                        results: channel.results.clone(),
                        result_focus: channel.result_focus.clone(),
                        can_browse,
                    })
                }),
            ))
            .children(self.channel_footer(snapshot, source, cx));
        deferred(
            anchored().anchor(Anchor::TopLeft).snap_to_window_with_margin(px(SPACE_MD)).child(menu),
        )
        .with_priority(1)
        .into_any_element()
    }

    fn menu_heading(
        &self,
        snapshot: &Snapshot,
        channel: &ChannelMenu,
        cx: &mut Context<Self>,
    ) -> Div {
        let input = snapshot.mixer.profile.source(channel.source);
        let title = match &channel.name {
            Some(field) => div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(SPACE_XS))
                .child(field.clone())
                .child(icon_button(
                    "rename-channel",
                    "check",
                    "Save the channel name",
                    Tone::Secondary,
                    INK,
                    !self.busy(),
                    cx,
                    |this, _, cx| this.save_channel_text(false, cx),
                )),
            None => div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(HEADING))
                .line_height(px(HEADING_LINE))
                .font_weight(FontWeight::SEMIBOLD)
                .child(input.map_or_else(String::new, |input| input.name.as_str().to_owned())),
        };
        div()
            .p(px(SPACE_MD))
            .pl(px(SPACE_LG))
            .flex()
            .items_center()
            .gap(px(SPACE_SM))
            .child(title)
            .child(icon_button(
                "close-channel",
                "x",
                "Close",
                Tone::Quiet,
                MUTED,
                true,
                cx,
                Shell::close_channel,
            ))
    }

    fn application_rows(
        &self,
        snapshot: &Snapshot,
        channel: &ChannelMenu,
        cx: &mut Context<Self>,
    ) -> Vec<AppRow> {
        let source = channel.source;
        let query = channel.search.read(cx).value().trim().to_lowercase();
        let matches = |name: &str, detail: &str| {
            query.is_empty()
                || name.to_lowercase().contains(&query)
                || detail.to_lowercase().contains(&query)
        };
        let rules = &snapshot.mixer.profile.assignments;
        let channel_name = |id: SourceId| {
            snapshot.mixer.profile.source(id).map_or("System", |s| s.name.as_str()).to_owned()
        };
        let assigned_elsewhere = |application: ApplicationId| {
            rules
                .iter()
                .find(|rule| rule.application == application && rule.source != source)
                .map(|rule| format!("In {}", channel_name(rule.source)))
        };
        let mut rows = Vec::with_capacity(self.installed_applications.list().len() + 3);
        let here = rules.iter().filter(|rule| rule.source == source).enumerate().filter_map(
            |(index, rule)| {
                let (_, id) = kind_of(rule.application);
                let detail = rule_detail(rule.application, None, None);
                let installed = self
                    .installed_applications
                    .find(rule.application, |name| matches(name, &detail));
                let name = installed.map_or_else(|| id.as_str().to_owned(), |app| app.name.clone());
                matches(&name, &detail).then(|| Choice {
                    index,
                    application: rule.application,
                    listing: Listing::Assigned { name, detail },
                    enabled: !self.busy(),
                })
            },
        );
        AppRow::section(&mut rows, "Assigned here", here);

        let active = self.active_choices(snapshot, source, &matches, &assigned_elsewhere);
        AppRow::section(&mut rows, "Active", active);

        let mut listed: std::collections::HashSet<_> = rules
            .iter()
            .filter(|rule| rule.source == source)
            .map(|rule| rule.application)
            .collect();
        if let Some(ApplicationSnapshot::Ready { applications, .. }) = &self.applications {
            listed.extend(applications.iter().map(|app| app.id));
        }
        let installed = self
            .installed_applications
            .list()
            .iter()
            .enumerate()
            .flat_map(|(index, app)| {
                let desktop = InputName::try_new(&app.id).ok().map(ApplicationId::Desktop);
                let binary = app
                    .executable
                    .as_deref()
                    .and_then(|name| InputName::try_new(name).ok())
                    .map(ApplicationId::Executable);
                desktop.into_iter().chain(binary).map(move |id| (index, app, id))
            })
            .filter_map(|(index, app, application)| {
                if !matches(&app.name, kind_of(application).1.as_str())
                    || !listed.insert(application)
                {
                    return None;
                }
                Some(Choice {
                    index,
                    application,
                    listing: Listing::Installed { elsewhere: assigned_elsewhere(application) },
                    enabled: !self.busy(),
                })
            });
        AppRow::section(&mut rows, "All applications", installed);
        if self.installed_applications == Installed::Reading {
            rows.push(AppRow::Note("Reading installed applications…"));
        } else if rows.is_empty() {
            rows.push(AppRow::Note("No applications match."));
        }

        rows
    }

    fn application_list(
        rows: Rc<Vec<AppRow>>,
        generation: librewave_core::MixerGeneration,
        channel: &ChannelMenu,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let source = channel.source;
        let selected = channel.selected;
        let focus = channel.result_focus.clone();
        gpui::uniform_list(
            "application-list",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                rows[range]
                    .iter()
                    .map(|row| {
                        let content = match row {
                            AppRow::Heading(name) => {
                                label(name).px(px(SPACE_SM)).into_any_element()
                            }
                            AppRow::Note(text) => note(text).into_any_element(),
                            AppRow::Choice(choice) => {
                                let row = this.application_row(choice, source, generation, cx);
                                let id = choice.identity();
                                let keyboard_rows = rows.clone();
                                row.on_key_down(cx.listener(move |this, event, window, cx| {
                                    if let Some(menu) = &mut this.channel {
                                        menu.navigate(&keyboard_rows, Some(id), event, window, cx);
                                    }
                                }))
                                .when(choice.enabled && selected == Some(id), |row| {
                                    row.track_focus(&focus).focus(|style| {
                                        style.bg(rgb(RAISED)).border_color(rgb(FOCUS))
                                    })
                                })
                                .into_any_element()
                            }
                        };
                        div().w_full().h(px(ROW_HEIGHT)).flex().items_center().child(content)
                    })
                    .collect()
            }),
        )
        .track_scroll(&channel.scroll)
        .track_focus(&channel.results)
        .w_full()
        .h(px(LIST_HEIGHT))
        .flex_shrink_0()
        .px(px(SPACE_SM))
    }

    fn active_choices(
        &self,
        snapshot: &Snapshot,
        source: SourceId,
        matches: &dyn Fn(&str, &str) -> bool,
        assigned_elsewhere: &dyn Fn(ApplicationId) -> Option<String>,
    ) -> Vec<Choice> {
        let rules = &snapshot.mixer.profile.assignments;
        match &self.applications {
            Some(ApplicationSnapshot::Ready { applications, movement, route, .. }) => {
                let busy = matches!(
                    route,
                    Some(ApplicationRoute::Pending { .. } | ApplicationRoute::Restoring { .. })
                );
                let fresh = self
                    .applications_received
                    .is_some_and(|t| t.elapsed() <= Duration::from_millis(1500));
                let movable = *movement == ApplicationMovement::Allowed && !busy && fresh;
                applications
                    .iter()
                    .enumerate()
                    .filter(|(_, app)| {
                        !rules.iter().any(|r| r.application == app.id && r.source == source)
                    })
                    .filter_map(|(index, app)| {
                        let detail = rule_detail(
                            app.id,
                            Some(app.streams),
                            assigned_elsewhere(app.id).as_deref(),
                        );
                        let name = app.name.as_str().to_owned();
                        let visible = matches(&name, &detail)
                            || self
                                .installed_applications
                                .find(app.id, |alias| matches(alias, &detail))
                                .is_some();
                        visible.then(|| Choice {
                            index,
                            application: app.id,
                            listing: Listing::Active { name, detail, blocked: app.move_blocked },
                            enabled: !self.busy() && movable && !app.move_blocked,
                        })
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    fn application_row(
        &self,
        choice: &Choice,
        source: SourceId,
        generation: librewave_core::MixerGeneration,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let ChoiceId { application, assigned_here: assigned } = choice.identity();
        let (kind, id) = kind_of(application);
        let installed_detail;
        let (section, name, detail, hint) = match &choice.listing {
            Listing::Assigned { name, detail } => {
                ("assigned", name, detail, "Forget this assignment")
            }
            Listing::Active { name, detail, blocked } => (
                "active",
                name,
                detail,
                if *blocked {
                    "This application does not allow its audio to move"
                } else {
                    "Assign to this channel"
                },
            ),
            Listing::Installed { elsewhere } => {
                let app = &self.installed_applications.list()[choice.index];
                installed_detail = rule_detail(application, None, elsewhere.as_deref());
                let (section, hint) = match kind {
                    RuleKind::Desktop => ("installed", "Assign streams reporting this app ID"),
                    RuleKind::Executable => {
                        ("executable", "Assign all streams reporting this executable name")
                    }
                };
                (section, &app.name, &installed_detail, hint)
            }
        };
        let entry = match choice.listing {
            Listing::Installed { .. } => Some(&self.installed_applications.list()[choice.index]),
            Listing::Assigned { .. } => {
                self.installed_applications.find(application, |entry| entry == name)
            }
            Listing::Active { .. } => self.installed_applications.find(application, |_| true),
        };
        let index = choice.index;
        let row = div()
            .id(format!("app-{section}-{kind:?}-{}", id.as_str()))
            .debug_selector(move || format!("app-{section}-{index}"))
            .aria_label(format!("{hint}. {detail}. {name}"))
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(SPACE_SM))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(gpui::rgba(0))
            .flex()
            .items_center()
            .gap(px(SPACE_MD))
            .when(choice.enabled, |row| {
                row.hover(|style| style.bg(rgb(super::theme::RAISED_HOVER)))
            })
            .child(application_icon(entry.and_then(|app| app.icon.clone()), kind, assigned))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(BODY))
                            .line_height(px(BODY_LINE))
                            .child(name.clone()),
                    )
                    .child(caption(detail.clone()).text_color(rgb(FAINT)).truncate()),
            )
            .child(if assigned {
                icon("x", MUTED, ICON_SMALL)
            } else {
                icon("plus", FAINT, ICON_SMALL)
            })
            .tooltip(tip(format!("{hint}\n{name}\n{detail}")));
        activate(row, choice.enabled, cx, move |this, _, cx| {
            this.send(
                Command::SetApplicationAssignment {
                    expected_generation: generation,
                    application,
                    source: (!assigned).then_some(source),
                },
                cx,
            );
        })
    }

    fn custom_entry(&self, menu: &ChannelMenu, cx: &mut Context<Self>) -> Div {
        let text = menu.search.read(cx).value().trim().to_owned();
        let kind = self.rule_kind(&text);
        let row = div().p(px(SPACE_MD)).flex().items_center().gap(px(SPACE_XS)).child(
            identified("rule-kind")
                .size(px(32.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(icon(kind.glyph(), if text.is_empty() { FAINT } else { MUTED }, ICON_SMALL))
                .tooltip(tip(match kind {
                    RuleKind::Desktop => "Typed text is saved as an app ID",
                    RuleKind::Executable => "Typed text is saved as an executable name",
                })),
        );
        row.child(div().flex_1().min_w_0().child(menu.search.clone()))
            .child(icon_button(
                "choose-application",
                "folder-open",
                "Choose an application or desktop entry",
                Tone::Quiet,
                MUTED,
                !self.busy(),
                cx,
                |this, _, cx| this.choose_application_file(cx),
            ))
            .child(icon_button(
                "save-rule",
                "plus",
                "Add this rule to the channel",
                Tone::Secondary,
                INK,
                !self.busy() && !text.is_empty(),
                cx,
                |this, _, cx| this.save_channel_text(true, cx),
            ))
    }

    fn channel_footer(
        &self,
        snapshot: &Snapshot,
        source: SourceId,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let input = snapshot.mixer.profile.source(source)?;
        if input.role == SourceRole::Microphone {
            return None;
        }
        let generation = snapshot.mixer.generation();
        let on = input.controls.low_latency();
        let switch = div()
            .w(px(30.))
            .h(px(18.))
            .p(px(3.))
            .rounded_full()
            .bg(rgb(if on { MONITOR } else { FAINT }))
            .flex()
            .items_center()
            .when(on, gpui::Styled::justify_end)
            .child(div().size(px(12.)).rounded_full().bg(rgb(GROUP)));
        let toggle = activate(
            button_face("low-latency", Tone::Quiet)
                .px(px(SPACE_SM))
                .child(switch)
                .child("Low latency"),
            !self.busy(),
            cx,
            move |this, _, cx| {
                this.send(Command::SetMixerLowLatency {
                    expected_generation: generation,
                    source,
                    enabled: !on,
                }, cx);
            },
        )
        .role(gpui::Role::Switch)
        .aria_label(format!("Low latency for {} in Wave:3 headphones", input.name))
        .aria_toggled(on.into())
        .tooltip(tip("Hear this input sooner in Wave:3 headphones. Pause it briefly to apply. Stream timing stays the same."));
        let footer = div()
            .border_t_1()
            .border_color(rgb(LINE))
            .p(px(SPACE_SM))
            .flex()
            .items_center()
            .justify_between()
            .child(toggle);
        if input.role != SourceRole::Software {
            return Some(footer);
        }
        let name = input.name.clone();
        let enabled = !self.busy() && super::mixer::input_layout_available(snapshot.mixer.runtime);
        let button = activate(
            button_face("remove-input", Tone::Quiet)
                .px(px(SPACE_SM))
                .text_color(rgb(DANGER))
                .child(icon("trash", DANGER, ICON_SMALL))
                .child("Remove input"),
            enabled,
            cx,
            move |this, window, cx| {
                this.close_channel(window, cx);
                this.ask(
                    format!("Remove {name}?"),
                    "Its levels are deleted. Applications assigned to it move to System.",
                    "Remove",
                    Command::RemoveMixerInput { expected_generation: generation, source },
                    window,
                    cx,
                );
            },
        );
        Some(footer.child(if enabled {
            button
        } else {
            button.tooltip(tip("Wait for the mixer to be ready before removing an input"))
        }))
    }

    fn routing_note(&self, channel: SourceId) -> Option<Div> {
        let text = match &self.applications {
            Some(ApplicationSnapshot::Ready { movement, route, unidentified_streams, .. }) => {
                if *movement != ApplicationMovement::Allowed {
                    Some((WARNING, "WirePlumber does not allow streams to move.".to_owned()))
                } else if let Some(route) = route.as_ref().filter(|route| {
                    !matches!(route, ApplicationRoute::Verified { source, .. } if *source != channel)
                }) {
                    Some(match route {
                        ApplicationRoute::Pending { .. } => {
                            (MUTED, "Moving the application audio…".to_owned())
                        }
                        ApplicationRoute::Verified { .. } => {
                            (MONITOR, "The application audio is on this channel.".to_owned())
                        }
                        ApplicationRoute::Restoring { .. } => {
                            (MUTED, "Restoring the previous audio targets…".to_owned())
                        }
                        ApplicationRoute::Failed { reason, .. } => (WARNING, reason.clone()),
                    })
                } else if *unidentified_streams > 0 {
                    Some((
                        FAINT,
                        if *unidentified_streams == 1 {
                            "1 playing stream does not name its application.".to_owned()
                        } else {
                            format!(
                                "{unidentified_streams} playing streams do not name their \
                                 application."
                            )
                        },
                    ))
                } else {
                    None
                }
            }
            _ if !self.audio_active() => {
                Some((FAINT, "Start audio to see playing applications.".to_owned()))
            }
            _ => self.application_error.clone().map(|error| (WARNING, error)),
        };
        text.map(|(color, text)| {
            div()
                .debug_selector(|| "routing-note".to_owned())
                .px(px(SPACE_LG))
                .truncate()
                .text_size(px(CAPTION))
                .line_height(px(CAPTION_LINE))
                .text_color(rgb(color))
                .child(text)
        })
    }
}

fn application_icon(path: Option<std::path::PathBuf>, kind: RuleKind, assigned: bool) -> Div {
    let tile = div().size(px(28.)).flex_shrink_0().flex().items_center().justify_center();
    match path {
        Some(path) => tile.child(gpui::img(path).size(px(24.))),
        None => tile.rounded(px(6.)).bg(rgb(RAISED)).child(icon(
            kind.glyph(),
            if assigned { MONITOR } else { MUTED },
            ICON_SMALL,
        )),
    }
}

fn note(text: &str) -> Div {
    div()
        .px(px(SPACE_SM))
        .py(px(SPACE_SM))
        .text_size(px(CAPTION))
        .line_height(px(CAPTION_LINE))
        .text_color(rgb(FAINT))
        .child(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::shell_with;

    #[cfg(feature = "gpui-tests")]
    fn with_music() -> Snapshot {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer.profile = snapshot
            .mixer
            .profile
            .with_input(InputName::try_new("Music").expect("name"))
            .expect("input");
        snapshot
    }

    #[cfg(feature = "gpui-tests")]
    fn assign_player(view: &Entity<Shell>, cx: &mut gpui::VisualTestContext) {
        view.update(cx, |view, cx| {
            let app = ApplicationId::Desktop(InputName::try_new("org.test.Player").expect("id"));
            let mixer = &mut view.snapshot.as_mut().expect("snapshot").mixer;
            mixer.profile = mixer
                .profile
                .assigned(app, Some(librewave_core::SYSTEM_SOURCE_ID))
                .expect("assignment");
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[cfg(feature = "gpui-tests")]
    fn playing(application: ApplicationId, route: Option<ApplicationRoute>) -> ApplicationSnapshot {
        ApplicationSnapshot::Ready {
            generation: librewave_core::ApplicationGeneration {
                daemon: [1; 16],
                epoch: 2,
                revision: 3,
            },
            applications: vec![librewave_core::Application {
                id: application,
                name: InputName::try_new("Test Player").expect("name"),
                streams: 1,
                move_blocked: false,
                source: Some(librewave_core::SYSTEM_SOURCE_ID),
            }],
            movement: ApplicationMovement::Allowed,
            route,
            unidentified_streams: 0,
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn verified_audio_only_appears_in_its_destination_menu(cx: &mut gpui::TestAppContext) {
        let application = ApplicationId::Executable(InputName::try_new("player").expect("binary"));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut snapshot = with_music();
            snapshot.mixer.runtime = librewave_core::MixerRuntimeState::Active;
            let mut shell = shell_with(snapshot);
            shell.applications = Some(playing(
                application,
                Some(ApplicationRoute::Verified {
                    application,
                    source: librewave_core::SYSTEM_SOURCE_ID,
                }),
            ));
            shell
        });
        for (source, visible) in
            [(librewave_core::SYSTEM_SOURCE_ID, true), (SourceId::new(3), false)]
        {
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.open_channel(source, window, cx);
                    cx.notify();
                });
            });
            assert!(cx.debug_bounds("channel-menu").is_some());
            assert_eq!(cx.debug_bounds("routing-note").is_some(), visible, "{source}");
            cx.simulate_keystrokes("escape");
            view.read_with(cx, |view, _| assert!(view.channel.is_none()));
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn tab_wrap_reaches_both_ends_of_a_software_channel(cx: &mut gpui::TestAppContext) {
        for (binary, steps) in
            [(None, "tab tab tab tab tab"), (Some("player"), "tab tab tab tab tab tab")]
        {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut shell = shell_with(with_music());
                let Installed::Ready(apps) = &mut shell.installed_applications else {
                    panic!("installed")
                };
                apps[0].executable = binary.map(str::to_owned);
                shell
            });
            let edit = cx.debug_bounds("edit-input-3").expect("edit");
            cx.simulate_click(edit.center(), gpui::Modifiers::none());
            cx.simulate_keystrokes(steps);
            cx.update(|window, cx| {
                let menu = view.read(cx).channel.as_ref().expect("open menu");
                assert!(menu.name.as_ref().expect("name").read(cx).focus.is_focused(window));
            });
            cx.simulate_keystrokes("shift-tab enter");
            assert!(cx.debug_bounds("confirmation").is_some());
            view.read_with(cx, |shell, _| assert_eq!(shell.request_epoch, 0));
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn tab_focus_cannot_follow_a_replacement_assignment(cx: &mut gpui::TestAppContext) {
        let mut snapshot = Snapshot::empty();
        let player = ApplicationId::Desktop(InputName::try_new("org.test.Player").expect("id"));
        let radio = ApplicationId::Desktop(InputName::try_new("org.test.Radio").expect("id"));
        for app in [player, radio] {
            snapshot.mixer.profile = snapshot
                .mixer
                .profile
                .assigned(app, Some(librewave_core::SYSTEM_SOURCE_ID))
                .expect("assignment");
        }
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        let edit = cx.debug_bounds("edit-input-2").expect("edit");
        cx.simulate_click(edit.center(), gpui::Modifiers::none());
        cx.simulate_keystrokes("tab tab");
        view.update(cx, |view, cx| {
            let mixer = &mut view.snapshot.as_mut().expect("snapshot").mixer;
            mixer.profile = mixer.profile.assigned(player, None).expect("external removal");
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("app-assigned-0").is_some());
        assert!(cx.debug_bounds("app-assigned-1").is_none());
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |view, _| assert_eq!(view.request_epoch, 0));
        cx.simulate_keystrokes("down enter");
        view.read_with(cx, |view, _| assert_eq!(view.request_epoch, 1));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_refresh_cannot_turn_a_highlighted_assignment_into_a_removal(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let edit = cx.debug_bounds("edit-input-2").expect("edit");
        cx.simulate_click(edit.center(), gpui::Modifiers::none());
        cx.simulate_keystrokes("down");
        assign_player(&view, cx);
        assert!(cx.debug_bounds("app-assigned-0").is_some());
        cx.simulate_keystrokes("enter escape");
        view.read_with(cx, |view, _| {
            assert_eq!(view.request_epoch, 0);
            assert!(view.channel.is_none());
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn picker_shortcuts_follow_search_and_selection(cx: &mut gpui::TestAppContext) {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer.runtime = librewave_core::MixerRuntimeState::Active;
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        cx.update(|window, cx| {
            view.update(cx, |shell, cx| {
                shell.open_channel(librewave_core::SYSTEM_SOURCE_ID, window, cx);
                cx.notify();
            });
        });
        cx.simulate_accessibility_activation();
        let shortcuts = |cx: &mut gpui::VisualTestContext| {
            let json =
                cx.update(|window, _| window.debug_a11y_tree_json().expect("accessibility tree"));
            let tree: serde_json::Value = serde_json::from_str(&json).expect("tree JSON");
            tree["nodes"]
                .as_object()
                .expect("nodes")
                .values()
                .filter_map(|node| node["aria"]["label"].as_str())
                .find(|text| text.contains("Esc  Close"))
                .expect("shortcuts")
                .to_owned()
        };
        cx.simulate_input("z");
        let hint = shortcuts(cx);
        assert!(hint.contains("Save typed rule"));
        assert!(!hint.contains("Browse"));
        cx.simulate_keystrokes("backspace down");
        let hint = shortcuts(cx);
        assert!(hint.contains("Navigate"));
        assert!(hint.contains("Enter  Activate"));
        assign_player(&view, cx);
        let hint = shortcuts(cx);
        assert!(!hint.contains("Enter"));
        assert!(hint.contains("Search"));
        cx.simulate_keystrokes("down");
        let hint = shortcuts(cx);
        assert!(hint.contains("Navigate"));
        assert!(hint.contains("Enter  Activate"));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn application_requests_only_run_with_a_visible_picker(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut snapshot = Snapshot::empty();
            snapshot.mixer.runtime = librewave_core::MixerRuntimeState::Active;
            shell_with(snapshot)
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.poll_applications(cx);
                assert!(view.application_request_epoch.is_none());
                view.open_channel(librewave_core::SYSTEM_SOURCE_ID, window, cx);
                view.window_visibility = gpui::WindowVisibility::Hidden;
                view.poll_applications(cx);
                assert!(view.application_request_epoch.is_none());
                view.window_visibility = gpui::WindowVisibility::Visible;
                view.poll_applications(cx);
                assert!(view.application_request_epoch.is_some());
            });
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn keyboard_search_reaches_offscreen_apps_and_restarts_at_the_first_match(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut shell = shell_with(Snapshot::empty());
            shell.installed_applications = Installed::players(100);
            shell
        });
        let edit = cx.debug_bounds("edit-input-2").expect("edit");
        cx.simulate_click(edit.center(), gpui::Modifiers::none());
        assert!(cx.debug_bounds("app-installed-0").is_some());
        assert!(cx.debug_bounds("app-installed-99").is_none());
        cx.simulate_keystrokes("tab shift-tab");
        cx.update(|window, cx| {
            let menu = view.read(cx).channel.as_ref().expect("open menu");
            assert!(menu.search.read(cx).focus.is_focused(window));
        });
        cx.simulate_keystrokes("down tab shift-tab");
        cx.update(|window, cx| {
            let menu = view.read(cx).channel.as_ref().expect("open menu");
            assert!(menu.result_focus.is_focused(window));
        });
        cx.simulate_keystrokes("up");
        cx.simulate_keystrokes("tab tab down down down down down down down down down");
        let row = cx.debug_bounds("app-installed-9").expect("tenth result revealed");
        let menu = cx.debug_bounds("channel-menu").expect("menu");
        assert!(row.bottom() <= menu.bottom());
        cx.update(|window, cx| {
            let state = view.read(cx).channel.as_ref().expect("open menu");
            assert!(state.result_focus.is_focused(window));
            assert_eq!(
                state.selected,
                Some(ChoiceId {
                    application: ApplicationId::Desktop(
                        InputName::try_new("org.example.Player9").expect("id")
                    ),
                    assigned_here: false
                })
            );
        });
        cx.simulate_keystrokes("up up up up up up up up up up");
        cx.simulate_input("PLAYER99");
        assert!(cx.debug_bounds("app-installed-0").is_none());
        assert!(cx.debug_bounds("app-installed-99").is_some());
        cx.simulate_keystrokes("down enter");
        view.read_with(cx, |view, _| assert_eq!(view.request_epoch, 1));
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn channel_panel_discards_drafts_and_reopens_from_saved_state(cx: &mut gpui::TestAppContext) {
        let snapshot = with_music();
        let source = snapshot.mixer.profile.sources.last().expect("added input").controls.source();
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        for _ in 0..3 {
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.open_channel(source, window, cx);
                    let field = view
                        .channel
                        .as_ref()
                        .expect("menu")
                        .name
                        .as_ref()
                        .expect("name editor")
                        .clone();
                    field.update(cx, |field, cx| {
                        gpui::EntityInputHandler::replace_text_in_range(
                            field,
                            Some(0..5),
                            "Unsaved",
                            window,
                            cx,
                        );
                    });
                    assert_eq!(field.read(cx).value(), "Unsaved");
                    view.close_channel(window, cx);
                    assert!(view.channel.is_none());
                    view.open_channel(source, window, cx);
                    assert_eq!(
                        view.channel
                            .as_ref()
                            .expect("menu")
                            .name
                            .as_ref()
                            .expect("name editor")
                            .read(cx)
                            .value(),
                        "Music"
                    );
                    view.close_channel(window, cx);
                });
            });
        }
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn channel_menu_floats_over_the_mixer_and_an_outside_click_only_closes_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let before = cx.debug_bounds("fader-2-monitor").expect("system fader");
        let opener = cx.debug_bounds("edit-input-2").expect("edit button");
        cx.simulate_click(opener.center(), gpui::Modifiers::none());
        let menu = cx.debug_bounds("channel-menu").expect("open menu");
        assert_eq!(cx.debug_bounds("fader-2-monitor"), Some(before), "the strip moved");
        assert!(cx.debug_bounds("app-installed-0").is_some());
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                let field = view.channel.as_ref().expect("menu").search.clone();
                field.update(cx, |field, cx| {
                    gpui::EntityInputHandler::replace_text_in_range(
                        field,
                        None,
                        "no such app",
                        window,
                        cx,
                    );
                });
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("app-installed-0").is_none());
        let filtered = cx.debug_bounds("channel-menu").expect("filtered menu");
        assert_eq!(filtered.size, menu.size, "filtering changed the menu size");
        let outside = gpui::point(menu.left() - px(40.), menu.bottom() + px(40.));
        cx.simulate_click(outside, gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.channel.is_none());
            assert!(!view.pending);
            assert!(view.in_flight_fader.is_none() && view.level_commits.is_empty());
        });
        assert!(cx.debug_bounds("channel-menu").is_none());
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn the_pop_up_closes_when_its_input_is_removed_elsewhere(cx: &mut gpui::TestAppContext) {
        let without = Snapshot::empty();
        let snapshot = with_music();
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        let music = cx.debug_bounds("edit-input-3").expect("music edit button");
        cx.simulate_click(music.center(), gpui::Modifiers::none());
        assert!(cx.debug_bounds("channel-menu").is_some());
        view.update(cx, |view, cx| {
            view.snapshot = Some(without);
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.channel.is_none()));
        assert!(cx.debug_bounds("channel-menu").is_none());
        let system = cx.debug_bounds("edit-input-2").expect("system edit button");
        cx.simulate_click(system.center(), gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.channel.as_ref().map(|menu| menu.source), Some(SourceId::new(2)));
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn the_file_picker_fills_the_rule_with_its_kind(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        let system = cx.debug_bounds("edit-input-2").expect("system edit button");
        cx.simulate_click(system.center(), gpui::Modifiers::none());
        for (path, kind, text) in [
            (
                "/usr/share/applications/org.example.Player.desktop",
                RuleKind::Desktop,
                "org.example.Player",
            ),
            ("/opt/player/bin/player", RuleKind::Executable, "player"),
        ] {
            let choose = cx.debug_bounds("choose-application").expect("file picker button");
            cx.simulate_click(choose.center(), gpui::Modifiers::none());
            assert!(cx.did_prompt_for_paths());
            cx.simulate_path_prompt_response(|options| {
                assert!(options.files && !options.directories && !options.multiple);
                Some(vec![std::path::PathBuf::from(path)])
            });
            cx.run_until_parked();
            view.read_with(cx, |view, cx| {
                assert_eq!(view.channel.as_ref().expect("menu").search.read(cx).value(), text);
                assert_eq!(view.picked_rule, Some((text.to_owned(), kind)), "{path}");
            });
        }
        let choose = cx.debug_bounds("choose-application").expect("file picker button");
        cx.simulate_click(choose.center(), gpui::Modifiers::none());
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.channel.as_ref().expect("menu").search.read(cx).value(), "player");
            assert_eq!(view.picked_rule, Some(("player".to_owned(), RuleKind::Executable)));
            assert!(view.action_error.is_none());
        });
    }

    #[cfg(feature = "gpui-tests")]
    fn save_channel_changes(
        shell: &mut Shell,
        expected: [Command; 2],
    ) -> std::thread::JoinHandle<()> {
        use librewave_platform_linux::ipc::{PeerCredentialPolicy, handle_connection};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let mut mixer = shell.snapshot.as_ref().expect("snapshot").mixer.clone();
        let socket = std::env::temp_dir().join(format!(
            "librewave-channel-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&socket).expect("test socket");
        shell.socket = socket.clone();
        std::thread::spawn(move || {
            for change in expected {
                let (stream, _) = listener.accept().expect("accept change");
                handle_connection(stream, PeerCredentialPolicy::current_user(), |command| {
                    assert_eq!(command, change);
                    mixer.profile = match command {
                        Command::SetMixerLowLatency { source, enabled, .. } => {
                            mixer.profile.with_low_latency(source, enabled)
                        }
                        Command::SetApplicationAssignment { application, source, .. } => {
                            mixer.profile.assigned(application, source)
                        }
                        _ => panic!("unexpected change"),
                    }
                    .expect("edit");
                    Ok(Response::MixerChanged { mixer: mixer.clone() })
                })
                .expect("respond");
            }
            std::fs::remove_file(socket).expect("remove socket");
        })
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn installed_desktop_and_executable_rules_round_trip_independently(
        cx: &mut gpui::TestAppContext,
    ) {
        use librewave_core::{MixerGeneration, SYSTEM_SOURCE_ID};
        let mut shell = two_launchers();
        let desktop = ApplicationId::Desktop(InputName::try_new("org.test.Player").expect("app"));
        let binary = ApplicationId::Executable(InputName::try_new("player").expect("binary"));
        let assignment = |generation, application| Command::SetApplicationAssignment {
            expected_generation: MixerGeneration(generation),
            application,
            source: Some(SYSTEM_SOURCE_ID),
        };
        let server =
            save_channel_changes(&mut shell, [assignment(0, binary), assignment(1, desktop)]);
        let (view, cx) = cx.add_window_view(|_, _| shell);
        let open = cx.debug_bounds("edit-input-2").expect("input");
        cx.simulate_click(open.center(), gpui::Modifiers::none());
        assert!(cx.debug_bounds("app-installed-0").is_some());
        assert!(cx.debug_bounds("app-executable-0").is_some());
        cx.simulate_input("Second");
        assert!(cx.debug_bounds("app-executable-1").is_some());
        cx.simulate_keystrokes("down down enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("app-assigned-0").is_some());
        assert!(cx.debug_bounds("app-executable-1").is_none());
        cx.simulate_keystrokes("up ctrl-a backspace");
        let app = cx.debug_bounds("app-installed-0").expect("unassigned desktop ID");
        cx.simulate_click(app.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let rules = &view.snapshot.as_ref().expect("snapshot").mixer.profile.assignments;
            assert_eq!(rules.len(), 2);
            assert_eq!([rules[0].application, rules[1].application], [binary, desktop]);
            assert!(view.action_error.is_none());
        });
        server.join().expect("server");
    }

    #[cfg(feature = "gpui-tests")]
    fn two_launchers() -> Shell {
        let mut shell = shell_with(Snapshot::empty());
        let Installed::Ready(installed) = &mut shell.installed_applications else {
            panic!("installed")
        };
        let mut other = installed[0].clone();
        other.id = "org.other.Player".into();
        other.name = "Second Player".into();
        installed.push(other);
        shell
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn a_binary_stream_only_replaces_its_exact_installed_identity(cx: &mut gpui::TestAppContext) {
        use librewave_core::SYSTEM_SOURCE_ID;
        let binary = ApplicationId::Executable(InputName::try_new("player").expect("binary"));
        let (view, cx) = cx.add_window_view(|_, _| two_launchers());
        let open = cx.debug_bounds("edit-input-2").expect("input");
        cx.simulate_click(open.center(), gpui::Modifiers::none());
        let choices = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |view, cx| {
                view.application_rows(
                    view.snapshot.as_ref().expect("snapshot"),
                    view.channel.as_ref().expect("menu"),
                    cx,
                )
                .iter()
                .filter_map(AppRow::enabled_choice)
                .map(|choice| choice.application)
                .collect::<Vec<_>>()
            })
        };
        assert_eq!(choices(cx).iter().filter(|id| **id == binary).count(), 1);
        view.update(cx, |view, cx| {
            view.snapshot.as_mut().expect("snapshot").mixer.runtime =
                librewave_core::MixerRuntimeState::Active;
            view.applications = Some(playing(binary, None));
            view.applications_received = Some(Instant::now());
            cx.notify();
        });
        assert!(cx.debug_bounds("app-active-0").is_some());
        assert!(cx.debug_bounds("app-installed-0").is_some());
        assert!(cx.debug_bounds("app-executable-0").is_none());
        assert_eq!(choices(cx).iter().filter(|id| **id == binary).count(), 1);
        cx.simulate_input("Second");
        assert!(cx.debug_bounds("app-active-0").is_some());
        cx.simulate_keystrokes("ctrl-a backspace");
        assign_player(&view, cx);
        assert!(cx.debug_bounds("app-assigned-0").is_some());
        assert!(cx.debug_bounds("app-active-0").is_some());
        assert!(cx.debug_bounds("app-installed-0").is_none());
        cx.simulate_keystrokes("down down");
        view.read_with(cx, |view, _| {
            let selected = view.channel.as_ref().expect("menu").selected.expect("active");
            assert_eq!(selected, ChoiceId { application: binary, assigned_here: false });
            assert_eq!(view.channel.as_ref().expect("menu").source, SYSTEM_SOURCE_ID);
        });
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn headphone_switch_round_trips_the_open_input_and_its_generation(
        cx: &mut gpui::TestAppContext,
    ) {
        let source = SourceId::new(3);
        let mut shell = shell_with(with_music());
        let server = save_channel_changes(
            &mut shell,
            [(1, true), (2, false)].map(|(generation, enabled)| Command::SetMixerLowLatency {
                expected_generation: librewave_core::MixerGeneration(generation),
                source,
                enabled,
            }),
        );
        let (view, cx) = cx.add_window_view(|_, _| shell);
        let edit = cx.debug_bounds("edit-input-3").expect("edit");
        cx.simulate_click(edit.center(), gpui::Modifiers::none());
        for expected in [true, false] {
            let switch = cx.debug_bounds("low-latency").expect("headphone switch");
            let remove = cx.debug_bounds("remove-input").expect("remove");
            assert!(switch.right() <= remove.left());
            cx.simulate_click(switch.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            view.read_with(cx, |shell, _| {
                assert!(shell.action_error.is_none());
                let profile = &shell.snapshot.as_ref().expect("snapshot").mixer.profile;
                assert_eq!(profile.source(source).expect("input").controls.low_latency(), expected);
                assert!(!profile.source(SourceId::new(2)).expect("system").controls.low_latency());
            });
        }
        server.join().expect("server");
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn removing_an_input_closes_the_menu_and_asks_first(cx: &mut gpui::TestAppContext) {
        let snapshot = with_music();
        let (view, cx) = cx.add_window_view(|_, _| shell_with(snapshot));
        let system = cx.debug_bounds("edit-input-2").expect("system edit button");
        cx.simulate_click(system.center(), gpui::Modifiers::none());
        assert!(cx.debug_bounds("channel-menu").is_some());
        assert!(cx.debug_bounds("remove-input").is_none(), "System cannot be removed");
        assert!(cx.debug_bounds("low-latency").is_some());
        cx.update(|window, cx| view.update(cx, |view, cx| view.close_channel(window, cx)));
        let music = cx.debug_bounds("edit-input-3").expect("music edit button");
        cx.simulate_click(music.center(), gpui::Modifiers::none());
        let remove = cx.debug_bounds("remove-input").expect("remove button");
        cx.simulate_click(remove.center(), gpui::Modifiers::none());
        view.read_with(cx, |view, _| {
            assert!(view.channel.is_none());
            assert!(!view.pending, "asking sends nothing");
            assert!(matches!(
                view.confirmation.as_ref().map(|c| c.command),
                Some(Command::RemoveMixerInput { source, .. }) if source == SourceId::new(3)
            ));
        });
        assert!(cx.debug_bounds("channel-menu").is_none());
        assert!(cx.debug_bounds("confirmation").is_some());
    }

    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn invalid_rule_keeps_draft_without_starting_request(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| shell_with(Snapshot::empty()));
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.open_channel(SourceId::new(2), window, cx);
                view.save_channel_text(true, cx);
                assert!(view.action_error.is_some());
                assert!(!view.pending);
                let menu = view.channel.as_ref().expect("menu");
                assert_eq!(menu.search.read(cx).value(), "");
                assert!(menu.name.is_none());
            });
        });
    }

    #[test]
    fn typed_identities_choose_their_rule_kind_without_a_toggle() {
        let mut shell = shell_with(Snapshot::empty());
        assert_eq!(shell.rule_kind("org.test.Player"), RuleKind::Desktop);
        assert_eq!(shell.rule_kind(" player "), RuleKind::Executable);
        assert_eq!(shell.rule_kind("com.example.Unknown"), RuleKind::Desktop);
        assert_eq!(shell.rule_kind("unknown-tool"), RuleKind::Executable);
        let Installed::Ready(installed) = &mut shell.installed_applications else {
            panic!("installed fixture")
        };
        installed[0].id = "Player".to_owned();
        installed[0].executable = Some("player.bin".to_owned());
        assert_eq!(shell.rule_kind("Player"), RuleKind::Desktop);
        assert_eq!(shell.rule_kind("player.bin"), RuleKind::Executable);
        shell.picked_rule = Some(("tool.bin".to_owned(), RuleKind::Executable));
        assert_eq!(shell.rule_kind("tool.bin"), RuleKind::Executable);
        assert_eq!(shell.rule_kind("tool.bin2"), RuleKind::Desktop);
    }

    #[test]
    fn late_application_reads_cannot_restore_a_previous_session_and_errors_are_visible() {
        let mut snapshot = Snapshot::empty();
        snapshot.mixer.runtime = librewave_core::MixerRuntimeState::Active;
        let mut shell = shell_with(snapshot);
        shell.request_epoch = 2;
        assert!(!shell.apply_application_result(
            1,
            Ok(Response::Applications {
                applications: ApplicationSnapshot::Unavailable {
                    reason: librewave_core::MixerInactiveReason::Starting
                }
            })
        ));
        assert!(shell.applications.is_none());
        assert!(shell.apply_application_result(
            2,
            Ok(Response::Mixer { mixer: librewave_core::MixerSnapshot::default() })
        ));
        assert!(shell.application_error.as_ref().is_some_and(|s| s.contains("unexpected")));
    }
}

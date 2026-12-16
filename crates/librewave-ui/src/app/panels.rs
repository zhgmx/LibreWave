use super::{Shell, meters::MetersChanged, stage::STAGE_WIDTH};
use gpui::{
    App, Context, ElementId, Entity, Render, RenderOnce, StyleRefinement, Subscription, Window,
    div, prelude::*, px,
};
use librewave_core::SourceId;

#[derive(Clone, Copy)]
pub(super) enum Panel {
    Frame,
    DeviceStage,
    Faders(SourceId),
    PickerAnchor(SourceId),
}

impl Panel {
    pub(super) fn view(self, cx: &Context<Shell>) -> impl IntoElement {
        PanelView { shell: cx.entity(), panel: self }
    }

    fn layout(self) -> (ElementId, Option<StyleRefinement>) {
        let style = StyleRefinement::default();
        match self {
            Self::Frame => ("frame".into(), None),
            Self::DeviceStage => {
                ("stage".into(), Some(style.w(px(STAGE_WIDTH)).h_full().flex_shrink_0()))
            }
            Self::Faders(id) => {
                (("faders", u64::from(id.get())).into(), Some(style.flex_1().min_h_0().w_full()))
            }
            Self::PickerAnchor(id) => {
                (("picker", u64::from(id.get())).into(), Some(style.size(px(0.))))
            }
        }
    }
}

#[derive(IntoElement)]
struct PanelView {
    shell: Entity<Shell>,
    panel: Panel,
}

impl PanelView {
    fn mount(self, cx: &mut App) -> (Entity<Self>, Subscription) {
        let view = cx.new(|_| self);
        let updates = view.update(cx, |view, cx| match view.panel {
            Panel::Frame => cx.subscribe(&view.shell, |_, _, _: &MetersChanged, cx| cx.notify()),
            _ => cx.observe(&view.shell, |_, _, cx| cx.notify()),
        });
        (view, updates)
    }
}

impl RenderOnce for PanelView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (id, style) = self.panel.layout();
        let view = window.with_global_id(id, |id, window| {
            window.with_element_state(id, |state: Option<_>, _| {
                let mounted = state.unwrap_or_else(|| self.mount(cx));
                (mounted.0.clone(), mounted)
            })
        });
        match style {
            Some(style) if window.is_a11y_active() => {
                let mut panel = div().child(view);
                *panel.style() = style;
                panel.into_any_element()
            }
            Some(style) => view.cached(style).into_any_element(),
            None => view.into_any_element(),
        }
    }
}

impl Render for PanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.shell.update(cx, |shell, cx| {
            let viewport = window.viewport_size();
            match self.panel {
                Panel::Frame => shell.frame(viewport, cx).into_any_element(),
                Panel::DeviceStage => {
                    shell.stage(false, viewport.height.into(), cx).into_any_element()
                }
                Panel::Faders(id) => {
                    let snapshot = shell.snapshot.as_ref().expect("visible mixer");
                    let source = snapshot.mixer.profile.source(id).expect("visible channel");
                    shell.channel_faders(source, snapshot.mixer.generation(), cx).into_any_element()
                }
                Panel::PickerAnchor(_) => {
                    let snapshot = shell.snapshot.as_ref().expect("visible mixer");
                    let menu = shell.channel.as_ref().expect("open picker");
                    shell.channel_menu(snapshot, menu, cx)
                }
            }
        })
    }
}

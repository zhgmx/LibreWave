use super::{MixerEdit, Shell};
use gpui::{
    AccessibleAction, Along, Axis, Bounds, Canvas, CursorStyle, DispatchPhase, Div, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Orientation, Pixels, Point, Role, ScrollDelta,
    ScrollEvent, SharedString, Stateful, WeakEntity, canvas, prelude::*,
};
use librewave_core::{MixTarget, SourceId};
use std::rc::Rc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LevelControl {
    Fader(SourceId, MixTarget),
    Output(MixTarget),
    Hardware(super::hardware::DeviceSession, &'static str),
}

impl LevelControl {
    pub(super) fn matches(
        self,
        edit: MixerEdit,
        linked: &std::collections::BTreeSet<SourceId>,
    ) -> bool {
        match (self, edit) {
            (Self::Fader(source, target), MixerEdit::Input(input)) => {
                input.source == source && (input.target == target || linked.contains(&source))
            }
            _ => edit_control(edit) == Some(self),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LevelDrag {
    pub(super) control: LevelControl,
    start: Pixels,
    offset: Pixels,
}

#[derive(Clone, Copy)]
pub(super) struct Thumb {
    pub(super) position: f32,
    pub(super) extent: Pixels,
}

pub(super) type LevelStep = dyn Fn(Option<MixerEdit>, i32) -> Option<MixerEdit>;

const NOTCH_PIXELS: f32 = 24.;
const NOTCH_LINES: f32 = 3.;
const SCROLL_CONTINUES: Duration = Duration::from_millis(400);
const NOTCH_RESET: Duration = Duration::from_millis(500);

pub(super) fn edit_control(edit: MixerEdit) -> Option<LevelControl> {
    match edit {
        MixerEdit::Input(input) => Some(LevelControl::Fader(input.source, input.target)),
        MixerEdit::Output { target, .. } => Some(LevelControl::Output(target)),
        MixerEdit::Hardware { session, control } => match control {
            librewave_core::Wave3Control::InputGain(_) => {
                Some(LevelControl::Hardware(session, "gain"))
            }
            librewave_core::Wave3Control::HeadphoneLevel(_) => {
                Some(LevelControl::Hardware(session, "headphone"))
            }
            _ => None,
        },
    }
}

impl Shell {
    fn begin_level_gesture(
        &mut self,
        drag: LevelDrag,
        edit: Option<MixerEdit>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.settings_modal.is_some() || self.level_gesture.is_some() {
            return;
        }
        self.level_gesture = Some(drag);
        if let Some(edit) = edit {
            self.preview_fader(edit, cx);
        }
        cx.notify();
    }

    pub(super) fn end_level_gesture(&mut self, cx: &mut gpui::Context<Self>) {
        if self.level_gesture.take().is_some() {
            cx.notify();
        }
        self.release_preview(cx);
    }

    pub(super) fn note_scroll(&mut self) {
        self.scrolled_at = Some(Instant::now());
    }

    fn scroll_continues(&self) -> bool {
        self.scrolled_at.is_some_and(|at| at.elapsed() < SCROLL_CONTINUES)
    }

    fn wheel_level(
        &mut self,
        control: LevelControl,
        step: &LevelStep,
        delta: ScrollDelta,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.settings_modal.is_some() || self.level_gesture.is_some() {
            return;
        }
        let travel = match delta {
            ScrollDelta::Lines(lines) => {
                (if lines.x.abs() > lines.y.abs() { -lines.x } else { lines.y }) / NOTCH_LINES
            }
            ScrollDelta::Pixels(pixels) => {
                let (x, y) = (f32::from(pixels.x), f32::from(pixels.y));
                (if x.abs() > y.abs() { -x } else { y }) / NOTCH_PIXELS
            }
        };
        if !travel.is_finite() {
            return;
        }
        let now = Instant::now();
        let paused = self.wheel_at.is_none_or(|at| now.duration_since(at) >= NOTCH_RESET);
        self.wheel_at = Some(now);
        if self.wheel_control != Some(control) || paused {
            self.wheel_control = Some(control);
            self.wheel_travel = 0.;
        }
        self.wheel_travel += travel;
        let notches = self.wheel_travel.trunc();
        self.wheel_travel -= notches;
        #[allow(clippy::cast_possible_truncation)]
        let notches = notches as i32;
        if notches != 0 {
            self.nudge_level(control, step, notches, cx);
        }
    }

    fn nudge_level(
        &mut self,
        control: LevelControl,
        step: &LevelStep,
        notches: i32,
        cx: &mut gpui::Context<Self>,
    ) {
        let shown = self.shown_level(control);
        if let Some(edit) = step(shown, notches) {
            self.send_fader(edit, cx);
        }
    }

    pub(super) fn cancel_level_gesture(&mut self, cx: &mut gpui::Context<Self>) {
        if self.level_gesture.take().is_some() || self.preview.take().is_some() {
            cx.notify();
        }
        self.preview = None;
    }
}

pub(super) fn level_gesture(
    control: LevelControl,
    enabled: bool,
    gesture: Option<LevelDrag>,
    thumb: Thumb,
    shell: WeakEntity<Shell>,
    at: impl Fn(Point<Pixels>, Bounds<Pixels>) -> Option<MixerEdit> + 'static,
    step: Rc<LevelStep>,
) -> Canvas<Option<gpui::Hitbox>> {
    let active = gesture.filter(|drag| drag.control == control);
    let axis = match control {
        LevelControl::Fader(..) => Axis::Vertical,
        LevelControl::Output(_) | LevelControl::Hardware(..) => Axis::Horizontal,
    };
    canvas(
        move |bounds, window, _| {
            enabled.then(|| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal))
        },
        move |bounds, hitbox, window, _| {
            let Some(hitbox) = hitbox else {
                if active.is_some() {
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                            let _ = shell.update(cx, Shell::cancel_level_gesture);
                        }
                    });
                }
                return;
            };
            let wheel_hitbox = hitbox.clone();
            let wheel_shell = shell.clone();
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !wheel_hitbox.should_handle_scroll(window) {
                    return;
                }
                if wheel_shell.upgrade().is_some_and(|shell| shell.read(cx).scroll_continues()) {
                    return;
                }
                cx.stop_propagation();
                let _ = wheel_shell.update(cx, |this, cx| {
                    this.wheel_level(control, &*step, event.delta, cx);
                });
            });
            if let Some(drag) = active {
                window.set_window_cursor_style(CursorStyle::ClosedHand);
                let entity = shell.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    if event.pressed_button != Some(MouseButton::Left) {
                        let _ = entity.update(cx, Shell::end_level_gesture);
                        return;
                    }
                    let position = event.position.apply_along(axis, |p| p - drag.offset);
                    let _ = entity.update(cx, |this, cx| {
                        if this.level_gesture == Some(drag)
                            && (this.preview.is_some() || event.position.along(axis) != drag.start)
                            && let Some(edit) = at(position, bounds)
                        {
                            this.preview_fader(edit, cx);
                        }
                    });
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                        let _ = shell.update(cx, Shell::end_level_gesture);
                    }
                });
            } else {
                window.set_cursor_style(
                    match axis {
                        Axis::Vertical => CursorStyle::ResizeUpDown,
                        Axis::Horizontal => CursorStyle::ResizeLeftRight,
                    },
                    &hitbox,
                );
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && hitbox.is_hovered(window)
                    {
                        let start = event.position.along(axis);
                        let center = bounds.origin.along(axis)
                            + thumb.extent / 2.
                            + (bounds.size.along(axis) - thumb.extent) * thumb.position;
                        let (offset, edit) = if (start - center).abs() <= thumb.extent / 2. {
                            (start - center, None)
                        } else {
                            (Pixels::ZERO, at(event.position, bounds))
                        };
                        let drag = LevelDrag { control, start, offset };
                        let _ =
                            shell.update(cx, |this, cx| this.begin_level_gesture(drag, edit, cx));
                    }
                });
            }
        },
    )
}

pub(super) struct LevelDescription {
    pub(super) label: SharedString,
    pub(super) decibels: f64,
    pub(super) minimum: f64,
    pub(super) maximum: f64,
    pub(super) orientation: Orientation,
}

pub(super) fn accessible_level(
    element: Stateful<Div>,
    control: LevelControl,
    description: LevelDescription,
    enabled: bool,
    step: &Rc<LevelStep>,
    shell: &WeakEntity<Shell>,
) -> Stateful<Div> {
    let mut element = element
        .role(Role::Slider)
        .aria_label(description.label)
        .aria_orientation(description.orientation)
        .aria_numeric_value(description.decibels)
        .aria_min_numeric_value(description.minimum)
        .aria_max_numeric_value(description.maximum)
        .aria_numeric_value_step(1.);
    if !enabled {
        return element;
    }
    for (action, notches) in [(AccessibleAction::Increment, 1), (AccessibleAction::Decrement, -1)] {
        let step = Rc::clone(step);
        let shell = shell.clone();
        element = element.on_a11y_action(action, move |_, _, cx| {
            let _ = shell.update(cx, |this, cx| this.nudge_level(control, &*step, notches, cx));
        });
    }
    element
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "gpui-tests")]
    #[gpui::test]
    fn one_wheel_notch_is_one_step(cx: &mut gpui::TestAppContext) {
        use super::*;
        use crate::app::tests::shell_with;
        use std::cell::RefCell;
        let (view, cx) = cx.add_window_view(|_, _| shell_with(librewave_core::Snapshot::empty()));
        let notches = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&notches);
        let step = move |_: Option<MixerEdit>, count: i32| {
            seen.borrow_mut().push(count);
            None
        };
        let control = LevelControl::Output(MixTarget::Monitor);
        let lines = |y: f32| ScrollDelta::Lines(gpui::point(0., y));
        view.update(cx, |view, cx| {
            view.wheel_level(control, &step, lines(3.), cx);
            view.wheel_level(control, &step, lines(-3.), cx);
            view.wheel_level(control, &step, lines(1.), cx);
            view.wheel_level(control, &step, lines(1.), cx);
            view.wheel_level(control, &step, lines(1.), cx);
            view.wheel_level(control, &step, lines(f32::NAN), cx);
            view.wheel_level(control, &step, lines(2.), cx);
            view.wheel_at = Instant::now().checked_sub(NOTCH_RESET);
            view.wheel_level(control, &step, lines(1.), cx);
        });
        assert_eq!(*notches.borrow(), vec![1, -1, 1]);
        view.read_with(cx, |view, _| assert!((view.wheel_travel - 1. / 3.).abs() < 1e-6));
    }
}

use super::{Axis, Centered, Label, Stack, Widget};

const WIDTH: f32 = 360.0;
const GAP: f32 = 8.0;

/// What a view shows when it has nothing to show: a Title Case title naming what is missing,
/// a sentence saying how to get it and the buttons that do it, centred in the view.
pub fn empty_state(title: &str, detail: &str, actions: Vec<Box<dyn Widget>>) -> Centered {
    let mut lines: Vec<Box<dyn Widget>> = vec![Box::new(Label::heading(title))];
    if !detail.is_empty() {
        lines.push(Box::new(Label::new(detail).secondary()));
    }
    if !actions.is_empty() {
        lines.push(Box::new(Stack::new(Axis::Horizontal, GAP, 0.0, actions)));
    }
    Centered::new(Box::new(Stack::new(Axis::Vertical, GAP, 0.0, lines)), WIDTH)
}

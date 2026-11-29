use accesskit::{Node, Role};
use bande_graphics::{
    Item, Palette, Paragraph, Point, Rect, TextAlign, TextRole, TextStyle, TextSystem,
};

use super::{Axis, Context, Size, Stack, Widget, WidgetId};

const WIDTH: f32 = 360.0;
const GAP: f32 = 6.0;
const ACTIONS_GAP: f32 = 16.0;
const BUTTON_GAP: f32 = 8.0;

/// The title and sentence of an empty state, for views that paint their own content; the
/// [`EmptyState`] widget draws the same.
pub struct EmptyText {
    title: Paragraph,
    detail: Option<Paragraph>,
    width: f32,
}

impl EmptyText {
    /// Lays out a Title Case title naming what is missing and a sentence saying how to get
    /// it, at most `available` wide.
    pub fn new(
        text: &mut TextSystem,
        palette: &Palette,
        title: &str,
        detail: &str,
        available: f32,
    ) -> Self {
        let width = WIDTH.min(available).max(0.0);
        let title = text.paragraph(
            title,
            TextStyle::role(TextRole::Heading, palette.ink),
            Some(width),
            TextAlign::Center,
        );
        let detail = (!detail.is_empty()).then(|| {
            text.paragraph(
                detail,
                TextStyle::role(TextRole::Body, palette.ink2),
                Some(width),
                TextAlign::Center,
            )
        });
        Self {
            title,
            detail,
            width,
        }
    }

    fn size(&self) -> Size {
        let detail = self
            .detail
            .as_ref()
            .map_or(0.0, |detail| GAP + detail.height());
        Size::new(self.width, (self.title.height() + detail).ceil())
    }

    /// Draws the text centred in `area`, or, when buttons go with it, ending above the middle
    /// of `area`, where the buttons start.
    pub fn paint(&self, area: Rect, with_actions: bool, items: &mut Vec<Item>) {
        let size = self.size();
        let middle = actions_top(area);
        let y = match with_actions {
            true => middle - ACTIONS_GAP - size.height,
            false => middle - (size.height / 2.0).round(),
        }
        .max(area.y);
        let x = (area.x + (area.width - size.width) / 2.0).round();
        items.push(Item::Text {
            origin: Point::new(x, y),
            paragraph: self.title.clone(),
        });
        if let Some(detail) = &self.detail {
            items.push(Item::Text {
                origin: Point::new(x, y + self.title.height() + GAP),
                paragraph: detail.clone(),
            });
        }
    }
}

/// Where the buttons of an empty state drawn in `area` start: its middle.
pub fn actions_top(area: Rect) -> f32 {
    (area.y + area.height / 2.0).round()
}

/// What a view shows when it has nothing to show: a Title Case title naming what is missing,
/// a sentence saying how to get it and the buttons that do it, centred in the view.
pub struct EmptyState {
    id: WidgetId,
    title: String,
    detail: String,
    actions: Vec<Box<dyn Widget>>,
    text: Option<EmptyText>,
    actions_size: Size,
    frame: Rect,
}

impl EmptyState {
    pub fn new(title: &str, detail: &str, actions: Vec<Box<dyn Widget>>) -> Self {
        let row: Box<dyn Widget> = Box::new(Stack::new(Axis::Horizontal, BUTTON_GAP, 0.0, actions));
        Self {
            id: WidgetId::next(),
            title: title.to_owned(),
            detail: detail.to_owned(),
            actions: vec![row],
            text: None,
            actions_size: Size::default(),
            frame: Rect::default(),
        }
    }
}

impl Widget for EmptyState {
    fn id(&self) -> WidgetId {
        self.id
    }

    fn measure(&mut self, cx: &mut Context, available: Size) -> Size {
        let palette = cx.palette;
        let text = EmptyText::new(
            &mut cx.text,
            &palette,
            &self.title,
            &self.detail,
            available.width,
        );
        self.actions_size = self.actions[0].measure(cx, available);
        let half = (text.size().height + ACTIONS_GAP).max(self.actions_size.height);
        self.text = Some(text);
        Size::new(available.width, available.height.max(2.0 * half))
    }

    fn place(&mut self, cx: &mut Context, frame: Rect) {
        self.frame = frame;
        let size = self.actions_size;
        let x = (frame.x + (frame.width - size.width) / 2.0).round();
        self.actions[0].place(
            cx,
            Rect::new(x, actions_top(frame), size.width, size.height),
        );
    }

    fn frame(&self) -> Rect {
        self.frame
    }

    fn paint(&self, cx: &Context, items: &mut Vec<Item>) {
        if let Some(text) = &self.text {
            text.paint(self.frame, self.actions_size.height > 0.0, items);
        }
        self.actions[0].paint(cx, items);
    }

    fn access(&self, _cx: &Context) -> Node {
        let mut node = Node::new(Role::Group);
        node.set_label(self.title.clone());
        if !self.detail.is_empty() {
            node.set_description(self.detail.clone());
        }
        node
    }

    fn children(&self) -> &[Box<dyn Widget>] {
        &self.actions
    }

    fn children_mut(&mut self) -> &mut [Box<dyn Widget>] {
        &mut self.actions
    }
}

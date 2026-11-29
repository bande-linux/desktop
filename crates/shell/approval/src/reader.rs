use accesskit::{Action, ActionRequest, Node, Role};
use bande_toolkit::ui::{Context, Event, Key, Modifiers, Size, Widget, WidgetId, focus_ring};
use bande_toolkit::{Item, Paragraph, Point, Radius, Rect, Shape, TextAlign, TextRole, TextStyle};

const PADDING: f32 = 10.0;
const ROW_GAP: f32 = 10.0;
const LABEL_GAP: f32 = 2.0;
const LINE: f32 = 40.0;
const TALLEST: f32 = 320.0;
const END_SLACK: f32 = 0.5;

pub struct Block {
    pub label: String,
    pub value: String,
    pub warns: bool,
}

pub struct Reader {
    id: WidgetId,
    name: String,
    blocks: Vec<Block>,
    laid: Vec<(Point, Paragraph)>,
    content: f32,
    offset: f32,
    frame: Rect,
}

impl Reader {
    pub fn new(name: &str, blocks: Vec<Block>) -> Self {
        Self {
            id: WidgetId::next(),
            name: name.to_owned(),
            blocks,
            laid: Vec::new(),
            content: 0.0,
            offset: 0.0,
            frame: Rect::default(),
        }
    }

    fn viewport(&self) -> f32 {
        (self.frame.height - 2.0 * PADDING).max(0.0)
    }

    fn limit(&self) -> f32 {
        (self.content - self.viewport()).max(0.0)
    }

    pub fn offset(&self) -> f32 {
        self.offset
    }

    pub fn is_read_to_the_end(&self) -> bool {
        self.frame.height > 0.0 && self.offset + END_SLACK >= self.limit()
    }

    fn scroll_to(&mut self, offset: f32) -> bool {
        let offset = offset.clamp(0.0, self.limit());
        let moved = offset != self.offset;
        self.offset = offset;
        moved
    }

    fn text(&self) -> String {
        self.blocks
            .iter()
            .map(|block| format!("{}: {}", block.label, block.value))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Widget for Reader {
    fn id(&self) -> WidgetId {
        self.id
    }

    fn measure(&mut self, cx: &mut Context, available: Size) -> Size {
        let width = (available.width - 2.0 * PADDING).max(1.0);
        let palette = cx.palette;
        let mut y = 0.0;
        self.laid.clear();
        for (index, block) in self.blocks.iter().enumerate() {
            if index > 0 {
                y += ROW_GAP;
            }
            let label = cx.text.paragraph(
                &block.label,
                TextStyle::role(TextRole::Label, palette.ink2),
                Some(width),
                TextAlign::Start,
            );
            let height = label.height();
            self.laid.push((Point::new(0.0, y), label));
            y += height + LABEL_GAP;
            let ink = match block.warns {
                true => palette.danger_text,
                false => palette.ink,
            };
            let value = cx.text.paragraph(
                &block.value,
                TextStyle::role(TextRole::Body, ink),
                Some(width),
                TextAlign::Start,
            );
            let height = value.height();
            self.laid.push((Point::new(0.0, y), value));
            y += height;
        }
        self.content = y.ceil();
        let tallest = TALLEST.min(available.height).max(LINE);
        Size::new(available.width, (self.content + 2.0 * PADDING).min(tallest))
    }

    fn place(&mut self, _cx: &mut Context, frame: Rect) {
        self.frame = frame;
        self.offset = self.offset.clamp(0.0, self.limit());
    }

    fn frame(&self) -> Rect {
        self.frame
    }

    fn paint(&self, cx: &Context, items: &mut Vec<Item>) {
        let shape = Shape::rounded(self.frame, Radius::M);
        items.push(Item::Fill {
            shape,
            paint: cx.palette.well.into(),
        });
        let origin = Point::new(self.frame.x + PADDING, self.frame.y + PADDING - self.offset);
        let text = self
            .laid
            .iter()
            .map(|(at, paragraph)| Item::Text {
                origin: Point::new(origin.x + at.x, origin.y + at.y),
                paragraph: paragraph.clone(),
            })
            .collect();
        items.push(Item::Clip {
            shape: Shape::rect(self.frame.inset(PADDING / 2.0)),
            items: text,
        });
        if cx.is_focused(self.id) {
            focus_ring(cx, shape, items);
        }
    }

    fn access(&self, _cx: &Context) -> Node {
        let mut node = Node::new(Role::Document);
        node.set_label(self.name.clone());
        node.set_value(self.text());
        node.set_read_only();
        node.set_scroll_y(f64::from(self.offset));
        node.set_scroll_y_min(0.0);
        node.set_scroll_y_max(f64::from(self.limit()));
        if self.limit() > 0.0 {
            node.add_action(Action::ScrollUp);
            node.add_action(Action::ScrollDown);
        }
        node
    }

    fn handle(&mut self, _cx: &mut Context, event: &Event) -> bool {
        let page = (self.viewport() - LINE).max(LINE);
        let to = match event {
            Event::Scroll(scroll) => self.offset + scroll.delta.y,
            Event::Key { key, modifiers } => match (key, modifiers) {
                (Key::Down, _) => self.offset + LINE,
                (Key::Up, _) => self.offset - LINE,
                (Key::PageDown, _) => self.offset + page,
                (Key::Space, Modifiers { shift: false, .. }) => self.offset + page,
                (Key::PageUp, _) | (Key::Space, _) => self.offset - page,
                (Key::Home, _) => 0.0,
                (Key::End, _) => self.limit(),
                _ => return false,
            },
            _ => return false,
        };
        self.scroll_to(to);
        true
    }

    fn perform(&mut self, _cx: &mut Context, request: &ActionRequest) -> bool {
        let page = (self.viewport() - LINE).max(LINE);
        match request.action {
            Action::ScrollDown => self.scroll_to(self.offset + page),
            Action::ScrollUp => self.scroll_to(self.offset - page),
            _ => false,
        }
    }

    fn accepts_focus(&self, _cx: &Context) -> bool {
        true
    }
}

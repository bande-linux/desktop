use accesskit::{Node, Role};
use bande_graphics::{Item, Rect};

use super::{Context, Size, Widget, WidgetId};

pub struct Centered {
    id: WidgetId,
    child: [Box<dyn Widget>; 1],
    width: f32,
    size: Size,
    frame: Rect,
}

impl Centered {
    pub fn new(child: Box<dyn Widget>, width: f32) -> Self {
        Self {
            id: WidgetId::next(),
            child: [child],
            width,
            size: Size::default(),
            frame: Rect::default(),
        }
    }
}

impl Widget for Centered {
    fn id(&self) -> WidgetId {
        self.id
    }

    fn measure(&mut self, cx: &mut Context, available: Size) -> Size {
        let width = self.width.min(available.width);
        self.size = self.child[0].measure(cx, Size::new(width, available.height));
        Size::new(available.width, available.height.max(self.size.height))
    }

    fn place(&mut self, cx: &mut Context, frame: Rect) {
        self.frame = frame;
        let x = frame.x + ((frame.width - self.size.width) / 2.0).max(0.0).round();
        let y = frame.y + ((frame.height - self.size.height) / 2.0).max(0.0).round();
        self.child[0].place(cx, Rect::new(x, y, self.size.width, self.size.height));
    }

    fn frame(&self) -> Rect {
        self.frame
    }

    fn paint(&self, cx: &Context, items: &mut Vec<Item>) {
        self.child[0].paint(cx, items);
    }

    fn access(&self, _cx: &Context) -> Node {
        Node::new(Role::GenericContainer)
    }

    fn children(&self) -> &[Box<dyn Widget>] {
        &self.child
    }

    fn children_mut(&mut self) -> &mut [Box<dyn Widget>] {
        &mut self.child
    }
}

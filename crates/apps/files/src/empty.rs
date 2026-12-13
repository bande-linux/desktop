use bande_l10n::tr;
use bande_toolkit::ui::{Axis, Button, EmptyText, Stack, Table, WidgetId, actions_top};
use bande_toolkit::{ControlSize, Item, Rect, TextAlign, TextRole, TextStyle};
use bande_volumes::{connected_volume_of, on_connected_volume};

use crate::browser::Location;
use crate::controls::{Signal, sender};
use crate::tabs::location_title;
use crate::view::{COLUMN_WIDTH, FilesView, Request};
use crate::views::ViewMode;

const GAP: f32 = 8.0;
const MARGIN: f32 = 16.0;
const BUTTON_PADDING: f32 = 16.0;
const TROUBLE_WIDTH: f32 = 220.0;

impl FilesView {
    pub(crate) fn empty_message(&self, index: usize) -> Option<(String, String)> {
        let column = self.browser.columns().get(index)?;
        let connected = column.folder().is_some_and(on_connected_volume);
        if column.entries.is_empty() && connected && column.is_listing() {
            return Some((tr!("Waiting for the Server…"), String::new()));
        }
        if !column.entries.is_empty() || column.is_listing() {
            return None;
        }
        Some(match &column.location {
            Location::Folder(_) if column.unavailable => (
                tr!("Server Not Responding"),
                tr!("The server isn’t responding. Files here can’t be reached right now."),
            ),
            Location::Folder(_) if column.denied => (
                tr!("No Access"),
                tr!(
                    "You don’t have permission to see the contents of “{folder}”.",
                    folder = location_title(&column.location)
                ),
            ),
            Location::Folder(_) | Location::Server { .. } => (tr!("Empty Folder"), String::new()),
            Location::Trash => (tr!("Trash Is Empty"), String::new()),
            Location::Recents => (tr!("No Recent Files"), tr!("Files you open appear here.")),
            Location::Network => (
                tr!("No Computers or Servers"),
                tr!("Computers and servers on your network appear here."),
            ),
            Location::Search(scope) => {
                let searching = self.searching.as_ref().filter(|shown| shown.answered)?;
                (
                    tr!("No Results"),
                    tr!(
                        "No results for “{text}” in {folder}.",
                        text = searching.text.clone(),
                        folder = location_title(&Location::Folder(scope.clone())),
                    ),
                )
            }
        })
    }

    pub(crate) fn wants_search_home(&self) -> bool {
        self.searching
            .as_ref()
            .is_some_and(|searching| !searching.everywhere)
            && self.empty_message(0).is_some()
    }

    pub(crate) fn sync_search_home(&mut self) {
        let wanted = self.wants_search_home();
        let shown = self.search_home_button.is_some();
        if wanted == shown {
            return;
        }
        match self.search_home_button.take() {
            Some(button) => self.remove(button),
            None => {
                let send = sender(&self.signals);
                let button = Button::new(&tr!("Search Home"), move || {
                    send(Signal::Scope(true));
                })
                .quiet();
                self.search_home_button = Some(self.insert(button));
            }
        }
    }

    fn wants_connection_trouble(&self) -> bool {
        let Some(column) = self.browser.columns().first() else {
            return false;
        };
        column.folder().is_some_and(on_connected_volume)
            && column.entries.is_empty()
            && (column.unavailable || column.is_listing())
    }

    pub(crate) fn sync_connection_trouble(&mut self) {
        let wanted = self.wants_connection_trouble();
        if wanted == self.trouble_buttons.is_some() {
            return;
        }
        match self.trouble_buttons.take() {
            Some(buttons) => self.remove(buttons),
            None => {
                let (again, disconnect) = (sender(&self.signals), sender(&self.signals));
                let buttons = Stack::new(
                    Axis::Horizontal,
                    GAP,
                    0.0,
                    vec![
                        Box::new(Button::new(&tr!("Try Again"), move || {
                            again(Signal::TryConnectionAgain);
                        })),
                        Box::new(Button::new(&tr!("Disconnect"), move || {
                            disconnect(Signal::DisconnectCurrent);
                        })),
                    ],
                );
                self.trouble_buttons = Some(self.insert(buttons));
            }
        }
    }

    pub(crate) fn trouble_frame(&mut self, area: Rect) -> Option<(WidgetId, Rect)> {
        let buttons = self.trouble_buttons?;
        let height = self.ui.context().control_height(ControlSize::Regular);
        Some((
            buttons,
            Rect::new(
                area.x + ((area.width - TROUBLE_WIDTH) / 2.0).round(),
                actions_top(area),
                TROUBLE_WIDTH,
                height,
            ),
        ))
    }

    pub(crate) fn disconnect_current(&mut self) {
        if let Some(volume) = self
            .browser
            .current_folder()
            .and_then(|folder| connected_volume_of(&folder))
        {
            self.requests.push(Request::Eject(volume));
        }
    }

    pub(crate) fn empty_area(&self) -> Rect {
        let content = self.content_frame();
        match self.mode {
            ViewMode::List => Rect::new(
                content.x,
                content.y + Table::HEADER_HEIGHT,
                content.width,
                (content.height - Table::HEADER_HEIGHT).max(0.0),
            ),
            ViewMode::Columns => Rect::new(content.x, content.y, COLUMN_WIDTH, content.height),
            ViewMode::Icons | ViewMode::Gallery => content,
        }
    }

    pub(crate) fn search_home_frame(&mut self, area: Rect) -> Option<(WidgetId, Rect)> {
        let button = self.search_home_button?;
        let height = self.ui.context().control_height(ControlSize::Regular);
        let width = self.button_width(&tr!("Search Home"));
        Some((
            button,
            Rect::new(
                area.x + ((area.width - width) / 2.0).round(),
                actions_top(area),
                width,
                height,
            ),
        ))
    }

    pub(crate) fn button_width(&mut self, title: &str) -> f32 {
        let ink = self.palette.ink;
        let label = self.text().paragraph(
            title,
            TextStyle::role(TextRole::Body, ink),
            None,
            TextAlign::Start,
        );
        (label.width() + 2.0 * BUTTON_PADDING).ceil()
    }

    pub(crate) fn paint_empty(&mut self, index: usize, area: Rect, items: &mut Vec<Item>) {
        let Some((title, detail)) = self.empty_message(index) else {
            return;
        };
        let palette = self.palette;
        let buttons =
            index == 0 && (self.search_home_button.is_some() || self.trouble_buttons.is_some());
        let width = area.width - 2.0 * MARGIN;
        EmptyText::new(self.text(), &palette, &title, &detail, width).paint(area, buttons, items);
    }
}

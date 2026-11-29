use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use bande_intents_media::mpris::clock;
use bande_l10n::{tr, trn};
use bande_toolkit::ui::{
    Axis, Button, Context, Label, LevelIndicator, PopUpButton, ScrollView, Stack, TextField,
    Toggle, Ui, Widget, WidgetId,
};
use bande_toolkit::{Appearance, Rect, Scene, TextSystem, Window, WindowEvent};

use crate::capture::Format;

const SPACING: f32 = 10.0;
const PADDING: f32 = 20.0;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Record,
    Pause,
    Resume,
    Stop,
    Mark,
    Microphone(usize),
    Format(Format),
    Noise(bool),
    Open(u64),
    Reveal(u64),
    Rename(u64),
    Trim(u64),
    Choose(Format, Vec<String>),
    Save(Vec<String>),
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Going {
    Idle,
    Recording,
    Paused,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: u64,
    pub name: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Editing {
    Rename {
        id: u64,
        name: String,
    },
    Trim {
        id: u64,
        from: String,
        to: String,
        format: Format,
    },
}

impl Editing {
    pub fn id(&self) -> u64 {
        match self {
            Self::Rename { id, .. } | Self::Trim { id, .. } => *id,
        }
    }
}

/// What the window shows, apart from the time and the level while recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub microphones: Vec<String>,
    pub microphone: usize,
    pub format: Format,
    pub noise: Option<bool>,
    pub going: Going,
    pub marks: usize,
    pub rows: Vec<Row>,
    pub editing: Option<Editing>,
    pub problem: Option<String>,
}

pub type Actions = Rc<RefCell<Vec<Action>>>;

pub struct Panel {
    pub ui: Ui,
    actions: Actions,
    content: WidgetId,
    time: Option<WidgetId>,
    fields: RefCell<Vec<WidgetId>>,
    level: Rc<Cell<f32>>,
    shown: Option<Shown>,
}

fn boxed(widget: impl Widget + 'static) -> Box<dyn Widget> {
    Box::new(widget)
}

fn row(widgets: Vec<Box<dyn Widget>>) -> Box<dyn Widget> {
    boxed(Stack::new(Axis::Horizontal, SPACING, 0.0, widgets))
}

fn column(spacing: f32, widgets: Vec<Box<dyn Widget>>) -> Box<dyn Widget> {
    boxed(Stack::new(Axis::Vertical, spacing, 0.0, widgets))
}

pub fn status(going: Going, length: Duration, marks: usize) -> String {
    let time = clock(length);
    match (going, marks) {
        (Going::Paused, _) => tr!("Paused at {time}", time = time),
        (_, 0) => tr!("Recording {time}", time = time),
        (_, marks) => trn!(
            "Recording {time} · one mark",
            "Recording {time} · {count} marks",
            count = marks,
            time = time
        ),
    }
}

impl Panel {
    pub fn new(appearance: Appearance) -> Self {
        let content = Stack::new(Axis::Vertical, 0.0, 0.0, vec![boxed(Label::new(""))]);
        let id = content.id();
        let mut ui = Ui::new(
            Box::new(ScrollView::new(content)),
            Context::new(TextSystem::new(), appearance.palette()),
        );
        ui.set_appearance(appearance);
        Self {
            ui,
            actions: Rc::default(),
            content: id,
            time: None,
            fields: RefCell::default(),
            level: Rc::default(),
            shown: None,
        }
    }

    /// What was asked since, with what the fields hold for Save and a new format.
    pub fn take_actions(&mut self) -> Vec<Action> {
        let actions: Vec<Action> = self.actions.borrow_mut().drain(..).collect();
        let fields: Vec<WidgetId> = self.fields.borrow().clone();
        let texts: Vec<String> = fields
            .iter()
            .filter_map(|field| self.ui.widget_ref::<TextField>(*field))
            .map(TextField::text)
            .collect();
        actions
            .into_iter()
            .map(|action| match action {
                Action::Save(_) => Action::Save(texts.clone()),
                Action::Choose(format, _) => Action::Choose(format, texts.clone()),
                other => other,
            })
            .collect()
    }

    fn on(&self, action: Action) -> impl FnMut() + 'static {
        let actions = Rc::clone(&self.actions);
        move || actions.borrow_mut().push(action.clone())
    }

    fn button(&self, title: &str, action: Action) -> Button {
        Button::new(title, self.on(action))
    }

    /// Shows `shown`, building the window again only when it changed.
    pub fn show(&mut self, shown: &Shown, length: Duration, level: f32) {
        self.level.set(level);
        if self.shown.as_ref() != Some(shown) {
            let page = self.page(shown, length);
            if let Some(content) = self.ui.widget(self.content)
                && let Some(child) = content.children_mut().first_mut()
            {
                *child = page;
            }
            self.shown = Some(shown.clone());
        }
        if let Some(time) = self.time {
            let text = status(shown.going, length, shown.marks);
            self.ui
                .update_widget::<Label>(time, |label, _| label.set_text(&text));
        }
    }

    fn controls(&self, shown: &Shown) -> Vec<Box<dyn Widget>> {
        let actions = Rc::clone(&self.actions);
        let microphone = PopUpButton::new(
            &tr!("Microphone"),
            &shown.microphones,
            shown.microphone,
            move |index| actions.borrow_mut().push(Action::Microphone(index)),
        );
        let actions = Rc::clone(&self.actions);
        let titles: Vec<&str> = Format::ALL.iter().map(|format| format.title()).collect();
        let selected = Format::ALL
            .iter()
            .position(|format| *format == shown.format)
            .unwrap_or_default();
        let format = PopUpButton::new(&tr!("Format"), &titles, selected, move |index| {
            if let Some(format) = Format::ALL.get(index) {
                actions.borrow_mut().push(Action::Format(*format));
            }
        });
        let mut widgets = vec![row(vec![boxed(microphone), boxed(format)])];
        match shown.noise {
            Some(on) => {
                let actions = Rc::clone(&self.actions);
                widgets.push(boxed(Toggle::new(
                    &tr!("Reduce background noise"),
                    on,
                    move |on| actions.borrow_mut().push(Action::Noise(on)),
                )));
            }
            None => widgets.push(boxed(
                Label::new(&tr!(
                    "To reduce background noise, install gstreamer1.0-plugins-bad with Software."
                ))
                .secondary(),
            )),
        }
        widgets.push(boxed(self.button(&tr!("Record"), Action::Record).primary()));
        widgets
    }

    fn recording(&mut self, shown: &Shown, length: Duration) -> Vec<Box<dyn Widget>> {
        let time = Label::heading(&status(shown.going, length, shown.marks));
        self.time = Some(time.id());
        let (title, action) = match shown.going {
            Going::Paused => (tr!("Resume"), Action::Resume),
            _ => (tr!("Pause"), Action::Pause),
        };
        vec![
            boxed(time),
            boxed(LevelIndicator::new(
                &tr!("Microphone level"),
                Rc::clone(&self.level),
            )),
            row(vec![
                boxed(self.button(&title, action)),
                boxed(self.button(&tr!("Add Mark"), Action::Mark)),
                boxed(self.button(&tr!("Stop"), Action::Stop).primary()),
            ]),
            boxed(
                Label::new(&tr!(
                    "Recording goes on when the window is closed. A notification says so."
                ))
                .secondary(),
            ),
        ]
    }

    fn field(&self, label: &str, text: &str) -> Box<dyn Widget> {
        let field = TextField::new(label, text, |_| {}).named(label, None);
        self.fields.borrow_mut().push(field.id());
        boxed(field)
    }

    fn editor(&self, editing: &Editing) -> Box<dyn Widget> {
        let mut fields: Vec<Box<dyn Widget>> = match editing {
            Editing::Rename { name, .. } => vec![self.field(&tr!("Name"), name)],
            Editing::Trim {
                from, to, format, ..
            } => {
                let actions = Rc::clone(&self.actions);
                let titles: Vec<&str> = Format::ALL.iter().map(|format| format.title()).collect();
                let selected = Format::ALL
                    .iter()
                    .position(|known| known == format)
                    .unwrap_or_default();
                vec![
                    self.field(&tr!("From"), from),
                    self.field(&tr!("To"), to),
                    boxed(PopUpButton::new(
                        &tr!("Format"),
                        &titles,
                        selected,
                        move |index| {
                            if let Some(format) = Format::ALL.get(index) {
                                let choose = Action::Choose(*format, Vec::new());
                                actions.borrow_mut().push(choose);
                            }
                        },
                    )),
                ]
            }
        };
        let save = match editing {
            Editing::Rename { .. } => tr!("Rename"),
            Editing::Trim { .. } => tr!("Save Copy"),
        };
        fields.push(boxed(self.button(&tr!("Cancel"), Action::Cancel).cancel()));
        fields.push(boxed(
            self.button(&save, Action::Save(Vec::new())).primary(),
        ));
        row(fields)
    }

    fn list(&self, shown: &Shown) -> Vec<Box<dyn Widget>> {
        if shown.rows.is_empty() {
            return vec![boxed(
                Label::new(&tr!("Your recordings appear here.")).secondary(),
            )];
        }
        shown
            .rows
            .iter()
            .map(|recording| {
                let id = recording.id;
                let mut parts = vec![
                    boxed(Label::new(&recording.name)),
                    boxed(Label::new(&recording.detail).secondary()),
                ];
                match shown.editing.as_ref().filter(|editing| editing.id() == id) {
                    Some(editing) => parts.push(self.editor(editing)),
                    None => parts.push(row(vec![
                        boxed(self.button(&tr!("Play"), Action::Open(id))),
                        boxed(self.button(&tr!("Rename…"), Action::Rename(id))),
                        boxed(self.button(&tr!("Trim…"), Action::Trim(id))),
                        boxed(self.button(&tr!("Show in Files"), Action::Reveal(id))),
                    ])),
                }
                column(4.0, parts)
            })
            .collect()
    }

    fn page(&mut self, shown: &Shown, length: Duration) -> Box<dyn Widget> {
        self.time = None;
        self.fields.borrow_mut().clear();
        let mut widgets = match shown.going {
            Going::Idle => self.controls(shown),
            Going::Recording | Going::Paused => self.recording(shown, length),
        };
        if let Some(problem) = &shown.problem {
            widgets.push(boxed(Label::new(problem)));
        }
        widgets.push(boxed(Label::heading(&tr!("Recordings"))));
        widgets.extend(self.list(shown));
        boxed(Stack::new(Axis::Vertical, SPACING, PADDING, widgets))
    }
}

/// The time `text` gives as `1:05`, `65` seconds or `1:02:03`.
pub fn parse_time(text: &str) -> Option<Duration> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let (last, rest) = parts.split_last()?;
    let seconds: f64 = last.parse().ok().filter(|seconds: &f64| *seconds >= 0.0)?;
    if !rest.is_empty() && seconds >= 60.0 {
        return None;
    }
    let whole = rest.iter().try_fold(0u64, |total, part| {
        let value: u64 = part.parse().ok()?;
        (value < 60 || total == 0).then_some(total * 60 + value)
    })?;
    Some(Duration::from_secs(whole * 60) + Duration::try_from_secs_f64(seconds).ok()?)
}

impl bande_app::View for Panel {
    fn scene(&mut self, window: &mut Window) -> Scene {
        bande_app::View::scene(&mut self.ui, window)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        bande_app::View::event(&mut self.ui, window, event)
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.ui.set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.ui.set_window_active(active);
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        Some(self.ui.accessibility())
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.ui.text_input_area()
    }
}

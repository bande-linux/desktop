mod description;
mod reader;

use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use accesskit::{Action, ActionRequest, Live, Node, Role as AccessRole, TreeUpdate};
use bande_l10n::tr;
use bande_toolkit::ui::Axis;
use bande_toolkit::ui::{
    Button, Context, Event, FreeLayout, Label, Size, Stack, Ui, Widget, WidgetId,
};
use bande_toolkit::{
    App, Color, Edges, Item, KeyboardFocus, LayerKind, LayerOptions, Rect, Role, Scene, TextSystem,
    Window, WindowError, WindowEvent, run,
};
use rustix::process::{DumpableBehavior, set_dumpable_behavior};
use sha2::{Digest, Sha256};

use crate::description::{Description, visible, visible_line};
use crate::reader::{Block, Reader};

const NAMESPACE: &str = "bande-approval";
const STILL_FOR: Duration = Duration::from_secs(1);
const WITHDRAWN_AFTER: Duration = Duration::from_secs(60);
const READ_WITHIN: Duration = Duration::from_secs(10);
const MOST_DESCRIBED: usize = 16 * 1024 * 1024;
const WIDEST: f32 = 560.0;
const MARGIN: f32 = 32.0;
const SPACING: f32 = 12.0;
const PADDING: f32 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Allow,
    Deny,
    Stop,
}

struct Request {
    channel: UnixStream,
    from: PathBuf,
}

fn request() -> Option<Request> {
    let mut arguments = std::env::args().skip(1);
    let mut channel: Option<RawFd> = None;
    let mut from = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--channel" => channel = arguments.next()?.parse().ok(),
            "--from" => from = arguments.next().map(PathBuf::from),
            _ => return None,
        }
    }
    let channel = channel.filter(|fd| *fd > 2)?;
    // SAFETY: the compositor starts this program with the question's channel open at this
    // number, and nothing else in this process owns it.
    let channel = unsafe { OwnedFd::from_raw_fd(channel) };
    Some(Request {
        channel: UnixStream::from(channel),
        from: from?,
    })
}

fn read_description(channel: &mut UnixStream) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + READ_WITHIN;
    let mut line = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        channel.set_read_timeout(Some(left))?;
        let read = channel.read(&mut buffer)?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        line.extend_from_slice(&buffer[..read]);
        if let Some(end) = line.iter().position(|byte| *byte == b'\n') {
            line.truncate(end);
            return Ok(line);
        }
        if line.len() > MOST_DESCRIBED {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn program_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

struct Status {
    label: Label,
    ready: bool,
}

impl Widget for Status {
    fn id(&self) -> WidgetId {
        self.label.id()
    }

    fn measure(&mut self, cx: &mut Context, available: Size) -> Size {
        self.label.measure(cx, available)
    }

    fn place(&mut self, cx: &mut Context, frame: Rect) {
        self.label.place(cx, frame);
    }

    fn frame(&self) -> Rect {
        self.label.frame()
    }

    fn paint(&self, cx: &Context, items: &mut Vec<Item>) {
        self.label.paint(cx, items);
    }

    fn access(&self, cx: &Context) -> Node {
        let mut node = self.label.access(cx);
        node.set_live(match self.ready {
            true => Live::Assertive,
            false => Live::Polite,
        });
        node
    }
}

struct AllowButton(Button);

impl Widget for AllowButton {
    fn id(&self) -> WidgetId {
        self.0.id()
    }

    fn measure(&mut self, cx: &mut Context, available: Size) -> Size {
        self.0.measure(cx, available)
    }

    fn place(&mut self, cx: &mut Context, frame: Rect) {
        self.0.place(cx, frame);
    }

    fn frame(&self) -> Rect {
        self.0.frame()
    }

    fn paint(&self, cx: &Context, items: &mut Vec<Item>) {
        self.0.paint(cx, items);
    }

    fn access(&self, cx: &Context) -> Node {
        let mut node = self.0.access(cx);
        node.remove_action(Action::Click);
        node
    }

    fn handle(&mut self, cx: &mut Context, event: &Event) -> bool {
        self.0.handle(cx, event)
    }

    fn accepts_focus(&self, cx: &Context) -> bool {
        self.0.accepts_focus(cx)
    }

    fn focuses_on_click(&self) -> bool {
        self.0.focuses_on_click()
    }
}

struct Card {
    id: WidgetId,
    title: String,
    content: [Box<dyn Widget>; 1],
    answered: Rc<Cell<bool>>,
    frame: Rect,
}

impl Widget for Card {
    fn id(&self) -> WidgetId {
        self.id
    }

    fn measure(&mut self, cx: &mut Context, available: Size) -> Size {
        let width = WIDEST.min(available.width - 2.0 * MARGIN).max(1.0);
        let height = (available.height - 2.0 * MARGIN).max(1.0);
        let measured = self.content[0].measure(cx, Size::new(width, height));
        Size::new(width, measured.height.min(height))
    }

    fn place(&mut self, cx: &mut Context, frame: Rect) {
        self.frame = frame;
        self.content[0].place(cx, frame);
    }

    fn frame(&self) -> Rect {
        self.frame
    }

    fn paint(&self, cx: &Context, items: &mut Vec<Item>) {
        self.content[0].paint(cx, items);
    }

    fn access(&self, _cx: &Context) -> Node {
        let mut node = Node::new(AccessRole::AlertDialog);
        node.set_label(self.title.clone());
        node.set_modal();
        node
    }

    fn dismissed(&self) -> bool {
        self.answered.get()
    }

    fn children(&self) -> &[Box<dyn Widget>] {
        &self.content
    }

    fn children_mut(&mut self) -> &mut [Box<dyn Widget>] {
        &mut self.content
    }
}

struct Prompt {
    ui: Ui,
    channel: UnixStream,
    allow_line: String,
    choice: Rc<RefCell<Option<Answer>>>,
    answered: Rc<Cell<bool>>,
    reader: WidgetId,
    allow: WidgetId,
    status: WidgetId,
    shown_since: Option<Instant>,
    quiet_since: Option<Instant>,
    typed_at: Option<Instant>,
    offset: f32,
    size: (u32, u32),
    ready: bool,
    done: bool,
}

impl Prompt {
    fn read_to_the_end(&mut self) -> (bool, f32) {
        self.ui
            .widget_as::<Reader>(self.reader)
            .map_or((false, 0.0), |reader| {
                (reader.is_read_to_the_end(), reader.offset())
            })
    }

    fn fits(&mut self) -> bool {
        let (width, height) = (self.size.0 as f32, self.size.1 as f32);
        let inside = |frame: Rect| {
            frame.x >= 0.0
                && frame.y >= 0.0
                && frame.x + frame.width <= width
                && frame.y + frame.height <= height
        };
        let reader = self
            .ui
            .widget_as::<Reader>(self.reader)
            .map(|reader| reader.frame());
        let allow = self
            .ui
            .widget_as::<AllowButton>(self.allow)
            .map(|allow| allow.frame());
        reader
            .zip(allow)
            .is_some_and(|(reader, allow)| inside(reader) && inside(allow))
    }

    fn settle_readiness(&mut self, now: Instant) -> bool {
        let (read, offset) = self.read_to_the_end();
        let read = read && self.fits();
        if offset != self.offset {
            self.offset = offset;
            if self.shown_since.is_some() {
                self.shown_since = Some(now);
            }
        }
        let ready = read
            && self
                .shown_since
                .is_some_and(|since| now.saturating_duration_since(since) >= STILL_FOR);
        if ready == self.ready {
            return false;
        }
        self.ready = ready;
        if let Some(allow) = self.ui.widget_as::<AllowButton>(self.allow) {
            allow.0.set_enabled(ready);
        }
        let said = match ready {
            true => tr!("Allow is available."),
            false => tr!("Allow is available once you have read to the end."),
        };
        self.say(&said, ready);
        true
    }

    fn say(&mut self, said: &str, urgent: bool) {
        if let Some(status) = self.ui.widget_as::<Status>(self.status) {
            status.ready = urgent;
            status.label.set_text(said);
        }
    }

    fn reply(&mut self, answer: Answer) {
        let line = match answer {
            Answer::Allow => format!("{}\n", self.allow_line),
            Answer::Deny => "deny\n".to_owned(),
            Answer::Stop => "stop\n".to_owned(),
        };
        if let Err(error) = self.channel.write_all(line.as_bytes()) {
            tracing::warn!("cannot give the answer: {error}");
        }
        self.answered.set(true);
        self.done = true;
    }

    fn settle_choice(&mut self, hurried: bool) -> bool {
        let Some(answer) = self.choice.borrow_mut().take() else {
            return false;
        };
        match (answer, self.ready, hurried) {
            (Answer::Allow, false, _) => false,
            (Answer::Allow, true, true) => {
                self.say(&tr!("Take a moment, then press Allow again."), true);
                true
            }
            _ => {
                self.reply(answer);
                true
            }
        }
    }

    fn perform(&mut self, request: &ActionRequest) -> bool {
        let before = self.ui.focus();
        let performed = self.ui.perform(request);
        if self.ui.focus() == Some(self.allow) && before != Some(self.allow) {
            match before {
                Some(before) => self.ui.set_focus(before),
                None => self.ui.clear_focus(),
            }
        }
        performed
    }
}

impl App for Prompt {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let size = window.size();
        if size != self.size {
            self.size = size;
            if self.shown_since.is_some() {
                self.shown_since = Some(Instant::now());
            }
        }
        let mut scene = self.ui.scene(size.0, size.1);
        scene.background = Color::TRANSPARENT;
        if self.settle_readiness(Instant::now()) {
            window.request_redraw();
        }
        scene
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) {
        let now = Instant::now();
        let mut hurried = false;
        let changed = match event {
            WindowEvent::Input(input) => {
                if self.quiet_since.is_some() {
                    self.quiet_since = Some(now);
                }
                if matches!(input, Event::Key { .. } | Event::Commit(_)) {
                    hurried = self
                        .typed_at
                        .is_some_and(|at| now.saturating_duration_since(at) < STILL_FOR);
                    self.typed_at = Some(now);
                }
                self.ui.handle(&input)
            }
            WindowEvent::Accessibility(request) => self.perform(&request),
            WindowEvent::Focus(focused) => {
                self.shown_since = focused.then_some(now);
                self.quiet_since = focused.then_some(now);
                self.ui.set_window_active(focused)
            }
            WindowEvent::AppearanceChanged(appearance) => {
                self.ui.set_appearance(appearance);
                true
            }
            _ => false,
        };
        let settled = self.settle_readiness(now);
        let chosen = self.settle_choice(hurried);
        if settled || chosen || changed {
            window.request_redraw();
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.channel.as_fd()]
    }

    fn source_ready(&mut self, _window: &mut Window, _index: usize) {
        let mut buffer = [0u8; 64];
        match self.channel.read(&mut buffer) {
            Ok(0) => self.done = true,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => {
                tracing::warn!("the question's channel broke: {error}");
                self.done = true;
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        let ready_at = self
            .shown_since
            .filter(|_| !self.ready)
            .map(|since| since + STILL_FOR);
        let withdrawn_at = self.quiet_since.map(|since| since + WITHDRAWN_AFTER);
        [ready_at, withdrawn_at, self.ui.deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    fn tick(&mut self, window: &mut Window, now: Instant) {
        if self
            .quiet_since
            .is_some_and(|since| now.saturating_duration_since(since) >= WITHDRAWN_AFTER)
        {
            tracing::info!("the question was not answered in time");
            self.done = true;
        }
        self.settle_readiness(now);
        window.request_redraw();
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn should_close(&mut self, _window: &mut Window) -> bool {
        self.done = true;
        true
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.ui.accessibility())
    }
}

fn card(
    described: &Description,
    from: &Path,
    choice: &Rc<RefCell<Option<Answer>>>,
    answered: &Rc<Cell<bool>>,
) -> (Card, WidgetId, WidgetId, WidgetId) {
    let title = visible_line(&described.summary);
    let asker = match &described.agent {
        Some(agent) => tr!(
            "The agent “{agent}” asks for this.",
            agent = visible_line(agent)
        ),
        None => tr!("A program asks for this."),
    };
    let mut lines: Vec<Box<dyn Widget>> = vec![
        Box::new(Label::heading(&title)),
        Box::new(Label::new(&asker)),
        Box::new(
            Label::new(&tr!(
                "{program} does it.",
                program = visible_line(&program_name(from))
            ))
            .secondary(),
        ),
    ];
    if described.foreign {
        lines.push(Box::new(Label::new(&tr!(
            "This agent can read what other people wrote, and they may have led it to ask."
        ))));
    }
    let blocks = described
        .rows
        .iter()
        .map(|row| Block {
            label: visible(&row.label),
            value: visible(&row.value),
            warns: row.kind == "loss",
        })
        .collect();
    let reader = Reader::new(&tr!("What it does"), blocks);
    let reader_id = reader.id();
    lines.push(Box::new(reader));
    let status = Status {
        label: Label::new(&tr!("Allow is available once you have read to the end.")).secondary(),
        ready: false,
    };
    let status_id = status.id();
    lines.push(Box::new(status));
    let chooser = |answer: Answer| {
        let choice = Rc::clone(choice);
        move || {
            choice.borrow_mut().get_or_insert(answer);
        }
    };
    let mut buttons: Vec<Box<dyn Widget>> = Vec::new();
    if described.agent.is_some() {
        buttons.push(Box::new(
            Button::new(&tr!("Stop This Agent"), chooser(Answer::Stop)).quiet(),
        ));
    }
    buttons.push(Box::new(
        Button::new(&tr!("Deny"), chooser(Answer::Deny)).cancel(),
    ));
    let mut allow = Button::new(&tr!("Allow"), chooser(Answer::Allow));
    if described.is_critical() {
        allow = allow.destructive();
    }
    allow.set_enabled(false);
    let allow = AllowButton(allow);
    let allow_id = allow.id();
    buttons.push(Box::new(allow));
    lines.push(Box::new(
        Stack::new(Axis::Horizontal, 8.0, 0.0, buttons).trailing(),
    ));
    let content = Stack::new(Axis::Vertical, SPACING, PADDING, lines);
    let card = Card {
        id: WidgetId::next(),
        title,
        content: [Box::new(content)],
        answered: Rc::clone(answered),
        frame: Rect::default(),
    };
    (card, reader_id, allow_id, status_id)
}

fn ask(mut request: Request) -> Result<(), WindowError> {
    let line = match read_description(&mut request.channel) {
        Ok(line) => line,
        Err(error) => {
            tracing::warn!("cannot read the question: {error}");
            return Ok(());
        }
    };
    let described: Description = match serde_json::from_slice(&line) {
        Ok(described) => described,
        Err(error) => {
            tracing::warn!("the question is not one: {error}");
            return Ok(());
        }
    };
    if let Err(error) = request.channel.set_nonblocking(true) {
        tracing::warn!("cannot wait for the asker: {error}");
        return Ok(());
    }
    let mut window = Window::open(
        Role::Layer(LayerOptions {
            layer: LayerKind::Overlay,
            anchor: Edges::ALL,
            exclusive_zone: -1,
            keyboard: KeyboardFocus::Exclusive,
            namespace: NAMESPACE.to_owned(),
        }),
        (0, 0),
    )?;
    let appearance = window.appearance();
    let mut ui = Ui::new(
        Box::new(FreeLayout::new()),
        Context::new(TextSystem::new(), appearance.palette()),
    );
    ui.set_appearance(appearance);
    let choice = Rc::default();
    let answered = Rc::default();
    let (card, reader, allow, status) = card(&described, &request.from, &choice, &answered);
    ui.present_dialog(card);
    ui.set_focus(reader);
    let mut prompt = Prompt {
        ui,
        channel: request.channel,
        allow_line: format!("allow {}", hex(&Sha256::digest(&line))),
        choice,
        answered,
        reader,
        allow,
        status,
        shown_since: None,
        quiet_since: None,
        typed_at: None,
        offset: 0.0,
        size: (0, 0),
        ready: false,
        done: false,
    };
    run(&mut window, &mut prompt)
}

fn main() -> ExitCode {
    bande_log::init(NAMESPACE);
    if set_dumpable_behavior(DumpableBehavior::NotDumpable).is_err() {
        return ExitCode::FAILURE;
    }
    let Some(request) = request() else {
        tracing::error!("usage: {NAMESPACE} --channel <descriptor> --from <program>");
        return ExitCode::FAILURE;
    };
    match ask(request) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

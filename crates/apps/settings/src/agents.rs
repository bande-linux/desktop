use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use bande_app::choose_folder;
use bande_datetime::local_zone;
use bande_l10n::tr;
use bande_settings_panes::PaneId;
use bande_toolkit::ui::{Axis, Button, PopUpButton, Stack, TextField, TextView, Toggle, Widget};
use bande_toolkit::{Spacing, TextRole};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::json;
use zbus::blocking::{Connection, Proxy};

use crate::follow::{Update, Updates, spawn};
use crate::forget::Forget;
use crate::pages::{Widgets, boxed, muted_row};
use crate::view::{Anchor, Detail, Intent, SettingsView, intent};
use crate::widgets::{Caption, Card, Header, Row, Text, Tone};

const BUS: &str = "org.bande.Agents";
const SANDBOX: &str = "/usr/bin/bande-agent";
const BWRAP: &str = "/usr/bin/bwrap";
const MCP: &str = "/usr/bin/bande-mcp";
const SERVER: &str = "bande";
const PATH: &str = "/org/bande/Agents";
const LOGGED: u32 = 200;
const SHOWN_PER_AGENT: usize = 20;
const JSON_FONT_SIZE: f32 = 12.0;
const LEVELS: [&str; 3] = ["off", "read", "change"];
const NEW_NAME: &str = "new-agent-name";
const NEW_COMMAND: &str = "new-agent-command";
const ADD: &str = "add-agent";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Permission {
    pub set: String,
    pub title: String,
    pub reads: String,
    pub changes: Option<String>,
    pub folders: bool,
    pub level: String,
    pub ask: bool,
    pub foreign: bool,
    pub given: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Agent {
    pub name: String,
    pub command: String,
    pub sandboxed: bool,
    pub host: String,
    pub connected: bool,
    pub stopped: bool,
    pub permissions: Vec<Permission>,
}

/// One thing an agent did or asked for, as the broker logged it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Logged {
    pub id: String,
    pub agent: String,
    pub made: i64,
    pub summary: String,
    pub asked: bool,
    pub outcome: String,
    #[serde(default)]
    pub receipt: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentsState {
    /// Whether agents can be added on this computer.
    pub installed: bool,
    /// Whether agents can run in a sandbox on this computer.
    pub sandbox: bool,
    pub agents: Vec<Agent>,
    pub log: Vec<Logged>,
    /// What the last Connect said.
    pub said: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentsCommand {
    Refresh,
    Add {
        name: String,
        command: String,
        sandboxed: bool,
        host: String,
    },
    Remove(String),
    Permit {
        agent: String,
        set: String,
        level: String,
        ask: bool,
        foreign: bool,
    },
    AddFolder(String),
    RemoveFolder(String, PathBuf),
    Connect(String),
    OpenInTerminal(String),
    Stop(String),
}

/// What is typed into Add Agent… before it is added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NewAgent {
    pub name: String,
    pub command: String,
    pub sandboxed: bool,
    pub host: String,
}

fn said(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(_, Some(message), _) => message.clone(),
        zbus::Error::FDO(error) => match error.as_ref() {
            zbus::fdo::Error::Failed(message) | zbus::fdo::Error::AccessDenied(message) => {
                message.clone()
            }
            _ => crate::failure::sentence(
                &zbus::Error::FDO(error.clone()),
                bande_l10n::text!("Agents"),
            ),
        },
        error => crate::failure::sentence(error, bande_l10n::text!("Agents")),
    }
}

fn installed(session: &Connection) -> bool {
    zbus::blocking::fdo::DBusProxy::new(session)
        .and_then(|bus| bus.list_activatable_names().map_err(zbus::Error::from))
        .is_ok_and(|names| names.iter().any(|name| name.as_str() == BUS))
}

fn can_sandbox() -> bool {
    Path::new(SANDBOX).exists() && Path::new(BWRAP).exists()
}

/// The agent's server as a client registers it: the same JSON `bande agent add` prints.
fn server_setup(name: &str) -> String {
    let server = json!({ "command": MCP, "args": ["--agent", name] });
    let whole = json!({ "mcpServers": { SERVER: server } });
    serde_json::to_string_pretty(&whole).unwrap_or_else(|_| whole.to_string())
}

fn read(agents: &Proxy<'_>) -> zbus::Result<(Vec<Agent>, Vec<Logged>)> {
    let listed: String = agents.call("Agents", &())?;
    let logged: String = agents.call("Log", &("", LOGGED))?;
    let parsed = |error: serde_json::Error| zbus::Error::Failure(error.to_string());
    Ok((
        serde_json::from_str(&listed).map_err(parsed)?,
        serde_json::from_str(&logged).map_err(parsed)?,
    ))
}

fn carry_out(
    session: &Connection,
    agents: &Proxy<'_>,
    command: &AgentsCommand,
) -> zbus::Result<Option<String>> {
    match command {
        AgentsCommand::Refresh => {}
        AgentsCommand::Add {
            name,
            command,
            sandboxed,
            host,
        } => agents
            .call_method("Add", &(name, command, sandboxed, host))
            .map(drop)?,
        AgentsCommand::Remove(name) => agents.call_method("Remove", &(name,)).map(drop)?,
        AgentsCommand::Permit {
            agent,
            set,
            level,
            ask,
            foreign,
        } => agents
            .call_method("Permit", &(agent, set, level, ask, foreign))
            .map(drop)?,
        AgentsCommand::AddFolder(name) => {
            let title = tr!("Choose a Folder for {agent}", agent = name.clone());
            if let Some(folder) = choose_folder(session, &title)? {
                agents
                    .call_method("AddFolder", &(name, folder.to_string_lossy().as_ref()))
                    .map(drop)?;
            }
        }
        AgentsCommand::RemoveFolder(name, folder) => agents
            .call_method("RemoveFolder", &(name, folder.to_string_lossy().as_ref()))
            .map(drop)?,
        AgentsCommand::Connect(name) => return agents.call("Connect", &(name,)).map(Some),
        AgentsCommand::OpenInTerminal(name) => {
            agents.call_method("OpenInTerminal", &(name,)).map(drop)?;
        }
        AgentsCommand::Stop(name) => agents.call_method("Stop", &(name,)).map(drop)?,
    }
    Ok(None)
}

fn follow_changes(session: &Connection, commands: Sender<AgentsCommand>) {
    let session = session.clone();
    spawn("agents-changed", move || {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(BUS)
            .and_then(|rule| rule.path(PATH))
            .and_then(|rule| rule.member("Changed"))
            .map(|rule| rule.build());
        let signals = rule
            .and_then(|rule| zbus::blocking::MessageIterator::for_match_rule(rule, &session, None));
        match signals {
            Ok(signals) => {
                for _ in signals {
                    if commands.send(AgentsCommand::Refresh).is_err() {
                        return;
                    }
                }
            }
            Err(error) => tracing::warn!("cannot follow changes of the agents: {error}"),
        }
    });
}

pub fn follow_agents(session: &Connection, updates: Updates) -> Sender<AgentsCommand> {
    let (sender, receiver) = mpsc::channel();
    let session = session.clone();
    let changes = sender.clone();
    spawn("agents", move || {
        if !installed(&session) {
            updates.send(Update::Agents(AgentsState::default()));
            return;
        }
        updates.send(Update::Agents(AgentsState {
            installed: true,
            sandbox: can_sandbox(),
            ..AgentsState::default()
        }));
        let agents = match Proxy::new(&session, BUS, PATH, BUS) {
            Ok(agents) => agents,
            Err(error) => {
                updates.send(Update::PaneFailed(PaneId::Agents, said_of(&error)));
                return;
            }
        };
        let mut following = false;
        while let Ok(first) = receiver.recv() {
            if !following {
                follow_changes(&session, changes.clone());
                following = true;
            }
            let mut said = None;
            for command in std::iter::once(first).chain(receiver.try_iter()) {
                match carry_out(&session, &agents, &command) {
                    Ok(Some(answer)) => said = Some(answer),
                    Ok(None) => {}
                    Err(error) => {
                        let message = said_of(&error);
                        if let AgentsCommand::Connect(_) = command {
                            said = Some(message);
                        } else {
                            updates.send(Update::PaneFailed(PaneId::Agents, message));
                        }
                    }
                }
            }
            let state = match read(&agents) {
                Ok((agents, log)) => AgentsState {
                    installed: true,
                    sandbox: can_sandbox(),
                    agents,
                    log,
                    said,
                },
                Err(error) => {
                    updates.send(Update::PaneFailed(PaneId::Agents, said_of(&error)));
                    continue;
                }
            };
            if !updates.send(Update::Agents(state)) {
                break;
            }
        }
    });
    sender
}

fn said_of(error: &zbus::Error) -> String {
    tracing::warn!("agents: {error}");
    said(error)
}

fn level_titles() -> [String; 3] {
    [tr!("Off"), tr!("Read"), tr!("Read and Change")]
}

impl SettingsView {
    fn agent_detail(agent: &Agent) -> String {
        let how = match agent.sandboxed {
            true => tr!("Runs in a sandbox"),
            false => tr!("Not in a sandbox: this is not a security boundary"),
        };
        match (agent.connected, agent.stopped) {
            (true, _) => format!("{} · {how}", tr!("Connected")),
            (false, true) => format!("{} · {how}", tr!("Stopped until you connect it")),
            (false, false) => how,
        }
    }

    pub(crate) fn agent_rows(&mut self) -> Widgets {
        let mut rows = Vec::new();
        for agent in self.agents.agents.clone() {
            let mut open = intent(&self.intents, Intent::OpenAgent);
            let name = agent.name.clone();
            let row = Row::new(
                Text::new(&agent.name, Tone::Primary),
                Some(boxed(bande_toolkit::ui::Label::new("›"))),
            )
            .detail(Text::new(&Self::agent_detail(&agent), Tone::Muted).caption())
            .on_activate(move || open(name.clone()));
            rows.push(self.item_row(format!("agent:{}", agent.name), row));
        }
        match self.new_agent.clone() {
            Some(form) => rows.extend(self.new_agent_rows(&form)),
            None => {
                let mut ask = intent(&self.intents, |()| Intent::AskNewAgent(true));
                let button = Button::new(&tr!("Add Agent…"), move || ask(()));
                self.anchors
                    .push((Anchor::Item(ADD.to_owned()), button.id()));
                let line = match self.agents.agents.is_empty() {
                    true => tr!(
                        "An agent is a program you choose that may use your apps, as far as you permit."
                    ),
                    false => tr!("Add another program that may use your apps"),
                };
                rows.push(boxed(Row::new(
                    Text::new(&line, Tone::Primary),
                    Some(boxed(button)),
                )));
            }
        }
        rows
    }

    fn new_agent_rows(&mut self, form: &NewAgent) -> Widgets {
        let mut rows = Vec::new();
        let mut name = intent(&self.intents, Intent::NewAgentName);
        let field = TextField::new(&tr!("Name"), &form.name, move |text| name(text.to_owned()))
            .without_text_checking();
        self.anchors
            .push((Anchor::Item(NEW_NAME.to_owned()), field.id()));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Name"), Tone::Primary),
            Some(boxed(field)),
        )));
        let mut command = intent(&self.intents, Intent::NewAgentCommand);
        let field = TextField::new(&tr!("Program or command"), &form.command, move |text| {
            command(text.to_owned())
        })
        .without_text_checking();
        self.anchors
            .push((Anchor::Item(NEW_COMMAND.to_owned()), field.id()));
        rows.push(boxed(
            Row::new(
                Text::new(&tr!("Program or command"), Tone::Primary),
                Some(boxed(field)),
            )
            .detail(
                Text::new(
                    &tr!("What starts the agent, as you would type it in a terminal."),
                    Tone::Muted,
                )
                .caption(),
            ),
        ));
        let toggle = self.agents.sandbox.then(|| {
            let sandboxed = intent(&self.intents, Intent::NewAgentSandboxed);
            let toggle = Toggle::new(&tr!("Run in a sandbox"), form.sandboxed, sandboxed);
            self.anchors
                .push((Anchor::Item("new-agent-sandbox".to_owned()), toggle.id()));
            boxed(toggle)
        });
        let detail = match form.sandboxed {
            _ if !self.agents.sandbox => tr!(
                "This computer can’t run agents in a sandbox yet, so an agent can do anything you can."
            ),
            true => {
                tr!("It sees only what you permit here, and reaches only the host its model is on.")
            }
            false => tr!(
                "It can do anything you can; what you permit here keeps it from mistakes, not from harm."
            ),
        };
        rows.push(boxed(
            Row::new(Text::new(&tr!("Run in a sandbox"), Tone::Primary), toggle)
                .detail(Text::new(&detail, Tone::Muted).caption()),
        ));
        if form.sandboxed {
            let mut host = intent(&self.intents, Intent::NewAgentHost);
            let field = TextField::new(&tr!("None"), &form.host, move |text| host(text.to_owned()))
                .without_text_checking();
            self.anchors
                .push((Anchor::Item("new-agent-host".to_owned()), field.id()));
            rows.push(boxed(
                Row::new(Text::new(&tr!("Host its model is on"), Tone::Primary), Some(boxed(field)))
                    .detail(
                        Text::new(
                            &tr!("Such as localhost:11434 for a model on this computer. What the agent reads goes there."),
                            Tone::Muted,
                        )
                        .caption(),
                    ),
            ));
        }
        let mut cancel = intent(&self.intents, |()| Intent::AskNewAgent(false));
        let mut add = intent(&self.intents, |()| Intent::AddAgent);
        let buttons = Stack::new(
            Axis::Horizontal,
            Spacing::S as f32,
            0.0,
            vec![
                boxed(Button::new(&tr!("Cancel"), move || cancel(())).cancel()),
                boxed(Button::new(&tr!("Add"), move || add(())).primary()),
            ],
        );
        rows.push(boxed(Row::new(
            Text::new(&tr!("You give it permissions next."), Tone::Muted).caption(),
            Some(boxed(buttons)),
        )));
        rows
    }

    pub(crate) fn ask_new_agent(&mut self, asking: bool) {
        let sandboxed = self.agents.sandbox;
        self.new_agent = asking.then(|| NewAgent {
            sandboxed,
            ..NewAgent::default()
        });
        self.agent_wanted = None;
        self.focus_next = Some(Anchor::Item(if asking { NEW_NAME } else { ADD }.to_owned()));
    }

    pub(crate) fn new_agent_field(&mut self, intent: Intent) {
        let Some(form) = self.new_agent.as_mut() else {
            return;
        };
        match intent {
            Intent::NewAgentName(name) => form.name = name,
            Intent::NewAgentCommand(command) => form.command = command,
            Intent::NewAgentHost(host) => form.host = host,
            Intent::NewAgentSandboxed(on) => form.sandboxed = on,
            _ => {}
        }
    }

    pub(crate) fn add_agent(&mut self) {
        let Some(form) = self.new_agent.clone() else {
            return;
        };
        self.clear_failure();
        let name = form.name.trim().to_owned();
        self.agent_wanted = Some(name.clone());
        self.commands
            .push(crate::follow::Command::Agents(AgentsCommand::Add {
                name,
                command: form.command,
                sandboxed: form.sandboxed,
                host: form.host,
            }));
    }

    /// Opens the page of an agent once it is listed, after it was added.
    pub(crate) fn take_agents(&mut self, mut state: AgentsState) {
        if state.said.is_none() {
            state.said = self.agents.said.take();
        }
        if let Some(name) = self.agent_wanted.clone()
            && state.agents.iter().any(|agent| agent.name == name)
        {
            self.agent_wanted = None;
            self.new_agent = None;
            self.open_agent(name);
        }
        if let Some(Detail::Agent(name)) = &self.detail
            && !state.agents.iter().any(|agent| &agent.name == name)
        {
            self.detail = None;
            self.focus_next = Some(Anchor::Item(ADD.to_owned()));
        }
        if let Some(form) = self.new_agent.as_mut()
            && !state.sandbox
        {
            form.sandboxed = false;
        }
        self.agents = state;
    }

    pub(crate) fn open_agent(&mut self, name: String) {
        self.clear_failure();
        self.forgetting = None;
        self.agents.said = None;
        self.detail = Some(Detail::Agent(name));
        self.focus_next = Some(Anchor::Back);
        *self.scroll.borrow_mut() = Default::default();
    }

    pub(crate) fn agent_command(&mut self, command: AgentsCommand) {
        self.clear_failure();
        self.agents.said = match &command {
            AgentsCommand::Connect(name) => Some(tr!("Starting {agent}…", agent = name.clone())),
            _ => None,
        };
        self.commands.push(crate::follow::Command::Agents(command));
    }

    fn permission_row(&mut self, agent: &Agent, permission: &Permission) -> Widgets {
        let mut rows = Vec::new();
        let titles = level_titles();
        let shown: Vec<String> = match permission.changes {
            Some(_) => titles.to_vec(),
            None => titles[..2].to_vec(),
        };
        let selected = LEVELS
            .iter()
            .position(|level| *level == permission.level)
            .unwrap_or_default()
            .min(shown.len() - 1);
        let (name, set, ask, foreign) = (
            agent.name.clone(),
            permission.set.clone(),
            permission.ask,
            permission.foreign,
        );
        let level = intent(&self.intents, move |at: usize| {
            Intent::Agent(AgentsCommand::Permit {
                agent: name.clone(),
                set: set.clone(),
                level: LEVELS.get(at).copied().unwrap_or("off").to_owned(),
                ask,
                foreign,
            })
        });
        let menu = PopUpButton::new(&permission.title, &shown, selected, level);
        let anchor = format!("permission:{}", permission.set);
        self.anchors.push((Anchor::Item(anchor), menu.id()));
        let mut controls: Widgets = vec![boxed(menu)];
        let on = permission.level != "off";
        if on && permission.changes.is_some() {
            let (name, set, level, foreign) = (
                agent.name.clone(),
                permission.set.clone(),
                permission.level.clone(),
                permission.foreign,
            );
            let asking = intent(&self.intents, move |on: bool| {
                Intent::Agent(AgentsCommand::Permit {
                    agent: name.clone(),
                    set: set.clone(),
                    level: level.clone(),
                    ask: on,
                    foreign,
                })
            });
            let toggle = Toggle::new(&tr!("Ask"), permission.ask, asking);
            self.anchors
                .push((Anchor::Item(format!("ask:{}", permission.set)), toggle.id()));
            controls.push(boxed(toggle));
        }
        let mut sentence = match (permission.level.as_str(), &permission.changes) {
            ("change", Some(changes)) => format!("{} {changes}", permission.reads),
            _ => permission.reads.clone(),
        };
        if on && permission.ask {
            sentence = format!("{sentence} {}", tr!("It may Ask for the rest, each time."));
        }
        if permission.folders {
            sentence = format!(
                "{sentence} {}",
                tr!("Whatever copies these folders elsewhere also copies what the agent writes.")
            );
        }
        let strangers = on && !agent.sandboxed && permission.set != "places";
        let title = match (strangers, permission.foreign) {
            (true, false) => tr!(
                "{permission}, not text from strangers",
                permission = permission.title.clone()
            ),
            (true, true) => tr!(
                "{permission}, with text from strangers",
                permission = permission.title.clone()
            ),
            (false, _) => permission.title.clone(),
        };
        let target = Forget::Strangers(agent.name.clone(), permission.set.clone());
        if self.forgetting.as_ref() == Some(&target) {
            rows.push(self.confirm_row(
                &tr!(
                    "Let {agent} read text from strangers in {permission}?",
                    agent = agent.name.clone(),
                    permission = permission.title.clone()
                ),
                &tr!(
                    "Text other people wrote then reaches a program that can do anything you can."
                ),
                &tr!("Turn On"),
            ));
        } else if strangers && !permission.foreign {
            let mut ask = intent(&self.intents, move |()| {
                Intent::AskForget(Some(target.clone()))
            });
            controls.push(boxed(Button::new(&tr!("Turn On…"), move || ask(()))));
        } else if strangers {
            let (name, set, level, ask) = (
                agent.name.clone(),
                permission.set.clone(),
                permission.level.clone(),
                permission.ask,
            );
            let mut turn_off = intent(&self.intents, move |()| {
                Intent::Agent(AgentsCommand::Permit {
                    agent: name.clone(),
                    set: set.clone(),
                    level: level.clone(),
                    ask,
                    foreign: false,
                })
            });
            controls.push(boxed(Button::new(&tr!("Turn Off"), move || turn_off(()))));
        }
        let row = Row::new(
            Text::new(&title, Tone::Primary),
            Some(boxed(Stack::new(
                Axis::Horizontal,
                Spacing::S as f32,
                0.0,
                controls,
            ))),
        )
        .detail(Text::new(&sentence, Tone::Muted).caption());
        rows.insert(0, boxed(row));
        if permission.folders && on {
            for folder in &permission.given {
                let (name, path) = (agent.name.clone(), folder.clone());
                let mut remove = intent(&self.intents, move |()| {
                    Intent::Agent(AgentsCommand::RemoveFolder(name.clone(), path.clone()))
                });
                let button = Button::new(&tr!("Remove"), move || remove(()));
                let row = Row::new(
                    Text::new(&folder.display().to_string(), Tone::Primary),
                    Some(boxed(button)),
                );
                rows.push(self.item_row(format!("folder:{}", folder.display()), row));
            }
            let name = agent.name.clone();
            let mut add = intent(&self.intents, move |()| {
                Intent::Agent(AgentsCommand::AddFolder(name.clone()))
            });
            let button = Button::new(&tr!("Add Folder…"), move || add(()));
            self.anchors
                .push((Anchor::Item("add-folder".to_owned()), button.id()));
            let line = match permission.given.is_empty() {
                true => tr!("No folder yet: add the folders it may use."),
                false => tr!("Another folder"),
            };
            rows.push(boxed(Row::new(
                Text::new(&line, Tone::Muted),
                Some(boxed(button)),
            )));
        }
        rows
    }

    pub(crate) fn logged_row(&mut self, entry: &Logged, with_agent: bool) -> Box<dyn Widget> {
        let formats = self.date_formats();
        let when = Timestamp::from_second(entry.made)
            .map(|made| formats.date_time(&made.to_zoned(local_zone()), true))
            .unwrap_or_default();
        let how = match (entry.asked, entry.outcome.as_str()) {
            (true, "denied") => Some(tr!("Asked; you chose Deny")),
            (true, "unanswered") => Some(tr!("Asked; not answered")),
            (true, "done") => Some(tr!("Asked; you chose Allow")),
            (true, "begun") => Some(tr!("Asked; waiting for your answer")),
            (_, "begun") => Some(tr!("Being done")),
            (_, "failed") => Some(tr!("Did not work")),
            (_, "interrupted") => Some(tr!("Stopped while it worked; it may be done in part")),
            _ => None,
        };
        let detail = [with_agent.then(|| entry.agent.clone()), how, Some(when)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let receipts = self.activity.as_deref().unwrap_or_default();
        let undoable = !entry.receipt.is_empty()
            && receipts
                .iter()
                .any(|receipt| receipt.receipt == entry.receipt);
        let control = undoable.then(|| {
            let mut undo = intent(&self.intents, Intent::UndoActivity);
            let receipt = entry.receipt.clone();
            boxed(
                Button::new(&tr!("Undo"), move || undo(receipt.clone()))
                    .tooltip(&tr!("Undo “{change}”", change = entry.summary.clone())),
            )
        });
        let row = Row::new(Text::new(&entry.summary, Tone::Primary), control)
            .detail(Text::new(&detail, Tone::Muted).caption());
        self.item_row(format!("logged:{}", entry.id), row)
    }

    pub(crate) fn agent_page(&mut self) -> Option<Widgets> {
        let Some(Detail::Agent(name)) = self.detail.clone() else {
            return None;
        };
        let agent = self
            .agents
            .agents
            .iter()
            .find(|agent| agent.name == name)?
            .clone();
        let mut page: Widgets = self.back_button(PaneId::Agents).into_iter().collect();
        page.push(boxed(Header::new(
            None,
            Text::new(&agent.name, Tone::Primary).role(TextRole::Title),
            &Self::agent_detail(&agent),
            None,
        )));
        let button = |view: &mut Self, label: String, anchor: &str, command: AgentsCommand| {
            let mut act = intent(&view.intents, move |()| Intent::Agent(command.clone()));
            let button = Button::new(&label, move || act(()));
            view.anchors
                .push((Anchor::Item(anchor.to_owned()), button.id()));
            boxed(button)
        };
        let target = Forget::Agent(agent.name.clone());
        let mut rows = Vec::new();
        if self.forgetting.as_ref() == Some(&target) {
            rows.push(self.confirm_row(
                &tr!("Remove “{agent}”?", agent = agent.name.clone()),
                &tr!("It is stopped and its permissions are gone. What it did stays in Activity, where you can still Undo it."),
                &tr!("Remove"),
            ));
        } else {
            let mut controls = vec![
                button(
                    self,
                    tr!("Connect"),
                    "agent-connect",
                    AgentsCommand::Connect(agent.name.clone()),
                ),
                button(
                    self,
                    tr!("Open in Terminal"),
                    "agent-terminal",
                    AgentsCommand::OpenInTerminal(agent.name.clone()),
                ),
            ];
            if agent.connected {
                controls.push(button(
                    self,
                    tr!("Stop"),
                    "agent-stop",
                    AgentsCommand::Stop(agent.name.clone()),
                ));
            }
            let mut ask = intent(&self.intents, move |()| {
                Intent::AskForget(Some(target.clone()))
            });
            controls.push(boxed(
                Button::new(&tr!("Remove…"), move || ask(())).destructive(),
            ));
            let line = self
                .agents
                .said
                .clone()
                .unwrap_or_else(|| tr!("Connect starts it once to see whether it answers."));
            rows.push(boxed(Row::new(
                Text::new(&line, Tone::Muted),
                Some(boxed(Stack::new(
                    Axis::Horizontal,
                    Spacing::S as f32,
                    0.0,
                    controls,
                ))),
            )));
        }
        page.push(boxed(Card::new(rows)));
        page.push(boxed(Caption::new(Text::label(&tr!("Use in a Client")))));
        let setup = server_setup(&agent.name);
        let mut copy = intent(&self.intents, Intent::CopyText);
        let copied = setup.clone();
        let button = Button::new(&tr!("Copy"), move || copy(copied.clone()));
        self.anchors
            .push((Anchor::Item("agent-copy".to_owned()), button.id()));
        let mut shown = TextView::document(&setup)
            .read_only()
            .borderless()
            .named(&tr!("Server settings"));
        shown.set_font(true, JSON_FONT_SIZE);
        page.push(boxed(Card::new(vec![
            boxed(Row::new(
                Text::new(
                    &tr!(
                        "Paste this into a client that speaks MCP to register {agent} as its server.",
                        agent = agent.name.clone()
                    ),
                    Tone::Muted,
                ),
                Some(boxed(button)),
            )),
            boxed(shown),
        ])));
        page.push(boxed(Caption::new(Text::label(&tr!("Permissions")))));
        let mut rows = Vec::new();
        for permission in &agent.permissions {
            rows.extend(self.permission_row(&agent, permission));
        }
        page.push(boxed(Card::new(rows)));
        page.push(boxed(Caption::new(Text::label(&tr!("Activity")))));
        let logged: Vec<Logged> = self
            .agents
            .log
            .iter()
            .filter(|entry| entry.agent == agent.name)
            .take(SHOWN_PER_AGENT)
            .cloned()
            .collect();
        let rows = match logged.is_empty() {
            true => vec![muted_row(&tr!(
                "What {agent} does and asks for appears here.",
                agent = agent.name.clone()
            ))],
            false => logged
                .iter()
                .map(|entry| self.logged_row(entry, false))
                .collect(),
        };
        page.push(boxed(Card::new(rows)));
        Some(page)
    }
}

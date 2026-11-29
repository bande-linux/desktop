use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use bande_l10n::tr;
use serde::{Deserialize, Serialize};

use crate::sets::{Level, SETS, set};

const NAME: usize = 80;
const COMMAND: usize = 4096;
const HOST: usize = 255;
const FILE: &str = "agents.json";
const HANDLE: usize = 16;
const HOUR: i64 = 3600;
/// The most changes an agent makes in an hour, so that its undos never push out the person's.
pub const CHANGES: u32 = 50;
/// The most bytes an agent sends to be written in an hour.
pub const BYTES: u64 = 64 * 1024 * 1024;

/// A folder the person let an agent reach, as the files owner names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub path: PathBuf,
    pub reference: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permission {
    pub set: String,
    pub level: Level,
    /// It may ask, each time, for what can only be allowed each time.
    pub ask: bool,
    /// It may read what others could have written.
    pub foreign: bool,
    #[serde(default)]
    pub folders: Vec<Folder>,
}

/// What an agent has done this hour, counted before it is answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Numbers {
    pub hour: i64,
    pub changes: u32,
    pub bytes: u64,
    pub denials: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    /// Names its log file; never shown.
    pub token: String,
    pub command: String,
    pub sandboxed: bool,
    pub host: String,
    pub permissions: Vec<Permission>,
    #[serde(default)]
    pub numbers: Numbers,
    #[serde(default)]
    pub stopped: bool,
}

impl Agent {
    pub fn permission(&self, id: &str) -> Option<&Permission> {
        self.permissions
            .iter()
            .find(|permission| permission.set == id)
    }

    fn permission_mut(&mut self, id: &str) -> &mut Permission {
        let at = match self.permissions.iter().position(|it| it.set == id) {
            Some(at) => at,
            None => {
                self.permissions.push(Permission {
                    set: id.to_owned(),
                    level: Level::Off,
                    ask: false,
                    foreign: self.sandboxed,
                    folders: Vec::new(),
                });
                self.permissions.len() - 1
            }
        };
        &mut self.permissions[at]
    }

    /// Counts one call, and refuses it when the hour's numbers are spent.
    pub fn count(&mut self, now: i64, changes: u32, bytes: u64) -> Result<(), String> {
        if now - self.numbers.hour >= HOUR {
            self.numbers = Numbers {
                hour: now,
                denials: self.numbers.denials,
                ..Numbers::default()
            };
        }
        let changes = self.numbers.changes.saturating_add(changes);
        let bytes = self.numbers.bytes.saturating_add(bytes);
        if changes > CHANGES || bytes > BYTES {
            return Err(tr!(
                "{agent} has changed as much as it may this hour. Try again later.",
                agent = self.name.clone()
            ));
        }
        self.numbers.changes = changes;
        self.numbers.bytes = bytes;
        Ok(())
    }
}

/// The agents the person added, kept in a file only they can read.
pub struct Agents {
    folder: PathBuf,
    pub list: Vec<Agent>,
}

pub fn private_folder(folder: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
}

/// Writes `contents` to `path` whole, readable by the person only.
pub fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("new");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

/// An unguessable handle.
pub fn handle() -> Result<String, String> {
    let mut bytes = [0u8; HANDLE];
    let mut filled = 0;
    while filled < bytes.len() {
        filled +=
            rustix::rand::getrandom(&mut bytes[filled..], rustix::rand::GetRandomFlags::empty())
                .map_err(|error| tr!("No handle can be made: {error}", error = error))?;
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn is_handle(text: &str) -> bool {
    text.len() == 2 * HANDLE
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_shown_line(text: &str, most: usize) -> bool {
    let count = text.chars().count();
    (1..=most).contains(&count)
        && text.trim() == text
        && !text.chars().any(|character| {
            character.is_control()
                || matches!(character, '\u{200e}' | '\u{200f}' | '\u{061c}')
                || ('\u{202a}'..='\u{202e}').contains(&character)
                || ('\u{2066}'..='\u{2069}').contains(&character)
        })
}

impl Agents {
    pub fn open(folder: PathBuf) -> io::Result<Self> {
        private_folder(&folder)?;
        let list: Vec<Agent> = match fs::read(folder.join(FILE)) {
            Ok(contents) => serde_json::from_slice(&contents)
                .map_err(|error| io::Error::other(format!("cannot read the agents: {error}")))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        if let Some(agent) = list.iter().find(|agent| !is_handle(&agent.token)) {
            return Err(io::Error::other(format!(
                "cannot read the agents: {} has no valid token",
                agent.name
            )));
        }
        Ok(Self { folder, list })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn save(&self) -> Result<(), String> {
        let contents = serde_json::to_vec_pretty(&self.list).map_err(|error| error.to_string())?;
        write_private(&self.folder.join(FILE), &contents).map_err(|error| {
            tracing::warn!("cannot keep the agents: {error}");
            tr!("Your agents cannot be saved: {error}", error = error)
        })
    }

    pub fn get(&self, name: &str) -> Result<&Agent, String> {
        self.list
            .iter()
            .find(|agent| agent.name == name)
            .ok_or_else(|| tr!("There is no agent called “{name}”.", name = name))
    }

    pub fn get_mut(&mut self, name: &str) -> Result<&mut Agent, String> {
        self.list
            .iter_mut()
            .find(|agent| agent.name == name)
            .ok_or_else(|| tr!("There is no agent called “{name}”.", name = name))
    }

    pub fn add(
        &mut self,
        name: &str,
        command: &str,
        sandboxed: bool,
        host: &str,
    ) -> Result<(), String> {
        if !is_shown_line(name, NAME) {
            return Err(tr!(
                "Give the agent a name of one line, at most 80 characters."
            ));
        }
        if self
            .list
            .iter()
            .any(|agent| agent.name.to_lowercase() == name.to_lowercase())
        {
            return Err(tr!(
                "There already is an agent called “{name}”.",
                name = name
            ));
        }
        if command.trim().is_empty() || command.len() > COMMAND || command.contains(['\0', '\n']) {
            return Err(tr!("Type the command that starts the agent, on one line."));
        }
        let host = host.trim();
        if host.len() > HOST
            || host.contains(|character: char| character.is_whitespace() || character == '/')
        {
            return Err(tr!(
                "Type the host its model is on, such as localhost:11434, or leave it empty."
            ));
        }
        self.list.push(Agent {
            name: name.to_owned(),
            token: handle()?,
            command: command.trim().to_owned(),
            sandboxed,
            host: host.to_owned(),
            permissions: Vec::new(),
            numbers: Numbers::default(),
            stopped: false,
        });
        self.save()
    }

    pub fn remove(&mut self, name: &str) -> Result<Agent, String> {
        let at = self
            .list
            .iter()
            .position(|agent| agent.name == name)
            .ok_or_else(|| tr!("There is no agent called “{name}”.", name = name))?;
        let agent = self.list.remove(at);
        self.save()?;
        Ok(agent)
    }

    pub fn permit(
        &mut self,
        name: &str,
        id: &str,
        level: Level,
        ask: bool,
        foreign: bool,
    ) -> Result<(), String> {
        if set(id).is_none() {
            return Err(tr!("There is no permission called “{name}”.", name = id));
        }
        let permission = self.get_mut(name)?.permission_mut(id);
        permission.level = level;
        permission.ask = ask;
        permission.foreign = foreign;
        self.save()
    }

    pub fn add_folder(&mut self, name: &str, folder: Folder) -> Result<(), String> {
        let Some(files) = SETS.iter().find(|set| set.folders) else {
            return Err(tr!("Folders cannot be given."));
        };
        let permission = self.get_mut(name)?.permission_mut(files.id);
        if !permission
            .folders
            .iter()
            .any(|kept| kept.path == folder.path)
        {
            permission.folders.push(folder);
        }
        self.save()
    }

    pub fn remove_folder(&mut self, name: &str, path: &Path) -> Result<(), String> {
        for permission in &mut self.get_mut(name)?.permissions {
            permission.folders.retain(|folder| folder.path != path);
        }
        self.save()
    }
}

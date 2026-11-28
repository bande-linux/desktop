use std::collections::HashMap;

use bande_l10n::{Text, text};
use serde::{Deserialize, Serialize};
use zbus::zvariant::Value;

use crate::agents::Permission;

/// How much one permission lets an agent do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    #[default]
    Off,
    Read,
    Change,
}

impl Level {
    pub fn from_word(word: &str) -> Option<Self> {
        match word {
            "off" => Some(Self::Off),
            "read" => Some(Self::Read),
            "change" => Some(Self::Change),
            _ => None,
        }
    }
}

/// A set of domains that the person permits together.
pub struct Set {
    pub id: &'static str,
    pub title: Text,
    pub domains: &'static [&'static str],
    pub reads: Text,
    /// What changing adds; `None` where the set can only be read.
    pub changes: Option<Text>,
    /// Whether it is kept to folders the person chose.
    pub folders: bool,
}

const ASKED: [&str; 3] = ["send", "disrupt", "critical"];

pub const SETS: [Set; 17] = [
    Set {
        id: "files",
        title: text!("Files"),
        domains: &[
            "files",
            "archives",
            "documents",
            "spreadsheets",
            "presentations",
        ],
        reads: text!("May see the names and content of the files in these folders."),
        changes: Some(text!(
            "May also make, move and change files there, and put them in the Trash."
        )),
        folders: true,
    },
    Set {
        id: "photos",
        title: text!("Photos"),
        domains: &["photos"],
        reads: text!("May see your pictures and when they were taken."),
        changes: Some(text!("May also make copies, albums and favourites.")),
        folders: false,
    },
    Set {
        id: "places",
        title: text!("Places in Photos"),
        domains: &["places"],
        reads: text!("May see where your pictures were taken."),
        changes: None,
        folders: false,
    },
    Set {
        id: "notes",
        title: text!("Notes"),
        domains: &["notes"],
        reads: text!("May read your notes."),
        changes: Some(text!("May also make and change notes.")),
        folders: false,
    },
    Set {
        id: "calendar",
        title: text!("Calendar"),
        domains: &["calendar"],
        reads: text!("May read your events."),
        changes: Some(text!("May also make and change events without guests.")),
        folders: false,
    },
    Set {
        id: "tasks",
        title: text!("Tasks"),
        domains: &["tasks"],
        reads: text!("May read your lists."),
        changes: Some(text!("May also make and change tasks.")),
        folders: false,
    },
    Set {
        id: "contacts",
        title: text!("Contacts"),
        domains: &["contacts"],
        reads: text!("May read the people in your contacts."),
        changes: Some(text!("May also ask to change them.")),
        folders: false,
    },
    Set {
        id: "mail",
        title: text!("Mail"),
        domains: &["mail"],
        reads: text!("May read your messages."),
        changes: Some(text!(
            "May also file and flag messages and write drafts; you send them."
        )),
        folders: false,
    },
    Set {
        id: "settings",
        title: text!("Settings"),
        domains: &["settings"],
        reads: text!("May read your settings."),
        changes: Some(text!(
            "May also change the settings that are safe to change."
        )),
        folders: false,
    },
    Set {
        id: "apps",
        title: text!("Apps and Windows"),
        domains: &["apps", "windows", "desktop", "terminal", "browser"],
        reads: text!("May see what is open and what is in front."),
        changes: Some(text!("May also arrange windows and open apps.")),
        folders: false,
    },
    Set {
        id: "media",
        title: text!("Music and Video"),
        domains: &["media", "music", "recordings"],
        reads: text!("May see what plays and your libraries."),
        changes: Some(text!("May also play and make playlists.")),
        folders: false,
    },
    Set {
        id: "clock",
        title: text!("Clock"),
        domains: &["clock"],
        reads: text!("May see your alarms and timers."),
        changes: Some(text!("May also make and change alarms and timers.")),
        folders: false,
    },
    Set {
        id: "computer",
        title: text!("This Computer"),
        domains: &[
            "session",
            "network",
            "devices",
            "print",
            "scanners",
            "disks",
            "processes",
            "software",
            "backups",
            "machines",
            "containers",
            "accounts",
        ],
        reads: text!("May see how this computer is and what its parts are called."),
        changes: Some(text!(
            "May also keep it awake and choose the printer that is used first."
        )),
        folders: false,
    },
    Set {
        id: "notices",
        title: text!("Notices"),
        domains: &["notifications", "clipboard"],
        reads: text!("May see the notices about what it may read."),
        changes: Some(text!(
            "May also show notices of its own and put one line on the clipboard."
        )),
        folders: false,
    },
    Set {
        id: "knowledge",
        title: text!("Calculator and Dictionary"),
        domains: &["calculator", "dictionary"],
        reads: text!("May calculate and look up words."),
        changes: Some(text!("May also open the answers for you.")),
        folders: false,
    },
    Set {
        id: "screen",
        title: text!("Screen and Sound"),
        domains: &["screen", "sharing", "camera", "speech"],
        reads: text!("May see whether the screen is shared or recorded."),
        changes: Some(text!("May also ask to share, record or speak.")),
        folders: false,
    },
    Set {
        id: "routines",
        title: text!("Routines"),
        domains: &["routines"],
        reads: text!("May see your routines."),
        changes: Some(text!("May also ask to make and change routines.")),
        folders: false,
    },
];

pub fn set(id: &str) -> Option<&'static Set> {
    SETS.iter().find(|set| set.id == id)
}

/// The set a domain is permitted in.
pub fn set_of(domain: &str) -> Option<&'static Set> {
    SETS.iter().find(|set| set.domains.contains(&domain))
}

/// The `domains` of the limits that `permissions` give: what owners read to keep an agent to
/// what it was permitted. Foreign text is left out where `foreign` says so.
pub fn domains(
    permissions: &[Permission],
    foreign: bool,
) -> HashMap<String, HashMap<String, Value<'static>>> {
    let mut domains = HashMap::new();
    for permission in permissions {
        let Some(set) = set(&permission.set) else {
            continue;
        };
        let mut effects = match permission.level {
            Level::Off => continue,
            Level::Read => vec!["read"],
            Level::Change => vec!["read", "change"],
        };
        if set.changes.is_none() {
            effects.retain(|effect| *effect == "read");
        }
        if foreign && permission.foreign && set.id != "places" {
            effects.push("read_foreign");
        }
        if permission.ask && set.changes.is_some() {
            effects.extend(ASKED);
        }
        let effects: Vec<String> = effects.into_iter().map(str::to_owned).collect();
        for domain in set.domains {
            let mut grant = HashMap::from([("effects".to_owned(), Value::from(effects.clone()))]);
            if set.folders {
                let within: Vec<String> = permission
                    .folders
                    .iter()
                    .map(|folder| folder.reference.clone())
                    .collect();
                grant.insert("within".to_owned(), Value::from(within));
            }
            domains.insert((*domain).to_owned(), grant);
        }
    }
    domains
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::SETS;

    const NOT_OFFERED: [&str; 2] = ["users", "reports"];

    #[test]
    fn every_domain_is_in_one_set_or_not_offered() {
        let pages = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../docs/architecture/intents/domains"
        );
        let mut domains = BTreeSet::new();
        for page in std::fs::read_dir(pages).unwrap() {
            let text = std::fs::read_to_string(page.unwrap().path()).unwrap();
            for line in text.lines() {
                if let Some(id) = line.strip_prefix("| `")
                    && let Some((domain, _)) = id.split_once('.')
                {
                    domains.insert(domain.to_owned());
                }
            }
        }
        let mut listed: Vec<&str> = SETS
            .iter()
            .flat_map(|set| set.domains.iter().copied())
            .filter(|domain| *domain != "places")
            .chain(NOT_OFFERED)
            .collect();
        listed.sort_unstable();
        let once = listed.len();
        listed.dedup();
        assert_eq!(listed.len(), once, "a domain is in two sets");
        assert_eq!(
            listed,
            domains.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }
}

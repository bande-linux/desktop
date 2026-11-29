use std::path::{Component, Path};

use bande_intents::{Client, Dict, Manifests, client::text};
use bande_l10n::tr;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::agents::Folder;

const FIND: &str = "files.find";
const PAGE: u32 = 100;

fn argument(value: Value<'_>) -> Result<OwnedValue, String> {
    OwnedValue::try_from(value).map_err(|error| error.to_string())
}

/// The folder at `path` as the files owner names it, found from the home folder down, so that
/// a permission holds the same reference the owner keeps an agent to. The home folder, what is
/// above it and what is outside it cannot be given.
pub fn folder(session: &Connection, manifests: &Manifests, path: &Path) -> Result<Folder, String> {
    let home = std::env::home_dir().ok_or_else(|| tr!("Your home folder is not known."))?;
    let below = path
        .strip_prefix(&home)
        .ok()
        .filter(|below| !below.as_os_str().is_empty())
        .ok_or_else(|| {
            tr!("Choose a folder inside your home folder; the home folder itself cannot be given.")
        })?;
    let (manifest, _) = manifests.intent(FIND).ok_or_else(|| {
        tr!("Files cannot be given now, since Bande’s file service is not installed.")
    })?;
    let client = Client::new(session);
    let mut within: Option<String> = None;
    for component in below.components() {
        let Component::Normal(name) = component else {
            return Err(tr!("Choose a folder by its own name, without links."));
        };
        let name = name.to_string_lossy();
        let mut arguments = Dict::new();
        arguments.insert("name".to_owned(), argument(Value::from(name.as_ref()))?);
        arguments.insert("kind".to_owned(), argument(Value::from("folder"))?);
        arguments.insert("recursive".to_owned(), argument(Value::from(false))?);
        if let Some(within) = &within {
            arguments.insert("within".to_owned(), argument(Value::from(within.as_str()))?);
        }
        let mut cursor = String::new();
        let found = loop {
            let page = client
                .find(&manifest.bus, FIND, &arguments, &cursor, PAGE)
                .map_err(|refusal| refusal.message)?;
            let found = page
                .things
                .iter()
                .find(|thing| text(thing, "name") == name)
                .map(|thing| text(thing, "reference").to_owned());
            cursor = page.cursor;
            if found.is_some() || cursor.is_empty() {
                break found;
            }
        };
        within = Some(found.ok_or_else(|| {
            tr!("“{folder}” cannot be given: hidden folders and what is in them are never shown to agents.", folder = path.display().to_string())
        })?);
    }
    let reference = within.ok_or_else(|| tr!("Choose a folder inside your home folder."))?;
    Ok(Folder {
        path: path.to_path_buf(),
        reference,
    })
}

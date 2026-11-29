use std::path::{Path, PathBuf};

use bande_fs::Trash;
use bande_intents::{Limits, Ref, Refusal, Store, Undo};
use bande_l10n::tr;
use bande_xdg::{percent_decode, percent_encode};
use zbus::blocking::Connection;

use crate::intents::{self, PutBack};
use crate::reach::{Reached, Scope};
use crate::tokens::{Seen, Tokens};

pub const DOMAIN: &str = "files";
pub const PLACE: &str = "place";
pub const CONTENT: &str = "content";
const REFERENCES: &str = "bande/files-intents";

/// The person's files.
pub struct Files {
    pub tokens: Tokens,
    pub trash: Trash,
    pub home: PathBuf,
    pub connection: Connection,
}

/// `path` as an undo keeps it.
pub fn written(path: &Path) -> String {
    percent_encode(path)
}

/// The path an undo kept.
pub fn read(text: &str) -> PathBuf {
    percent_decode(text)
}

impl Files {
    pub fn open(connection: &Connection) -> Result<Self, Refusal> {
        let nowhere = || Refusal::unavailable(tr!("There is no home folder"));
        let state = bande_xdg::state_home().ok_or_else(nowhere)?;
        let home = std::env::home_dir().ok_or_else(nowhere)?;
        let data = bande_xdg::data_home().ok_or_else(nowhere)?;
        let data = std::fs::canonicalize(&data).unwrap_or(data);
        Ok(Self {
            tokens: Tokens::open(&state.join(REFERENCES))?,
            trash: Trash::new(data.join("Trash"), rustix::process::getuid().as_raw()),
            home: std::fs::canonicalize(&home).unwrap_or(home),
            connection: connection.clone(),
        })
    }

    pub fn home_folder(&self) -> Result<Ref<intents::File>, Refusal> {
        let metadata = std::fs::symlink_metadata(&self.home)
            .map_err(|error| Refusal::unavailable(error.to_string()))?;
        self.references(&[Seen::new(self.home.clone(), metadata)])?
            .pop()
            .ok_or_else(|| Refusal::unavailable(tr!("There is no home folder")))
    }

    pub fn references(&self, seen: &[Seen]) -> Result<Vec<Ref<intents::File>>, Refusal> {
        Ok(self
            .tokens
            .of(seen)?
            .iter()
            .map(|token| Ref::new(token))
            .collect())
    }

    /// Exactly the file the token was last given to, wherever it is.
    fn unchanged(&self, reference: &Ref<intents::File>) -> Result<Option<Reached>, Refusal> {
        let Some(known) = self.settled(reference.token())? else {
            return Ok(None);
        };
        let same = std::fs::symlink_metadata(&known.path)
            .is_ok_and(|metadata| known.identity == Some(crate::tokens::Identity::of(&metadata)));
        match same {
            true => self.reach(reference, &anyone()).map(Some),
            false => Ok(None),
        }
    }

    fn those(
        &self,
        files: Vec<Ref<intents::File>>,
        which: impl Fn(&Reached) -> bool,
    ) -> Result<Vec<Ref<intents::File>>, Refusal> {
        let mut left = Vec::new();
        for file in files {
            if self
                .unchanged(&file)?
                .is_some_and(|reached| which(&reached))
            {
                left.push(file);
            }
        }
        Ok(left)
    }
}

/// The scope of what the owner itself looks at.
pub fn anyone() -> Scope {
    Scope::new(&Limits::default(), DOMAIN)
}

fn touching(undo: Undo, files: &[Ref<intents::File>], properties: &[&str]) -> Undo {
    files
        .iter()
        .fold(undo, |undo, file| undo.touching(file, properties))
}

impl Store for Files {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let reference = Ref::<intents::File>::parse(reference)
            .ok_or_else(|| Refusal::not_found(reference.to_owned()))?;
        let reached = self.reach(&reference, &anyone())?;
        properties
            .iter()
            .map(|property| match property.as_str() {
                PLACE => Ok(written(&reached.at.path)),
                _ => reached.content(),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|looks| looks.join("\n"))
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(trash) = undo.arguments::<intents::Trash>() {
            let left = self.those(trash.files.0, |file| {
                file.trashed.is_none() && !bande_fs::is_partial(&file.at.name.to_string_lossy())
            })?;
            return match left.is_empty() {
                true => Ok(None),
                false => {
                    let undo = Undo::by(intents::Trash {
                        files: bande_intents::Refs(left.clone()),
                    })?;
                    Ok(Some(touching(undo, &left, &[PLACE, CONTENT])))
                }
            };
        }
        if let Some(restore) = undo.arguments::<intents::Restore>() {
            let left = self.those(restore.files.0, |file| file.trashed.is_some())?;
            return match left.is_empty() {
                true => Ok(None),
                false => {
                    let undo = Undo::by(intents::Restore {
                        files: bande_intents::Refs(left.clone()),
                    })?;
                    Ok(Some(touching(undo, &left, &[PLACE])))
                }
            };
        }
        let Some(back) = undo.arguments::<PutBack>() else {
            return Ok(Some(undo));
        };
        let made = match back.made {
            Some(made) => self.unchanged(&made)?.map(|reached| reached.file),
            None => None,
        };
        let mut left = Vec::new();
        let mut places = Vec::new();
        for (file, place) in back.files.0.into_iter().zip(back.places.0) {
            let moved = self
                .unchanged(&file)?
                .is_some_and(|reached| reached.at.path != read(&place.0));
            if moved {
                left.push(file);
                places.push(place);
            }
        }
        if left.is_empty() && made.is_none() {
            return Ok(None);
        }
        let undo = Undo::by(PutBack {
            files: bande_intents::List(left.clone()),
            places: bande_intents::List(places),
            made,
        })?;
        Ok(Some(touching(undo, &left, &[PLACE])))
    }
}

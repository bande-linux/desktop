use bande_mail_core::accounts::Account;
use bande_mail_core::error::{Error, Result};
use bande_mail_core::imap::{Flag, Folder, Role, Selected, Session};

use crate::note::{self, Note};
use crate::store::{FolderState, Found, Store};

pub const ROOT: &str = "Notes";
const FETCH_BATCH: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub root: String,
    pub folders: Vec<Found>,
    pub trash: Option<String>,
}

fn leaf(folder: &Folder) -> &str {
    &folder.name
}

fn is_root(folder: &Folder) -> bool {
    let parent = folder
        .delimiter
        .and_then(|delimiter| folder.path.rsplit_once(delimiter))
        .map(|(parent, _)| parent);
    leaf(folder).eq_ignore_ascii_case(ROOT)
        && parent.is_none_or(|parent| parent.eq_ignore_ascii_case("INBOX"))
}

pub fn tree(folders: &[Folder]) -> Option<Tree> {
    let root = folders
        .iter()
        .filter(|folder| folder.selectable && is_root(folder))
        .min_by_key(|folder| folder.path.len())?;
    let mut tree = vec![Found {
        path: root.path.clone(),
        name: ROOT.to_owned(),
        depth: 0,
        shared: false,
    }];
    if let Some(delimiter) = root.delimiter {
        let prefix = format!("{}{delimiter}", root.path);
        tree.extend(
            folders
                .iter()
                .filter(|folder| folder.selectable && folder.path.starts_with(&prefix))
                .map(|folder| Found {
                    path: folder.path.clone(),
                    name: folder.name.clone(),
                    depth: folder.path[prefix.len()..].matches(delimiter).count() + 1,
                    shared: false,
                }),
        );
    }
    Some(Tree {
        root: root.path.clone(),
        folders: tree,
        trash: folders
            .iter()
            .find(|folder| folder.role == Some(Role::Trash))
            .map(|folder| folder.path.clone()),
    })
}

fn root_to_create(folders: &[Folder]) -> String {
    let nested = folders
        .iter()
        .filter(|folder| folder.role != Some(Role::Inbox))
        .all(|folder| {
            folder.delimiter.is_some_and(|delimiter| {
                folder
                    .path
                    .to_ascii_uppercase()
                    .starts_with(&format!("INBOX{delimiter}"))
            })
        });
    match (nested, folders.iter().find_map(|folder| folder.delimiter)) {
        (true, Some(delimiter)) if folders.len() > 1 => format!("INBOX{delimiter}{ROOT}"),
        _ => ROOT.to_owned(),
    }
}

pub fn find_tree(session: &mut Session) -> Result<Option<Tree>> {
    let folders = session.list()?;
    if let Some(tree) = tree(&folders) {
        return Ok(Some(tree));
    }
    match session.create(&root_to_create(&folders)) {
        Err(Error::Refused(text)) => {
            tracing::warn!("cannot create a Notes folder: {text}");
            Ok(None)
        }
        other => {
            other?;
            Ok(tree(&session.list()?))
        }
    }
}

fn mark_shared(session: &mut Session, folders: &mut [Found], own: &[&str]) -> Result<()> {
    let namespaces = match session.namespaces() {
        Err(Error::Refused(_) | Error::Protocol(_)) => None,
        namespaces => Some(namespaces?),
    };
    for folder in folders {
        folder.shared = namespaces
            .as_ref()
            .is_none_or(|namespaces| !namespaces.is_personal(&folder.path))
            || session.is_shared(&folder.path, own)?;
    }
    Ok(())
}

fn state_of(selected: &Selected) -> FolderState {
    FolderState {
        uid_validity: Some(selected.uid_validity),
        uid_next: selected.uid_next,
        present: Some(selected.exists),
        modseq: selected.highest_modseq,
    }
}

pub fn sync_account(
    session: &mut Session,
    store: &mut Store,
    account: &Account,
) -> Result<Option<bool>> {
    let Some(mut tree) = find_tree(session)? else {
        return Ok(None);
    };
    let login = account.user.split('@').next().unwrap_or(&account.user);
    mark_shared(
        session,
        &mut tree.folders,
        &[&account.user, login, &account.email],
    )?;
    store.replace_folders(account.id, &tree.folders)?;
    let mut changed = false;
    for folder in store
        .folders()?
        .into_iter()
        .filter(|folder| folder.account == account.id)
    {
        changed |= sync_folder(
            session,
            store,
            account,
            folder.id,
            &folder.path,
            tree.trash.as_deref(),
        )?;
    }
    Ok(Some(changed))
}

fn sync_folder(
    session: &mut Session,
    store: &Store,
    account: &Account,
    folder: i64,
    path: &str,
    trash: Option<&str>,
) -> Result<bool> {
    let selected = session.select(path)?;
    let known_state = store.folder_state(folder)?;
    if known_state.uid_validity != Some(selected.uid_validity) {
        if known_state.uid_validity.is_some() {
            store.start_over(folder)?;
        }
        let state = FolderState {
            uid_validity: Some(selected.uid_validity),
            ..FolderState::default()
        };
        store.set_folder_state(folder, state)?;
    }
    let removals = store.removals(folder)?;
    let dirty = store.dirty(folder)?;
    let unchanged = known_state == state_of(&selected);
    if unchanged && removals.is_empty() && dirty.is_empty() {
        return Ok(false);
    }
    for removal in &removals {
        let mut gone = false;
        if removal.uid_validity == selected.uid_validity {
            let removed = match (removal.trash, trash) {
                (true, Some(trash)) if trash != path => session.move_to(&[removal.uid], trash),
                _ => session.expunge(&[removal.uid]),
            };
            match removed {
                Err(Error::Refused(text)) => tracing::warn!("cannot remove a note: {text}"),
                other => {
                    other?;
                    gone = true;
                }
            }
        }
        store.removed(removal, gone)?;
    }
    let mut changed = !removals.is_empty();
    if !unchanged || !removals.is_empty() {
        changed |= fetch_changes(session, store, folder, &known_state, &selected)?;
    }
    let present = match selected.exists {
        0 => Vec::new(),
        _ => session.uids()?,
    };
    for stored in store.dirty(folder)? {
        let on_server = stored.uid.is_some_and(|uid| present.contains(&uid));
        let taken = store.uuid_taken(folder, &stored.note.uuid, stored.id)?;
        let uuid = match stored.uid.is_some() && !on_server && taken {
            true => note::new_uuid(),
            false => stored.note.uuid.clone(),
        };
        let written = Note {
            uuid: uuid.clone(),
            ..stored.note.clone()
        };
        let raw = note::write(&written, &account.name, &account.email);
        let uid = session.append(path, &[Flag::Seen], &raw)?;
        if let Some(base) = stored.uid.filter(|_| on_server) {
            session.expunge(&[base])?;
        }
        store.uploaded(&stored, &uuid, uid)?;
        changed = true;
    }
    let state = match changed {
        true => FolderState {
            uid_validity: Some(selected.uid_validity),
            ..FolderState::default()
        },
        false => state_of(&selected),
    };
    store.set_folder_state(folder, state)?;
    Ok(changed)
}

fn fetch_changes(
    session: &mut Session,
    store: &Store,
    folder: i64,
    known_state: &FolderState,
    selected: &Selected,
) -> Result<bool> {
    let mut server = match selected.exists {
        0 => Vec::new(),
        _ => session.uids()?,
    };
    server.sort_unstable();
    let known = store.known(folder)?;
    let mut gone = known
        .iter()
        .map(|(uid, _, _)| *uid)
        .filter(|uid| server.binary_search(uid).is_err())
        .collect::<Vec<_>>();
    let kept = known
        .iter()
        .map(|(uid, _, _)| *uid)
        .filter(|uid| server.binary_search(uid).is_ok())
        .collect::<Vec<_>>();
    if let (Some(since), Some(_)) = (known_state.modseq, selected.highest_modseq)
        && !kept.is_empty()
        && known_state.uid_validity == Some(selected.uid_validity)
    {
        gone.extend(
            session
                .fetch_flags(&kept, Some(since))?
                .into_iter()
                .filter(|fetched| fetched.flags.is_some_and(|flags| flags.deleted))
                .map(|fetched| fetched.uid),
        );
    }
    let added = server
        .iter()
        .filter(|uid| !known.iter().any(|(known, _, _)| known == *uid))
        .copied()
        .collect::<Vec<_>>();
    for batch in added.chunks(FETCH_BATCH) {
        for fetched in session.fetch_bodies(batch)? {
            let Some(raw) = fetched.body else {
                continue;
            };
            match note::read(&raw) {
                Some(note) => store.arrived(folder, fetched.uid, &note)?,
                None => tracing::info!("cannot read the note with UID {}", fetched.uid),
            }
        }
    }
    store.forget_clean(folder, &gone)?;
    Ok(!gone.is_empty() || !added.is_empty())
}

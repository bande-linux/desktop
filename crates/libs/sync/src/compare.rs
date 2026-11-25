//! The pure comparison: what is here, what is there and what both last agreed on, to what is to be
//! done. Nothing in it touches a file, a server or a clock.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;

use crate::model::{Digest, Record, ancestors, is_within, parent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Folder,
    File {
        /// Is it the version both sides agreed on?
        agreed: bool,
        /// Known for what is here.
        digest: Option<Digest>,
        /// Equal for one file under two names, where that is known.
        id: Option<String>,
    },
}

#[derive(Debug, Default)]
pub struct Side {
    pub items: BTreeMap<String, Node>,
    /// Nothing is said about these and what is under them.
    pub unknown: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Unknown,
    Absent,
    Folder,
    Agreed,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Both sides have the folder.
    Agree,
    /// Neither side is what was agreed on any more.
    Forget,
    MakeHere,
    MakeThere,
    /// The file here goes there, replacing the agreed version or nothing.
    Upload,
    /// The file there is fetched; what is done with it depends on its content.
    Take,
    RemoveHere,
    RemoveThere,
    RemoveFolderHere,
    RemoveFolderThere,
    /// Renames here, or there, to this path.
    MoveHere(String),
    MoveThere(String),
    /// A file and a folder have one name: what is here gets another.
    Aside,
}

#[derive(Debug, Default)]
pub struct Plan {
    /// In the order they are to be done in.
    pub actions: Vec<(String, Action)>,
    /// The server holds the name already, in another case: the one that is wanted and the one
    /// that is there.
    pub taken: Vec<(String, String)>,
    /// Something can only be decided when this is done.
    pub again: bool,
}

impl Side {
    fn state(&self, path: &str) -> State {
        let unknown = self.unknown.contains(path)
            || ancestors(path).any(|above| self.unknown.contains(above));
        if unknown || self.unknown.contains("") {
            return State::Unknown;
        }
        match self.items.get(path) {
            None => State::Absent,
            Some(Node::Folder) => State::Folder,
            Some(Node::File { agreed: true, .. }) => State::Agreed,
            Some(Node::File { agreed: false, .. }) => State::Changed,
        }
    }

    fn file(&self, path: &str) -> (Option<&Digest>, Option<&str>) {
        match self.items.get(path) {
            Some(Node::File { digest, id, .. }) => (digest.as_ref(), id.as_deref()),
            _ => (None, None),
        }
    }
}

pub fn within<'a, T>(
    map: &'a BTreeMap<String, T>,
    folder: &str,
) -> impl Iterator<Item = (&'a String, &'a T)> {
    let from = format!("{folder}/");
    let to = format!("{folder}0");
    map.range::<str, _>((Bound::Included(from.as_str()), Bound::Excluded(to.as_str())))
}

fn decide(record: Option<&Record>, here: State, there: State) -> Option<Action> {
    use Action::{
        Agree, Aside, Forget, MakeHere, MakeThere, RemoveFolderHere, RemoveFolderThere, RemoveHere,
        RemoveThere, Take, Upload,
    };
    use State::{Absent, Agreed, Changed, Folder, Unknown};
    Some(match (record, here, there) {
        (_, Unknown, _) | (_, _, Unknown) => return None,
        (None, Absent, Absent) => return None,
        (None, Folder, Folder) => Agree,
        (None, Folder, Absent) => MakeThere,
        (None, Absent, Folder) => MakeHere,
        (None, Agreed | Changed, Absent) => Upload,
        (None, Absent | Agreed | Changed, Agreed | Changed) => Take,
        (None, Folder, Agreed | Changed) | (None, Agreed | Changed, Folder) => Aside,

        (Some(Record::Folder), Folder, Folder) => return None,
        (Some(Record::Folder), Folder, Absent | Agreed | Changed) => RemoveFolderHere,
        (Some(Record::Folder), Absent | Agreed | Changed, Folder) => RemoveFolderThere,
        (Some(Record::Folder), _, _) => Forget,

        (Some(Record::File(_)), Agreed, Agreed) => return None,
        (Some(Record::File(_)), Changed, Agreed) => Upload,
        (Some(Record::File(_)), Agreed | Changed | Absent, Changed) => Take,
        (Some(Record::File(_)), Agreed, Absent | Folder) => RemoveHere,
        (Some(Record::File(_)), Absent | Folder, Agreed) => RemoveThere,
        (Some(Record::File(_)), Changed, Absent) => Upload,
        (Some(Record::File(_)), Absent, Absent | Folder)
        | (Some(Record::File(_)), Folder, Absent | Folder | Changed)
        | (Some(Record::File(_)), Changed, Folder) => Forget,
    })
}

fn keeps(action: &Action) -> bool {
    matches!(
        action,
        Action::Upload | Action::Take | Action::MakeHere | Action::MakeThere | Action::Aside
    )
}

fn pair_moves(
    records: &BTreeMap<String, Record>,
    here: &Side,
    there: &Side,
    decided: &mut BTreeMap<String, Action>,
) {
    let mut gone_here: HashMap<Digest, Vec<String>> = HashMap::new();
    let mut gone_there: HashMap<String, String> = HashMap::new();
    for (path, action) in decided.iter() {
        let Some(agreed) = records.get(path).and_then(Record::file) else {
            continue;
        };
        match action {
            Action::RemoveThere
                if here.state(path) == State::Absent && agreed.version.is_some() =>
            {
                gone_here
                    .entry(agreed.digest)
                    .or_default()
                    .push(path.clone());
            }
            Action::RemoveHere if there.state(path) == State::Absent => {
                let id = agreed
                    .version
                    .as_ref()
                    .and_then(|version| version.id.clone());
                if let Some(id) = id {
                    gone_there.insert(id, path.clone());
                }
            }
            _ => {}
        }
    }
    let mut moves = Vec::new();
    for (path, action) in decided.iter() {
        match action {
            Action::Upload if !records.contains_key(path) => {
                let from = here
                    .file(path)
                    .0
                    .and_then(|digest| gone_here.get_mut(digest));
                if let Some(from) = from.and_then(Vec::pop) {
                    moves.push((from, path.clone(), true));
                }
            }
            Action::Take if !records.contains_key(path) && here.state(path) == State::Absent => {
                let from = there.file(path).1.and_then(|id| gone_there.remove(id));
                if let Some(from) = from {
                    moves.push((from, path.clone(), false));
                }
            }
            _ => {}
        }
    }
    for (from, to, upload) in moves {
        decided.remove(&to);
        decided.insert(
            from,
            if upload {
                Action::MoveThere(to)
            } else {
                Action::MoveHere(to)
            },
        );
    }
}

fn settle_folders(
    records: &BTreeMap<String, Record>,
    here: &Side,
    there: &Side,
    decided: &mut BTreeMap<String, Action>,
) {
    let mut targets_here = BTreeSet::new();
    let mut targets_there = BTreeSet::new();
    for action in decided.values() {
        match action {
            Action::MoveHere(to) => targets_here.extend(ancestors(to).map(str::to_owned)),
            Action::MoveThere(to) => targets_there.extend(ancestors(to).map(str::to_owned)),
            _ => {}
        }
    }
    let folders = decided
        .iter()
        .filter(|(_, action)| {
            matches!(action, Action::RemoveFolderHere | Action::RemoveFolderThere)
        })
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    for path in folders.into_iter().rev() {
        let kept = within(decided, &path).any(|(_, action)| keeps(action));
        let removed_here = decided.get(&path) == Some(&Action::RemoveFolderThere);
        let instead = if removed_here {
            let wanted = kept || targets_there.contains(&path) || targets_here.contains(&path);
            match here.state(&path) {
                _ if !wanted => continue,
                State::Absent => Action::MakeHere,
                _ => Action::Aside,
            }
        } else {
            let wanted = kept || targets_here.contains(&path) || targets_there.contains(&path);
            match there.state(&path) {
                _ if !wanted => continue,
                State::Absent => Action::MakeThere,
                _ => Action::Aside,
            }
        };
        debug_assert!(records.contains_key(&path));
        decided.insert(path, instead);
    }
}

fn order(action: &Action) -> u8 {
    match action {
        Action::Forget | Action::Agree => 0,
        Action::Aside => 1,
        Action::MakeHere | Action::MakeThere => 2,
        Action::MoveHere(_) | Action::MoveThere(_) => 3,
        Action::RemoveHere | Action::RemoveThere => 4,
        Action::RemoveFolderHere | Action::RemoveFolderThere => 5,
        Action::Upload | Action::Take => 6,
    }
}

fn blocked_by<'a>(taken: &'a [(String, String)], path: &str) -> Option<&'a str> {
    taken
        .iter()
        .find(|(wanted, _)| is_within(path, wanted))
        .map(|(_, known)| known.as_str())
}

pub fn compare(
    records: &BTreeMap<String, Record>,
    here: &Side,
    there: &Side,
    there_ignores_case: bool,
) -> Plan {
    let paths = records
        .keys()
        .chain(here.items.keys())
        .chain(there.items.keys())
        .collect::<BTreeSet<_>>();
    let mut decided = BTreeMap::new();
    for path in paths {
        let action = decide(records.get(path), here.state(path), there.state(path));
        if let Some(action) = action {
            decided.insert(path.clone(), action);
        }
    }
    pair_moves(records, here, there, &mut decided);
    settle_folders(records, here, there, &mut decided);

    let mut plan = Plan::default();
    let asides = decided
        .iter()
        .filter(|(_, action)| **action == Action::Aside)
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    if !asides.is_empty() {
        plan.again = true;
        decided.retain(|path, action| {
            let target = match action {
                Action::MoveHere(to) | Action::MoveThere(to) => to.as_str(),
                _ => path.as_str(),
            };
            !asides
                .iter()
                .any(|aside| is_within(path, aside) || is_within(target, aside))
        });
    }

    let mut names = HashMap::new();
    if there_ignores_case {
        for path in there.items.keys().chain(&there.unknown) {
            names.insert(path.to_lowercase(), path.clone());
        }
    }
    let mut made_here = BTreeSet::new();
    let mut made_there = BTreeSet::new();
    for (path, action) in decided {
        let needs_here = match &action {
            Action::MakeHere | Action::Take => Some(path.as_str()),
            Action::MoveHere(to) => Some(to.as_str()),
            _ => None,
        };
        let needs_there = match &action {
            Action::MakeThere => Some(path.as_str()),
            Action::Upload if there.state(&path) == State::Absent => Some(path.as_str()),
            Action::MoveThere(to) => Some(to.as_str()),
            _ => None,
        };
        let placed = |side: &Side, made: &BTreeSet<String>, needs: Option<&str>| {
            needs.is_none_or(|path| {
                let parent = parent(path);
                parent.is_empty() || made.contains(parent) || side.state(parent) == State::Folder
            })
        };
        let blocker = needs_there.and_then(|to| blocked_by(&plan.taken, to));
        if let Some(blocker) = blocker {
            if matches!(&action, Action::MoveThere(_)) && is_within(&path, blocker) {
                plan.actions.push((path, Action::RemoveThere));
                plan.again = true;
            }
            continue;
        }
        if !placed(here, &made_here, needs_here) || !placed(there, &made_there, needs_there) {
            plan.again = true;
            continue;
        }
        if there_ignores_case && let Some(to) = needs_there {
            let own = matches!(&action, Action::MoveThere(_)).then_some(path.as_str());
            let known = names.get(&to.to_lowercase());
            if let Some(known) = known
                && known != to
                && Some(known.as_str()) != own
            {
                plan.again |= records.contains_key(known) && here.state(known) == State::Absent;
                plan.taken.push((to.to_owned(), known.clone()));
                continue;
            }
            names.insert(to.to_lowercase(), to.to_owned());
        }
        match action {
            Action::MakeHere => {
                made_here.insert(path.clone());
            }
            Action::MakeThere => {
                made_there.insert(path.clone());
            }
            _ => {}
        }
        plan.actions.push((path, action));
    }
    plan.actions
        .sort_by(|(one_path, one), (other_path, other)| {
            order(one).cmp(&order(other)).then_with(|| match one {
                Action::RemoveFolderHere | Action::RemoveFolderThere => other_path.cmp(one_path),
                _ => one_path.cmp(other_path),
            })
        });
    plan
}

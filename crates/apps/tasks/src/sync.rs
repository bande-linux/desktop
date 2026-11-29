use bande_dav::{Applied, Client, Error, Local, Offline, Synced, href_for, new_uid, sync_named};
use jiff::Timestamp;

use crate::intents::named;
use crate::store::{COLOURS, Library, ListInfo, TaskList, Unsent};
use crate::todo::TaskObject;

fn title(data: &str) -> String {
    TaskObject::parse(data).map_or_else(String::new, |task| named(&task.todo))
}

/// Pushes the list's changes and pulls what changed on the server. An edit the server refused
/// because the task changed there first is kept as a second task beside the server's version.
pub fn sync_list(client: &Client, list: &TaskList) -> Result<Synced, Error> {
    let url = list
        .info
        .url
        .as_deref()
        .ok_or_else(|| Error::NotFound(list.info.name.clone()))?;
    let items: Vec<Local<'_>> = list
        .items
        .iter()
        .map(|stored| Local {
            href: &stored.href,
            etag: stored.etag.as_deref(),
            data: &stored.data,
            pending: stored.pending,
        })
        .collect();
    let offline = Offline {
        collection: &list.info.id,
        url,
        ctag: list.info.ctag.as_deref(),
        sync_token: list.info.sync_token.as_deref(),
        items: &items,
    };
    Ok(sync_named(client, &offline, title, |data| {
        let uid = new_uid();
        let copy = TaskObject::parse(data)?.copied(&uid);
        Some((
            href_for(Some(url), &uid, "ics"),
            copy.to_ics(Timestamp::now()),
        ))
    }))
}

/// The lists an account's server has, in the colours known of them.
pub fn remote_lists(
    library: &Library,
    account: &str,
    lists: &[bande_dav::RemoteCalendar],
) -> Vec<ListInfo> {
    lists
        .iter()
        .enumerate()
        .map(|(index, list)| {
            let known = library
                .lists
                .iter()
                .find(|kept| kept.info.url.as_deref() == Some(list.url.as_str()))
                .map(|kept| kept.info.colour.as_str());
            let colour = known.unwrap_or(COLOURS[index % COLOURS.len()]);
            ListInfo::remote(account, list, colour)
        })
        .collect()
}

/// Takes the lists an account's server has; whether one is new or back, to sync it too.
pub fn take_lists(
    library: &mut Library,
    account: &str,
    lists: &[bande_dav::RemoteCalendar],
) -> bool {
    let infos = remote_lists(library, account, lists);
    library.set_lists(account, infos)
}

/// Marks what was sent of a list as sent; a name or colour changed since is still to send.
pub fn list_sent(library: &mut Library, list: &str, unsent: Unsent, name: &str, colour: &str) {
    if let Some(index) = library.list_index(list)
        && library.lists[index].info.unsent == Some(unsent)
    {
        let info = &mut library.lists[index].info;
        info.unsent = (info.name != name || info.colour != colour).then_some(Unsent::Rename);
        library.save(index);
    }
}

/// Applies a sync to the offline copy, keeping what was edited meanwhile.
pub fn apply(library: &mut Library, mut synced: Synced) -> Applied {
    let Some(index) = library.list_index(&synced.collection) else {
        return Applied::default();
    };
    let list = &mut library.lists[index];
    list.info.ctag = synced.ctag.take();
    list.info.sync_token = synced.sync_token.take();
    if let Some(shared) = synced.shared {
        list.info.shared = shared;
    }
    let applied = synced.merge_into(&mut list.items);
    library.save(index);
    applied
}

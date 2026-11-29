use std::cell::RefCell;
use std::path::{Path, PathBuf};

use bande_address_book::vcard::Birthday;
use bande_dav::{Cached, Trash, read_or_set_aside};
pub use bande_dav::{Pending, new_uid};
use bande_l10n::tr;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::ical::{CalendarObject, Event, Occurrence};

pub const ACCOUNTS_FILE: &str = "accounts.json";
const CALENDARS_DIR: &str = "calendars";
pub const LOCAL_ACCOUNT: &str = "local";
pub const BIRTHDAYS_CALENDAR: &str = "birthdays";
const PROGRAM: &str = "bande-calendar";

pub fn data_dir() -> PathBuf {
    bande_xdg::data_home()
        .unwrap_or_else(std::env::temp_dir)
        .join(PROGRAM)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountKind {
    Local,
    CalDav {
        server: String,
        user: String,
        home: String,
        #[serde(default)]
        addresses: Vec<String>,
    },
    Subscription {
        url: String,
        #[serde(default)]
        refresh_minutes: Option<u32>,
        #[serde(default)]
        alerts: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub kind: AccountKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarInfo {
    pub id: String,
    pub account: String,
    pub url: Option<String>,
    pub name: String,
    pub color: String,
    pub read_only: bool,
    pub visible: bool,
    pub ctag: Option<String>,
    pub sync_token: Option<String>,
    #[serde(default)]
    pub refreshed: Option<i64>,
    #[serde(default)]
    pub opened: bool,
    /// Others can read it.
    #[serde(default)]
    pub shared: bool,
}

type Expansion = (Timestamp, Timestamp, TimeZone, Vec<Occurrence>);

#[derive(Debug, Default)]
pub struct Expanded(RefCell<Option<Expansion>>);

impl Clone for Expanded {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for Expanded {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    pub href: String,
    pub etag: Option<String>,
    pub data: String,
    pub pending: Option<Pending>,
    #[serde(skip)]
    pub parsed: Option<CalendarObject>,
    #[serde(skip)]
    expanded: Expanded,
}

impl Cached for Stored {
    fn fresh(href: String, etag: Option<String>, data: String, pending: Option<Pending>) -> Self {
        Self::new(href, etag, data, pending)
    }

    fn href(&self) -> &str {
        &self.href
    }

    fn data(&self) -> &str {
        &self.data
    }

    fn pending(&self) -> Option<Pending> {
        self.pending
    }

    fn set_etag(&mut self, etag: Option<String>) {
        self.etag = etag;
    }

    fn set_pending(&mut self, pending: Option<Pending>) {
        self.pending = pending;
    }
}

impl Stored {
    pub fn new(href: String, etag: Option<String>, data: String, pending: Option<Pending>) -> Self {
        let parsed = parse_one(&data);
        Self {
            href,
            etag,
            data,
            pending,
            parsed,
            expanded: Expanded::default(),
        }
    }

    fn reparse(&mut self) {
        self.set_parsed(parse_one(&self.data));
    }

    fn set_parsed(&mut self, parsed: Option<CalendarObject>) {
        self.parsed = parsed;
        self.expanded = Expanded::default();
    }

    pub fn occurrences(&self, from: Timestamp, to: Timestamp, local: &TimeZone) -> Vec<Occurrence> {
        let Some(object) = &self.parsed else {
            return Vec::new();
        };
        let Ok(mut memo) = self.expanded.0.try_borrow_mut() else {
            return object.occurrences(from, to, local);
        };
        if let Some((start, end, zone, found)) = memo.as_ref()
            && (*start, *end) == (from, to)
            && zone == local
        {
            return found.clone();
        }
        let found = object.occurrences(from, to, local);
        *memo = Some((from, to, local.clone(), found.clone()));
        found
    }
}

fn parse_one(data: &str) -> Option<CalendarObject> {
    CalendarObject::parse(data)
        .map_err(|error| tracing::debug!("cannot read an event: {error}"))
        .ok()?
        .into_iter()
        .next()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Calendar {
    pub info: CalendarInfo,
    pub objects: Vec<Stored>,
}

impl Calendar {
    pub fn new(info: CalendarInfo) -> Self {
        Self {
            info,
            objects: Vec::new(),
        }
    }

    pub fn at_href(&self, href: &str) -> Option<usize> {
        self.objects
            .iter()
            .position(|stored| stored.href == href && stored.pending != Some(Pending::Delete))
    }

    pub fn find(&self, uid: &str) -> Option<usize> {
        self.objects.iter().position(|stored| {
            stored.pending != Some(Pending::Delete)
                && stored
                    .parsed
                    .as_ref()
                    .is_some_and(|object| object.uid() == uid)
        })
    }

    pub fn for_sync(&self) -> Self {
        Self {
            info: self.info.clone(),
            objects: self
                .objects
                .iter()
                .map(|stored| Stored {
                    href: stored.href.clone(),
                    etag: stored.etag.clone(),
                    data: match stored.pending {
                        Some(_) => stored.data.clone(),
                        None => String::new(),
                    },
                    pending: stored.pending,
                    parsed: None,
                    expanded: Expanded::default(),
                })
                .collect(),
        }
    }

    pub fn has_pending(&self) -> bool {
        self.objects.iter().any(|stored| stored.pending.is_some())
    }
}

#[derive(Deserialize)]
struct Head {
    info: CalendarInfo,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub accounts: Vec<Account>,
    pub calendars: Vec<CalendarInfo>,
}

impl Summary {
    pub fn load(dir: &Path) -> Self {
        let accounts: Vec<Account> =
            read_or_set_aside(&dir.join(ACCOUNTS_FILE)).unwrap_or_default();
        let mut calendars: Vec<CalendarInfo> = std::fs::read_dir(dir.join(CALENDARS_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|entry| read_or_set_aside::<Head>(&entry.path()))
            .map(|head| head.info)
            .filter(|info| accounts.iter().any(|account| account.id == info.account))
            .collect();
        calendars.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            accounts,
            calendars,
        }
    }

    pub fn writable(&self) -> impl Iterator<Item = (&CalendarInfo, Option<&str>)> {
        self.calendars
            .iter()
            .filter(|info| !info.read_only)
            .map(|info| {
                let account = self
                    .accounts
                    .iter()
                    .find(|account| account.id == info.account && account.id != LOCAL_ACCOUNT)
                    .map(|account| account.name.as_str());
                (info, account)
            })
    }

    pub fn automatic(&self) -> Option<usize> {
        self.writable()
            .position(|(info, _)| info.url.is_some())
            .or_else(|| self.writable().next().map(|_| 0))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub calendar: usize,
    pub object: usize,
    pub occurrence: Occurrence,
}

#[derive(Debug, Default)]
pub struct Library {
    dir: Option<PathBuf>,
    pub accounts: Vec<Account>,
    pub calendars: Vec<Calendar>,
    pub trash: Trash,
    unsaved: RefCell<Option<String>>,
    held: RefCell<Option<Vec<usize>>>,
}

pub fn href_for(calendar: &CalendarInfo, uid: &str) -> String {
    bande_dav::href_for(calendar.url.as_deref(), uid, "ics")
}

fn calendar_file(dir: &Path, id: &str) -> PathBuf {
    let name: String = id
        .chars()
        .map(
            |character| match character.is_ascii_alphanumeric() || character == '-' {
                true => character,
                false => '_',
            },
        )
        .collect();
    dir.join(CALENDARS_DIR).join(format!("{name}.json"))
}

impl Library {
    pub fn load(dir: PathBuf) -> Self {
        let accounts: Vec<Account> =
            read_or_set_aside(&dir.join(ACCOUNTS_FILE)).unwrap_or_default();
        let mut calendars: Vec<Calendar> = std::fs::read_dir(dir.join(CALENDARS_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|entry| read_or_set_aside::<Calendar>(&entry.path()))
            .collect();
        for calendar in &mut calendars {
            for stored in &mut calendar.objects {
                stored.reparse();
            }
        }
        calendars.retain(|calendar| {
            accounts
                .iter()
                .any(|account| account.id == calendar.info.account)
        });
        calendars.sort_by(|a, b| a.info.name.cmp(&b.info.name));
        let mut library = Self {
            trash: Trash::of(&dir),
            dir: Some(dir),
            accounts,
            calendars,
            unsaved: RefCell::default(),
            held: RefCell::default(),
        };
        library.ensure_local();
        crate::offer::offer_to_search(&library.calendars);
        library
    }

    pub fn snapshot(&self) -> Self {
        Self {
            dir: None,
            accounts: self.accounts.clone(),
            calendars: self
                .calendars
                .iter()
                .filter(|calendar| calendar.info.visible)
                .cloned()
                .collect(),
            ..Self::default()
        }
    }

    /// Reads everything again, after a change that was not saved; the birthdays, which are never
    /// saved, stay as they are.
    pub fn read_again(&mut self) {
        if let Some(dir) = self.dir.clone() {
            let birthdays = self
                .calendar_index(BIRTHDAYS_CALENDAR)
                .map(|index| self.calendars.remove(index));
            *self = Self::load(dir);
            self.calendars.extend(birthdays);
        }
    }

    /// Why a calendar could not be saved, if one could not since this was last asked.
    pub fn take_unsaved(&self) -> Option<String> {
        self.unsaved.take()
    }

    fn ensure_local(&mut self) {
        if !self
            .accounts
            .iter()
            .any(|account| account.kind == AccountKind::Local)
        {
            self.accounts.insert(
                0,
                Account {
                    id: LOCAL_ACCOUNT.to_owned(),
                    name: String::new(),
                    kind: AccountKind::Local,
                },
            );
            self.save_accounts();
        }
        if !self
            .calendars
            .iter()
            .any(|calendar| calendar.info.account == LOCAL_ACCOUNT)
        {
            let calendar = Calendar::new(CalendarInfo {
                id: new_uid(),
                account: LOCAL_ACCOUNT.to_owned(),
                url: None,
                name: tr!("Calendar"),
                color: "#E8590C".to_owned(),
                read_only: false,
                visible: true,
                ctag: None,
                sync_token: None,
                refreshed: None,
                opened: false,
                shared: false,
            });
            self.calendars.push(calendar);
            self.save(self.calendars.len() - 1);
        }
    }

    pub fn save_accounts(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
        let written = serde_json::to_string_pretty(&self.accounts)
            .map_err(std::io::Error::other)
            .and_then(|text| bande_xdg::replace_private_file(&dir.join(ACCOUNTS_FILE), &text));
        if let Err(error) = written {
            tracing::warn!("cannot save the accounts: {error}");
        }
    }

    /// Shows `people`'s birthdays as a read-only calendar that is made from Contacts each
    /// time and never saved; none removes it.
    pub fn set_birthdays(&mut self, people: &[(String, String, Birthday)]) {
        let shown = self
            .calendars
            .iter()
            .position(|calendar| calendar.info.id == BIRTHDAYS_CALENDAR);
        if people.is_empty() {
            if let Some(index) = shown {
                self.calendars.remove(index);
            }
            return;
        }
        let mut calendar = Calendar::new(CalendarInfo {
            id: BIRTHDAYS_CALENDAR.to_owned(),
            account: LOCAL_ACCOUNT.to_owned(),
            url: None,
            name: tr!("Birthdays"),
            color: "#2B8A3E".to_owned(),
            read_only: true,
            visible: shown.is_none_or(|index| self.calendars[index].info.visible),
            ctag: None,
            sync_token: None,
            refreshed: None,
            opened: false,
            shared: false,
        });
        for (uid, name, birthday) in people {
            let uid = bande_content_lines::escape(uid);
            let (rule, year) = match (birthday.month, birthday.day) {
                (2, 29) => ("FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=-1", 2000),
                _ => ("FREQ=YEARLY", birthday.year.unwrap_or(2000)),
            };
            let start = format!("{year:04}{:02}{:02}", birthday.month, birthday.day);
            let summary =
                bande_content_lines::escape(&tr!("{name}’s birthday", name = name.clone()));
            let data = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Bande//Calendar//EN\r\nBEGIN:VEVENT\r\n\
                 UID:birthday-{uid}\r\nDTSTAMP:20000101T000000Z\r\nDTSTART;VALUE=DATE:{start}\r\n\
                 RRULE:{rule}\r\nSUMMARY:{summary}\r\nTRANSP:TRANSPARENT\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            );
            calendar
                .objects
                .push(Stored::new(format!("birthday-{uid}.ics"), None, data, None));
        }
        match shown {
            Some(index) => self.calendars[index] = calendar,
            None => self.calendars.push(calendar),
        }
    }

    /// Makes `change` and then writes each calendar it changed once, in the order it changed them
    /// and none after one that cannot be written; none at all when `change` fails.
    pub fn at_once<R, E>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<R, E>,
    ) -> Result<R, E> {
        self.held.replace(Some(Vec::new()));
        let done = change(self);
        let held = self.held.take().unwrap_or_default();
        if done.is_ok() {
            let earlier = self.unsaved.take();
            for index in held {
                self.save(index);
                if self.unsaved.borrow().is_some() {
                    break;
                }
            }
            if let Some(earlier) = earlier {
                self.unsaved.borrow_mut().get_or_insert(earlier);
            }
        }
        done
    }

    pub fn save(&self, index: usize) {
        if let Some(held) = self.held.borrow_mut().as_mut() {
            if !held.contains(&index) {
                held.push(index);
            }
            return;
        }
        crate::offer::offer_to_search(&self.calendars);
        let (Some(dir), Some(calendar)) = (&self.dir, self.calendars.get(index)) else {
            return;
        };
        if calendar.info.id == BIRTHDAYS_CALENDAR {
            return;
        }
        let file = calendar_file(dir, &calendar.info.id);
        let written = serde_json::to_string(calendar)
            .map_err(std::io::Error::other)
            .and_then(|text| bande_xdg::replace_private_file(&file, &text));
        if let Err(error) = written {
            tracing::warn!("cannot save {}: {error}", calendar.info.name);
            self.unsaved.replace(Some(error.to_string()));
        }
    }

    pub fn add_account(&mut self, account: Account, calendars: Vec<CalendarInfo>) {
        self.accounts.push(account);
        self.save_accounts();
        for info in calendars {
            self.calendars.push(Calendar::new(info));
            self.save(self.calendars.len() - 1);
        }
    }

    pub fn update_account(&mut self, id: &str, kind: AccountKind, calendars: Vec<CalendarInfo>) {
        let Some(account) = self.accounts.iter_mut().find(|account| account.id == id) else {
            return;
        };
        account.kind = kind;
        self.save_accounts();
        while let Some(index) = self.calendars.iter().position(|calendar| {
            calendar.info.account == id
                && !calendar.info.opened
                && !calendars
                    .iter()
                    .any(|found| found.url.is_some() && found.url == calendar.info.url)
        }) {
            self.remove_calendar(index);
        }
        for info in calendars {
            match self
                .calendars
                .iter()
                .position(|calendar| calendar.info.account == id && calendar.info.url == info.url)
            {
                Some(index) => {
                    let kept = &mut self.calendars[index].info;
                    kept.name = info.name;
                    kept.read_only = info.read_only;
                    kept.shared = info.shared;
                    self.save(index);
                }
                None => {
                    self.add_calendar(info);
                }
            }
        }
    }

    pub fn add_calendar(&mut self, info: CalendarInfo) -> usize {
        self.calendars.push(Calendar::new(info));
        let index = self.calendars.len() - 1;
        self.save(index);
        index
    }

    pub fn rename_calendar(&mut self, index: usize, name: &str) {
        if let Some(calendar) = self.calendars.get_mut(index) {
            calendar.info.name = name.trim().to_owned();
            self.save(index);
        }
    }

    pub fn remove_calendar(&mut self, index: usize) {
        if index >= self.calendars.len() {
            return;
        }
        let calendar = self.calendars.remove(index);
        if let Some(dir) = &self.dir
            && let Err(error) = std::fs::remove_file(calendar_file(dir, &calendar.info.id))
        {
            tracing::warn!("cannot remove {}: {error}", calendar.info.name);
        }
        self.forget_removed(&calendar.info.id);
    }

    fn forget_removed(&self, calendar: &str) {
        if let Err(error) = self.trash.forget_collection(calendar) {
            tracing::warn!("cannot forget what was removed: {error}");
        }
    }

    pub fn remove_account(&mut self, id: &str) {
        if id == LOCAL_ACCOUNT {
            return;
        }
        self.accounts.retain(|account| account.id != id);
        if let Some(dir) = &self.dir {
            for calendar in self
                .calendars
                .iter()
                .filter(|calendar| calendar.info.account == id)
            {
                let file = calendar_file(dir, &calendar.info.id);
                if let Err(error) = std::fs::remove_file(&file) {
                    tracing::warn!("cannot remove {}: {error}", file.display());
                }
                self.forget_removed(&calendar.info.id);
            }
        }
        self.calendars
            .retain(|calendar| calendar.info.account != id);
        self.save_accounts();
    }

    pub fn set_subscription(&mut self, id: &str, refresh: Option<Option<u32>>, keep: Option<bool>) {
        let Some(AccountKind::Subscription {
            refresh_minutes,
            alerts,
            ..
        }) = self
            .accounts
            .iter_mut()
            .find(|account| account.id == id)
            .map(|account| &mut account.kind)
        else {
            return;
        };
        if let Some(refresh) = refresh {
            *refresh_minutes = refresh;
        }
        if let Some(keep) = keep.filter(|keep| keep != alerts) {
            *alerts = keep;
            for calendar in self
                .calendars
                .iter_mut()
                .filter(|calendar| calendar.info.account == id)
            {
                calendar.info.refreshed = None;
            }
        }
        self.save_accounts();
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.id == id)
    }

    /// The addresses of the person in a calendar, when events in it can have guests.
    pub fn me(&self, calendar: usize) -> Option<Vec<String>> {
        let info = &self.calendars.get(calendar)?.info;
        match &self.account(&info.account)?.kind {
            AccountKind::CalDav { addresses, .. } if !addresses.is_empty() => {
                Some(addresses.clone())
            }
            AccountKind::CalDav { user, .. } if user.contains('@') => Some(vec![user.clone()]),
            _ => None,
        }
    }

    /// Where a new event goes: the calendar `chosen` in Settings, else the one last used, else the
    /// first that syncs.
    pub fn default_calendar(&self, chosen: &str, last: Option<&str>) -> Option<usize> {
        let usable = |index: &usize| {
            let info = &self.calendars[*index].info;
            !info.read_only && info.visible
        };
        self.calendar_index(chosen)
            .filter(usable)
            .or_else(|| last.and_then(|id| self.calendar_index(id)).filter(usable))
            .or_else(|| {
                self.writable()
                    .find(|(index, calendar)| usable(index) && calendar.info.url.is_some())
                    .map(|(index, _)| index)
            })
            .or_else(|| self.writable().map(|(index, _)| index).find(usable))
            .or_else(|| self.writable().map(|(index, _)| index).next())
    }

    pub fn calendar_index(&self, id: &str) -> Option<usize> {
        self.calendars
            .iter()
            .position(|calendar| calendar.info.id == id)
    }

    pub fn writable(&self) -> impl Iterator<Item = (usize, &Calendar)> {
        self.calendars
            .iter()
            .enumerate()
            .filter(|(_, calendar)| !calendar.info.read_only)
    }

    pub fn occurrences(&self, from: Timestamp, to: Timestamp, local: &TimeZone) -> Vec<Found> {
        let mut found = Vec::new();
        for (calendar_index, calendar) in self.calendars.iter().enumerate() {
            if !calendar.info.visible {
                continue;
            }
            for (object_index, stored) in calendar.objects.iter().enumerate() {
                if stored.pending == Some(Pending::Delete) {
                    continue;
                }
                found.extend(
                    stored
                        .occurrences(from, to, local)
                        .into_iter()
                        .map(|occurrence| Found {
                            calendar: calendar_index,
                            object: object_index,
                            occurrence,
                        }),
                );
            }
        }
        found.sort_by(|a, b| {
            (!a.occurrence.all_day, &a.occurrence.start)
                .cmp(&(!b.occurrence.all_day, &b.occurrence.start))
        });
        found
    }

    pub fn event(&self, found: &Found) -> Option<&Event> {
        self.calendars
            .get(found.calendar)?
            .objects
            .get(found.object)?
            .parsed
            .as_ref()?
            .events
            .get(found.occurrence.event)
    }

    pub fn object(&self, calendar: usize, object: usize) -> Option<&CalendarObject> {
        self.calendars
            .get(calendar)?
            .objects
            .get(object)?
            .parsed
            .as_ref()
    }

    pub fn search(&self, text: &str, around: Timestamp, local: &TimeZone) -> Vec<Found> {
        let needle = text.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let span = jiff::SignedDuration::from_hours(24 * 366 * 2);
        let (from, to) = (
            around.saturating_sub(span).unwrap_or(around),
            around.saturating_add(span).unwrap_or(around),
        );
        let matches = |event: &Event| {
            [&event.summary, &event.location, &event.description]
                .iter()
                .any(|field| field.to_lowercase().contains(&needle))
        };
        let mut found: Vec<Found> = Vec::new();
        for (calendar_index, calendar) in self.calendars.iter().enumerate() {
            if !calendar.info.visible {
                continue;
            }
            for (object_index, stored) in calendar.objects.iter().enumerate() {
                let Some(object) = stored
                    .parsed
                    .as_ref()
                    .filter(|_| stored.pending != Some(Pending::Delete))
                else {
                    continue;
                };
                if !object.events.iter().any(matches) {
                    continue;
                }
                let occurrences = object.occurrences(from, to, local);
                let next = occurrences
                    .iter()
                    .find(|occurrence| occurrence.end.timestamp() >= around)
                    .or(occurrences.last());
                if let Some(occurrence) = next
                    .filter(|occurrence| object.events.get(occurrence.event).is_some_and(matches))
                {
                    found.push(Found {
                        calendar: calendar_index,
                        object: object_index,
                        occurrence: occurrence.clone(),
                    });
                }
            }
        }
        found.sort_by(|a, b| a.occurrence.start.cmp(&b.occurrence.start));
        found
    }

    pub fn put_object(&mut self, calendar: usize, object: CalendarObject) -> Option<usize> {
        let info = self.calendars.get(calendar)?.info.clone();
        if info.read_only {
            return None;
        }
        let data = object.to_ics(Timestamp::now());
        let local = info.account == LOCAL_ACCOUNT;
        let target = self.calendars.get_mut(calendar)?;
        let index = match target.find(object.uid()) {
            Some(index) => {
                let stored = &mut target.objects[index];
                stored.pending = match (local, stored.pending) {
                    (true, _) => None,
                    (false, Some(Pending::Create)) => Some(Pending::Create),
                    (false, _) => Some(Pending::Update),
                };
                stored.data = data;
                stored.set_parsed(Some(object));
                index
            }
            None => {
                let href = href_for(&info, object.uid());
                let pending = (!local).then_some(Pending::Create);
                let mut stored = Stored::new(href, None, data, pending);
                stored.set_parsed(Some(object));
                target.objects.push(stored);
                target.objects.len() - 1
            }
        };
        self.save(calendar);
        Some(index)
    }

    pub fn remove_object(&mut self, calendar: usize, object: usize) {
        let Some(target) = self.calendars.get_mut(calendar) else {
            return;
        };
        if target.info.read_only {
            return;
        }
        let local = target.info.account == LOCAL_ACCOUNT;
        let Some(stored) = target.objects.get_mut(object) else {
            return;
        };
        match (local, stored.pending) {
            (true, _) | (false, Some(Pending::Create)) => {
                target.objects.remove(object);
            }
            (false, _) => stored.pending = Some(Pending::Delete),
        }
        self.save(calendar);
    }

    /// Removes an event and keeps it in the trash.
    pub fn trash_object(&mut self, calendar: usize, object: usize) -> std::io::Result<()> {
        let Some(stored) = self
            .calendars
            .get(calendar)
            .and_then(|calendar| calendar.objects.get(object))
        else {
            return Ok(());
        };
        let id = &self.calendars[calendar].info.id;
        self.trash.keep(&[(id, &stored.href, &stored.data)])?;
        self.remove_object(calendar, object);
        Ok(())
    }

    pub fn restore(&mut self, calendar: usize, href: &str, data: String) -> Option<usize> {
        let target = self.calendars.get_mut(calendar)?;
        if target.info.read_only {
            return None;
        }
        let local = target.info.account == LOCAL_ACCOUNT;
        let index = match target.objects.iter().position(|stored| stored.href == href) {
            Some(index) => {
                let stored = &mut target.objects[index];
                stored.pending = match (local, stored.pending) {
                    (true, _) => None,
                    (false, Some(Pending::Create)) => Some(Pending::Create),
                    (false, _) => Some(Pending::Update),
                };
                stored.data = data;
                stored.reparse();
                index
            }
            None => {
                let pending = (!local).then_some(Pending::Create);
                target
                    .objects
                    .push(Stored::new(href.to_owned(), None, data, pending));
                target.objects.len() - 1
            }
        };
        self.save(calendar);
        Some(index)
    }

    pub fn move_object(&mut self, from: usize, object: usize, to: usize) -> Option<usize> {
        let moved = self.object(from, object)?.clone();
        if from == to || self.calendars.get(to)?.info.read_only {
            return None;
        }
        let index = self.put_object(to, moved)?;
        self.remove_object(from, object);
        Some(index)
    }
}

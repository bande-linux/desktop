use super::{CalendarView, Confirm, Drag, Found, Request, Selection, Snapshot, keep};
use crate::intents::{Held, Names};
use crate::store::{BIRTHDAYS_CALENDAR, Library};

struct Anchors {
    inspector: Option<Anchor>,
    drag: Option<Selection>,
    confirm: Option<Anchor>,
}

struct Anchor {
    selection: Selection,
    href: String,
    data: String,
    edited: bool,
}

impl CalendarView {
    fn found_is(&self, found: &Found, held: &Held) -> bool {
        found.occurrence.uid == held.uid
            && self
                .library
                .calendars
                .get(found.calendar)
                .is_some_and(|calendar| calendar.info.id == held.calendar)
    }

    fn inspector_is_edited(&self) -> bool {
        self.inspector.as_ref().is_some_and(|inspector| {
            !inspector.read_only
                && (inspector.edited_details().is_some() || inspector.unreadable().is_some())
        })
    }

    fn is_editing(&self, held: &Held) -> bool {
        let inspected = self.inspector_is_edited()
            && self
                .inspector
                .as_ref()
                .is_some_and(|inspector| self.found_is(&inspector.found, held));
        let dragged = match &self.drag {
            Some(Drag::Move { found, .. } | Drag::Resize { found, .. }) => {
                self.found_is(found, held)
            }
            Some(Drag::Create { .. }) | None => false,
        };
        let asked = match &self.confirm {
            Some(Confirm::Details { found, .. } | Confirm::Reschedule { found, .. }) => {
                self.found_is(found, held)
            }
            _ => false,
        };
        inspected || dragged || asked
    }

    fn anchor(&self, found: &Found, edited: bool) -> Option<Anchor> {
        let stored = self
            .library
            .calendars
            .get(found.calendar)?
            .objects
            .get(found.object)?;
        Some(Anchor {
            selection: self.selection_of(found),
            href: stored.href.clone(),
            data: stored.data.clone(),
            edited,
        })
    }

    fn anchors(&self) -> Anchors {
        Anchors {
            inspector: self
                .inspector
                .as_ref()
                .and_then(|inspector| self.anchor(&inspector.found, self.inspector_is_edited())),
            drag: match &self.drag {
                Some(Drag::Move { found, .. } | Drag::Resize { found, .. }) => {
                    Some(self.selection_of(found))
                }
                Some(Drag::Create { .. }) | None => None,
            },
            confirm: match &self.confirm {
                Some(Confirm::Details { found, .. }) => self.anchor(found, true),
                Some(Confirm::Reschedule { found, .. } | Confirm::Delete(found)) => {
                    self.anchor(found, false)
                }
                _ => None,
            },
        }
    }

    fn relocate(&self, selection: &Selection, found: &mut Found) -> bool {
        let place = self
            .library
            .calendar_index(&selection.calendar)
            .and_then(|calendar| {
                let object = self.library.calendars[calendar].find(&selection.uid)?;
                let events = &self.library.object(calendar, object)?.events;
                let event = events
                    .iter()
                    .position(|event| {
                        event.recurrence_id.as_ref().map(|moment| moment.key())
                            == Some(selection.key)
                    })
                    .or_else(|| {
                        events
                            .iter()
                            .position(|event| event.recurrence_id.is_none())
                    })
                    .unwrap_or(0);
                Some((calendar, object, event))
            });
        match place {
            Some((calendar, object, event)) => {
                found.calendar = calendar;
                found.object = object;
                found.occurrence.event = event;
                true
            }
            None => false,
        }
    }

    fn bring_back_edited(&mut self, anchor: &Anchor) {
        let calendar = self.library.calendar_index(&anchor.selection.calendar);
        if let Some(calendar) = calendar.filter(|calendar| {
            anchor.edited
                && self.library.calendars[*calendar]
                    .find(&anchor.selection.uid)
                    .is_none()
        }) {
            self.library
                .restore(calendar, &anchor.href, anchor.data.clone());
        }
    }

    /// Changes the library from outside the window; what is open, dragged or asked about keeps to
    /// its event, and one that is being edited stays.
    pub fn change_library<T>(&mut self, work: impl FnOnce(&mut Library) -> T) -> T {
        let anchors = self.anchors();
        let done = work(&mut self.library);
        for anchor in anchors.inspector.iter().chain(&anchors.confirm) {
            self.bring_back_edited(anchor);
        }
        if let Some(anchor) = anchors.inspector {
            self.follow_inspected(&anchor);
        }
        if let (Some(selection), Some(mut drag)) = (anchors.drag, self.drag.take())
            && match &mut drag {
                Drag::Move { found, .. } | Drag::Resize { found, .. } => {
                    self.relocate(&selection, found)
                }
                Drag::Create { .. } => true,
            }
        {
            self.drag = Some(drag);
        }
        if let (Some(anchor), Some(mut confirm)) = (anchors.confirm, self.confirm.take())
            && match &mut confirm {
                Confirm::Details { found, .. }
                | Confirm::Reschedule { found, .. }
                | Confirm::Delete(found) => self.relocate(&anchor.selection, found),
                _ => true,
            }
        {
            self.confirm = Some(confirm);
        }
        self.refresh_search();
        done
    }

    fn follow_inspected(&mut self, anchor: &Anchor) {
        let Some(inspector) = &self.inspector else {
            return;
        };
        let mut found = inspector.found.clone();
        let same = self.relocate(&anchor.selection, &mut found)
            && (anchor.edited
                || self.library.calendars[found.calendar].objects[found.object].data
                    == anchor.data);
        if same {
            if let Some(inspector) = &mut self.inspector {
                inspector.found = found;
            }
            return;
        }
        self.close_inspector(false);
        self.pending_open = Some(anchor.selection.clone());
    }

    fn snapshot_of(&self, held: &Held) -> Option<Snapshot> {
        let calendar = self.library.calendar_index(&held.calendar)?;
        let calendar = &self.library.calendars[calendar];
        let stored = &calendar.objects[calendar.find(&held.uid)?];
        Some(Snapshot {
            calendar: held.calendar.clone(),
            href: stored.href.clone(),
            data: Some(stored.data.clone()),
        })
    }

    /// Changes events for another program, as steps Undo takes back; `false` and nothing is done
    /// when one of them is being edited.
    pub fn change_for_program(
        &mut self,
        held: &[Held],
        work: impl FnOnce(&mut Library) -> bool,
    ) -> bool {
        if held.iter().any(|held| self.is_editing(held)) {
            return false;
        }
        let before: Vec<_> = held.iter().map(|held| self.snapshot_of(held)).collect();
        if !self.change_library(work) {
            self.change_library(Library::read_again);
            return true;
        }
        let mut steps = Vec::new();
        for (held, before) in held.iter().zip(before) {
            let after = self.snapshot_of(held);
            if after == before {
                continue;
            }
            steps.extend(before.or(after.map(|after| Snapshot {
                data: None,
                ..after
            })));
        }
        if !steps.is_empty() {
            keep(&mut self.undo, steps);
            self.redo.clear();
        }
        self.requests.push(Request::Changed);
        true
    }

    /// Shows the event another program named.
    pub fn show_reference(&mut self, names: &Names, reference: &str) {
        let Some((calendar, found)) = names.found(&self.library, reference, &self.zone) else {
            return;
        };
        self.close_inspector(true);
        self.go_to(found.start.date());
        let selection = Selection {
            calendar,
            uid: found.uid,
            key: found.key,
        };
        self.selected = Some(selection.clone());
        self.pending_open = Some(selection);
    }

    /// The reference of the selected event.
    pub fn selected_reference(&self, names: &Names) -> Option<String> {
        let selected = self
            .selected
            .as_ref()
            .filter(|selected| selected.calendar != BIRTHDAYS_CALENDAR)?;
        let calendar = self.library.calendar_index(&selected.calendar)?;
        let stored = &self.library.calendars[calendar];
        let object = stored.objects[stored.find(&selected.uid)?]
            .parsed
            .as_ref()?;
        names.reference_at(&selected.calendar, object, selected.key, &self.zone)
    }
}

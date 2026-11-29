# Tasks

Domain: [tasks](../../architecture/intents/domains/tasks.md). Package A2, after A1a and D5.

**There is.** The Tasks app (`crates/apps/tasks`): lists on this computer and on CalDAV servers
through `bande-dav`, with an account of its own that A1b replaces; the VTODO model with due,
start, priority, completion, repeats, alerts and subtasks; the shared iCalendar values
(`bande-icalendar`) and account sheet (`bande-dav-sheet`); due alerts in the background; its
domain.

**Left.** Due tasks in Calendar, through `tasks.find`. Until A1b, Calendar's account sheet offers
its CalDAV account to Tasks as it does its CardDAV one to Contacts (`bande_dav::offer` with Tasks
as a taker). `message` with D4.

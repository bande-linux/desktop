# Calendar

Part of [Bande Intents](../../intents.md). Main noun `event`; `calendar.calendar`. Owner: the
Calendar app. Work package D5.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `calendar.event` | title, repeats text (foreign with guests or from outside), starts, ends date_time, all_day bool, calendar ref, place\*, notes\* text, url\* url, alerts list<duration>, attendees\* list<address>, answer enum, shared bool | title, starts, ends, calendar |
| `calendar.calendar` | name~ text, colour text, shown, read_only, shared bool, account ref (with `accounts`) | all |
| `calendar.person` | name\* text, address address | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `calendar.find` | `text`, `starts_after`, `starts_before`, `calendar`, `answer`, `trash` | `read`; foreign where what is in it is, and for invitations |  | done | A |
| `calendar.get` | `events`, `properties` | as `find` |  | done | A |
| `calendar.find_calendar` | `text` | `read` |  | done | A |
| `calendar.find_person` | `text` (the server's directory) | `send`, foreign |  | app | B |
| `calendar.create` | `title`, `starts`, `ends`, `all_day`, `calendar`, `place`, `url`, `notes`, `repeats`, `alerts`, `attendees` | `change`; attendees or shared: `send` | `calendar.trash` | done | A |
| `calendar.update` | `event`, `span` (`this`, `this-and-following`, `all`) and the same | as `create` | the earlier event | done | A |
| `calendar.trash` | `event`, `span` | as `create` | `calendar.restore`, or the earlier series | done | A |
| `calendar.restore` | `event` | as `create` | `calendar.trash` | done | A |
| `calendar.set_answer` | `event`, `answer` (`accept`, `tentative`, `decline`) | `send` |  | done; Unavailable until C3 | A |
| `calendar.open` | `event` or `date` | `show` |  | done | A |
| `calendar.compute_free_time` | `starts`, `until`, `length`; gives starts and ends | `read` |  | app; `free_slots` is UI-free inside the app | B |
| `calendar.compute_busy_time` | `people`, `starts`, `until` (RFC 6638) | `send`, foreign |  | app | B |
| `calendar.create_calendar` | `name`, `colour`, `account` | `change`; shared: `send` | removes it while empty | app (`worker.rs`) | B |
| `calendar.update_calendar` | `calendar`, `name`, `colour`, `shown` | as `create_calendar` | the earlier values | app | B |
| `calendar.import` | `file`, `calendar` | `change`; items with `ORGANIZER` or `ATTENDEE`, or shared: `send` | removes those, with the same effect | app | B |
| `calendar.snooze` | `event`, `length` | `change` | `calendar.dismiss` | app | B |
| `calendar.dismiss` | `event` | `change` | shows it again | app | B |
| `calendar.delete_calendar` | `calendar` | `critical`; shared: also `send` |  | app | C |
| `calendar.add_subscription` | `url` | `send` | `calendar.remove_subscription` | app | C |
| `calendar.remove_subscription` | `calendar` | `change` | adds it again | app | C |
| `calendar.create_export` | `calendar`, `within` | `change`; shared: `send` | `files.trash` | app | C |

Phrases in Search: "show event {event}".

An event is from outside when its calendar is a subscription, shared or a colleague's, when it has
guests, or when Calendar did not make it; what Calendar imports, or makes for an agent, is marked so.
A series is found as its next event when no times are given. `span` is `this` when absent. An event
of whole days ends on the day after its last. Birthdays are Contacts'. An event that is being edited
in the window is `Conflict`. A calendar is shared when its server names another owner (`DAV:owner`)
or someone it is shared with (`share-access`, `invite`), which each sync asks.

`repeats` is an RFC 5545 rule, `alerts` are durations before. `compute_free_time` uses the person's
calendars only.

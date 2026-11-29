# Tasks

Part of [Bande Intents](../../intents.md). Main noun `task`; `tasks.list`. Owner: the Tasks app.
Work package A2.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `tasks.task` | title text (foreign in a shared list), list ref, parent ref, due, starts date or date_time, completed date_time, done bool, priority enum, notes\* rich_text, url\* url, message ref<mail.message>, repeats text, alerts list<duration> | title, list, due, done |
| `tasks.list` | name~ text, account ref (with `accounts`), colour text, shared bool | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `tasks.find` | `text`, `list`, `due_after`, `due_before`, `done`, `priority`, `order` (`due`, `priority`), `trash` | `read`; foreign where what is in it is |  | done | A |
| `tasks.get` | `tasks`, `properties` | as `find` |  | done | A |
| `tasks.find_list` | `text` | `read` |  | done | A |
| `tasks.update` | `task` and the same | as `create` | the earlier tasks | done | A |
| `tasks.trash`, `tasks.restore` | `tasks` | as `create` | each other | done | A |
| `tasks.create` | `title`, `list`, `parent`, `due`, `starts`, `priority`, `notes`, `repeats`, `alerts`, `url`, `message` | `change`; shared: `send` | `tasks.trash` | done; `message` with D4 | A |
| `tasks.open` | `task` | `show` |  | done | A |
| `tasks.set_done` | `tasks`, `done` | `change`; shared: `send` | the earlier values | done | A |
| `tasks.create_list` | `name`; on this computer until `account` with D3 | `change`; shared: `send` | removes it while empty | done | B |
| `tasks.update_list` | `list`, `name`, `colour` | `change`; shared: `send` | the earlier values | done | B |
| `tasks.delete_list` | `list` | `critical`; shared: also `send` |  | new | C |

Phrases in Search: "add task {title}".

A task is a `VTODO` (RFC 5545) on this computer or in a CalDAV collection that holds to-dos, and
keeps every property Tasks does not show. A resource that also holds an event is Calendar's, and is
read-only here. `find` matches titles and notes; without `order` the soonest due come first, and
those without a due date last. `done` is a completed or cancelled task; marking a repeating task
done moves it to its next time instead. `alerts` are durations before it is due, and need a due or start day; one due on a day, or without a due
day starting on one, then is due or starts at nine that morning, or at the next hour when that has
passed, as in the window. A task made due
at a time without `alerts` alerts then. Tasks shows them while it runs, and runs in the background while a
task waits to alert. `trash` removes the subtasks (`RELATED-TO`) too, and `update` to another `list` takes them along; a
task moved there without a `parent` there is no longer part of the one it left. The order the person gives is
`X-APPLE-SORT-ORDER`, which other CalDAV clients keep. A task that is being edited in the window is
`Conflict`. A list is shared when its server names another owner or someone it is shared with, as
in [calendar](calendar.md).

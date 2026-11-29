# Bande Tasks

The to-do lists of the Bande desktop: lists on this computer and on CalDAV servers, kept offline
and in sync. Packaged as `bande-tasks`.

## What it does

- **Accounts.** File ▸ Add Account… is the account sheet Contacts uses (`bande-dav-sheet`): the
  address and password, the CalDAV server of the address's own domain (RFC 6764) to confirm or
  change, or the server entered by hand; sign-in through `bande-dav` over HTTPS only. The lists
  are the collections of the `calendar-home-set` that hold to-dos (`VTODO` in
  `supported-calendar-component-set`, or no set). An account without any gets a list "Tasks"
  made there (`MKCALENDAR`). "Also use this account for Calendar" offers it to Calendar
  (`bande_dav::offer`). Passwords go to the Secret Service; a refused one is asked for again.
- **On this computer.** Lists that never leave the machine; File ▸ New List… makes one in the
  account of the list shown.
- **Offline sync.** Every list is kept in `~/.local/share/bande-tasks` with its pending changes,
  as well as new and renamed lists, and sent when the network is back, every 15 minutes, after each
  change and on View ▸ Refresh; each sync also finds the lists made or removed elsewhere. It is
  `bande-dav`'s sync (`bande_dav::sync_named`): `sync-collection` or etags, `If-None-Match: *` and
  `If-Match`. An edit that meets a task changed elsewhere is kept as a second task beside the
  server's version. A resource with an event as well as a to-do is Calendar's and read-only here;
  one with only an event is kept by its address alone. A list removed elsewhere that still holds
  tasks typed here and not sent stays on this computer, marked as no longer on the server and
  taking no new tasks, until its tasks are moved to another list or the list is deleted; once it
  holds nothing unsent, the next sync removes it, and if the server has it again, it is read anew.
- **To-dos.** `VTODO` (RFC 5545) with summary, notes, link, due and start (a day or a time in a
  zone), status and completion, priority, repeats (`RRULE`, expanded by `bande-icalendar`),
  alerts (`VALARM` before it is due) and subtasks (`RELATED-TO`); every property and component
  Tasks does not show is kept. Marking a repeating task done moves it to its next time. The order
  is `X-APPLE-SORT-ORDER`, which other clients keep; without one, the order it was made in.
- **The window.** Today (due today or before), Scheduled (by day) and All, then the lists of each
  account with their open tasks counted; the tasks with their subtasks beneath; and the selected
  task beside them: title, done, due day and time, alert, repeats, priority, list, link and notes.
  What is typed is kept a second after typing stops, when another task is chosen, and when the
  window closes or Tasks quits. Search finds titles and notes in every list.
- **Alerts.** A task's alerts are notifications that open it; a due time given to a task without
  alerts brings an alert at that time, which Alert ▸ None turns off; clearing the time, or the day,
  turns off the alerts that counted from it.
  Tasks runs in the background (`--background`, from its autostart entry) while a task waits to
  alert, and shows those it missed in the last day once. An alert a program adds while Tasks does
  not run is shown at the next start of Tasks, until a process that only serves intents can turn
  into the background one.
- **Intents.** The [tasks domain](../../../docs/architecture/intents/domains/tasks.md), served
  from `--intents` without a window.

Shortcuts: Ctrl+N new task, Shift+Ctrl+N new subtask, Space marks the selected task done or not
done, Delete deletes it, Ctrl+Up and Ctrl+Down move it, Ctrl+Z undoes, Ctrl+F searches, Ctrl+R
refreshes. Return in the list goes to the task's title, and Return or Escape there back to the
list. Clicking a task's circle marks it done; dragging a task onto another in its list moves it
there.

## Layout

| Path | What it is |
|---|---|
| `src/todo.rs` | the `VTODO` model |
| `src/store.rs` | the accounts and the offline copy of every list |
| `src/sync.rs` | the sync of a list, and the lists of an account |
| `src/worker.rs` | the sync thread; passwords through `bande-keyring` |
| `src/service.rs` | the lists while only intents are served |
| `src/intents/` | the tasks domain |
| `src/alerts.rs` | due alerts and their notifications |
| `src/view.rs` | the window |
| `src/main.rs` | the app: window, menus, sync timer, alerts and arguments |

## Tests

`tests/tasks.rs` syncs a list with Xandikos and another client through an offline edit and a
conflict, puts milk on the shopping list without a question and undoes marking it done, and runs
the owner harness. The whole list is in `docs/quality/tests.md`.

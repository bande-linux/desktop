# Notes

Part of [Bande Intents](../../intents.md). Main noun `note`; `notes.folder`. Owner: the Notes app.
Work package D2.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `notes.note` | title text, body rich_text, folder ref, created, modified date_time, by_agent bool (then title and body\*, as in a shared folder) | title, folder, modified |
| `notes.folder` | name~ text, account ref<accounts.account>, parent ref | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `notes.find` | `text`, `folder`, `modified_after`, `modified_before`, `order` (`modified`, `title`), `trash` | `read`; foreign where what is in it is |  | done | A |
| `notes.get` | `notes`, `properties` | as `find` |  | done | A |
| `notes.find_folder` | `text` | `read` |  | done | A |
| `notes.create` | `title`, `body`, `folder` | `change`; shared: `send` | `notes.trash` | done | A |
| `notes.append` | `note`, `body`, `at` (`start`, `end`) | as `create` | the earlier text | done | A |
| `notes.update` | `note`, `title`, `body` | as `create` | the earlier text | done | A |
| `notes.move` | `notes`, `folder` | as `create` | move back | done | A |
| `notes.trash`, `notes.restore` | `notes` | as `create` | each other | done | A |
| `notes.open` | `note` | `show` |  | done | A |
| `notes.create_export` | `note`, `format` (`markdown`, `html`, `pdf`), `within` | `change`; shared: `send` | `files.trash` | new | B |
| `notes.create_folder` | `name`, `account` | `change`; shared: `send` | removes it while empty | new | B |
| `notes.update_folder` | `folder`, `name` | `change`; shared: `send` | the earlier name | new | C |
| `notes.delete` | `notes` | `critical`; shared: also `send` |  | new | C |

Phrases in Search: "new note {title}", "open note {note}".

A note's title is its first line and its body what follows; a `notes.create` without `title` takes
the first line of the body for it. Without `folder` the note is on this computer, so `notes.create`
works offline. A folder's `account` comes with the `accounts` domain (D3). Text is kept in Notes' own format, so an appended note loses nothing, and one with
pictures or attachments is `Conflict` for what would write it again: `append`, `update`, `move`, and
`restore` once the server has moved it. The trash keeps a note for 30 days. Pins, tags and locks do
not exist.

A folder is shared when the server's `NAMESPACE` puts it with another user or with everybody, or its
access list (`GETACL`) names anyone but the account's exact login or is not for the user to see; it is looked at in each sync.
What an agent wrote is marked in the store and in the message (`X-Bande-By-Agent`).

The editor saves by itself, so an intent first saves what is typed in the window and then changes the
note; the window follows at once with the caret where it was. What an editor saves after something
else changed the note is kept as a note of its own. Nothing changes without its undo: an
intent that finds the window too busy to save what is typed is `Unavailable`, an undo is kept from the
store when the window is too busy to save first, and undoing a change to a note's text is `Conflict`
once the text is no longer what the change wrote. Notes forgets what has
been in the trash for 30 days when it starts and once a day while it runs.

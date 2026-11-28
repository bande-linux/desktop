# Notes

Things: `notes.note` (title, body, folder, created, modified) and `notes.folder`.

- `find {"type": "notes.note", "text": "…"}` finds notes by their words; `"filters": {"order": "modified"}`
  gives the newest first.
- `notes.create` takes `title` and `body`; without `title` the body's first line is the title.
  Without `folder` the note is kept on this computer.
- `notes.append` adds to the end (`"at": "start"` for the beginning); `notes.update` replaces the
  title or the whole body. Prefer `append` when something is added.
- `notes.trash` and `notes.restore` take a list of notes; the trash keeps them for 30 days.
- `notes.open` shows a note to the person.

A note in a shared folder is read by others: changing it is sent, and needs `ask`.

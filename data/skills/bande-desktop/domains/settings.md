# Settings

Things: `settings.setting` (title, value, kind, accepts).

- `find {"type": "settings.setting", "text": "text size"}` finds settings by their words; `get`
  says the value and what it accepts.
- `settings.set` takes the `setting` and a `value` it accepts. Most changes are undone with
  `undo`; those that could lock the person out need `ask`.
- `settings.open_pane` shows a pane of Settings.

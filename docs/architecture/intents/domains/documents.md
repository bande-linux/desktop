# Documents, spreadsheets and presentations

Part of [Bande Intents](../../intents.md). Main nouns `document`, `workbook`, `presentation`. Owner:
`documents.get` `bande-files-intents`; `create`, `append` and `update` the Text Editor app;
`create_from_pages`, `update_form`, `create_export` and `open` the Viewer app;
[providers](../providers.md) for the rest. Work package D1c, D23, A7, C7.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `documents.document` (a view of a file) | text\*, title\*, author\* text, outline\* rich_text, pages, words integer, fields\* list<text>, picture picture | title |
| `spreadsheets.workbook` (a view of a file) | sheets\* list<text>, values\* rows | all |
| `presentations.presentation` (a view of a file) | outline\*, text\*, notes\* rich_text, slides integer | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `documents.get` | `document` or a `mail.attachment`, `properties` | foreign |  | done for text, title, author, outline (PDF, Markdown, RTF, HTML), pages (PDF) and words, in the confined reader (`bande-content`); `fields`, `picture` and an attachment not yet | A |
| `spreadsheets.get` | `workbook`, `sheet`, `range` | foreign |  | part: text only, in the confined importer | B |
| `presentations.get` | `presentation`, `properties` | foreign |  | part: text only, in the confined importer | B |
| `documents.create` | `name`, `within`, `format` (`txt`, `md`, `rtf`, `odt`, `docx`), `body` | `change`; shared: `send` | `files.trash` | done | A |
| `documents.append` | `document`, `body` | as `create` | the earlier content | done | A |
| `documents.update` | `document`, `find`, `replace` (`text`) | as `create`, and foreign | the earlier content | done | A |
| `documents.create_export` | `document`, `format` (`pdf`, `docx`, `odt`, `html`, `txt`), `within`, `recognise_text`, `language` | as `create` | `files.trash` | new | A |
| `documents.create_from_pages` | `documents`, `pages`, `rotations`, `name`, `within` | as `create` | `files.trash` | part: the toolkit's PDF writing keeps pages | A |
| `spreadsheets.create` | `name`, `within`, `format`, `values` | `change`; shared: `send` | `files.trash` | new | B |
| `spreadsheets.update_range` | `workbook`, `sheet`, `range`, `values`, `formulas` | as `create` | the earlier content | new | B |
| `spreadsheets.append` | `workbook`, `sheet`, `values` | as `create` | the earlier content | new | B |
| `spreadsheets.create_export` | `workbook`, `sheet`, `format`, `within` | as `create` | `files.trash` | new | B |
| `presentations.create` | `name`, `within`, `format`, `outline` | `change`; shared: `send` | `files.trash` | new | B |
| `presentations.create_export` | `presentation`, `format`, `within` | as `create` | `files.trash` | new | B |
| `documents.open` | `document`, `page`, `text`; as `files.open` | `show` |  | app | B |
| `documents.update_form` | `document`, `names`, `values` | as `create`, and foreign | the earlier content | new | B |
| `presentations.append` | `presentation`, `title`, `body` | as `create` | the earlier content | new | C |

`body` and `outline` are `rich_text`; a heading starts a section or a slide. `values` are `rows`:
without `formulas` a value that begins with `=`, `+`, `-` or `@` is text. Text Editor keeps the
earlier content and has the files owner put the new file in its place, so the undo puts it back; a
provider that cannot makes a copy. Text Editor changes Markdown in its source, writes `body` into plain
text as it is written, and refuses a document it would not write back whole (`Conflict`): one with
parts it does not read, such as headers, notes, comments, tracked changes or pictures, and a Word or
OpenDocument file with parts it does not write, such as settings and themes. In a window with changes not saved, plain text is changed there as one step to undo and
nothing is saved; rich text there, text being composed, a document still being opened and the undo
are `Conflict`. The person opens one with `documents.open` or `files.reveal`.

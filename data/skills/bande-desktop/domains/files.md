# Files

Things: `files.file` (name, size, kind, modified, …) for files and folders alike; photos,
documents and archives are views of a file with their own domains.

- You reach only the folders the person gave you: `intents {}` lists them with their references.
  Search within one with `find {"type": "files.file", "within": "files.file:…"}`.
- `filters` takes `name` (words of the name), `kind` (`folder`, `picture`, `document`, …),
  `modified_after`, `larger_than`, `order` (`name`, `modified`, `used`, `size`) and `trash`.
- `files.create_folder` (`name`, `within`), `files.move` and `files.copy` (`files`, `to`,
  `new_folder`), `files.update` renames (`files`, `names` in the same order), `files.trash` and
  `files.restore`.
- `files.compute_usage` tells how much space a folder takes.
- `files.open` and `files.reveal` show files to the person.
- `files.delete_trash` empties the trash for good and always goes through `ask`.

A file's name is foreign: someone else may have chosen it.

# Backups

Part of [Bande Intents](../../intents.md). Main noun `backup`. Owner: `bande-system-intents`, in
front of the backup service. Work package D15.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `backups.backup` (`:only`) | disk~ text, last, next date_time, running bool, size integer | all |
| `backups.version` | file ref, made date_time, size integer | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `backups.get` | `:only`, `properties` | `read` |  | done but `size`, which the backup service does not report | A |
| `backups.find_version` | `files`, `before` | `read`; foreign, as the files are opened |  | done | A |
| `backups.start` | `at` | `change` | `backups.stop` | done but `at` (C8) | A |
| `backups.restore` | `files`, `version`, `to`; keeps both | `change`; shared: `send` | `files.trash` | done | A |
| `backups.stop` | `:only` | `disrupt` |  | done | B |
| `backups.set_disk` | `disk`, `erase` | `critical` |  | ready | B |
| `backups.pause`, `backups.resume` | `:only` | `disrupt`; `change` | each other | ready | C |
| `backups.remove_disk` | `disk` | `critical` |  | ready | C |
| `backups.update` | `excluded` | `critical` | the earlier list | ready | C |

Phrases in Search: "back up now".

A version is one content of a file: backups that hold it unchanged are one version, made when the
file was last changed. A restore never overwrites: it writes beside what is there, through the
files owner's `Register`. The password of a backup is asked by its owner.

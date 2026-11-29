# Files

Part of [Bande Intents](../../intents.md). Main noun `file`; `files.location` is a server, volume or
standard folder. `archives` has the main noun `archive`. Owner: `bande-files-intents`. Work package
D1a, D1b.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `files.file` | name\* text, size integer, kind enum, modified, created, used date_time, access `private` `group` `others`, origin\* url, digest text, trashed bool | name, size, modified, kind |
| `files.location` | name~ text, kind `server` `volume` `folder`, connected bool, free integer, folder ref<files.file> (while connected) | all |
| `files.sync` | folder ref<files.file>, location ref, state `up-to-date` `syncing` `waiting` `paused` `needs-you`, waiting integer, last date_time | all |
| `archives.archive` (a view of a file) | items, size integer, names\* list<text> | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `files.find_location` | `text` | `read` |  | done; saved servers, mounted volumes and standard folders, no discovery | A |
| `archives.get` | `archive`, `properties` | foreign |  | done | A |
| `files.find` | `name`, `text`, `kind`, `within`, `recursive`, `modified_after`, `modified_before`, `used_after`, `larger_than`, `duplicates`, `trash`, `order` (`name`, `modified`, `used`, `size`) | `read`; foreign with `text` or where what is in it is |  | done | A |
| `files.get` | `files`, `properties` | as `find` |  | done | A |
| `files.find_sync` | `text` | `read` |  | new, with Synced folders | B |
| `files.create_folder` | `name`, `within` | `change`; shared: `send` | `files.trash` | done | A |
| `files.move`, `files.copy` | `files`, `to`, `new_folder`, `if_exists` (`keep-both`, `skip`) | `change`; shared: `send` | move back, trash the copies | done | A |
| `files.update` | `files`, `names` in the same order | `change`; shared: `send` | the old names | done | A |
| `files.trash`, `files.restore` | `files` | `change`; shared: `send` | each other | done | A |
| `files.reveal` | `file` | `show` |  | done | A |
| `archives.create` | `files`, `name`, `format` (`zip`, `tar-gz`, `tar-bz2`, `tar-xz`), `within` | `change`; shared: `send` | `files.trash` | done | A |
| `archives.extract` | `archive`, `within` | `change`; shared: `send` | `files.trash` | done | A |
| `files.open` | `files`, `app` | `show` |  | done | A |
| `files.compute_usage` | `within`, `depth`; gives file and size | `read` |  | done | A |
| `files.delete_trash` | `older_than` | `critical` |  | done | A |
| `files.connect_location` | `location` (a saved server) | `send` | `files.disconnect_location` | ready, only with a remembered sign-in | B |
| `files.disconnect_location` | `location` (a server) | `disrupt` |  | ready | B |
| `files.create_link` | `file`, `within` | `change`; shared: `send` | `files.trash` | ready (`libs/fs/src/ops.rs`) | B |
| `files.compute_changes` | `within`, `since` | `read`; foreign where what is in it is |  | new, on the backup client | B |
| `files.delete` | `files` | `critical`; shared: also `send` |  | ready | B |
| `files.add_location` | `address` (`uri`: `sftp`, `smb`, `davs`) | `send` | `files.remove_location` | part: saved servers | B |
| `files.remove_location` | `location` | `disrupt` |  | ready | B |
| `files.start_sync` | `sync` (look now) | `change`; shared: `send` | | new, with Synced folders | B |
| `files.pause_sync`, `files.resume_sync` | `sync` | `change` | each other | new, with Synced folders | B |
| `files.set_access` | `files`, `who` (`group`, `others`), `access` (`none`, `read`, `write`) | `disrupt`; wider for others: `critical` | the earlier access | ready (`libs/fs/src/permissions.rs`) | C |

Phrases in Search: "connect {location}".

`kind` is `folder`, `picture`, `sound`, `video`, `document`, `spreadsheet`, `presentation`,
`archive` or `other`. `within` is the home folder when it is absent. `find` leaves out what is hidden;
within a folder outside the home folder `text` matches names only. There is no `replace`; what
`Register` replaces goes to the Trash; given new content for a file Open gave, it writes it beside
that file and exchanges the two, reaching nothing else in the folder. `delete` and `delete_trash` name the count, the size
and the oldest and newest in the prompt, and an agent deletes only what it was granted. A move to a
server that has to be connected first is one plan and one prompt; a password or a new host key is
asked by Files, of the person. Moves between volumes are jobs, and cancelling leaves each file whole
on one side; a file that changes while it is copied stays where it was, and the job says so.

`extract` makes one new folder and what is in it is foreign; hidden items and application launchers
are left out, and nothing in it can be run. `within` is the folder of the archive, or of the first
file, when it is absent. `bande-fs` already refuses paths and
links out of the folder, devices and bombs. A password has no parameter: the app asks. The Archives
app is never started with a file, because it then expands at once.

Setting up, changing and stopping a [synced folder](../../../plans/apps/synced-folders.md), and
deciding a conflict, are the person's.

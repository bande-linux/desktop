# Software

Part of [Bande Intents](../../intents.md). Main noun `package`. Owner: the Software app. Work
package D10.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `software.package` | name~ text, summary\*, notes\* text, version text, size integer, installed, restart bool, source~ text, permissions list<text> | name, installed |
| `software.update` | package ref, version text, size integer, restart bool | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `software.find` | `text`, `installed` | `read` for names, foreign for descriptions |  | done | A |
| `software.find_update` |  | `read`, from what is already known |  | done | A |
| `software.get` | `packages`, `properties` | foreign |  | done | A |
| `software.find_unused` | `text` | `read` |  | done | B |
| `software.install` | `packages` | `critical` | `software.remove` | done | A |
| `software.remove` | `packages`, `keep_data` | `critical` | `software.install` | done; with `keep_data` off a Flatpak's own files are deleted | A |
| `software.install_update` | `updates` or all, `then` (`nothing`, `restart`, `shut-down`) | `critical` |  | done in `bande-packages`, shared with Settings; `at` comes with the shared timed plans | A |
| `software.open` | `package` | `show`; pictures load after the person's click |  | done | B |
| `software.start_check` |  | `disrupt` (contacts the sources) |  | done | B |
| `software.remove_unused` | `packages` | `critical` |  | done | B |

A package is known by its AppStream id, package name or Flatpak reference. Installing is from
sources already set up, by name, with the size, the source and the permissions in the prompt: the
system asks an administrator for a package, and nothing for a Flatpak of one's own, so there Allow
is the only question. Adding a source and installing a package file have no intent. A removal names
everything that goes with it. An unused package is one nothing needs anymore, as the package
manager itself says: a Debian package `autoremove` would remove, or a Flatpak runtime nothing runs
on. Installing updates stages for the next restart what only a restart can apply, and `then` asks
the shell to restart or shut down once it has finished.

# Processes

Part of [Bande Intents](../../intents.md). Main noun `process`. Owner: the System Monitor app. Work
package D11.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `processes.process` | name~ text, app ref, processor, memory, disk, network number, started date_time | all but started |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `processes.find` | `text`, `order` (`processor`, `memory`, `disk`, `network`) | `read` |  | done | A |
| `processes.get` | `processes`, `properties` | `read` |  | done | A |
| `processes.compute_load` | `properties`; gives them | `read` |  | done | A |
| `processes.stop` | `process`, `force` | `disrupt`; with `force` `critical` |  | done | A |

A process is known by its id, start time and boot. Command lines, environments, open files and
connections are not returned: they hold secrets. `stop` asks it to quit and refuses the session's
own (`session.slice`, the user's systemd and login scopes); `force` does not ask.

# Session

Part of [Bande Intents](../../intents.md). Main noun `session`; power and staying awake. Owner:
`bande-system-intents`. Work package D14.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `session.session` (`:only`) | battery integer, charging, awake bool, uptime duration, version text, blockers list<text>, stops date_time, computer, processor, graphics~ text, memory integer, battery_left duration | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `session.get` | `:only`, `properties` | `read` |  | done but `stops` (C8) and `graphics` | A |
| `session.pause` | `how` (`lock`, `sleep`) | lock `change`, sleep `disrupt` |  | done | A |
| `session.stop` | `how` (`log-out`, `restart`, `shut-down`), `at` | `disrupt` | `session.cancel` while it waits | C8: the dialog that asks the apps has no answer for a caller | A |
| `session.cancel` | `:only` | `change` for what the caller started, otherwise `disrupt` for an agent |  | C8 | A |
| `session.start_awake`, `session.stop_awake` | `until` | `change`, at most 4 hours; else `critical` | each other | done but `until` (C8) | A |

Phrases in Search: "lock", "sleep", "stay awake".

Staying awake lasts four hours, as `bande-stay-awake.service`; the screen still locks.

Open work is never forced: an app that asks about it keeps the session, and the plan ends
`declined`.

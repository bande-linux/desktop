# Notifications

Part of [Bande Intents](../../intents.md). Main noun `notification`; also `clipboard`. Owner:
`crates/services/notify-daemon` (`bande-notify`), `crates/services/clipboard`. Work package D16.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `notifications.notification` | app ref, title\*, body\* text, made date_time | app, made |
| `notifications.rule` | app ref, rule `on` `quiet` `off` | all |
| `clipboard.item` | title\* text, made date_time, types list<text> | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `notifications.find` | `text`, `app` | foreign |  | done | B |
| `notifications.find_rule` | `app` | `read` |  | done | B |
| `clipboard.find`, `clipboard.get` | `text`; `items`; concealed items do not exist | `critical`, foreign |  | ready; the library has no guard for a `find` or `get` | C |
| `notifications.create` | `title`, `body` (`text` 4 KiB); no actions, and the agent is named | `show` | `notifications.dismiss` | done | A |
| `notifications.set_rule` | `app`, `rule` (`on`, `quiet`, `off`) | `change`; for an agent `quiet` or `off`: `disrupt` | the earlier rule | done | A |
| `notifications.dismiss` | `notifications`, `app` | `change`; for an agent, of notifications it did not make: `disrupt` |  | done | B |
| `clipboard.set` | `text` (1 MiB) or a file | `change` or `disrupt`, see the [rules](../../intents.md#intents-that-would-add-up-to-one-of-these); `send` while the screen is shared | the earlier item, unless concealed | part: `text` | B |
| `clipboard.delete` | `items`, `older_than` | `disrupt` |  | part: `older_than`, as `items` come from `clipboard.find` | B |

`bande-notify` serves `notifications` on `org.bande.Notifications`, and `bande-clipboard` serves
`clipboard` on `org.bande.Clipboard`. `on` keeps a rule that already shows or sounds, else gives
the app's defaults, `quiet` keeps its notifications in the centre without a banner or a sound, and
`off` drops them. A rule's reference is its app's. An agent finds its own notifications and those of apps whose domains it may
read. While previews are hidden, a notification's body is neither found nor given. A notification
made through an intent carries the agent's name, or "Bande". The clipboard is `send` while the
notification daemon knows the screen is shared or recorded.

Activating another program's notification has no intent.

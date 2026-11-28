# Clock

Part of [Bande Intents](../../intents.md). Things `clock.alarm`, `clock.timer`, `clock.city`. Owner:
the Clock app. Work package D6.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `clock.alarm` | time time, date date, label text, enabled bool, repeats text, sound enum, ringing bool | all |
| `clock.timer` | length, left duration, state `running` `paused` `done`, label text | all |
| `clock.stopwatch` (`:only`) | running bool, elapsed duration | all |
| `clock.city` | name~ text, offset duration | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `clock.find_alarm`, `clock.find_timer` |  | `read`; foreign for a label an agent wrote |  | done | A |
| `clock.find_city` | `text`; those in Clock when absent | `read` |  | done | A |
| `clock.update_alarm` | `alarm`, `time`, `date`, `label`, `enabled`, `repeats` | `change`, or `disrupt` (below) | the earlier values | done | A |
| `clock.trash_alarm`, `clock.restore_alarm` | `alarm` | `change`, or `disrupt` (below) | each other | done | A |
| `clock.start_timer` | `length`, `label` | `change` | `clock.stop_timer` | done | A |
| `clock.pause_timer`, `clock.resume_timer`, `clock.stop_timer` | `timer` | `change`, or `disrupt` (below) | each other; a stopped timer starts again with what was left | done | A |
| `clock.snooze_alarm`, `clock.dismiss_alarm` | `alarm` | `change`, or `disrupt` (below) |  | done | A |
| `clock.create_alarm` | `time`, `date`, `label`, `repeats`, `sound` (`default`, `gentle`, `loud`) | `change` | `clock.trash_alarm` | done | A |
| `clock.compute_time` | `city`, `at`; gives a date_time | `read` |  | done | A |
| `clock.update_timer` | `timer`, `length`, `label` | `change` | the earlier values | app | B |
| `clock.start_stopwatch`, `clock.stop_stopwatch` | `:only` | `change` | each other | app | B |
| `clock.add_city`, `clock.remove_city` | `city` | `change` | each other | app | B |

An alarm or timer that is ringing is `disrupt` for an agent that did not make it; turning off a
ringing alarm silences it. A removed alarm is kept for a day. A city's token is the name of its
time zone. `repeats` is `DAILY`, or `WEEKLY` with days, and an alarm has that or a `date`. Labels
are at most 255 bytes, in the window too. The sounds are Clock's Mallet, Low and Knock; an alarm
with another one has no `sound`.

The owner is Clock's program, never its file. A process started to serve intents starts the
program without a window, which first rings or notifies the alarms it missed, as at any start, and
then performs; with no window ever opened and nothing left to wait for, it leaves after an idle
minute. While Clock's file cannot be read, every intent is refused and nothing is saved over it.

Phrases in Search: "timer {length}", "alarm {time}".

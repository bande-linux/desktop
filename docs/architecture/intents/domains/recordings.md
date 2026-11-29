# Recordings and speech

Part of [Bande Intents](../../intents.md). Main nouns `recording` and `reading`. Owner: the Recorder
app; `bande-system-intents` for speech. Work package A6, D22.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `recordings.recording` (a view of a file in the recordings folder) | length duration, recording bool | all |
| `speech.reading` (`:only`) | running bool | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `recordings.find` | `text`, `after` | `read` |  | done | B |
| `recordings.get` | `recording`, `properties` | `read` |  | done | C |
| `recordings.start` | `source` (a microphone's name), `name`; never unattended | `critical` |  | done | B |
| `recordings.stop` | `recording` | `change` for what the caller started, otherwise `disrupt` for an agent |  | done | B |
| `recordings.create_export` | `recording`, `format` (`opus`, `flac`), `begin`, `end` (`duration`), `within`; not of what an agent recorded, for an agent | `change`; shared: `send` | `files.trash` | done | B |
| `speech.start` | `text`, or a thing the caller may read | `show`; for an agent see the [rules](../../intents.md#intents-that-would-add-up-to-one-of-these) | `speech.stop` | new (Speech Dispatcher) | B |
| `speech.stop` |  | `show` |  | new | B |
| `recordings.pause`, `recordings.resume` | `recording` | `change` | each other | done | B |

Recorder records sound only; a screen recording is a file of [sharing](sharing.md). `start` is
`critical`, so Search offers no phrase for it.

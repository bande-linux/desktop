# Calculator and dictionary

Part of [Bande Intents](../../intents.md). `calculator` has no things; `dictionary` has the main
noun `entry`. Owner: `bande-system-intents`. Work package D21.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `dictionary.entry` | word, text text, language text, source~ text | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `dictionary.find` | `word`, `language` | `read`; foreign from a dictionary the person added or one converted from another format |  | done | A |
| `calculator.compute` | `expression`; gives a text | `read` |  | done | A |
| `dictionary.open` | `word` | `show`; refused while an online source is on |  | done | B |

Phrases in Search: "define {word}". Search shows results of its own for expressions.

`dictionary.find` uses installed dictionaries only and returns the entries' text. The calculator's
tape, adding dictionaries and online sources have no intent.

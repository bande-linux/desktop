# Routines

Part of [Bande Intents](../../intents.md). Main noun `routine`. Owner: `bande-routines`. Work
package C8.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `routines.routine` | name~ text, trigger text, at date_time, every text, steps list<text>, tile bool, unattended list<text>, missed bool, enabled bool, last date_time, by_agent bool | name, enabled |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `routines.find`, `routines.get` | `text`; `routines`, `properties` | `read` |  | done | B |
| `routines.create` | `name`, `at`, `every`, `missed`, `tile`, `steps`, `arguments`, `unattended` | the strongest effect in it | `routines.trash` | done | B |
| `routines.update` | `routine` and the same | as `create` | the earlier routine | done | B |
| `routines.trash`, `routines.restore` | `routine` | `change`; as `create` | each other | done | B |
| `routines.start` | `routine` | its effects |  | done | B |
| `routines.set_enabled` | `routine`, `enabled` | on: as `create`, off: `change` | the earlier value | done | B |

Phrases in Search: "run {routine}".

`steps` names intents in order; `arguments` holds one JSON object per step, its values for the
step's parameters, checked when the routine is made and spent when it fires. `at` names the first
fire, in its zone; `every` is an RFC 5545 rule made from `at`. `unattended` names the steps the
person let run without being there, by argument of `send` and `disrupt`; a `critical` step never
runs unattended. `tile` asks for a Quick Settings tile. A key is not an argument: given in
Settings ▸ Routines, kept in the global shortcuts store named by the routine's token under
`org.bande.Routines`, the service starts the routine whose id an `Activated` names. An event as a
trigger comes when an owner declares an event a routine can wait for; none does yet.

See [Later and by itself](../../intents.md#later-and-by-itself). Search runs them by name and by a
short alias the person gives.

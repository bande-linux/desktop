# Media

Part of [Bande Intents](../../intents.md). Main noun `player`. Owner: `bande-system-intents`. Work
package D7.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `media.player` | name~ text, app ref, state `playing` `paused` `stopped`, title\*, artist\* text, position, length duration, level integer | all but position |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `media.find` |  | `read` for players, foreign for what they play |  | done | A |
| `media.start`, `media.pause` | `player` | `change`; each is the other's undo |  | done | A |
| `media.set_track` | `player`, `track` (`next`, `previous`) | `change` |  | done | A |
| `media.set_volume` | `player`, `level`: the player's own volume | `change` | the earlier level | done | A |
| `media.set_position` | `player`, `position` | `change`; the earlier position is the undo |  | done | B |
| `media.set_speed` | `player`, `speed` | `change` | the earlier speed | app | B |
| `media.append` | `files`, sound and video without playlists; Bande's Player only | `change` | removes them | app | B |
| `media.set_stream` | `player`, `kind` (`sound`, `subtitles`), `stream` | `change` | the earlier stream | app (`libs/media`) | C |
| `media.open` | `player` | `show` |  | done | C |

Phrases in Search: "play", "pause", "next track", "previous track".

Any MPRIS player, also of other applications; a reference names the bus connection that has the
player's name. Without a `player` an intent acts on the one that plays, else the first that is
paused, else the first that is stopped. For an agent, every change but `media.pause` is `disrupt` on a player that is not Bande's
Player or Music. The level is the MPRIS `Volume`, which a player may not let others change; a volume above
100 % has no undo, and an undo is refused once the level has changed again. The undo of a
`media.set_position` is refused once the player has gone on to another track. The code is in
`crates/libs/intents-media`, whose MPRIS client Quick Settings uses too.

Playing a file is `files.open`; a library is [`music`](music.md).

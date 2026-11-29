# Music

Domain: [music](../../architecture/intents/domains/music.md). Package A4. Size L.

**There is.** The Music app (`crates/apps/music`): the Music folder read and followed, tags read
in a confined process through GStreamer, songs, albums, artists and M3U playlists, a queue played
by `bande-media-engine`, search, MPRIS through `bande-media-mpris` (shared with Player), Search
offers, and the `music` domain but `set_favourite`.

**Work.**
1. Gapless playback: the engine opens the next song only once one ended; `about-to-finish` in
   `bande-media-engine` and a `Command` to queue the next file.
2. Covers: the art the engine reads is not shown yet; a cover looked up only when asked, from a
   server the person set.
3. Playlists in the window (new, rename, add the selection), and `music.set_favourite`.

**Done when** 20,000 tracks are listed at once, and "play the new album" works with MPRIS and
intents alike.

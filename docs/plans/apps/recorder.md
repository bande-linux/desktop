# Recorder

Domain: [recordings](../../architecture/intents/domains/recordings.md). Package A6. Size M.

**There is.** `crates/apps/recorder`: recording from a chosen microphone to Opus or FLAC with pause,
marks and noise suppression (`webrtcdsp`) as a choice; a list with play, rename, trim into a copy
and Show in Files; recording on with the window closed, with a notification that says so; the
`recordings` domain; a recording written through every second, so a crash keeps all but its last
second.

**Left.** Share by Mail from the list (today through Files' Share menu); the Bande theme icon in
`data/icons/src/apps.py`; a two-hour recording and the microphone indicator checked on real
hardware.

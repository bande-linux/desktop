use bande_intents::{IN_SET, Intent, List, Name, Ref, Refs, Text, Thing, Words};
use bande_l10n::text;

pub const TEXT_BYTES: usize = 255;
pub const PLAYLIST_BYTES: usize = 8 << 20;

/// A song in the Music folder.
#[derive(Thing)]
#[thing(id = "music.track", title = text!("Song"))]
pub struct Track {
    pub reference: Ref<Self>,
    #[thing(foreign, find)]
    pub title: Text<TEXT_BYTES>,
    #[thing(foreign, find)]
    pub artist: Option<Text<TEXT_BYTES>>,
    #[thing(foreign)]
    pub album: Option<Text<TEXT_BYTES>>,
    pub length: Option<jiff::Span>,
}

/// An album, as the songs' tags name it.
#[derive(Thing)]
#[thing(id = "music.album", title = text!("Album"))]
pub struct Album {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub artist: Option<Name>,
}

/// An artist, as the songs' tags name them.
#[derive(Thing)]
#[thing(id = "music.artist", title = text!("Artist"))]
pub struct Artist {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
}

/// A playlist, kept as an M3U file.
#[derive(Thing)]
#[thing(id = "music.playlist", title = text!("Playlist"))]
pub struct Playlist {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub count: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Order {
    Album,
    Title,
    Added,
}

/// Find songs by words, artist, album, genre or playlist.
#[derive(Intent)]
#[intent(id = "music.find", title = text!("Find Songs"), effects = [Read, ReadForeign])]
pub struct Find {
    /// Words that are all in the title, artist or album.
    pub text: Option<Text<256>>,
    pub artist: Option<Ref<Artist>>,
    pub album: Option<Ref<Album>>,
    pub genre: Option<Text<TEXT_BYTES>>,
    pub playlist: Option<Ref<Playlist>>,
    /// By album and track, by title, or the newest first.
    pub order: Option<Order>,
}

/// Find albums by words in their name or artist.
#[derive(Intent)]
#[intent(id = "music.find_album", title = text!("Find Albums"), effects = [Read])]
pub struct FindAlbum {
    pub text: Option<Text<256>>,
}

/// Find artists by words in their name.
#[derive(Intent)]
#[intent(id = "music.find_artist", title = text!("Find Artists"), effects = [Read])]
pub struct FindArtist {
    pub text: Option<Text<256>>,
}

/// Find playlists by words in their name.
#[derive(Intent)]
#[intent(id = "music.find_playlist", title = text!("Find Playlists"), effects = [Read])]
pub struct FindPlaylist {
    pub text: Option<Text<256>>,
}

/// Play songs, an album, an artist or a playlist in place of the queue.
#[derive(Intent)]
#[intent(
    id = "music.start",
    title = text!("Play Music"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("play {album}"))]
)]
pub struct Start {
    pub tracks: Option<Refs<Track>>,
    pub album: Option<Ref<Album>>,
    pub artist: Option<Ref<Artist>>,
    pub playlist: Option<Ref<Playlist>>,
    /// In an order chosen at random.
    pub shuffle: bool,
}

/// Add songs to the end of the queue.
#[derive(Intent)]
#[intent(id = "music.append", title = text!("Add to Queue"), effects = [Change], undo)]
pub struct Append {
    pub tracks: Refs<Track>,
}

/// Make a playlist of songs.
#[derive(Intent)]
#[intent(id = "music.create_playlist", title = text!("New Playlist"), effects = [Change], undo)]
pub struct CreatePlaylist {
    pub name: Text<TEXT_BYTES>,
    pub tracks: Option<Refs<Track>>,
}

/// Rename a playlist, or add songs to its end and take songs out of it.
#[derive(Intent)]
#[intent(id = "music.update_playlist", title = text!("Change Playlist"), effects = [Change], undo)]
pub struct UpdatePlaylist {
    pub playlist: Ref<Playlist>,
    pub name: Option<Text<TEXT_BYTES>>,
    pub add: Option<Refs<Track>>,
    pub remove: Option<Refs<Track>>,
}

#[derive(Intent)]
#[intent(id = "music.put_back_queue", title = text!("Play Music"), effects = [Change])]
pub struct PutBackQueue {
    pub tracks: List<Ref<Track>, IN_SET>,
    pub at: Option<i64>,
}

#[derive(Intent)]
#[intent(id = "music.put_back_playlist", title = text!("Change Playlist"), effects = [Change])]
pub struct PutBackPlaylist {
    pub playlist: Ref<Playlist>,
    /// The file as it was; without it, the playlist is taken away.
    pub text: Option<Text<PLAYLIST_BYTES>>,
}

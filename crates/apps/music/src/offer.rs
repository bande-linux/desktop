use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use bande_search::{Offer, offer_in_background};

use crate::library::Library;

pub const DOMAIN: &str = "org.bande.Music";
pub const ALBUM_ARGUMENT: &str = "album:";
pub const ARTIST_ARGUMENT: &str = "artist:";
pub const PLAYLIST_ARGUMENT: &str = "playlist:";

/// Offers the albums, artists and playlists to the desktop's search, so that finding one there
/// plays it.
pub fn offer_library(library: &Library) {
    let albums = library.albums.iter().map(|album| Offer {
        id: format!("{ALBUM_ARGUMENT}{}", album.token),
        kind: "album".to_owned(),
        title: album.name.clone(),
        detail: album.artist.clone().unwrap_or_default(),
        target: format!("{ALBUM_ARGUMENT}{}", album.token),
        body: album.artist.clone().unwrap_or_default(),
    });
    let artists = library.artists.iter().map(|artist| Offer {
        id: format!("{ARTIST_ARGUMENT}{}", artist.token),
        kind: "artist".to_owned(),
        title: artist.name.clone(),
        detail: String::new(),
        target: format!("{ARTIST_ARGUMENT}{}", artist.token),
        body: String::new(),
    });
    let playlists = library.playlists.iter().map(|playlist| Offer {
        id: format!("{PLAYLIST_ARGUMENT}{}", playlist.token),
        kind: "playlist".to_owned(),
        title: playlist.name.clone(),
        detail: String::new(),
        target: format!("{PLAYLIST_ARGUMENT}{}", playlist.token),
        body: String::new(),
    });
    let items: Vec<Offer> = albums.chain(artists).chain(playlists).collect();
    let mut hasher = DefaultHasher::new();
    for item in &items {
        (&item.id, &item.title, &item.detail).hash(&mut hasher);
    }
    offer_in_background(DOMAIN, format!("{:016x}", hasher.finish()), items);
}

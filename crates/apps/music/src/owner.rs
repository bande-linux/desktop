use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bande_app::{Cx, MainLoop};
use bande_intents::{
    Describe, Domain, Done, Effect, Find, Found, IN_SET, Job, Limits, List, Name, Owner, Perform,
    Plan, Reason, Ref, Referent, Refusal, Row, RowKind, Store, Text, Undo, Wanted,
};
use bande_l10n::{tr, trn};
use bande_search::fold;

use crate::catalog::Catalog;
use crate::intents::{
    self, Album, Append, Artist, CreatePlaylist, FindAlbum, FindArtist, FindPlaylist, Order,
    Playlist, PutBackPlaylist, PutBackQueue, Start, TEXT_BYTES, Track, UpdatePlaylist,
};
use crate::library::{self, Library};
use crate::playback::{Queued, queued};
use crate::{INFO, MusicApp};

const DOMAIN: &str = "music";
const PROGRAM: &str = "/usr/bin/bande-music";
const SETTLING: Duration = Duration::from_secs(8);
const FOUND_AT_MOST: usize = 10_001;

/// The music domain, over the library and the program's queue.
pub struct Music {
    main_loop: MainLoop<MusicApp>,
    catalog: OnceLock<Arc<Catalog>>,
}

pub fn owner(main_loop: &MainLoop<MusicApp>) -> Owner {
    let main_loop = main_loop.clone();
    Owner::new(INFO.id, PROGRAM).with(
        Domain::new(move |_| {
            Ok(Music {
                main_loop: main_loop.clone(),
                catalog: OnceLock::new(),
            })
        })
        .find::<intents::Find>()
        .find::<FindAlbum>()
        .find::<FindArtist>()
        .find::<FindPlaylist>()
        .perform::<Start>()
        .perform::<Append>()
        .perform::<CreatePlaylist>()
        .perform::<UpdatePlaylist>()
        .private::<PutBackQueue>()
        .private::<PutBackPlaylist>(),
    )
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("There is no such song, album, artist or playlist"))
}

fn changed_since() -> Refusal {
    Refusal::conflict(tr!("The playlist was changed by something else"))
}

fn unsaved(error: &std::io::Error) -> Refusal {
    Refusal::failed(tr!(
        "The playlist could not be saved: {error}",
        error = error.to_string()
    ))
}

fn covered<T: Referent>(limits: &Limits, reference: &Ref<T>) -> bool {
    limits.covers(DOMAIN, reference.as_str())
}

fn words(text: Option<&Text<256>>) -> Vec<String> {
    text.map(|text| library::words(&text.0)).unwrap_or_default()
}

fn checked_name(name: &str) -> Result<String, Refusal> {
    let name = name.trim();
    match name.is_empty() || name.contains(char::is_control) {
        true => Err(Refusal::invalid(
            "name",
            vec![tr!("one line that is not empty")],
        )),
        false => Ok(Name::new(name).as_str().to_owned()),
    }
}

fn span(milliseconds: u64) -> Option<jiff::Span> {
    jiff::Span::try_from(Duration::from_millis(milliseconds)).ok()
}

fn shuffled<T>(items: &mut [T]) {
    for last in (1..items.len()).rev() {
        let mut bytes = [0u8; 8];
        if let Err(error) =
            rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty())
        {
            return tracing::warn!("cannot shuffle: {error}");
        }
        let other = (u64::from_le_bytes(bytes) % (last as u64 + 1)) as usize;
        items.swap(last, other);
    }
}

impl Music {
    fn catalog(&self) -> &Catalog {
        self.catalog.get_or_init(Catalog::shared)
    }

    fn library(&self) -> Arc<Library> {
        self.catalog().settled(SETTLING)
    }

    fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut MusicApp, &mut Cx<MusicApp>) -> T + Send + 'static,
    ) -> Result<T, Refusal> {
        self.main_loop.run_started(work)?.ok_or_else(|| {
            Refusal::unavailable(tr!(
                "Music could not start or is quitting. Try again in a moment."
            ))
        })
    }

    fn tracks(
        &self,
        library: &Library,
        tracks: &[Ref<Track>],
        limits: &Limits,
    ) -> Result<Vec<usize>, Refusal> {
        tracks
            .iter()
            .map(|track| {
                covered(limits, track)
                    .then(|| library.track(track.token()))
                    .flatten()
                    .ok_or_else(gone)
            })
            .collect()
    }

    fn change_queue(
        &self,
        job: &Job,
        change: impl FnOnce(&mut MusicApp, &mut Cx<MusicApp>) + Send + 'static,
    ) -> Result<Done<()>, Refusal> {
        let (earlier, at) = self.with(|app, _| app.queued())?;
        let tracks = earlier
            .iter()
            .take(IN_SET)
            .map(|token| Ref::new(token))
            .collect();
        let undo = Undo::by(PutBackQueue {
            tracks: List(tracks),
            at: i64::try_from(at).ok(),
        })?;
        job.keep(undo.clone())?;
        match self.with(change) {
            Ok(()) => Ok(Done::undone_by((), undo)),
            Err(refusal) => {
                if let Err(unkept) = job.not_done() {
                    tracing::warn!("cannot leave out an undo that was not needed: {unkept}");
                }
                Err(refusal)
            }
        }
    }

    fn playlist_text(&self, token: &str) -> Result<(library::Playlist, String), Refusal> {
        let playlist = self.library().playlist(token).cloned().ok_or_else(gone)?;
        let text = fs::read_to_string(&playlist.file).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => gone(),
            _ => Refusal::failed(error.to_string()),
        })?;
        Ok((playlist, text))
    }
}

impl Store for Music {
    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(put_back) = undo.arguments::<PutBackPlaylist>() {
            let now = match self.playlist_text(put_back.playlist.token()) {
                Ok((_, text)) => Some(text),
                Err(refusal) if refusal.reason == Reason::NotFound => None,
                Err(refusal) => return Err(refusal),
            };
            let changed = now != put_back.text.map(|text| text.0);
            return Ok(changed.then_some(undo));
        }
        match undo.arguments::<PutBackQueue>() {
            Some(_) => Ok(None),
            None => Ok(Some(undo)),
        }
    }

    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        if let Some(playlist) = Ref::<Playlist>::parse(reference) {
            return self.playlist_text(playlist.token()).map(|(_, text)| text);
        }
        let library = self.library();
        if let Some(track) = Ref::<Track>::parse(reference) {
            let index = library.track(track.token()).ok_or_else(gone)?;
            return Ok(library.tracks[index].path.to_string_lossy().into_owned());
        }
        if let Some(album) = Ref::<Album>::parse(reference) {
            return library
                .album(album.token())
                .map(|album| album.name.clone())
                .ok_or_else(gone);
        }
        if let Some(artist) = Ref::<Artist>::parse(reference) {
            return library
                .artist(artist.token())
                .map(|artist| artist.name.clone())
                .ok_or_else(gone);
        }
        Err(gone())
    }
}

impl Find<Music> for intents::Find {
    type Thing = Track;

    fn find(self, music: &Music, limits: &Limits) -> Result<Found<Track>, Refusal> {
        let library = music.library();
        let words = words(self.text.as_ref());
        let mut chosen: Option<Vec<usize>> = None;
        let mut narrow = |tracks: Vec<usize>| {
            chosen = Some(match chosen.take() {
                None => tracks,
                Some(kept) => {
                    let wanted: HashSet<usize> = tracks.into_iter().collect();
                    kept.into_iter()
                        .filter(|index| wanted.contains(index))
                        .collect()
                }
            });
        };
        if let Some(playlist) = &self.playlist {
            let found = covered(limits, playlist)
                .then(|| library.playlist(playlist.token()))
                .flatten()
                .ok_or_else(gone)?;
            narrow(library.playlist_tracks(found));
        }
        if let Some(album) = &self.album {
            let found = covered(limits, album)
                .then(|| library.album(album.token()))
                .flatten()
                .ok_or_else(gone)?;
            narrow(found.tracks.clone());
        }
        if let Some(artist) = &self.artist {
            let found = covered(limits, artist)
                .then(|| library.artist(artist.token()))
                .flatten()
                .ok_or_else(gone)?;
            narrow(found.tracks.clone());
        }
        let genre = self.genre.as_ref().map(|genre| fold(genre.0.trim()));
        let mut found: Vec<usize> = chosen
            .unwrap_or_else(|| (0..library.tracks.len()).collect())
            .into_iter()
            .filter(|index| {
                let track = &library.tracks[*index];
                let in_genre = genre.as_ref().is_none_or(|genre| {
                    track
                        .tags
                        .genre
                        .as_deref()
                        .is_some_and(|tagged| fold(tagged) == *genre)
                });
                in_genre && track.matches(&words)
            })
            .collect();
        match self.order {
            Some(Order::Title) => {
                found.sort_by_cached_key(|index| fold(&library.tracks[*index].title()));
            }
            Some(Order::Added) => {
                found.sort_by_key(|index| std::cmp::Reverse(library.tracks[*index].added));
            }
            Some(Order::Album) => found.sort_unstable(),
            None => {}
        }
        let references = found
            .into_iter()
            .map(|index| Ref::new(&library.tracks[index].token))
            .filter(|reference| covered(limits, reference))
            .take(FOUND_AT_MOST)
            .collect();
        Ok(Found {
            references,
            matched_foreign: !words.is_empty() || genre.is_some(),
        })
    }
}

impl Describe<Track> for Music {
    fn describe(
        &self,
        reference: &Ref<Track>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Track, Refusal> {
        let library = self.library();
        let track = covered(limits, reference)
            .then(|| library.track(reference.token()))
            .flatten()
            .and_then(|index| library.tracks.get(index))
            .ok_or_else(gone)?;
        let text = |text: Option<&String>| text.map(|text| Text::<TEXT_BYTES>::clipped(text));
        Ok(Track {
            reference: reference.clone(),
            title: Text::clipped(&track.title()),
            artist: wanted
                .has("artist")
                .then(|| text(track.tags.artist.as_ref()))
                .flatten(),
            album: wanted
                .has("album")
                .then(|| text(track.tags.album.as_ref()))
                .flatten(),
            length: wanted
                .has("length")
                .then(|| track.tags.length_ms.and_then(span))
                .flatten(),
        })
    }
}

fn found<T, I>(things: I, limits: &Limits, words: &[String]) -> Found<T>
where
    T: Referent,
    I: Iterator<Item = (String, String)>,
{
    Found::new(
        things
            .filter(|(_, text)| library::has_words(text, words))
            .map(|(token, _)| Ref::new(&token))
            .filter(|reference| covered(limits, reference))
            .take(FOUND_AT_MOST)
            .collect(),
    )
}

impl Find<Music> for FindAlbum {
    type Thing = Album;

    fn find(self, music: &Music, limits: &Limits) -> Result<Found<Album>, Refusal> {
        let library = music.library();
        let albums = library.albums.iter().map(|album| {
            let text = format!(
                "{} {}",
                album.name,
                album.artist.as_deref().unwrap_or_default()
            );
            (album.token.clone(), text)
        });
        Ok(found(albums, limits, &words(self.text.as_ref())))
    }
}

impl Describe<Album> for Music {
    fn describe(
        &self,
        reference: &Ref<Album>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Album, Refusal> {
        let library = self.library();
        let album = covered(limits, reference)
            .then(|| library.album(reference.token()))
            .flatten()
            .ok_or_else(gone)?;
        Ok(Album {
            reference: reference.clone(),
            title: Name::new(&album.name),
            name: wanted.has("name").then(|| Name::new(&album.name)),
            artist: wanted
                .has("artist")
                .then(|| album.artist.as_deref().map(Name::new))
                .flatten(),
        })
    }
}

impl Find<Music> for FindArtist {
    type Thing = Artist;

    fn find(self, music: &Music, limits: &Limits) -> Result<Found<Artist>, Refusal> {
        let library = music.library();
        let artists = library
            .artists
            .iter()
            .map(|artist| (artist.token.clone(), artist.name.clone()));
        Ok(found(artists, limits, &words(self.text.as_ref())))
    }
}

impl Describe<Artist> for Music {
    fn describe(
        &self,
        reference: &Ref<Artist>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Artist, Refusal> {
        let library = self.library();
        let artist = covered(limits, reference)
            .then(|| library.artist(reference.token()))
            .flatten()
            .ok_or_else(gone)?;
        Ok(Artist {
            reference: reference.clone(),
            title: Name::new(&artist.name),
            name: wanted.has("name").then(|| Name::new(&artist.name)),
        })
    }
}

impl Find<Music> for FindPlaylist {
    type Thing = Playlist;

    fn find(self, music: &Music, limits: &Limits) -> Result<Found<Playlist>, Refusal> {
        let library = music.library();
        let playlists = library
            .playlists
            .iter()
            .map(|playlist| (playlist.token.clone(), playlist.name.clone()));
        Ok(found(playlists, limits, &words(self.text.as_ref())))
    }
}

impl Describe<Playlist> for Music {
    fn describe(
        &self,
        reference: &Ref<Playlist>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Playlist, Refusal> {
        let library = self.library();
        let playlist = covered(limits, reference)
            .then(|| library.playlist(reference.token()))
            .flatten()
            .ok_or_else(gone)?;
        Ok(Playlist {
            reference: reference.clone(),
            title: Name::new(&playlist.name),
            name: wanted.has("name").then(|| Name::new(&playlist.name)),
            count: wanted
                .has("count")
                .then(|| i64::try_from(library.playlist_tracks(playlist).len()).ok())
                .flatten(),
        })
    }
}

fn songs(count: usize) -> String {
    trn!("{count} song", "{count} songs", count = count)
}

impl Perform<Music> for Start {
    type Prepared = Vec<Queued>;
    type Output = ();

    fn prepare(self, music: &Music, limits: &Limits) -> Result<Plan<Vec<Queued>>, Refusal> {
        let library = music.library();
        let given = [
            self.tracks.is_some(),
            self.album.is_some(),
            self.artist.is_some(),
            self.playlist.is_some(),
        ];
        if given.iter().filter(|given| **given).count() != 1 {
            return Err(Refusal::invalid(
                "tracks",
                vec![tr!("songs, an album, an artist or a playlist")],
            ));
        }
        let (indices, summary, reference) = if let Some(tracks) = &self.tracks {
            let indices = music.tracks(&library, &tracks.0, limits)?;
            let summary = tr!("Play {songs}", songs = songs(indices.len()));
            (indices, summary, None)
        } else if let Some(album) = &self.album {
            let found = covered(limits, album)
                .then(|| library.album(album.token()))
                .flatten()
                .ok_or_else(gone)?;
            let summary = tr!("Play the album {album}", album = found.name.clone());
            (found.tracks.clone(), summary, Some(album.as_str()))
        } else if let Some(artist) = &self.artist {
            let found = covered(limits, artist)
                .then(|| library.artist(artist.token()))
                .flatten()
                .ok_or_else(gone)?;
            let summary = tr!("Play {artist}", artist = found.name.clone());
            (found.tracks.clone(), summary, Some(artist.as_str()))
        } else if let Some(playlist) = &self.playlist {
            let found = covered(limits, playlist)
                .then(|| library.playlist(playlist.token()))
                .flatten()
                .ok_or_else(gone)?;
            let summary = tr!(
                "Play the playlist {playlist}",
                playlist = found.name.clone()
            );
            (
                library.playlist_tracks(found),
                summary,
                Some(playlist.as_str()),
            )
        } else {
            return Err(gone());
        };
        if indices.is_empty() {
            return Err(Refusal::not_found(tr!("There is nothing to play")));
        }
        let mut queue = queued(&library, &indices);
        if self.shuffle {
            shuffled(&mut queue);
        }
        Ok(Plan {
            effects: vec![Effect::Change],
            rows: vec![Row::new(
                RowKind::Count,
                tr!("Songs"),
                queue.len().to_string(),
            )],
            summary,
            references: reference.map(str::to_owned).into_iter().collect(),
            prepared: queue,
        })
    }

    fn perform(queue: Vec<Queued>, music: &Music, job: &Job) -> Result<Done<()>, Refusal> {
        music.change_queue(job, move |app, cx| app.replace_queue(cx, queue, 0, true))
    }
}

impl Perform<Music> for Append {
    type Prepared = Vec<Queued>;
    type Output = ();

    fn prepare(self, music: &Music, limits: &Limits) -> Result<Plan<Vec<Queued>>, Refusal> {
        let library = music.library();
        let indices = music.tracks(&library, &self.tracks.0, limits)?;
        let queue = queued(&library, &indices);
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Add {songs} to the queue", songs = songs(queue.len())),
            rows: vec![Row::new(
                RowKind::Count,
                tr!("Songs"),
                queue.len().to_string(),
            )],
            references: Vec::new(),
            prepared: queue,
        })
    }

    fn perform(more: Vec<Queued>, music: &Music, job: &Job) -> Result<Done<()>, Refusal> {
        music.change_queue(job, move |app, cx| app.append(cx, more))
    }
}

impl Perform<Music> for PutBackQueue {
    type Prepared = (Vec<Queued>, usize);
    type Output = ();

    fn prepare(
        self,
        music: &Music,
        limits: &Limits,
    ) -> Result<Plan<(Vec<Queued>, usize)>, Refusal> {
        let library = music.library();
        let earlier_at = self.at.and_then(|at| usize::try_from(at).ok()).unwrap_or(0);
        let mut indices = Vec::new();
        let mut at = 0;
        for (position, track) in self.tracks.0.iter().enumerate() {
            if let Some(index) = covered(limits, track)
                .then(|| library.track(track.token()))
                .flatten()
            {
                at += usize::from(position < earlier_at);
                indices.push(index);
            }
        }
        let queue = queued(&library, &indices);
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Put back the queue of {songs}", songs = songs(queue.len())),
            rows: vec![Row::new(
                RowKind::Count,
                tr!("Songs"),
                queue.len().to_string(),
            )],
            references: Vec::new(),
            prepared: (queue, at),
        })
    }

    fn perform(
        (queue, at): (Vec<Queued>, usize),
        music: &Music,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        music
            .with(move |app, cx| app.replace_queue(cx, queue, at, false))
            .map(Done::new)
    }
}

pub struct Written {
    token: String,
    name: String,
    entries: Vec<PathBuf>,
    earlier: Option<String>,
}

fn write(written: Written, music: &Music, job: &Job) -> Result<Done<Playlist>, Refusal> {
    let reference = Ref::<Playlist>::new(&written.token);
    let undo = Undo::by(PutBackPlaylist {
        playlist: reference.clone(),
        text: written.earlier.clone().map(Text::from),
    })?
    .touching(&reference, &["name", "count"]);
    if let Some(earlier) = &written.earlier
        && music.playlist_text(&written.token)?.1 != *earlier
    {
        return Err(changed_since());
    }
    job.keep(undo.clone())?;
    music
        .catalog()
        .write_playlist(Some(&written.token), &written.name, &written.entries)
        .map_err(|error| unsaved(&error))?;
    let playlist = music.describe(
        &reference,
        &Wanted::of(&["name", "count"]),
        &Limits::default(),
    )?;
    Ok(Done::undone_by(playlist, undo))
}

impl Perform<Music> for CreatePlaylist {
    type Prepared = Written;
    type Output = Playlist;

    fn prepare(self, music: &Music, limits: &Limits) -> Result<Plan<Written>, Refusal> {
        if limits.within(DOMAIN).is_some() {
            return Err(Refusal::new(
                Reason::NotGranted,
                tr!("Nothing new may be made here"),
            ));
        }
        let name = checked_name(&self.name.0)?;
        let library = music.library();
        let tracks = self.tracks.map(|tracks| tracks.0).unwrap_or_default();
        let indices = music.tracks(&library, &tracks, limits)?;
        let entries: Vec<PathBuf> = indices
            .iter()
            .map(|index| library.tracks[*index].path.clone())
            .collect();
        let token = library::new_token().map_err(|error| Refusal::failed(error.to_string()))?;
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("New playlist {name}", name = name.clone()),
            rows: vec![
                Row::new(RowKind::Text, tr!("Name"), name.clone()),
                Row::new(RowKind::Count, tr!("Songs"), entries.len().to_string()),
            ],
            references: Vec::new(),
            prepared: Written {
                token,
                name,
                entries,
                earlier: None,
            },
        })
    }

    fn perform(written: Written, music: &Music, job: &Job) -> Result<Done<Playlist>, Refusal> {
        write(written, music, job)
    }
}

impl Perform<Music> for UpdatePlaylist {
    type Prepared = Written;
    type Output = Playlist;

    fn prepare(self, music: &Music, limits: &Limits) -> Result<Plan<Written>, Refusal> {
        if !covered(limits, &self.playlist) {
            return Err(gone());
        }
        let (playlist, earlier) = music.playlist_text(self.playlist.token())?;
        if !library::is_rewritable(&earlier) {
            return Err(Refusal::conflict(tr!(
                "The playlist has lines Music cannot keep, such as stream addresses"
            )));
        }
        let name = match &self.name {
            Some(name) => checked_name(&name.0)?,
            None => playlist.name.clone(),
        };
        let library = music.library();
        let paths = |tracks: Option<&bande_intents::Refs<Track>>| -> Result<Vec<PathBuf>, Refusal> {
            let tracks = tracks.map(|tracks| tracks.0.as_slice()).unwrap_or_default();
            Ok(music
                .tracks(&library, tracks, limits)?
                .into_iter()
                .map(|index| library.tracks[index].path.clone())
                .collect())
        };
        let removed: HashSet<PathBuf> = paths(self.remove.as_ref())?.into_iter().collect();
        let added = paths(self.add.as_ref())?;
        let mut entries: Vec<PathBuf> = playlist
            .entries
            .iter()
            .filter(|entry| !removed.contains(*entry))
            .cloned()
            .collect();
        let taken_out = playlist.entries.len() - entries.len();
        entries.extend(added.iter().cloned());
        let mut rows = vec![Row::new(RowKind::Text, tr!("Name"), name.clone())];
        if !added.is_empty() {
            rows.push(Row::new(
                RowKind::Count,
                tr!("Added"),
                added.len().to_string(),
            ));
        }
        if taken_out > 0 {
            rows.push(Row::new(
                RowKind::Count,
                tr!("Taken out"),
                taken_out.to_string(),
            ));
        }
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Change the playlist {name}", name = playlist.name.clone()),
            rows,
            references: vec![self.playlist.as_str().to_owned()],
            prepared: Written {
                token: playlist.token,
                name,
                entries,
                earlier: Some(earlier),
            },
        })
    }

    fn perform(written: Written, music: &Music, job: &Job) -> Result<Done<Playlist>, Refusal> {
        write(written, music, job)
    }
}

impl Perform<Music> for PutBackPlaylist {
    type Prepared = (String, Option<String>);
    type Output = ();

    fn prepare(
        self,
        _music: &Music,
        limits: &Limits,
    ) -> Result<Plan<(String, Option<String>)>, Refusal> {
        if !covered(limits, &self.playlist) {
            return Err(gone());
        }
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Put back a playlist"),
            rows: Vec::new(),
            references: vec![self.playlist.as_str().to_owned()],
            prepared: (
                self.playlist.token().to_owned(),
                self.text.map(|text| text.0),
            ),
        })
    }

    fn perform(
        (token, text): (String, Option<String>),
        music: &Music,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        music
            .catalog()
            .put_back_playlist(&token, text.as_deref())
            .map(|()| Done::new(()))
            .map_err(|error| unsaved(&error))
    }
}

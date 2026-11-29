use std::path::{Path, PathBuf};

use bande_content::{PhotoFacts, Reading, read_photo};
use bande_intents::{
    Describe, Effect, Found, IN_SET, Intent, Limits, List, Location, Name, Reason, Ref, Refs,
    Refusal, Text, Thing, Wanted,
};
use bande_l10n::{text, tr};
use jiff::Zoned;
use rustix::fs::OFlags;

use crate::find::listed_hidden;
use crate::intents::File;
use crate::look::shortened;
use crate::opening::opened;
use crate::reach::{Reached, Scope, no_file};
use crate::store::Files;
use crate::tokens::Seen;

const DOMAIN: &str = "photos";
const PLACES: &str = "places";
const KEPT: usize = IN_SET + 1;
const NEAR_METRES: f64 = 1000.0;
const READ: [&str; 7] = [
    "taken", "width", "height", "camera", "lens", "exposure", "place",
];

/// A photo, which is a file.
#[derive(Thing)]
#[thing(id = "photos.photo", title = text!("Photo"), view_of = ["files.file"])]
pub struct Photo {
    pub reference: Ref<Self>,
    #[thing(foreign)]
    pub title: Text<1024>,
    #[thing(find)]
    pub taken: Option<Zoned>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    #[thing(find)]
    pub camera: Option<Name>,
    pub lens: Option<Name>,
    #[thing(foreign)]
    pub exposure: Option<Text<256>>,
    /// Only with the permission Places.
    pub place: Option<Location>,
}

/// Find photos in the home folder by when they were taken, their camera and where.
#[derive(Intent)]
#[intent(id = "photos.find", title = text!("Find Photos"), effects = [Read, ReadForeign])]
pub struct Find {
    pub taken_after: Option<Zoned>,
    pub taken_before: Option<Zoned>,
    /// Words of the camera's name.
    pub camera: Option<Text<255>>,
    /// Words of the lens's name.
    pub lens: Option<Text<255>>,
    /// The folder to look in; the home folder when absent.
    pub within: Option<Ref<File>>,
    /// Near a place, within its `u` in metres or a kilometre; it needs the permission Places.
    pub near: Option<Location>,
}

/// Get what the camera wrote about photos.
#[derive(Intent)]
#[intent(id = "photos.get", title = text!("Get Photos"), effects = [Read, ReadForeign])]
pub struct Get {
    pub photos: Refs<Photo>,
    pub properties: List<Text<64>, 16>,
}

fn not_a_photo() -> Refusal {
    Refusal::conflict(tr!("This is not a photo"))
}

fn places_not_granted() -> Refusal {
    Refusal::new(Reason::NotGranted, tr!("Places are not permitted"))
}

fn as_file(photo: &Ref<Photo>) -> Result<Ref<File>, Refusal> {
    Ref::parse(photo.as_str()).ok_or_else(no_file)
}

fn is_photo(reached: &Reached) -> bool {
    reached.at.metadata.is_file()
        && reached.trashed.is_none()
        && Reading::photo(Path::new(&reached.shown_name())).is_some()
}

fn near(place: &Location) -> Option<(f64, f64, f64)> {
    let mut parts = place.0.strip_prefix("geo:")?.split(';');
    let (latitude, longitude) = parts.next()?.split_once(',')?;
    let longitude = longitude.split(',').next()?;
    let metres = parts
        .find_map(|part| part.strip_prefix("u="))
        .map_or(Some(NEAR_METRES), |metres| metres.parse().ok())?;
    Some((latitude.parse().ok()?, longitude.parse().ok()?, metres))
}

fn seconds(taken: Option<&Zoned>, otherwise: i64) -> i64 {
    taken.map_or(otherwise, |taken| taken.timestamp().as_second())
}

#[zbus::proxy(
    interface = "org.bande.Search.Photos",
    default_service = "org.bande.Search",
    default_path = "/org/bande/Search/Photos"
)]
trait Photos {
    fn find(
        &self,
        within: &str,
        taken: (i64, i64),
        camera: &str,
        lens: &str,
        near: &[(f64, f64, f64)],
        limit: u32,
    ) -> zbus::Result<Vec<(String, i64)>>;
}

impl bande_intents::Find<Files> for Find {
    type Thing = Photo;

    fn find(self, owner: &Files, limits: &Limits) -> Result<Found<Photo>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let near = match &self.near {
            Some(_) if !limits.allows(PLACES, Effect::Read) => return Err(places_not_granted()),
            Some(place) => vec![near(place).ok_or_else(|| {
                Refusal::invalid("near", vec!["geo:59.33,18.07;u=100".to_owned()])
            })?],
            None => Vec::new(),
        };
        let taken = (
            seconds(self.taken_after.as_ref(), i64::MIN),
            seconds(self.taken_before.as_ref(), i64::MAX),
        );
        let camera = self.camera.as_ref().map_or("", |text| text.0.as_str());
        let lens = self.lens.as_ref().map_or("", |text| text.0.as_str());
        let photos = PhotosProxyBlocking::new(&owner.connection)?;
        let mut found: Vec<(PathBuf, i64)> = Vec::new();
        for root in owner.roots(self.within.as_ref(), &scope)? {
            match (root.starts_with(&owner.home), &self.within) {
                (true, _) => {}
                (false, None) => continue,
                (false, Some(_)) => {
                    return Err(Refusal::unavailable(tr!(
                        "Only photos in the home folder can be found"
                    )));
                }
            }
            let listed = photos.find(
                &root.to_string_lossy(),
                taken,
                camera,
                lens,
                &near,
                u32::try_from(KEPT).unwrap_or(u32::MAX),
            )?;
            found.extend(
                listed
                    .into_iter()
                    .map(|(path, taken)| (PathBuf::from(path), taken))
                    .filter(|(path, _)| path.starts_with(&root) && !listed_hidden(path, &root)),
            );
        }
        found.sort_by_key(|found| std::cmp::Reverse(found.1));
        found.truncate(KEPT);
        let seen: Vec<Seen> = found
            .into_iter()
            .filter_map(|(path, _)| {
                let metadata = std::fs::symlink_metadata(&path).ok()?;
                Some(Seen {
                    path,
                    metadata: Some(metadata),
                    follows: true,
                })
            })
            .collect();
        Ok(Found {
            references: owner
                .references(&seen)?
                .iter()
                .map(|file| Ref::new(file.token()))
                .collect(),
            matched_foreign: false,
        })
    }
}

impl Describe<Photo> for Files {
    fn describe(
        &self,
        photo: &Ref<Photo>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Photo, Refusal> {
        let reached = self.reach(&as_file(photo)?, &Scope::new(limits, DOMAIN))?;
        if !is_photo(&reached) {
            return Err(not_a_photo());
        }
        let facts = match READ.iter().any(|name| wanted.has(name)) {
            true => read_photo(opened(&reached.at, OFlags::NONBLOCK)?).unwrap_or_default(),
            false => PhotoFacts::default(),
        };
        let places = limits.allows(PLACES, Effect::Read);
        Ok(Photo {
            reference: photo.clone(),
            title: reached.shown_name().into(),
            taken: facts.taken_at(),
            width: facts.width.map(i64::from),
            height: facts.height.map(i64::from),
            camera: facts.camera.as_deref().map(Name::new),
            lens: facts.lens.as_deref().map(Name::new),
            exposure: facts.exposure.map(shortened),
            place: facts
                .place
                .filter(|_| places)
                .map(|(latitude, longitude)| Location(format!("geo:{latitude:.6},{longitude:.6}"))),
        })
    }
}

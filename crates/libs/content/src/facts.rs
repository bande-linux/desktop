use std::io::Cursor;

use exif::{Exif, In, Tag};
use serde::{Deserialize, Serialize};

use crate::decode::Kind;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub kind: Option<Kind>,
    pub natural: Option<(u32, u32)>,
    pub frames: Option<(usize, bool)>,
    pub camera: Vec<(&'static str, String)>,
}

impl Facts {
    pub fn frames(self, count: usize, complete: bool) -> Self {
        Self {
            frames: (count > 1).then_some((count, complete)),
            ..self
        }
    }
}

const SHOWN: [(&str, &[Tag]); 7] = [
    ("info-camera", &[Tag::Make, Tag::Model]),
    ("info-lens", &[Tag::LensModel]),
    ("info-taken", &[Tag::DateTimeOriginal]),
    ("info-exposure", &[Tag::ExposureTime]),
    ("info-aperture", &[Tag::FNumber]),
    ("info-iso", &[Tag::PhotographicSensitivity]),
    ("info-focal-length", &[Tag::FocalLength]),
];

fn text(exif: &Exif, tag: Tag) -> Option<String> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    let shown = field.display_value().with_unit(exif).to_string();
    let shown = shown.trim().trim_matches('"').trim().to_owned();
    (!shown.is_empty()).then_some(shown)
}

fn degrees(exif: &Exif, value: Tag) -> Option<f64> {
    let field = exif.get_field(value, In::PRIMARY)?;
    let exif::Value::Rational(parts) = &field.value else {
        return None;
    };
    let degrees = parts
        .iter()
        .take(3)
        .zip([1.0, 60.0, 3600.0])
        .map(|(part, divisor)| part.to_f64() / divisor)
        .sum::<f64>();
    degrees.is_finite().then_some(degrees)
}

fn location(exif: &Exif) -> Option<String> {
    let coordinate = |value: Tag, reference: Tag| {
        let side = text(exif, reference).unwrap_or_default();
        Some(
            format!("{:.5}° {side}", degrees(exif, value)?)
                .trim()
                .to_owned(),
        )
    };
    Some(format!(
        "{}, {}",
        coordinate(Tag::GPSLatitude, Tag::GPSLatitudeRef)?,
        coordinate(Tag::GPSLongitude, Tag::GPSLongitudeRef)?
    ))
}

fn signed(exif: &Exif, value: Tag, reference: Tag, negative: &str) -> Option<f64> {
    let degrees = degrees(exif, value)?;
    Some(
        match text(exif, reference).is_some_and(|side| side.starts_with(negative)) {
            true => -degrees,
            false => degrees,
        },
    )
}

/// What a camera wrote about a photo, as values.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PhotoFacts {
    /// The date and time on the camera's clock when it was taken, as `2026-11-24T13:00:00`.
    pub taken: Option<String>,
    /// Minutes east of UTC that `taken` is in, when the camera wrote it.
    pub offset: Option<i16>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub exposure: Option<String>,
    /// Latitude and longitude in degrees.
    pub place: Option<(f64, f64)>,
}

impl PhotoFacts {
    /// When it was taken: in the zone the camera wrote, else in this computer's zone.
    pub fn taken_at(&self) -> Option<jiff::Zoned> {
        let civil: jiff::civil::DateTime = self.taken.as_deref()?.parse().ok()?;
        match self.offset {
            Some(minutes) => {
                let offset = jiff::tz::Offset::from_seconds(i32::from(minutes) * 60).ok()?;
                civil.to_zoned(jiff::tz::TimeZone::fixed(offset)).ok()
            }
            None => civil.to_zoned(jiff::tz::TimeZone::system()).ok(),
        }
    }
}

fn taken(exif: &Exif) -> Option<(String, Option<i16>)> {
    let field = exif.get_field(Tag::DateTimeOriginal, In::PRIMARY)?;
    let exif::Value::Ascii(parts) = &field.value else {
        return None;
    };
    let mut taken = exif::DateTime::from_ascii(parts.first()?).ok()?;
    if let Some(exif::Value::Ascii(offset)) = exif
        .get_field(Tag::OffsetTimeOriginal, In::PRIMARY)
        .map(|field| &field.value)
        && let Some(offset) = offset.first()
        && taken.parse_offset(offset).is_err()
    {
        taken.offset = None;
    }
    let shown = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        taken.year, taken.month, taken.day, taken.hour, taken.minute, taken.second
    );
    let valid = shown.parse::<jiff::civil::DateTime>().is_ok();
    valid.then_some((shown, taken.offset))
}

const NEW_SUBFILE_TYPE: Tag = Tag(exif::Context::Tiff, 0x00fe);

fn dimensions(bytes: &[u8], exif: Option<&Exif>) -> Option<(u32, u32)> {
    let preview_first = exif
        .and_then(|exif| exif.get_field(NEW_SUBFILE_TYPE, In::PRIMARY))
        .and_then(|field| field.value.get_uint(0))
        .is_some_and(|kind| kind & 1 != 0);
    if preview_first {
        return None;
    }
    let read = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok());
    let (width, height) = read.or_else(|| {
        let side = |tag| exif?.get_field(tag, In::PRIMARY)?.value.get_uint(0);
        Some((side(Tag::PixelXDimension)?, side(Tag::PixelYDimension)?))
    })?;
    let turned = exif
        .and_then(|exif| exif.get_field(Tag::Orientation, In::PRIMARY))
        .and_then(|field| field.value.get_uint(0))
        .is_some_and(|orientation| (5..=8).contains(&orientation));
    Some(match turned {
        true => (height, width),
        false => (width, height),
    })
}

/// Reads what a camera wrote in the photo `bytes`, and its size as it is shown.
pub fn photo_facts(bytes: &[u8]) -> PhotoFacts {
    let exif = exif::Reader::new()
        .read_from_container(&mut Cursor::new(bytes))
        .ok();
    let (width, height) = dimensions(bytes, exif.as_ref()).unzip();
    let Some(exif) = exif else {
        return PhotoFacts {
            width,
            height,
            ..PhotoFacts::default()
        };
    };
    let joined = |tags: &[Tag]| {
        let mut parts: Vec<String> = tags.iter().filter_map(|tag| text(&exif, *tag)).collect();
        if let [make, model] = parts.as_slice()
            && model.starts_with(make.as_str())
        {
            parts.remove(0);
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    };
    let (taken, offset) = taken(&exif).unzip();
    let place = signed(&exif, Tag::GPSLatitude, Tag::GPSLatitudeRef, "S")
        .zip(signed(&exif, Tag::GPSLongitude, Tag::GPSLongitudeRef, "W"))
        .filter(|(latitude, longitude)| latitude.abs() <= 90.0 && longitude.abs() <= 180.0);
    PhotoFacts {
        taken,
        offset: offset.flatten(),
        width,
        height,
        camera: joined(&[Tag::Make, Tag::Model]),
        lens: joined(&[Tag::LensModel]),
        exposure: joined(&[Tag::ExposureTime, Tag::FNumber])
            .into_iter()
            .chain(text(&exif, Tag::PhotographicSensitivity).map(|iso| format!("ISO {iso}")))
            .reduce(|exposure, iso| format!("{exposure} {iso}")),
        place,
    }
}

pub fn container_facts(bytes: &[u8]) -> Facts {
    let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes));
    camera_facts(exif.ok().map(|exif| exif.buf().to_vec()))
}

pub fn camera_facts(chunk: Option<Vec<u8>>) -> Facts {
    let Some(exif) = chunk.and_then(|chunk| exif::Reader::new().read_raw(chunk).ok()) else {
        return Facts::default();
    };
    let mut camera: Vec<(&'static str, String)> = SHOWN
        .iter()
        .filter_map(|(label, tags)| {
            let mut parts: Vec<String> = tags.iter().filter_map(|tag| text(&exif, *tag)).collect();
            if let [make, model] = parts.as_slice()
                && model.starts_with(make.as_str())
            {
                parts.remove(0);
            }
            (!parts.is_empty()).then(|| (*label, parts.join(" ")))
        })
        .collect();
    if let Some(place) = location(&exif) {
        camera.push(("info-location", place));
    }
    Facts {
        camera,
        ..Facts::default()
    }
}

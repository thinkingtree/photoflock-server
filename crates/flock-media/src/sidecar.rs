//! A RAW's XMP sidecar: its capture date (and offset), GPS and orientation win over the RAW's own EXIF.

use crate::{attribute_value, element_value};
use flock_format::dates::{self, Clock};

/// The names a RAW's sidecar may have beside it, preferred first, as the app looks for them: `IMG_1.CR2.xmp`, then
/// the Adobe style `IMG_1.xmp`, each in either case.
pub fn names(raw: &str) -> [String; 4] {
    let stem = flock_format::paths::split_name(raw).0;
    [format!("{raw}.xmp"), format!("{raw}.XMP"), format!("{stem}.xmp"), format!("{stem}.XMP")]
}

/// Sidecars larger than this are never read (the app's limit).
pub const MAX_SIZE: u64 = 8 << 20;

/// What a sidecar says, before it's applied.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sidecar {
    /// The capture time, as EXIF-style text and its offset.
    pub date: Option<Clock>,
    pub location: Option<(f64, f64)>,
    pub orientation: Option<u16>,
}

/// The first value of `property` the packet holds, as an attribute or an element, as the app reads it.
fn property(text: &str, name: &str) -> Option<String> {
    let value = attribute_value(text, name, '"').or_else(|| attribute_value(text, name, '\'')).or_else(|| element_value(text, name))?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// A sidecar's values, as the app reads them: the parts the helper's rows use.
pub fn read(packet: &[u8]) -> Sidecar {
    let text = String::from_utf8_lossy(packet);
    let mut sidecar = Sidecar::default();
    for name in ["exif:DateTimeOriginal", "photoshop:DateCreated", "xmp:CreateDate", "exif:DateTimeDigitized"] {
        if let Some(clock) = property(&text, name).and_then(|v| dates::xmp_date(&v)) {
            sidecar.date = Some(clock);
            break;
        }
    }
    let coordinate = |name: &str, positive: char, negative: char| property(&text, name).and_then(|v| coordinate(&v, positive, negative));
    if let (Some(latitude), Some(longitude)) = (coordinate("exif:GPSLatitude", 'N', 'S'), coordinate("exif:GPSLongitude", 'E', 'W')) {
        if !(latitude == 0.0 && longitude == 0.0) {
            sidecar.location = Some((latitude, longitude));
        }
    }
    sidecar.orientation = property(&text, "tiff:Orientation").and_then(|v| v.trim().parse::<u16>().ok()).filter(|o| (1..=8).contains(o));
    sidecar
}

/// XMP GPS: `DDD,MM.mmmk` or `DDD,MM,SSk`, `k` a hemisphere letter.
pub fn coordinate(text: &str, positive: char, negative: char) -> Option<f64> {
    let body = text.trim_matches(' ');
    let hemisphere = body.chars().last()?;
    if hemisphere != positive && hemisphere != negative {
        return None;
    }
    let body = &body[..body.len() - hemisphere.len_utf8()];
    let parts: Vec<Option<f64>> = body.split(',').map(|p| p.trim_matches(' ').parse::<f64>().ok()).collect();
    if !(1..=3).contains(&parts.len()) || parts.iter().any(Option::is_none) {
        return None;
    }
    let value: f64 = parts.iter().flatten().enumerate().map(|(i, v)| v / 60f64.powi(i as i32)).sum();
    if !value.is_finite() || value > if positive == 'N' { 90.0 } else { 180.0 } {
        return None;
    }
    Some(if hemisphere == negative { -value } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lightroom_sidecar() {
        let packet = br#"<x:xmpmeta><rdf:RDF><rdf:Description exif:DateTimeOriginal="2023-06-07T08:09:10.00+02:00"
            exif:GPSLatitude="48,51.5N" exif:GPSLongitude="2,21,0E" tiff:Orientation="6"/></rdf:RDF></x:xmpmeta>"#;
        let sidecar = read(packet);
        assert_eq!(sidecar.date, Some(Clock { text: "2023:06:07 08:09:10".into(), offset: Some("+02:00".into()) }));
        let (lat, lon) = sidecar.location.unwrap();
        assert!((lat - 48.858333).abs() < 1e-5 && (lon - 2.35).abs() < 1e-9);
        assert_eq!(sidecar.orientation, Some(6));
    }

    #[test]
    fn names_and_coordinates() {
        assert_eq!(names("IMG_1.CR2"), ["IMG_1.CR2.xmp", "IMG_1.CR2.XMP", "IMG_1.xmp", "IMG_1.XMP"].map(String::from));
        assert_eq!(coordinate("33,52.5S", 'N', 'S'), Some(-33.875));
        assert_eq!(coordinate("91,0N", 'N', 'S'), None);
        assert_eq!(coordinate("10,x,1N", 'N', 'S'), None);
        assert_eq!(coordinate("10", 'N', 'S'), None);
    }
}

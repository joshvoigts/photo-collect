use std::time::{SystemTime, UNIX_EPOCH};

/// Days since the Unix epoch -> (year, month, day). Howard Hinnant's
/// `civil_from_days` algorithm; exact for the whole proleptic Gregorian
/// calendar, no dependencies.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11], March-based year
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// Unix seconds -> ("20240714", "143022").
pub fn stamp_from_epoch(secs: i64) -> (String, String) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (
        format!("{y:04}{m:02}{d:02}"),
        format!("{:02}{:02}{:02}", rem / 3600, (rem % 3600) / 60, rem % 60),
    )
}

/// EXIF date-time ("2024:07:14 14:30:22") -> ("20240714", "143022").
/// Returns None for anything that does not parse sanely.
pub fn normalize_exif(s: &str) -> Option<(String, String)> {
    let (date, time) = s.split_once(' ')?;
    let d: Vec<&str> = date.split(':').collect();
    let t: Vec<&str> = time.split(':').collect();
    if d.len() != 3 || t.len() < 3 {
        return None;
    }
    let (y, mo, da): (u32, u32, u32) = (d[0].parse().ok()?, d[1].parse().ok()?, d[2].parse().ok()?);
    let (h, mi, se): (u32, u32, u32) = (t[0].parse().ok()?, t[1].parse().ok()?, t[2].parse().ok()?);
    if !(1970..=2200).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&da)
        || h > 23
        || mi > 59
        || se > 60
    {
        return None;
    }
    Some((
        format!("{y:04}{mo:02}{da:02}"),
        format!("{h:02}{mi:02}{se:02}"),
    ))
}

/// Best available timestamp: EXIF date if present, else file mtime.
pub fn stamp(exif: Option<(String, String)>, mtime_ns: i64) -> (String, String) {
    exif.unwrap_or_else(|| stamp_from_epoch(mtime_ns.div_euclid(1_000_000_000)))
}

/// "20240714-143022_a1b2c3d4" — sorts chronologically, and the phash suffix is
/// a visible dedup handle. The suffix is the high 32 bits, matching the leading
/// characters of the manifest's full 64-bit phash. The manifest holds the full
/// provenance, so the name stays short.
pub fn output_stem(stamp: &(String, String), phash: u64) -> String {
    format!("{}-{}_{:08x}", stamp.0, stamp.1, (phash >> 32) as u32)
}

/// Name for the `n`th attempt at `stem`: the bare stem first, then "-2", "-3",
/// used when the name is already taken by another photo.
pub fn variant(stem: &str, n: u32) -> String {
    if n <= 1 {
        format!("{stem}.jpg")
    } else {
        format!("{stem}-{n}.jpg")
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19918), (2024, 7, 14));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(
            stamp_from_epoch(0),
            ("19700101".to_string(), "000000".to_string())
        );
        assert_eq!(
            stamp_from_epoch(1_720_967_422),
            ("20240714".to_string(), "143022".to_string())
        );
    }

    #[test]
    fn exif_normalization() {
        assert_eq!(
            normalize_exif("2024:07:14 14:30:22"),
            Some(("20240714".to_string(), "143022".to_string()))
        );
        assert_eq!(normalize_exif("2024:07:14 14:30:22\0"), None); // NUL-padded values are trimmed upstream; a raw NUL here means garbage
        assert_eq!(normalize_exif("not a date"), None);
        assert_eq!(normalize_exif("2024:99:99 99:99:99"), None);
    }

    #[test]
    fn stamp_falls_back_to_mtime() {
        let s = stamp(Some(("20240714".into(), "143022".into())), 0);
        assert_eq!(s, ("20240714".to_string(), "143022".to_string()));
        let s = stamp(None, 1_720_967_422_000_000_000);
        assert_eq!(s, ("20240714".to_string(), "143022".to_string()));
    }

    #[test]
    fn name_shape() {
        let stem = output_stem(
            &("20240714".to_string(), "143022".to_string()),
            0xa1b2c3d4_e0f10203,
        );
        assert_eq!(stem, "20240714-143022_a1b2c3d4");
        assert_eq!(variant(&stem, 1), "20240714-143022_a1b2c3d4.jpg");
        assert_eq!(variant(&stem, 2), "20240714-143022_a1b2c3d4-2.jpg");
    }
}

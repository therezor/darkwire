//! Wall-clock time in a named zone, and back to an instant.
//!
//! This is the *input* half of the timezone story; `format` is the output half.
//! A `datetime-local` field hands back `2026-08-01T14:30` — a wall-clock
//! reading with no zone attached — and something has to decide which clock that
//! was. Left implicit, the answer is the machine's zone, silently, which is
//! exactly what the install-wide `ui.timezone` exists to remove: the field would
//! then mean one thing while the row it renders back means another.
//!
//! **This duplicates the wall-clock resolution in `darkwire-core`'s cron module,
//! on purpose.** The scheduler and the browser-facing input agree about what a
//! wall clock means without one depending on the other, and the two are kept
//! honest by having the same DST cases in both test files rather than by sharing
//! code across a layer boundary.
//!
//! The DST rules are the same, and they are the reason this is not four lines:
//!
//! - A wall-clock time the zone **skipped** (spring forward) is `None`. It is
//!   not an error and not a near-miss to round into the next hour — it is a time
//!   that did not happen, and a caller shows the operator that rather than
//!   booking something an hour from where they pointed.
//! - A wall-clock time that happened **twice** (fall back) resolves to the
//!   earlier instant, so a job written for it runs once.

use std::str::FromStr;

use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{AmbiguousOffset, TimeZone, TimeZoneDatabase};

/// The zone this IANA name names, spelt exactly as the database spells it.
///
/// The database lookup itself ignores case. A name that only matches when
/// folded is refused, so a config value means one zone however it is compared.
#[must_use]
pub fn time_zone(name: &str) -> Option<TimeZone> {
    lookup(jiff::tz::db(), name)
}

/// The system's copy first, then the compiled-in one. Debian and Ubuntu moved
/// the old names (`Europe/Kiev`) to `tzdata-legacy`, and a browser still
/// reports them, but jiff reads its own copy only when the system has none.
fn lookup(system: &TimeZoneDatabase, name: &str) -> Option<TimeZone> {
    system
        .get(name)
        .ok()
        .or_else(|| {
            cfg!(feature = "bundled-zones")
                .then(|| TimeZoneDatabase::bundled().get(name).ok())
                .flatten()
        })
        .filter(|zone| zone.iana_name() == Some(name))
}

/// The areas a place's zone is named under. The database also holds
/// `Factory`, `posixrules`, `Etc/GMT+5` and old aliases such as `Cuba`,
/// none of which a person picks.
const AREAS: [&str; 10] = [
    "Africa/",
    "America/",
    "Antarctica/",
    "Arctic/",
    "Asia/",
    "Atlantic/",
    "Australia/",
    "Europe/",
    "Indian/",
    "Pacific/",
];

/// The zones a person picks from for `ui.timezone`, sorted: every place's
/// zone the database knows, and UTC. For a client without `Intl`.
#[must_use]
pub fn time_zone_names() -> Vec<String> {
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .filter(|name| name == "UTC" || AREAS.iter().any(|area| name.starts_with(area)))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Whether the zone database knows this name. Case-sensitive, as the IANA names
/// are. Cheap enough to call before trusting a config value.
#[must_use]
pub fn is_valid_time_zone(time_zone: &str) -> bool {
    self::time_zone(time_zone).is_some()
}

/// The instant at which `zone`'s wall clock reads `wall`, or `None` when the
/// zone skipped that reading. A reading that happened twice is the earlier one.
fn earliest_instant(zone: &TimeZone, wall: DateTime) -> Option<Timestamp> {
    let ambiguous = zone.to_ambiguous_timestamp(wall);
    match ambiguous.offset() {
        AmbiguousOffset::Gap { .. } => None,
        AmbiguousOffset::Unambiguous { .. } | AmbiguousOffset::Fold { .. } => {
            ambiguous.earlier().ok()
        }
    }
}

/// An instant as the `YYYY-MM-DDTHH:mm` a `datetime-local` input wants, read in
/// `time_zone` rather than the machine's.
///
/// Returns `""` for an unknown zone or an instant outside the representable
/// range, which is what an empty input reads as — a field that cannot show the
/// value should be blank rather than garbage.
#[must_use]
pub fn zoned_input_value(at_ms: i64, time_zone: &str) -> String {
    let Some(zone) = self::time_zone(time_zone) else {
        return String::new();
    };
    let Ok(instant) = Timestamp::from_millisecond(at_ms) else {
        return String::new();
    };
    zone.to_datetime(instant)
        .strftime("%Y-%m-%dT%H:%M")
        .to_string()
}

/// A `datetime-local` value read as a wall clock in `time_zone`, as an instant
/// in milliseconds.
///
/// `None` means one of two things a caller must tell apart from success and
/// need not tell apart from each other: the text was not a `YYYY-MM-DDTHH:mm`
/// at all, or it named a wall-clock time the zone skipped. Both are "this is
/// not a real moment", and both deserve the same field error.
///
/// A seconds component after the minute is read past rather than refused: a
/// `datetime-local` with a `step` under a minute emits `HH:mm:ss`, and the
/// schedule is minute-resolution.
#[must_use]
pub fn instant_from_zoned_input(value: &str, time_zone: &str) -> Option<i64> {
    let zone = self::time_zone(time_zone)?;
    let wall_clock = parse_wall_clock(value.trim())?;
    earliest_instant(&zone, wall_clock).map(Timestamp::as_millisecond)
}

/// The leading `YYYY-MM-DDTHH:mm` of a value, as a naive date-time.
///
/// Hand-checked by position rather than parsed by pattern so that `2026-13-40`
/// is refused as a month and a day rather than overflowing into a real date the
/// operator did not type; the calendar constructors reject what the digits
/// alone cannot.
fn parse_wall_clock(value: &str) -> Option<DateTime> {
    let bytes = value.as_bytes();
    if bytes.len() < 16
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
    {
        return None;
    }
    let year = field(value, 0..4)?;
    let month = field(value, 5..7)?;
    let day = field(value, 8..10)?;
    let hour = field(value, 11..13)?;
    let minute = field(value, 14..16)?;
    let date = Date::new(year, month, day).ok()?;
    let time = Time::new(hour, minute, 0, 0).ok()?;
    Some(date.to_datetime(time))
}

/// A run of ASCII digits at `range`, or `None` when anything else is there.
fn field<N: FromStr>(value: &str, range: std::ops::Range<usize>) -> Option<N> {
    let digits = value.get(range)?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

// Inline: jiff reads the system database once per process, so only the private
// lookup can be handed one that lacks a name.
#[cfg(all(test, feature = "bundled-zones"))]
mod tests {
    use jiff::tz::TimeZoneDatabase;

    fn name_of(name: &str) -> Option<String> {
        super::lookup(&TimeZoneDatabase::none(), name)
            .and_then(|zone| zone.iana_name().map(str::to_owned))
    }

    #[test]
    fn a_name_the_system_copy_lacks_is_read_from_the_bundle() {
        assert_eq!(name_of("Europe/Kiev").as_deref(), Some("Europe/Kiev"));
    }

    #[test]
    fn the_bundle_is_held_to_the_same_spelling() {
        assert_eq!(name_of("europe/kiev"), None);
    }
}

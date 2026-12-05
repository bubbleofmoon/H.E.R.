//! The runtime's civil clock. Stored instants and protocol timestamps remain UTC.

use jiff::{tz::{Offset, TimeZone}, Timestamp, Zoned};
use serde_json::Value;

/// Resolves a host time zone, falling back to UTC when unknown.
pub(crate) fn fallback_zone(host: TimeZone) -> TimeZone {
    if host.is_unknown() { TimeZone::UTC } else { host }
}

/// The system time zone with a UTC fallback when unknown.
pub(crate) fn system_zone_or_utc() -> TimeZone {
    fallback_zone(TimeZone::system())
}

/// Stable, deterministic identifier for a time zone (IANA name when known, else fixed/transition offset signature).
pub(crate) fn stable_zone_name(zone: &TimeZone) -> String {
    if let Some(name) = zone.iana_name() {
        return name.to_string();
    }
    if zone.is_unknown() {
        return "UTC".to_string();
    }
    if let Ok(offset) = zone.to_fixed_offset() {
        return format!("UTC{offset}");
    }
    let epoch = Timestamp::UNIX_EPOCH;
    let offset = zone.to_offset(epoch);
    match zone.following(epoch).next() {
        Some(next) => format!("UTC{offset}@{}->{}", next.timestamp().as_second(), next.offset()),
        None => format!("UTC{offset}"),
    }
}

/// An explicit zone comes from the registry; host mode follows the operating system (including TZ).
pub(crate) fn configured_zone(config: &Value) -> TimeZone {
    crate::settings::TIME_ZONE.text(config)
        .filter(|name| name != "host")
        .and_then(|name| TimeZone::get(&name).ok())
        .unwrap_or_else(system_zone_or_utc)
}

/// Formatting only: clamp externally supplied instants outside the civil calendar's representable range.
pub(crate) fn at(ms: i64, zone: &TimeZone) -> Zoned {
    let ms = ms.clamp(Timestamp::MIN.as_millisecond(), Timestamp::MAX.as_millisecond());
    Timestamp::from_millisecond(ms).expect("clamped timestamp").to_zoned(zone.clone())
}

pub(crate) fn iso_utc(ms: i64) -> String {
    let utc = at(ms, &TimeZone::UTC).datetime();
    format!("{}.{:03}Z", utc.strftime("%Y-%m-%dT%H:%M:%S"), utc.millisecond())
}

/// The unpadded month and day match the existing zh-CN time line.
pub(crate) fn display(time: &Zoned) -> String {
    format!("{}/{}/{} {}", time.year(), time.month(), time.day(), time.strftime("%H:%M:%S"))
}

/// Only database names or numeric offsets may appear in a clock label.
pub(crate) fn label(time: &Zoned) -> String {
    time.time_zone().iana_name()
        .filter(|name| crate::model_text_policy::denied_terms(name).is_empty())
        .map_or_else(|| format!("UTC{}", time.offset()), str::to_owned)
}

/// Parses the Schedule page's local input without accepting an offset or a shifted time in a clock gap.
pub(crate) fn parse_wall_minute(text: &str, zone: &TimeZone) -> Option<i64> {
    let (date, time) = text.split_once('T')?;
    if date.len() != 10 {
        return None;
    }
    let date = date.parse::<jiff::civil::Date>().ok()?;
    let (hour, minute) = crate::settings::daily_parts(time)?;
    let slot = zone.to_ambiguous_timestamp(date.at(hour as i8, minute as i8, 0, 0));
    if matches!(slot.offset(), jiff::tz::AmbiguousOffset::Gap { .. }) {
        return None;
    }
    Some(slot.earlier().ok()?.as_millisecond())
}

/// Fixed-offset calendar for Beijing tariff accounting.
pub(crate) fn beijing_tariff_zone() -> TimeZone {
    Offset::from_hours(8).expect("valid Beijing tariff offset").to_time_zone()
}

pub(crate) fn utc_stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}-{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        now.subsec_millis()
    )
}

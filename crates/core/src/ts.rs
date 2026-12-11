//! The hub's one timestamp form: a UTC instant written as RFC 3339, byte for byte the way `chrono` wrote `DateTime<Utc>`.
//!
//! The data uses [`time::OffsetDateTime`] (which `sqlx` maps from `timestamptz` and `utoipa` describes as a `date-time` string). What `time`'s own
//! serde modules write differs from the wire form every client, golden vector and signed snapshot already uses, so each serialised field names this
//! module: `#[serde(with = "content_hub_core::ts")]`, or `content_hub_core::ts::option` with `#[serde(default)]` for an optional one.
//!
//! The form: `YYYY-MM-DDTHH:MM:SS`, then the fraction only when it is not zero, as 3, 6 or 9 digits (the shortest of those that holds it), then `Z`.
//! Reading accepts any RFC 3339 offset and normalises to UTC (a space instead of `T` is accepted, as before).
//!
//! Main exports: [`serialize`], [`deserialize`], [`option`], [`nullable`], [`format`], [`format_secs`], [`format_millis`], [`format_numeric`], [`format_minutes`], [`format_rfc2822`], [`parse`], [`now`], [`unix_now`].

use serde::{Deserialize, Deserializer, Serializer};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// The current instant, in UTC.
pub fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// The current Unix time in whole seconds.
pub fn unix_now() -> i64 {
    now().unix_timestamp()
}

/// The date and time as `YYYY-MM-DDTHH:MM:SS` (UTC), without the fraction or the `Z`.
fn base(d: &OffsetDateTime) -> String {
    let d = d.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        d.year(),
        u8::from(d.month()),
        d.day(),
        d.hour(),
        d.minute(),
        d.second()
    )
}

/// The instant in the hub's wire form: the fraction as 3, 6 or 9 digits only when it is not zero, then `Z`.
pub fn format(d: &OffsetDateTime) -> String {
    let nanos = d.to_offset(UtcOffset::UTC).nanosecond();
    // The shortest of 3, 6 or 9 digits that holds the fraction exactly.
    let fraction = if nanos == 0 {
        String::new()
    } else if nanos.is_multiple_of(1_000_000) {
        format!(".{:03}", nanos / 1_000_000)
    } else if nanos.is_multiple_of(1_000) {
        format!(".{:06}", nanos / 1_000)
    } else {
        format!(".{nanos:09}")
    };
    format!("{}{fraction}Z", base(d))
}

/// The instant as chrono's `to_rfc3339` wrote it: the same fraction rule, then the numeric offset `+00:00` instead of `Z` (the JSON feed's form).
pub fn format_numeric(d: &OffsetDateTime) -> String {
    let wire = format(d);
    format!("{}+00:00", wire.trim_end_matches('Z'))
}

/// The instant as an RFC 2822 date, `Mon, 02 Nov 2026 12:00:00 +0000` (the RSS feed's form).
pub fn format_rfc2822(d: &OffsetDateTime) -> String {
    let d = d.to_offset(UtcOffset::UTC);
    // `Weekday` and `Month` display as full English names; the first three letters are the RFC 2822 abbreviations.
    let weekday = d.weekday().to_string();
    let month = d.month().to_string();
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} +0000",
        &weekday[..3],
        d.day(),
        &month[..3],
        d.year(),
        d.hour(),
        d.minute(),
        d.second()
    )
}

/// The instant as `YYYY-MM-DD HH:MM UTC`, for a person reading an alert.
pub fn format_minutes(d: &OffsetDateTime) -> String {
    let d = d.to_offset(UtcOffset::UTC);
    format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", d.year(), u8::from(d.month()), d.day(), d.hour(), d.minute())
}

/// The instant in whole seconds, `YYYY-MM-DDTHH:MM:SSZ` (the form feeds and sitemaps use).
pub fn format_secs(d: &OffsetDateTime) -> String {
    format!("{}Z", base(d))
}

/// The instant with exactly three fractional digits, `YYYY-MM-DDTHH:MM:SS.mmmZ` (the form the platform senders sign into requests).
pub fn format_millis(d: &OffsetDateTime) -> String {
    format!("{}.{:03}Z", base(d), d.to_offset(UtcOffset::UTC).millisecond())
}

/// Read an RFC 3339 instant with any offset; the result is in UTC.
///
/// # Errors
/// [`time::error::Parse`] when the text is not RFC 3339.
pub fn parse(text: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(text, &Rfc3339).map(|d| d.to_offset(UtcOffset::UTC))
}

/// `#[serde(with = "…")]`: write the instant in the wire form.
///
/// # Errors
/// Whatever the serializer returns.
pub fn serialize<S: Serializer>(d: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&format(d))
}

/// `#[serde(with = "…")]`: read an RFC 3339 instant (UTC after reading).
///
/// # Errors
/// A deserializer error when the value is not an RFC 3339 string.
pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<OffsetDateTime, D::Error> {
    let text = String::deserialize(d)?;
    parse(&text).map_err(serde::de::Error::custom)
}

/// `#[serde(default, deserialize_with = "…")]` for a patch field that distinguishes absent (`None`), `null` (`Some(None)`) and a value (`Some(Some(t))`).
///
/// # Errors
/// A deserializer error when the value is neither `null` nor an RFC 3339 string.
pub fn nullable<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<OffsetDateTime>>, D::Error> {
    Option::<String>::deserialize(d)?.map(|t| parse(&t).map_err(serde::de::Error::custom)).transpose().map(Some)
}

/// The same for an optional instant: `null` or absent is `None` (add `#[serde(default)]` for absent).
pub mod option {
    use super::{OffsetDateTime, format, parse};
    use serde::{Deserialize, Deserializer, Serializer};

    /// Write `Some` in the wire form and `None` as `null`.
    ///
    /// # Errors
    /// Whatever the serializer returns.
    pub fn serialize<S: Serializer>(d: &Option<OffsetDateTime>, s: S) -> Result<S::Ok, S::Error> {
        match d {
            Some(d) => s.collect_str(&format(d)),
            None => s.serialize_none(),
        }
    }

    /// Read `null` as `None` and a string as an RFC 3339 instant.
    ///
    /// # Errors
    /// A deserializer error when the value is neither `null` nor an RFC 3339 string.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<OffsetDateTime>, D::Error> {
        Option::<String>::deserialize(d)?.map(|t| parse(&t).map_err(serde::de::Error::custom)).transpose()
    }
}

/// Unit tests for the wire form.
#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    /// A record with both field shapes, as the hub's models have.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Row {
        /// A required instant.
        #[serde(with = "super")]
        at: OffsetDateTime,
        /// An optional instant.
        #[serde(default, with = "super::option")]
        until: Option<OffsetDateTime>,
    }

    /// An instant from Unix seconds and nanoseconds.
    fn at(secs: i64, nanos: u32) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(secs).expect("in range").replace_nanosecond(nanos).expect("nanos")
    }

    /// The forms chrono's `DateTime<Utc>` wrote, which clients, vectors and signed snapshots rely on.
    #[test]
    fn writes_the_form_chrono_wrote() {
        // 2026-11-01T12:00:00Z
        let s = 1_793_534_400;
        assert_eq!(format(&at(s, 0)), "2026-11-01T12:00:00Z");
        assert_eq!(format(&at(s, 500_000_000)), "2026-11-01T12:00:00.500Z");
        assert_eq!(format(&at(s, 120_000_000)), "2026-11-01T12:00:00.120Z");
        assert_eq!(format(&at(s, 123_456_000)), "2026-11-01T12:00:00.123456Z");
        assert_eq!(format(&at(s, 123_450_000)), "2026-11-01T12:00:00.123450Z");
        assert_eq!(format(&at(s, 123_456_789)), "2026-11-01T12:00:00.123456789Z");
        assert_eq!(format(&at(s, 7)), "2026-11-01T12:00:00.000000007Z");
        assert_eq!(format_secs(&at(s, 999_000_000)), "2026-11-01T12:00:00Z");
        assert_eq!(format(&at(0, 0)), "1970-01-01T00:00:00Z");
        assert_eq!(format_numeric(&at(s, 0)), "2026-11-01T12:00:00+00:00");
        assert_eq!(format_numeric(&at(s, 500_000_000)), "2026-11-01T12:00:00.500+00:00");
        assert_eq!(format_minutes(&at(s, 0)), "2026-11-01 12:00 UTC");
        assert_eq!(format_rfc2822(&at(s, 0)), "Sun, 01 Nov 2026 12:00:00 +0000");
        assert_eq!(format_rfc2822(&at(0, 0)), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(format_millis(&at(s, 0)), "2026-11-01T12:00:00.000Z");
        assert_eq!(format_millis(&at(s, 123_456_789)), "2026-11-01T12:00:00.123Z");
    }

    /// An offset is normalised to UTC on reading, and the fraction survives.
    #[test]
    fn reads_any_offset_into_utc() {
        assert_eq!(parse("2026-11-01T14:00:00+02:00").expect("parse"), at(1_793_534_400, 0));
        assert_eq!(parse("2026-11-01T12:00:00.500Z").expect("parse"), at(1_793_534_400, 500_000_000));
        // A space instead of the `T` is accepted, as chrono accepted it.
        assert_eq!(parse("2026-11-01 12:00:00Z").expect("space"), at(1_793_534_400, 0));
        assert!(parse("yesterday").is_err());
    }

    /// Serde round trip, with the optional field absent, null and present.
    #[test]
    fn round_trips_through_json() {
        let row = Row { at: at(1_793_534_400, 120_000_000), until: Some(at(1_793_534_400, 0)) };
        let json = serde_json::to_string(&row).expect("json");
        assert_eq!(json, r#"{"at":"2026-11-01T12:00:00.120Z","until":"2026-11-01T12:00:00Z"}"#);
        assert_eq!(serde_json::from_str::<Row>(&json).expect("back"), row);
        let none: Row = serde_json::from_str(r#"{"at":"2026-11-01T12:00:00Z"}"#).expect("absent");
        assert_eq!(none.until, None);
        assert_eq!(serde_json::to_string(&none).expect("json"), r#"{"at":"2026-11-01T12:00:00Z","until":null}"#);
        assert_eq!(
            serde_json::from_str::<Row>(r#"{"at":"2026-11-01T12:00:00Z","until":null}"#).expect("null").until,
            None
        );
    }

    /// A patch field tells absent, `null` and a value apart.
    #[test]
    fn nullable_tells_absent_null_and_value_apart() {
        /// A patch with one clearable instant.
        #[derive(Deserialize)]
        struct Patch {
            /// Absent, `null` or a value.
            #[serde(default, deserialize_with = "super::nullable")]
            when: Option<Option<OffsetDateTime>>,
        }
        assert_eq!(serde_json::from_str::<Patch>("{}").expect("absent").when, None);
        assert_eq!(serde_json::from_str::<Patch>(r#"{"when":null}"#).expect("null").when, Some(None));
        assert_eq!(
            serde_json::from_str::<Patch>(r#"{"when":"2026-11-01T12:00:00Z"}"#).expect("value").when,
            Some(Some(at(1_793_534_400, 0)))
        );
    }
}

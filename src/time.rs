use crate::error::{RestError, Result};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Largest number of whole seconds (either side of the epoch) a [`Time`] can
/// hold, so that [`Time::unix_micro`] always fits in an `i64` (about ±292,000
/// years).
const MAX_SECS: i64 = i64::MAX / 1_000_000 - 1;

/// A UTC instant with nanosecond precision and custom JSON serialization
/// matching the format expected by the REST API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time {
    // Field order matters: the derived ordering compares `secs` first.
    secs: i64,
    nanos: u32,
}

/// Internal structure for JSON serialization/deserialization
#[derive(Debug, Serialize, Deserialize)]
struct TimeInternal {
    /// Unix timestamp in seconds
    unix: i64,
    /// Microseconds component
    us: i64,
    /// Timezone (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    tz: Option<String>,
    /// ISO 8601 formatted string (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    iso: Option<String>,
    /// Full timestamp in microseconds as string (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    full: Option<String>,
    /// Unix timestamp in milliseconds as string (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    unixms: Option<String>,
}

impl Time {
    /// The current time, read from the system's wall clock.
    pub fn now() -> Result<Self> {
        let ts = oscall::time::now().map_err(|e| RestError::Other(format!("system clock: {e}")))?;
        Self::from_unix_nanos(ts.secs, ts.nanos)
            .ok_or_else(|| RestError::Other("system clock out of range".to_string()))
    }

    /// Create a Time from unix timestamp and microseconds.
    ///
    /// Returns `None` if `usec` is not in `0..1_000_000` or the timestamp is
    /// out of range.
    pub fn from_unix(unix: i64, usec: i64) -> Option<Self> {
        if !(0..1_000_000).contains(&usec) {
            return None;
        }
        Self::from_unix_nanos(unix, usec as u32 * 1000)
    }

    /// Create a Time from unix timestamp and nanoseconds.
    ///
    /// Returns `None` if `nanos` is not below `1_000_000_000` or the
    /// timestamp is out of range.
    pub fn from_unix_nanos(unix: i64, nanos: u32) -> Option<Self> {
        if nanos >= 1_000_000_000 || !(-MAX_SECS..=MAX_SECS).contains(&unix) {
            return None;
        }
        Some(Time { secs: unix, nanos })
    }

    /// Get the unix timestamp in seconds
    pub fn unix(&self) -> i64 {
        self.secs
    }

    /// Get the microseconds component
    pub fn usec(&self) -> i64 {
        (self.nanos / 1000) as i64
    }

    /// Get the nanoseconds component
    pub fn nanos(&self) -> u32 {
        self.nanos
    }

    /// Get the timestamp in microseconds
    pub fn unix_micro(&self) -> i64 {
        self.secs * 1_000_000 + (self.nanos / 1000) as i64
    }

    /// Get the timestamp in milliseconds
    pub fn unix_milli(&self) -> i64 {
        self.secs * 1000 + (self.nanos / 1_000_000) as i64
    }

    /// Get the timestamp formatted as the API expects it
    /// (`YYYY-MM-DD HH:MM:SS`, UTC). Note this is space-separated, not the
    /// `T`-separated RFC 3339 / ISO 8601 form.
    pub fn iso(&self) -> String {
        let (y, mo, d, h, mi, s) = self.civil();
        format!("{}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}", fmt_year(y))
    }

    /// The AWS Signature V4 timestamp form, `YYYYMMDDTHHMMSSZ`.
    pub(crate) fn amz_date(&self) -> String {
        let (y, mo, d, h, mi, s) = self.civil();
        format!("{}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z", fmt_year(y))
    }

    /// Split into proleptic Gregorian (year, month, day, hour, minute, second)
    /// in UTC, using Howard Hinnant's `civil_from_days` algorithm.
    fn civil(&self) -> (i64, u32, u32, u32, u32, u32) {
        let days = self.secs.div_euclid(86_400);
        let sod = self.secs.rem_euclid(86_400) as u32;

        let z = days + 719_468; // shift the epoch to 0000-03-01
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097); // day of era, [0, 146096]
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
        let mp = (5 * doy + 2) / 153; // month from March, [0, 11]
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = yoe + era * 400 + i64::from(month <= 2);

        (year, month, day, sod / 3600, sod / 60 % 60, sod % 60)
    }
}

/// Four-digit zero-padded year; years outside 0000–9999 carry a sign.
fn fmt_year(y: i64) -> String {
    if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else {
        format!("{y:+05}")
    }
}

impl TryFrom<Time> for SystemTime {
    type Error = RestError;

    /// Fails if the platform's `SystemTime` cannot represent the instant.
    fn try_from(t: Time) -> Result<Self> {
        let st = if t.secs >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(t.secs as u64, t.nanos))
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(t.secs.unsigned_abs()))
                .and_then(|s| s.checked_add(Duration::from_nanos(t.nanos.into())))
        };
        st.ok_or_else(|| RestError::Other("time out of range for SystemTime".to_string()))
    }
}

impl TryFrom<SystemTime> for Time {
    type Error = RestError;

    fn try_from(t: SystemTime) -> Result<Self> {
        let time = match t.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_secs())
                .ok()
                .and_then(|s| Time::from_unix_nanos(s, d.subsec_nanos())),
            Err(e) => {
                // Before the epoch: round the whole seconds down so the
                // nanosecond part stays positive.
                let d = e.duration();
                let (secs, nanos) = match d.subsec_nanos() {
                    0 => (d.as_secs(), 0),
                    n => (d.as_secs() + 1, 1_000_000_000 - n),
                };
                i64::try_from(secs)
                    .ok()
                    .and_then(|s| Time::from_unix_nanos(-s, nanos))
            }
        };
        time.ok_or_else(|| RestError::Other("time out of range".to_string()))
    }
}

impl Serialize for Time {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let internal = TimeInternal {
            unix: self.unix(),
            us: self.usec(),
            tz: Some("UTC".to_string()),
            iso: Some(self.iso()),
            full: Some(self.unix_micro().to_string()),
            unixms: Some(self.unix_milli().to_string()),
        };
        internal.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let internal = TimeInternal::deserialize(deserializer)?;
        Time::from_unix(internal.unix, internal.us)
            .ok_or_else(|| D::Error::custom("timestamp out of range"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json;

    #[test]
    fn test_time_serialization() {
        let time = Time::from_unix(1597242491, 747497).unwrap();
        let json = serde_json::to_string(&time).unwrap();

        // Parse back to check structure
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["unix"], 1597242491);
        assert_eq!(value["us"], 747497);
        assert_eq!(value["tz"], "UTC");
        assert_eq!(value["iso"], "2020-08-12 14:28:11");
        assert_eq!(value["full"], "1597242491747497");
        assert_eq!(value["unixms"], "1597242491747");
    }

    #[test]
    fn test_time_deserialization() {
        let json = r#"{"unix": 1597242491, "us": 747497}"#;
        let time: Time = serde_json::from_str(json).unwrap();

        assert_eq!(time.unix(), 1597242491);
        assert_eq!(time.usec(), 747497);
    }

    #[test]
    fn test_time_null() {
        let json = "null";
        let result: std::result::Result<Option<Time>, _> = serde_json::from_str(json);
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn test_civil_dates() {
        let cases = [
            (0, "1970-01-01 00:00:00", "19700101T000000Z"),
            (-1, "1969-12-31 23:59:59", "19691231T235959Z"),
            (951_782_400, "2000-02-29 00:00:00", "20000229T000000Z"),
            (951_868_799, "2000-02-29 23:59:59", "20000229T235959Z"),
            (4_107_542_400, "2100-03-01 00:00:00", "21000301T000000Z"),
            (253_402_300_799, "9999-12-31 23:59:59", "99991231T235959Z"),
            (
                253_402_300_800,
                "+10000-01-01 00:00:00",
                "+100000101T000000Z",
            ),
            (-62_167_219_200, "0000-01-01 00:00:00", "00000101T000000Z"),
            (-62_167_219_201, "-0001-12-31 23:59:59", "-00011231T235959Z"),
        ];
        for (secs, iso, amz) in cases {
            let t = Time::from_unix(secs, 0).unwrap();
            assert_eq!(t.iso(), iso, "iso for {secs}");
            assert_eq!(t.amz_date(), amz, "amz for {secs}");
        }
    }

    #[test]
    fn test_ranges_and_negative_subseconds() {
        assert!(Time::from_unix(0, -1).is_none());
        assert!(Time::from_unix(0, 1_000_000).is_none());
        assert!(Time::from_unix_nanos(0, 1_000_000_000).is_none());
        assert!(Time::from_unix(MAX_SECS + 1, 0).is_none());
        assert!(Time::from_unix(-MAX_SECS - 1, 0).is_none());

        let max = Time::from_unix(MAX_SECS, 999_999).unwrap();
        assert!(max.unix_micro() > 0);
        let min = Time::from_unix(-MAX_SECS, 0).unwrap();
        assert!(min.unix_micro() < 0);
        let _ = (max.iso(), min.iso());

        // 1969-12-31 23:59:59.5 is -1 s + 0.5 s.
        let t = Time::from_unix_nanos(-1, 500_000_000).unwrap();
        assert_eq!(t.unix_milli(), -500);
        assert_eq!(t.unix_micro(), -500_000);
        assert!(t < Time::from_unix(0, 0).unwrap());
    }

    #[test]
    fn test_system_time_round_trip() {
        // Multiples of 100 ns: Windows' `SystemTime` has 100 ns resolution.
        for (s, n) in [(1_597_242_491, 747_497_100), (-1, 500_000_000), (-5, 0)] {
            let t = Time::from_unix_nanos(s, n).unwrap();
            assert_eq!(Time::try_from(SystemTime::try_from(t).unwrap()).unwrap(), t);
        }
        let now = Time::now().unwrap();
        let sys = Time::try_from(SystemTime::now()).unwrap();
        assert!((sys.unix() - now.unix()).abs() <= 2);
    }
}

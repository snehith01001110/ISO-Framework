//! UTC timestamps in the worktree ledger. The lifecycle feature retains its
//! Chrono API. The owned profile writes the same strings without that dependency.

#[cfg(feature = "lifecycle")]
pub type Timestamp = chrono::DateTime<chrono::Utc>;

#[cfg(feature = "lifecycle")]
pub fn now() -> Timestamp {
    chrono::Utc::now()
}

#[cfg(feature = "lifecycle")]
pub(crate) fn shift(at: Timestamp, seconds: i64) -> Timestamp {
    at + chrono::Duration::seconds(seconds)
}

#[cfg(not(feature = "lifecycle"))]
pub(crate) use utc::shift;
#[cfg(not(feature = "lifecycle"))]
pub use utc::{now, Timestamp};

#[cfg(not(feature = "lifecycle"))]
mod utc {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::time::{SystemTime, UNIX_EPOCH};

    const DAY: i64 = 86_400;
    const BILLION: u32 = 1_000_000_000;
    // Keep dates within the range the default lifecycle reader can reopen.
    const MIN_SECONDS: i64 = days_since_epoch(-262_143, 1, 1) * DAY;
    const MAX_SECONDS: i64 = days_since_epoch(262_142, 12, 31) * DAY + DAY - 1;

    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub struct Timestamp {
        seconds: i64,
        nanos: u32,
    }

    pub fn now() -> Timestamp {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(age) => Timestamp {
                seconds: age.as_secs() as i64,
                nanos: age.subsec_nanos(),
            },
            Err(error) => {
                let age = error.duration();
                let fraction = age.subsec_nanos();
                Timestamp {
                    seconds: -(age.as_secs() as i64) - i64::from(fraction != 0),
                    nanos: (BILLION - fraction) % BILLION,
                }
            }
        }
    }

    pub(crate) fn shift(at: Timestamp, seconds: i64) -> Timestamp {
        Timestamp {
            seconds: at
                .seconds
                .saturating_add(seconds)
                .clamp(MIN_SECONDS, MAX_SECONDS),
            ..at
        }
    }

    impl Timestamp {
        pub fn to_rfc3339(self) -> String {
            self.format("+00:00")
        }

        fn format(self, zone: &str) -> String {
            let (year, month, day) = civil_date(self.seconds.div_euclid(DAY));
            let clock = self.seconds.rem_euclid(DAY);
            let (hour, minute) = (clock / 3600, clock / 60 % 60);
            let second = clock % 60 + i64::from(self.nanos >= BILLION);
            let year = if (0..=9999).contains(&year) {
                format!("{year:04}")
            } else {
                format!("{year:+05}")
            };
            let nanos = self.nanos % BILLION;
            let fraction = match nanos {
                0 => String::new(),
                n if n % 1_000_000 == 0 => format!(".{:03}", n / 1_000_000),
                n if n % 1000 == 0 => format!(".{:06}", n / 1000),
                n => format!(".{n:09}"),
            };
            format!("{year}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{fraction}{zone}")
        }

        fn parse(input: &str) -> Option<Self> {
            let mut rest = input.trim_start();
            let year = if rest.starts_with(['+', '-']) {
                let negative = rest.starts_with('-');
                rest = &rest[1..];
                let year = number(&mut rest, 1, usize::MAX)?;
                if negative {
                    -year
                } else {
                    year
                }
            } else {
                number(&mut rest, 1, 4)?
            };
            if !(-262_143..=262_142).contains(&year) {
                return None;
            }
            rest = rest.trim_start().strip_prefix('-')?.trim_start();
            let month = number(&mut rest, 1, 2)?;
            rest = rest.trim_start().strip_prefix('-')?.trim_start();
            let day = number(&mut rest, 1, 2)?;
            let days = days_since_epoch(year, month, day);
            if civil_date(days) != (year, month, day) {
                return None;
            }

            rest = rest.strip_prefix(['T', 't', ' '])?.trim_start();
            let hour = number(&mut rest, 1, 2)?;
            rest = rest.trim_start().strip_prefix(':')?.trim_start();
            let minute = number(&mut rest, 1, 2)?;
            rest = rest.trim_start().strip_prefix(':')?.trim_start();
            let second = number(&mut rest, 1, 2)?;
            if hour >= 24 || minute >= 60 || second > 60 {
                return None;
            }
            let nanos = if let Some(fraction) = rest.strip_prefix('.') {
                let length = fraction.bytes().take_while(u8::is_ascii_digit).count();
                let digits = length.min(9);
                let value = fraction[..digits].parse::<u32>().ok()?;
                rest = &fraction[length..];
                value * 10u32.pow((9 - digits) as u32)
            } else {
                0
            };
            let seconds = days * DAY + hour * 3600 + minute * 60 + second.min(59) - offset(rest)?;
            if !(MIN_SECONDS..=MAX_SECONDS).contains(&seconds) {
                return None;
            }
            Some(Self {
                seconds,
                nanos: nanos + u32::from(second == 60) * BILLION,
            })
        }
    }

    impl Serialize for Timestamp {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(&self.format("Z"))
        }
    }

    impl<'de> Deserialize<'de> for Timestamp {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let text = String::deserialize(deserializer)?;
            Self::parse(&text)
                .ok_or_else(|| serde::de::Error::custom("invalid ISO state timestamp"))
        }
    }

    fn number(input: &mut &str, min: usize, max: usize) -> Option<i64> {
        let digits = input
            .bytes()
            .take(max)
            .take_while(u8::is_ascii_digit)
            .count();
        if digits < min {
            return None;
        }
        let (value, rest) = input.split_at(digits);
        *input = rest;
        value.parse().ok()
    }

    fn offset(zone: &str) -> Option<i64> {
        let zone = zone.trim();
        if zone.eq_ignore_ascii_case("z") || zone.eq_ignore_ascii_case("utc") {
            return Some(0);
        }
        let (sign, mut rest) = match zone.chars().next()? {
            '+' => (1, &zone[1..]),
            '-' => (-1, &zone[1..]),
            '−' => (-1, &zone['−'.len_utf8()..]),
            _ => return None,
        };
        let hours = number(&mut rest, 2, 2)?;
        rest = rest
            .trim_start_matches(|character: char| character == ':' || character.is_whitespace());
        let minutes = number(&mut rest, 2, 2)?;
        (rest.is_empty() && hours < 24 && minutes < 60)
            .then_some(sign * (hours * 3600 + minutes * 60))
    }

    // A Gregorian era is 400 years (146,097 days). Counting from March puts
    // leap day last in the year, so the leap rules require no month table.
    const fn days_since_epoch(year: i64, month: i64, day: i64) -> i64 {
        let year = year - if month <= 2 { 1 } else { 0 };
        let era = year.div_euclid(400);
        let year_in_era = year.rem_euclid(400);
        let march_month = if month > 2 { month - 3 } else { month + 9 };
        let ordinal = (153 * march_month + 2) / 5 + day - 1;
        era * 146_097 + year_in_era * 365 + year_in_era / 4 - year_in_era / 100 + ordinal - 719_468
    }

    fn civil_date(days: i64) -> (i64, i64, i64) {
        let days = days + 719_468;
        let era = days.div_euclid(146_097);
        let day_in_era = days.rem_euclid(146_097);
        let year_in_era =
            (day_in_era - day_in_era / 1460 + day_in_era / 36_524 - day_in_era / 146_096) / 365;
        let ordinal = day_in_era - (365 * year_in_era + year_in_era / 4 - year_in_era / 100);
        let march_month = (5 * ordinal + 2) / 153;
        let day = ordinal - (153 * march_month + 2) / 5 + 1;
        let month = if march_month < 10 {
            march_month + 3
        } else {
            march_month - 9
        };
        (era * 400 + year_in_era + i64::from(month <= 2), month, day)
    }
}

#[cfg(all(test, not(feature = "lifecycle")))]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike, Utc};

    #[test]
    fn owned_timestamps_interoperate_with_the_chrono_ledger() {
        for year in [
            -10000, -1, 0, 1600, 1900, 1969, 1970, 2000, 2026, 2100, 9999, 10000,
        ] {
            for month in 1..=12 {
                for day in [1, 28, 29, 30, 31] {
                    let Some(old) = Utc.with_ymd_and_hms(year, month, day, 23, 59, 59).single()
                    else {
                        continue;
                    };
                    for nanos in [0, 123_000_000, 123_456_000, 123_456_789, 1_123_456_789] {
                        let old = old.with_nanosecond(nanos).unwrap();
                        let old_json = serde_json::to_string(&old).unwrap();
                        let owned: Timestamp = serde_json::from_str(&old_json).unwrap();
                        assert_eq!(serde_json::to_string(&owned).unwrap(), old_json);
                        assert_eq!(owned.to_rfc3339(), old.to_rfc3339());
                    }
                }
            }
        }
    }

    #[test]
    fn timestamps_normalize_offsets_and_reject_invalid_state_dates() {
        let offset: Timestamp = serde_json::from_str(r#""2026-01-01T00:30:00+01:00""#).unwrap();
        let utc: Timestamp = serde_json::from_str(r#""2025-12-31T23:30:00Z""#).unwrap();
        assert_eq!(offset, utc);
        assert_eq!(shift(utc, 3600).to_rfc3339(), "2026-01-01T00:30:00+00:00");
        for invalid in [
            "2026-02-29T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00.Z",
            "2026-01-01T00:00:00+24:00",
        ] {
            assert!(
                serde_json::from_value::<Timestamp>(serde_json::json!(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn decoder_matches_chrono_on_relaxed_forms_and_date_bounds() {
        for text in [
            "2026-12-25T00:00:00+0000",
            "2026-12-25 00:00:00 UTC",
            "2012-  12-12T12:  12:12Z",
            "  2026-2-1t 0 : 0 : 0.123456789123 −05 30 ",
            "2026-02-29T00:00:00Z",
            "+262142-12-31T23:59:59.999999999Z",
            "-262143-01-01T00:00:00Z",
            "+262143-01-01T00:00:00Z",
            "-262144-12-31T23:59:59Z",
            "+300000-01-01T00:00:00Z",
            "-262143-01-01T00:00:00+01:00",
        ] {
            let json = serde_json::json!(text);
            let legacy = serde_json::from_value::<chrono::DateTime<Utc>>(json.clone());
            let owned = serde_json::from_value::<Timestamp>(json);
            assert_eq!(legacy.is_ok(), owned.is_ok(), "{text}");
            if let (Ok(legacy), Ok(owned)) = (legacy, owned) {
                assert_eq!(legacy.to_rfc3339(), owned.to_rfc3339(), "{text}");
            }
        }
        let latest: Timestamp =
            serde_json::from_value(serde_json::json!("+262142-12-31T23:59:59Z")).unwrap();
        assert_eq!(shift(latest, 3600), latest);
    }
}

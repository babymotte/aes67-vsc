/*
 *  Copyright (C) 2026 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! TAI timestamps as NMOS writes them, `<seconds>:<nanoseconds>`: resource versions and activation times.

use nmos_rs::common::TaiTimestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt,
    str::FromStr,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// TAI is ahead of UTC by this many seconds (since 2017).
const TAI_UTC_OFFSET_SECS: u64 = 37;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TaiTime {
    pub secs: u64,
    pub nanos: u32,
}

impl TaiTime {
    pub fn now() -> Self {
        Self::from_system(SystemTime::now())
    }

    pub fn from_system(time: SystemTime) -> Self {
        let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        Self::from_duration(since_epoch + Duration::from_secs(TAI_UTC_OFFSET_SECS))
    }

    pub fn to_system(self) -> SystemTime {
        UNIX_EPOCH
            + self
                .as_duration()
                .saturating_sub(Duration::from_secs(TAI_UTC_OFFSET_SECS))
    }

    pub fn from_duration(duration: Duration) -> Self {
        Self {
            secs: duration.as_secs(),
            nanos: duration.subsec_nanos(),
        }
    }

    /// Since the TAI epoch, or as a relative time, the duration itself.
    pub fn as_duration(self) -> Duration {
        Duration::new(self.secs, self.nanos)
    }

    pub fn plus(self, duration: Duration) -> Self {
        Self::from_duration(self.as_duration().saturating_add(duration))
    }

    /// How long it takes until this time, nothing if it has passed.
    pub fn remaining(self) -> Duration {
        self.as_duration().saturating_sub(Self::now().as_duration())
    }
}

impl From<TaiTimestamp> for TaiTime {
    fn from(value: TaiTimestamp) -> Self {
        Self {
            secs: value.seconds(),
            nanos: value.nanoseconds(),
        }
    }
}

impl From<TaiTime> for TaiTimestamp {
    fn from(value: TaiTime) -> Self {
        TaiTimestamp::new(value.secs, value.nanos).expect("nanos are less than a second")
    }
}

impl fmt::Display for TaiTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.secs, self.nanos)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("'{0}' is not a TAI time <seconds>:<nanoseconds>")]
pub struct InvalidTaiTime(String);

impl FromStr for TaiTime {
    type Err = InvalidTaiTime;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidTaiTime(s.to_owned());
        let (secs, nanos) = s.split_once(':').ok_or_else(invalid)?;
        let all_digits = |it: &str| !it.is_empty() && it.bytes().all(|b| b.is_ascii_digit());
        if !all_digits(secs) || !all_digits(nanos) {
            return Err(invalid());
        }
        let secs = secs.parse().map_err(|_| invalid())?;
        let nanos = nanos.parse().map_err(|_| invalid())?;
        if nanos >= 1_000_000_000 {
            return Err(invalid());
        }
        Ok(Self { secs, nanos })
    }
}

impl Serialize for TaiTime {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TaiTime {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Hands out resource versions: the current TAI time, but always later than the last one, so that two
/// changes in quick succession still get different versions.
#[derive(Debug, Default)]
pub struct VersionClock {
    last: Mutex<TaiTime>,
}

impl VersionClock {
    pub fn next(&self) -> TaiTime {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let now = TaiTime::now();
        let next = if now > *last {
            now
        } else {
            last.plus(Duration::from_nanos(1))
        };
        *last = next;
        next
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parses_and_formats() {
        let t: TaiTime = "1234:5678".parse().unwrap();
        assert_eq!(
            t,
            TaiTime {
                secs: 1234,
                nanos: 5678
            }
        );
        assert_eq!(t.to_string(), "1234:5678");
        assert!("1234".parse::<TaiTime>().is_err());
        assert!("1234:1000000000".parse::<TaiTime>().is_err());
        assert!("-1:0".parse::<TaiTime>().is_err());
        assert!("1:+5".parse::<TaiTime>().is_err());
    }

    #[test]
    fn is_ahead_of_utc() {
        let now = SystemTime::now();
        let tai = TaiTime::from_system(now);
        let utc = now.duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(tai.secs - utc.as_secs(), TAI_UTC_OFFSET_SECS);
        assert_eq!(tai.to_system(), now);
    }

    #[test]
    fn times_far_away_do_not_overflow() {
        let end = TaiTime {
            secs: u64::MAX,
            nanos: 999_999_999,
        };
        assert_eq!(end.plus(Duration::from_secs(1)), end);
        assert!(end.remaining() > Duration::from_secs(1 << 40));
        assert_eq!(TaiTime::default().remaining(), Duration::ZERO);
    }

    #[test]
    fn versions_increase() {
        let clock = VersionClock::default();
        let versions: Vec<_> = (0..100).map(|_| clock.next()).collect();
        assert!(versions.windows(2).all(|w| w[0] < w[1]));
    }
}

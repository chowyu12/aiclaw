use chrono::{DateTime, Duration, Utc};
use jiff::{Timestamp, ToSpan, civil, tz::TimeZone};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(super) enum Rule {
    Daily {
        time: String,
    },
    Weekdays {
        time: String,
    },
    Weekly {
        time: String,
        days: Vec<u8>,
    },
    Interval {
        #[serde(rename = "everyMinutes")]
        minutes: f64,
    },
    Once {
        at: DateTime<Utc>,
    },
}

#[derive(PartialEq, Eq)]
pub(super) enum Due {
    Wait,
    Run,
    Missed,
}

impl Rule {
    pub(super) fn normalize(&mut self) -> Result<(), String> {
        match self {
            Self::Daily { time } | Self::Weekdays { time } => normalize_time(time),
            Self::Weekly { time, days } => {
                normalize_time(time)?;
                if days.is_empty() || days.iter().any(|day| *day > 6) {
                    return Err("请至少选择一个有效的星期".into());
                }
                days.sort_unstable();
                days.dedup();
                Ok(())
            }
            Self::Interval { minutes } => {
                if !minutes.is_finite() || *minutes < 5.0 || *minutes > (i64::MAX / 60_000) as f64 {
                    return Err("间隔必须是至少 5 分钟的有效时间".into());
                }
                *minutes = minutes.round();
                Ok(())
            }
            Self::Once { .. } => Ok(()),
        }
    }

    pub(super) fn next(
        &self,
        after: DateTime<Utc>,
        anchor: DateTime<Utc>,
        timezone: &TimeZone,
    ) -> Option<DateTime<Utc>> {
        let (time, days) = match self {
            Self::Once { at } => return (*at > after).then_some(*at),
            Self::Interval { minutes } => {
                let step = (*minutes * 60_000.0) as i64;
                if after < anchor {
                    return Some(anchor);
                }
                let offset = after.signed_duration_since(anchor).num_milliseconds();
                let elapsed = (offset / step + 1).checked_mul(step)?;
                return anchor.checked_add_signed(Duration::try_milliseconds(elapsed)?);
            }
            Self::Daily { time } => (time, &[0, 1, 2, 3, 4, 5, 6][..]),
            Self::Weekdays { time } => (time, &[1, 2, 3, 4, 5][..]),
            Self::Weekly { time, days } => (time, days.as_slice()),
        };
        let time = parse_time(time)?;
        let date = Timestamp::from_millisecond(after.timestamp_millis())
            .ok()?
            .to_zoned(timezone.clone())
            .date();
        for offset in 0..=8 {
            let date = date.checked_add(offset.days()).ok()?;
            if !days.contains(&(date.weekday().to_sunday_zero_offset() as u8)) {
                continue;
            }
            let instant = date
                .to_datetime(time)
                .to_zoned(timezone.clone())
                .ok()?
                .timestamp();
            let candidate = DateTime::from_timestamp_millis(instant.as_millisecond())?;
            if candidate > after {
                return Some(candidate);
            }
        }
        None
    }

    pub(super) fn due(&self, anchor: DateTime<Utc>, now: DateTime<Utc>, zone: &TimeZone) -> Due {
        match self.next(anchor, anchor, zone) {
            Some(at) if at <= now && now.signed_duration_since(at) <= Duration::hours(12) => {
                Due::Run
            }
            Some(at) if at <= now => Due::Missed,
            _ => Due::Wait,
        }
    }
}

fn parse_time(raw: &str) -> Option<civil::Time> {
    let (hour, minute) = raw.trim().split_once(':')?;
    if !(1..=2).contains(&hour.len())
        || minute.len() != 2
        || !hour
            .bytes()
            .chain(minute.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    civil::Time::new(hour.parse().ok()?, minute.parse().ok()?, 0, 0).ok()
}

fn normalize_time(time: &mut String) -> Result<(), String> {
    let parsed = parse_time(time).ok_or("时间要写成 09:00 这样")?;
    *time = format!("{:02}:{:02}", parsed.hour(), parsed.minute());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    #[test]
    fn local_rules_advance_across_dst_and_keep_wall_time() {
        let timezone = TimeZone::get("America/New_York").unwrap();
        let before = time("2026-03-08T05:00:00Z");
        let daily = Rule::Daily {
            time: "02:30".into(),
        };
        let first = daily.next(before, before, &timezone).unwrap();
        assert_eq!(first, time("2026-03-08T07:30:00Z"));
        assert_eq!(
            daily.next(first, before, &timezone),
            Some(time("2026-03-09T06:30:00Z"))
        );
        let overlap = time("2026-11-01T04:00:00Z");
        let daily = Rule::Daily {
            time: "01:30".into(),
        };
        let first = daily.next(overlap, overlap, &timezone).unwrap();
        assert_eq!(first, time("2026-11-01T05:30:00Z"));
        assert_eq!(
            daily.next(first, overlap, &timezone),
            Some(time("2026-11-02T06:30:00Z"))
        );
    }
}

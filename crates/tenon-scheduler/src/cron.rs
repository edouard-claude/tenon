use crate::ScheduleError;
use chrono::{Datelike, Timelike};

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

#[derive(Clone, Copy, Debug)]
struct Field {
    bits: u64,
    star: bool,
}

impl Field {
    fn parse(text: &str, low: u8, high: u8, names: &[&str]) -> Option<Self> {
        let number = |value: &str| {
            let named = names
                .iter()
                .position(|name| value.eq_ignore_ascii_case(name));
            let n = match named {
                Some(index) => index as u8 + low,
                None => decimal(value)?,
            };
            (low..=high).contains(&n).then_some(n)
        };
        let mut bits = 0u64;
        for item in text.split(',') {
            let (base, step) = match item.split_once('/') {
                Some((base, step)) => (base, decimal(step)?),
                None => (item, 1),
            };
            if step == 0 {
                return None;
            }
            let (first, last) = if base == "*" {
                (low, high)
            } else if let Some((first, last)) = base.split_once('-') {
                (number(first)?, number(last)?)
            } else {
                let n = number(base)?;
                (n, if item.contains('/') { high } else { n })
            };
            if first > last {
                return None;
            }
            for n in (first..=last).step_by(usize::from(step)) {
                bits |= 1u64 << n;
            }
        }
        Some(Self {
            bits,
            star: text.starts_with('*'),
        })
    }

    fn has(self, n: u32) -> bool {
        self.bits & (1u64 << n) != 0
    }
}

fn decimal(value: &str) -> Option<u8> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// POSIX-style five-field cron with numeric lists, ranges, steps and three-letter names.
#[derive(Clone, Debug)]
pub struct Cron {
    minute: Field,
    hour: Field,
    dom: Field,
    month: Field,
    dow: Field,
}

impl std::str::FromStr for Cron {
    type Err = ScheduleError;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        if input.len() > 512 {
            return Err(ScheduleError::Cron("expression"));
        }
        let mut fields = input.split_ascii_whitespace();
        let mut parse = |name, low, high, names: &[&str]| {
            fields
                .next()
                .and_then(|value| Field::parse(value, low, high, names))
                .ok_or(ScheduleError::Cron(name))
        };
        let parsed = Self {
            minute: parse("minute", 0, 59, &[])?,
            hour: parse("hour", 0, 23, &[])?,
            dom: parse("day of month", 1, 31, &[])?,
            month: parse("month", 1, 12, &MONTHS)?,
            dow: parse("day of week", 0, 7, &DAYS)?,
        };
        if fields.next().is_some() {
            return Err(ScheduleError::Cron("field count"));
        }
        Ok(parsed)
    }
}

impl Cron {
    pub(crate) fn matches(&self, local: chrono::DateTime<chrono_tz::Tz>) -> bool {
        let day = local.weekday().num_days_from_sunday();
        let dow = self.dow.has(day) || (day == 0 && self.dow.has(7));
        let dom = self.dom.has(local.day());
        // Traditional cron treats two explicitly restricted day fields as alternatives.
        let day_matches = if self.dom.star || self.dow.star {
            dom && dow
        } else {
            dom || dow
        };
        local.second() == 0
            && self.minute.has(local.minute())
            && self.hour.has(local.hour())
            && self.month.has(local.month())
            && day_matches
    }
}

use super::*;
use serde_json::Value;

fn at(text: &str) -> Timestamp {
    parse_rfc3339(text).unwrap().timestamp()
}

fn schedule(expression: &str, zone: &str, policy: Misfire, lookback: u32) -> Schedule {
    let trigger = TriggerDefinition::Recurring {
        cron: expression.into(),
        timezone: zone.into(),
    }
    .try_into()
    .unwrap();
    Schedule::new(trigger, policy, lookback).unwrap()
}

#[test]
fn supplied_iana_schedule_and_wildcards() {
    let example: Value = serde_json::from_str(include_str!(
        "../../../specification/examples/schedule.json"
    ))
    .unwrap();
    let trigger: TriggerDefinition = serde_json::from_value(example["trigger"].clone()).unwrap();
    let schedule = Schedule::new(trigger.try_into().unwrap(), Misfire::Latest, 3600).unwrap();
    let now = at("2026-12-03T04:00:00Z");
    let plan = schedule.plan(now - SignedDuration::from_mins(1), now, true, false);
    assert_eq!(
        plan.fires,
        [Fire {
            scheduled_utc: now.into(),
            disposition: Disposition::Admit
        }]
    );
}

#[test]
fn repeated_local_minute_has_distinct_utc_identities_and_missing_minute_never_fires() {
    let autumn = schedule("30 1 * * *", "America/New_York", Misfire::Skip, 0);
    let first = at("2026-11-01T05:30:00Z");
    let second = at("2026-11-01T06:30:00Z");
    assert_eq!(
        autumn
            .plan(first - SignedDuration::from_secs(1), first, true, false)
            .fires,
        [Fire {
            scheduled_utc: first.into(),
            disposition: Disposition::Admit
        }]
    );
    assert_eq!(
        autumn.plan(first, second, true, false).fires,
        [Fire {
            scheduled_utc: second.into(),
            disposition: Disposition::Admit
        }]
    );
    let spring = schedule("30 2 * * *", "America/New_York", Misfire::Latest, 86400);
    assert!(
        spring
            .plan(
                at("2026-03-08T04:00:00Z"),
                at("2026-03-08T20:00:00Z"),
                true,
                false
            )
            .fires
            .is_empty()
    );
}

#[test]
fn exact_one_shot_offset_fraction_lookback_and_duplicate_tick() {
    let trigger = Trigger::try_from(TriggerDefinition::Once {
        at: "2026-05-01T09:15:37.500+05:30".into(),
    })
    .unwrap();
    let schedule = Schedule::new(trigger, Misfire::Latest, 120).unwrap();
    let slot = at("2026-05-01T03:45:37.500Z");
    let cursor = slot - SignedDuration::from_nanos(1);
    let now = slot + SignedDuration::from_secs(120);
    let plan = schedule.plan(cursor, now, true, false);
    assert_eq!(
        plan.fires,
        [Fire {
            scheduled_utc: slot.into(),
            disposition: Disposition::Admit
        }]
    );
    assert!(
        schedule
            .plan(plan.through, now, true, false)
            .fires
            .is_empty()
    );
    assert_eq!(
        schedule
            .plan(cursor, now + SignedDuration::from_millis(1), true, false)
            .fires[0]
            .disposition,
        Disposition::Misfire
    );
}

#[test]
fn skip_latest_overlap_pause_and_clock_rewind() {
    let now = at("2026-04-09T10:06:18Z");
    let before = at("2026-04-09T09:59:10Z");
    let skip = schedule("*/5 * * * *", "UTC", Misfire::Skip, 600);
    let latest = schedule("*/5 * * * *", "UTC", Misfire::Latest, 600);
    let skipped = skip.plan(before, now, true, false);
    assert_eq!(skipped.fires.len(), 2);
    assert!(
        skipped
            .fires
            .iter()
            .all(|fire| fire.disposition == Disposition::Misfire)
    );
    assert_eq!(
        latest.plan(before, now, true, true).fires[1].disposition,
        Disposition::Overlap
    );
    let selected = latest.plan(before, now, true, false);
    assert_eq!(
        selected
            .fires
            .iter()
            .map(|f| f.disposition)
            .collect::<Vec<_>>(),
        [Disposition::Misfire, Disposition::Admit]
    );
    let rewind = latest.plan(now, before, true, false);
    assert_eq!(
        rewind,
        Plan {
            through: now.into(),
            fires: vec![]
        }
    );
    let disabled = latest.plan(before, now, false, false);
    assert_eq!(disabled, rewind);
    assert!(
        latest
            .plan(disabled.through, now, true, false)
            .fires
            .is_empty()
    );
}

#[test]
fn forward_jump_paginates_and_selects_only_one_recovery_globally() {
    let schedule = schedule("0 8 * * *", "UTC", Misfire::Latest, MAX_LOOKBACK_SECONDS);
    let cursor = at("2026-06-01T00:00:00Z");
    let reboot = at("2026-06-04T10:00:00Z");
    let first = schedule.plan(cursor, reboot, true, false);
    assert_eq!(first.through, cursor + SignedDuration::from_hours(24));
    let mut through = first.through;
    let mut fires = first.fires;
    while through < reboot.into() {
        let page = schedule.plan(through, reboot, true, false);
        through = page.through;
        fires.extend(page.fires);
    }
    assert_eq!(fires.len(), 4);
    assert!(
        fires[..3]
            .iter()
            .all(|fire| fire.disposition == Disposition::Misfire)
    );
    assert_eq!(
        fires[3],
        Fire {
            scheduled_utc: at("2026-06-04T08:00:00Z").into(),
            disposition: Disposition::Admit
        }
    );
}

#[test]
fn five_field_syntax_and_invalid_inputs() {
    for expression in [
        "",
        "1 2 3 4",
        "0 0 1 * * 0",
        "*/0 * * * *",
        "60 * * * *",
        "0 24 * * *",
        "0 1 0 * *",
        "0 1 * 13 *",
        "0 1 * * 8",
        "0 5-3 * * *",
        ", * * * *",
        "0/1/2 * * * *",
        "0 12 * XYZ fri",
        "? * * * *",
    ] {
        assert!(expression.parse::<Cron>().is_err(), "{expression}");
    }
    let clock = schedule("0,15-45/15 8 1 Jan-Mar MON-FRI", "UTC", Misfire::Skip, 0);
    let first_sunday = at("2026-02-01T08:15:00Z");
    assert_eq!(
        clock
            .plan(
                first_sunday - SignedDuration::from_secs(1),
                first_sunday,
                true,
                false
            )
            .fires
            .len(),
        1
    );
    let sunday = first_sunday + SignedDuration::from_hours(7 * 24);
    assert!(
        clock
            .plan(sunday - SignedDuration::from_secs(1), sunday, true, false)
            .fires
            .is_empty()
    );
    let monday = sunday + SignedDuration::from_hours(24);
    assert_eq!(
        clock
            .plan(monday - SignedDuration::from_secs(1), monday, true, false)
            .fires
            .len(),
        1
    );
    assert!(
        Trigger::try_from(TriggerDefinition::Once {
            at: "tomorrow".into()
        })
        .is_err()
    );
    assert!(
        Trigger::try_from(TriggerDefinition::Recurring {
            cron: "0 * * * *".into(),
            timezone: "not/a/timezone".into()
        })
        .is_err()
    );
    assert!(
        Schedule::new(
            Trigger::Once(monday.into()),
            Misfire::Latest,
            MAX_LOOKBACK_SECONDS + 1
        )
        .is_err()
    );
}

#[test]
fn historical_zone_with_subminute_offset() {
    let clock = schedule("0 8 * * *", "Asia/Kathmandu", Misfire::Skip, 0);
    // Before 1920 Kathmandu used UTC+05:41:16.
    let due = at("1900-01-02T02:18:44Z");
    assert_eq!(
        clock
            .plan(due - SignedDuration::from_mins(1), due, true, false)
            .fires,
        [Fire {
            scheduled_utc: due.into(),
            disposition: Disposition::Admit
        }]
    );
}

#[test]
fn one_shot_wire_offsets_fractions_and_extended_syntax() {
    let utc = at("2026-01-02T03:04:05.123456789Z");
    for equivalent in [
        "2026-01-02t03:04:05.123456789z",
        "2026-01-02 03:04:05.123456789Z",
        "2026-01-02T08:49:05.1234567891+05:45",
        "2026-01-01T23:34:05.123456789-03:30",
    ] {
        assert_eq!(parse_rfc3339(equivalent), Ok(utc.into()));
    }
    for invalid in [
        "20260102T03:04:05Z",
        "2026-01-02T03:04Z",
        "2026-01-02T03:04:05Z[UTC]",
        "2026-01-02T03:04:05+01",
        "2026-01-02T03:04:05+2500",
        "2026-01-02T03:04:05+24:00",
        "2026-01-02T03:04:05+00:60",
        "2026-01-02T03:04:05.Z",
        "2026-01-02T03:04:05,1Z",
        "2026-02-30T03:04:05Z",
        "2026-01-02T03:04:05Zé",
    ] {
        assert_eq!(
            parse_rfc3339(invalid),
            Err(ScheduleError::Instant),
            "{invalid}"
        );
    }
}

#[test]
fn leap_second_identities_keep_order_format_and_offsets() {
    let ordered = [
        "2016-12-31T23:59:59Z",
        "2016-12-31T23:59:59.999999999Z",
        "2016-12-31T23:59:60Z",
        "2016-12-31T23:59:60.250Z",
        "2016-12-31T23:59:60.250001Z",
        "2017-01-01T00:00:00Z",
    ]
    .map(|text| parse_rfc3339(text).unwrap());
    assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));
    let keys = ordered.map(FireInstant::key);
    assert_eq!(
        keys,
        [
            "2016-12-31T23:59:59+00:00",
            "2016-12-31T23:59:59.999999999+00:00",
            "2016-12-31T23:59:60+00:00",
            "2016-12-31T23:59:60.250+00:00",
            "2016-12-31T23:59:60.250001+00:00",
            "2017-01-01T00:00:00+00:00",
        ]
    );
    // SQLite compares the keys as text.
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    for (key, instant) in keys.iter().zip(ordered) {
        assert_eq!(parse_rfc3339(key), Ok(instant));
        assert_eq!(parse_rfc3339(&instant.to_string()), Ok(instant));
    }
    let leap = ordered[3];
    assert!(leap.is_leap_second());
    assert_eq!(leap.to_string(), "2016-12-31T23:59:60.250Z");
    assert_eq!(
        serde_json::to_value(leap).unwrap(),
        "2016-12-31T23:59:60.250Z"
    );
    assert_eq!(leap.timestamp(), at("2017-01-01T00:00:00Z"));
    assert_eq!(
        parse_rfc3339("2017-01-01T05:29:60.2500000009+05:30"),
        Ok(leap)
    );
    assert_eq!(parse_rfc3339("2016-12-31t18:59:60.25-05:00"), Ok(leap));
    assert_eq!(
        parse_rfc3339("2026-02-30T23:59:60Z"),
        Err(ScheduleError::Instant)
    );
    assert_eq!(
        at("2026-05-01T03:45:37.500Z").to_string(),
        "2026-05-01T03:45:37.5Z"
    );
    assert_eq!(
        FireInstant::from(at("2026-05-01T03:45:37.500Z")).to_string(),
        "2026-05-01T03:45:37.500Z"
    );
}

#[test]
fn leap_second_one_shot_waits_for_the_next_minute_and_fires_once() {
    let trigger = Trigger::try_from(TriggerDefinition::Once {
        at: "2016-12-31T23:59:60.5Z".into(),
    })
    .unwrap();
    let slot = parse_rfc3339("2016-12-31T23:59:60.500Z").unwrap();
    let schedule = Schedule::new(trigger.clone(), Misfire::Skip, 0).unwrap();
    let cursor = at("2016-12-31T23:59:00Z");
    let early = schedule.plan(cursor, at("2016-12-31T23:59:59.999999999Z"), true, false);
    assert!(early.fires.is_empty());
    let minute = at("2017-01-01T00:00:00Z");
    let due = schedule.plan(early.through, minute, true, false);
    assert_eq!(
        due.fires,
        [Fire {
            scheduled_utc: slot,
            disposition: Disposition::Admit
        }]
    );
    assert_eq!(due.through, minute);
    assert!(
        schedule
            .plan(due.through, minute, true, false)
            .fires
            .is_empty()
    );
    // A leap cursor is exclusive, and still precedes later instants of the same second.
    assert!(schedule.plan(slot, minute, true, false).fires.is_empty());
    let before = parse_rfc3339("2016-12-31T23:59:60.499Z").unwrap();
    assert_eq!(schedule.plan(before, minute, true, false).fires.len(), 1);
    assert_eq!(schedule.plan(before, slot, true, false).through, slot);
    // Lateness is measured from the first POSIX reading able to observe the slot.
    let late = minute + SignedDuration::from_mins(1);
    assert_eq!(
        schedule.plan(cursor, late, true, false).fires[0].disposition,
        Disposition::Misfire
    );
    let recover = Schedule::new(trigger, Misfire::Latest, 60).unwrap();
    assert_eq!(
        recover.plan(cursor, late, true, false).fires[0].disposition,
        Disposition::Admit
    );
    // Recurring slots never land on a leap second.
    let clock = schedule_every_minute();
    let page = clock.plan(at("2016-12-31T23:59:30Z"), slot, true, false);
    assert!(page.fires.is_empty());
    assert_eq!(clock.plan(slot, minute, true, false).fires.len(), 1);
}

fn schedule_every_minute() -> Schedule {
    schedule("* * * * *", "UTC", Misfire::Skip, 0)
}

#[test]
fn boundary_buckets_do_not_discard_representable_minutes() {
    let clock = schedule("* * * * *", "UTC", Misfire::Skip, 0);
    let minute = SignedDuration::from_mins(1);
    for (start, end) in [
        (Timestamp::MIN, Timestamp::MIN + minute),
        (Timestamp::MAX - minute, Timestamp::MAX),
    ] {
        let page = clock.plan(start, end, true, false);
        assert_eq!(page.fires.len(), 1);
        assert_eq!(
            page.fires[0]
                .scheduled_utc
                .timestamp()
                .as_second()
                .rem_euclid(60),
            0
        );
    }
}

use super::*;
use serde_json::Value;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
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
    let plan = schedule.plan(now - Duration::minutes(1), now, true, false);
    assert_eq!(
        plan.fires,
        [Fire {
            scheduled_utc: now,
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
            .plan(first - Duration::seconds(1), first, true, false)
            .fires,
        [Fire {
            scheduled_utc: first,
            disposition: Disposition::Admit
        }]
    );
    assert_eq!(
        autumn.plan(first, second, true, false).fires,
        [Fire {
            scheduled_utc: second,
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
    let cursor = slot - Duration::nanoseconds(1);
    let now = slot + Duration::seconds(120);
    let plan = schedule.plan(cursor, now, true, false);
    assert_eq!(
        plan.fires,
        [Fire {
            scheduled_utc: slot,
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
            .plan(cursor, now + Duration::milliseconds(1), true, false)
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
            through: now,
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
    assert_eq!(first.through, cursor + Duration::days(1));
    let mut through = first.through;
    let mut fires = first.fires;
    while through < reboot {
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
            scheduled_utc: at("2026-06-04T08:00:00Z"),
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
                first_sunday - Duration::seconds(1),
                first_sunday,
                true,
                false
            )
            .fires
            .len(),
        1
    );
    let sunday = first_sunday + Duration::days(7);
    assert!(
        clock
            .plan(sunday - Duration::seconds(1), sunday, true, false)
            .fires
            .is_empty()
    );
    let monday = sunday + Duration::days(1);
    assert_eq!(
        clock
            .plan(monday - Duration::seconds(1), monday, true, false)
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
            Trigger::Once(monday),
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
            .plan(due - Duration::minutes(1), due, true, false)
            .fires,
        [Fire {
            scheduled_utc: due,
            disposition: Disposition::Admit
        }]
    );
}

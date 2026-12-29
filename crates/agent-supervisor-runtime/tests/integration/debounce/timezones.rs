use super::*;

#[test]
fn weekday_window_calendar_bounds_handle_leap_years_and_all_days() -> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default().with_weekday_hours(8, 18)?;
    for (stamp, expected) in [
        ("2024-02-29T07:59:59Z", false),
        ("2024-02-29T08:00:00Z", true),
        ("2024-02-29T17:59:59.999999999Z", true),
        ("2024-02-29T18:00:00Z", false),
        ("2000-01-01T12:00:00Z", false),
        ("2026-01-01T08:00:00Z", true),
        ("2026-12-14T08:00:00Z", true),
        ("2026-12-19T08:00:00Z", false),
        ("2026-12-20T12:00:00Z", false),
    ] {
        assert_eq!(
            is_within_weekday_window(&ts(stamp)?, &policy)?,
            expected,
            "unexpected window result for {stamp}"
        );
    }
    Ok(())
}

#[test]
fn timezone_fixed_offset_and_europe_paris_dst_compute_exact_window_and_next_allowed()
-> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default().with_weekday_hours(8, 18)?;
    let paris = policy.with_timezone(WindowTimezone::EuropeParis);
    for (stamp, expected) in [
        ("2026-12-15T06:59:59Z", false),
        ("2026-12-15T07:00:00Z", true),
        ("2026-12-15T16:59:59Z", true),
        ("2026-12-15T17:00:00Z", false),
        ("2026-07-15T05:59:59Z", false),
        ("2026-07-15T06:00:00Z", true),
        ("2026-07-15T15:59:59Z", true),
        ("2026-07-15T16:00:00Z", false),
    ] {
        assert_eq!(
            is_within_weekday_window(&ts(stamp)?, &paris)?,
            expected,
            "paris window mismatch at {stamp}"
        );
    }

    for (now, next) in [
        ("2026-03-27T17:00:00Z", "2026-03-30T06:00:00Z"),
        ("2026-03-29T00:30:00Z", "2026-03-30T06:00:00Z"),
        ("2026-10-23T16:00:00Z", "2026-10-26T07:00:00Z"),
        ("2026-10-25T00:30:00Z", "2026-10-26T07:00:00Z"),
    ] {
        assert_deferral_unlocks_at_next_allowed(
            now,
            &[],
            &paris,
            WakeupBlockReason::OutsideWindow,
            next,
        )?;
    }

    let nyc_fixed = policy.with_timezone(WindowTimezone::Fixed(UtcOffset::from_minutes(-300)?));
    assert!(!is_within_weekday_window(
        &ts("2026-12-21T01:00:00Z")?,
        &nyc_fixed
    )?);
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-21T01:00:00Z",
        &[],
        &nyc_fixed,
        WakeupBlockReason::OutsideWindow,
        "2026-12-21T13:00:00Z",
    )?;
    Ok(())
}

use chrono::{DateTime, LocalResult, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use cron::TimeUnitSpec;
use notarium_core::{DomainError, DomainResult, error::ValidationReason, value::Timestamp};

const MIN_INTERVAL_MS: i64 = 60_000;

pub(super) struct Calendar {
    cron: cron::Schedule,
    zone: Tz,
}

impl Calendar {
    pub(super) fn parse(cron: &str, zone: &str) -> DomainResult<Self> {
        let bad_query = || DomainError::validation(ValidationReason::InvalidQuery);
        if cron.len() > 256 || zone.len() > 128 {
            return Err(bad_query());
        }
        let parsed: cron::Schedule = cron.parse().map_err(|_| bad_query())?;
        // Sub-minute schedules can never satisfy the 60-second minimum interval
        // and would otherwise inflate DST-gap scans by up to 60x.
        if parsed.seconds().count() > 1 {
            return Err(bad_query());
        }
        Ok(Self {
            cron: parsed,
            zone: zone.parse().map_err(|_| bad_query())?,
        })
    }

    fn utc(&self, local: NaiveDateTime) -> Option<DateTime<Utc>> {
        let zoned = match self.zone.from_local_datetime(&local) {
            LocalResult::None => return None,
            LocalResult::Single(value) => value,
            LocalResult::Ambiguous(first, second) => first.min(second),
        };
        Some(zoned.to_utc())
    }

    pub(super) fn next_ms_after_slot(
        &self,
        claimed_slot: Timestamp,
        now: Timestamp,
    ) -> DomainResult<Option<i64>> {
        // Cron steps through civil fields carried by UTC. Normalizing each
        // candidate independently gives one window during autumn's fold and
        // none in a spring gap. Cron's finite year range and the single
        // permitted second per minute bound the scan. Only exhaustion of
        // that range proves that no valid window remains.
        let instant = claimed_slot.max(now);
        let floor_ms = claimed_slot
            .unix_seconds()
            .saturating_mul(1000)
            .saturating_add(MIN_INTERVAL_MS);
        let date =
            DateTime::from_timestamp(instant.unix_seconds(), 0).ok_or_else(invalid_timestamp)?;
        let civil = date.with_timezone(&self.zone).naive_local().and_utc();
        Ok(self
            .cron
            .after(&civil)
            .filter_map(|candidate| self.utc(candidate.naive_utc()))
            .map(|candidate| candidate.timestamp_millis())
            .find(|&candidate| {
                candidate.div_euclid(1000) > instant.unix_seconds() && candidate >= floor_ms
            }))
    }

    /// Compare a persisted UTC due with the single UTC instant for its civil
    /// label. Existing controls may have stored the late side of an autumn fold.
    pub(super) fn civil_slot_ms(&self, slot: i64) -> DomainResult<i64> {
        if slot % 1000 != 0 {
            return Err(invalid_timestamp());
        }
        let date = DateTime::from_timestamp_millis(slot).ok_or_else(invalid_timestamp)?;
        let civil = date.with_timezone(&self.zone).naive_local();
        if !self.cron.includes(civil.and_utc()) {
            return Err(invalid_timestamp());
        }
        self.utc(civil)
            .map(|value| value.timestamp_millis())
            .ok_or_else(invalid_timestamp)
    }

    pub(super) fn validate_slot(&self, slot: i64) -> DomainResult<()> {
        let normalized = self.civil_slot_ms(slot)?;
        if normalized != slot {
            return Err(invalid_timestamp());
        }
        let _ = Timestamp::from_unix_parts(slot.div_euclid(1000), 0)?;
        Ok(())
    }
}

fn invalid_timestamp() -> DomainError {
    DomainError::validation(ValidationReason::InvalidTimestamp)
}

/// Calculate the next civil window after both the due slot and trusted time.
#[cfg(test)]
pub(crate) fn compute_next_slot(
    cron: &str,
    zone: &str,
    claimed: Timestamp,
    now: Timestamp,
) -> DomainResult<Option<Timestamp>> {
    Calendar::parse(cron, zone)?
        .next_ms_after_slot(claimed, now)?
        .map(|next| Timestamp::from_unix_parts(next.div_euclid(1000), 0))
        .transpose()
}

pub(crate) fn validate_stored_calendar(
    cron: &str,
    zone: &str,
    slot: Option<i64>,
) -> DomainResult<()> {
    let calendar = Calendar::parse(cron, zone)?;
    if let Some(slot) = slot {
        calendar.validate_slot(slot)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_civil_windows_skip_gaps_and_remove_the_late_fold() {
        let tick = |value| Timestamp::parse(value).unwrap();
        let weekly = "0 30 1 * * Sun *";
        let expected = Some(tick("2026-11-08T06:30:00Z"));
        let first = tick("2026-11-01T05:30:00Z");
        for now in [
            "2026-11-01T05:30:00.124Z",
            "2026-11-01T06:10:00Z",
            "2026-11-01T06:30:01Z",
        ] {
            assert_eq!(
                compute_next_slot(weekly, "America/New_York", first, tick(now)),
                Ok(expected)
            );
        }
        let calendar = Calendar::parse(weekly, "America/New_York").unwrap();
        let fold = tick("2026-11-01T06:30:00Z").unix_seconds() * 1000;
        assert_eq!(
            calendar.civil_slot_ms(fold),
            Ok(first.unix_seconds() * 1000)
        );
        assert!(calendar.validate_slot(fold).is_err());
        let before = tick("2026-03-01T07:30:00Z");
        assert_eq!(
            compute_next_slot("0 30 2 * * Sun *", "America/New_York", before, before),
            Ok(Some(tick("2026-03-15T06:30:00Z")))
        );
    }

    #[test]
    fn finite_calendar_and_distant_misfire_are_bounded_by_the_reference() {
        let tick = |value| Timestamp::parse(value).unwrap();
        let last = tick("2026-12-01T12:00:00Z");
        assert_eq!(
            compute_next_slot("0 0 12 1 12 * 2026", "UTC", last, last),
            Ok(None)
        );
        assert_eq!(
            compute_next_slot(
                "0 0 3 * * Sun *",
                "UTC",
                tick("2000-01-02T03:00:00Z"),
                tick("2026-11-19T12:00:00.900Z"),
            ),
            Ok(Some(tick("2026-11-22T03:00:00Z")))
        );
    }

    #[test]
    fn finite_calendar_continues_after_many_spring_gaps() {
        let cron = "0 * 1-2 24-31 3 Sun 2030-2040,2042-2046,2048-2051,2053-2057,2059-2069";
        let zone = "Antarctica/Troll";
        let slot = Timestamp::parse("2030-03-24T02:59:00Z").unwrap();
        let next = Timestamp::parse("2069-03-24T01:00:00Z").unwrap();
        let calendar = Calendar::parse(cron, zone).unwrap();
        calendar.validate_slot(slot.unix_seconds() * 1000).unwrap();
        calendar.validate_slot(next.unix_seconds() * 1000).unwrap();
        // The 35 intervening spring transitions each skip 120 matching minutes.
        assert_eq!(compute_next_slot(cron, zone, slot, slot), Ok(Some(next)));
    }

    #[test]
    fn sub_minute_cron_is_rejected_and_dst_scan_is_bounded() {
        for sub_minute in ["* * * * * * *", "*/10 * * * * * *", "0,30 * * * * * *"] {
            assert!(
                Calendar::parse(sub_minute, "UTC").is_err(),
                "sub-minute cron `{sub_minute}` must be rejected at parse time"
            );
        }
        // Valid 60s-interval cron parses and validates both consecutive intervals.
        let cal = Calendar::parse("0 * * * * * *", "UTC").unwrap();
        let slot = Timestamp::parse("2026-11-01T06:00:00Z")
            .unwrap()
            .unix_seconds()
            * 1000;
        assert!(cal.validate_slot(slot).is_ok());

        // All 4,440 matching minutes through 2099 fall inside spring gaps.
        // The bundled zone data permits the March 2100 window.
        let gap_cal = Calendar::parse("0 * 2 8-14 3 Sun 2026-2099", "America/New_York").unwrap();
        let start = Timestamp::parse("2026-03-08T06:00:00Z").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(gap_cal.next_ms_after_slot(start, start).unwrap(), None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "DST gap scan must remain bounded"
        );

        // Historical sub-minute offset jump (`Africa/Monrovia`, 1972-01-07):
        // civil `23:59:30` (-00:44:30) = 00:44:00Z and `00:44:30` (+00:00) = 00:44:30Z
        // are only 30s apart. The slot is valid by itself, but a claim at
        // 00:44:00Z must skip it to preserve the minimum interval.
        let monrovia = Calendar::parse("30 * * * * * *", "Africa/Monrovia").unwrap();
        let slot_42 = Timestamp::parse("1972-01-07T00:42:00Z").unwrap();
        let slot_43 = Timestamp::parse("1972-01-07T00:43:00Z").unwrap();
        let slot_44 = Timestamp::parse("1972-01-07T00:44:00Z").unwrap();
        assert!(
            monrovia
                .validate_slot(slot_42.unix_seconds() * 1000)
                .is_ok()
        );
        assert!(
            monrovia
                .validate_slot(slot_43.unix_seconds() * 1000)
                .is_ok()
        );
        assert!(
            monrovia
                .validate_slot(slot_44.unix_seconds() * 1000)
                .is_ok()
        );
        assert_eq!(
            compute_next_slot("30 * * * * * *", "Africa/Monrovia", slot_44, slot_44),
            Ok(Some(Timestamp::parse("1972-01-07T00:45:30Z").unwrap()))
        );
    }
}

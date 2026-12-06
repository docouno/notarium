use chrono::{DateTime, LocalResult, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use cron::TimeUnitSpec;
use notarium_core::{DomainError, DomainResult, error::ValidationReason, value::Timestamp};

const MIN_INTERVAL_MS: i64 = 60_000;
const MAX_CALENDAR_SCAN_CANDIDATES: usize = 4096;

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

    fn after_with_floor(
        &self,
        instant: Timestamp,
        floor_ms: Option<i64>,
    ) -> DomainResult<impl Iterator<Item = i64> + '_> {
        // Cron steps through civil fields carried by UTC. Normalizing each
        // candidate independently gives one window during autumn's fold and
        // no window for a nonexistent local time in the spring. Cap raw
        // candidates so degenerate DST gaps cannot spin indefinitely, and
        // enforce `MIN_INTERVAL_MS` in the shared UTC slot generator so
        // sub-minute historical timezone transitions never wedge `claim_schedule`.
        let date =
            DateTime::from_timestamp(instant.unix_seconds(), 0).ok_or_else(invalid_timestamp)?;
        let civil = date.with_timezone(&self.zone).naive_local().and_utc();
        let mut min_next_ms = floor_ms.map(|prev| prev.saturating_add(MIN_INTERVAL_MS));
        Ok(self
            .cron
            .after_owned(civil)
            .take(MAX_CALENDAR_SCAN_CANDIDATES)
            .filter_map(move |candidate| self.utc(candidate.naive_utc()))
            .map(|candidate| candidate.timestamp_millis())
            .filter(move |candidate| candidate.div_euclid(1000) > instant.unix_seconds())
            .filter(move |&candidate| {
                if min_next_ms.is_some_and(|floor| candidate < floor) {
                    return false;
                }
                min_next_ms = Some(candidate.saturating_add(MIN_INTERVAL_MS));
                true
            }))
    }

    #[cfg(test)]
    pub(super) fn next_ms(&self, after: Timestamp) -> DomainResult<Option<i64>> {
        Ok(self.after_with_floor(after, None)?.next())
    }

    pub(super) fn next_ms_after_slot(
        &self,
        claimed_slot: Timestamp,
        now: Timestamp,
    ) -> DomainResult<Option<i64>> {
        let claimed_ms = claimed_slot.unix_seconds().saturating_mul(1000);
        Ok(self
            .after_with_floor(claimed_slot.max(now), Some(claimed_ms))?
            .next())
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

    pub(super) fn validate_slot(&self, slot: i64, active: bool) -> DomainResult<()> {
        let normalized = self.civil_slot_ms(slot)?;
        if normalized != slot {
            return Err(invalid_timestamp());
        }
        let at = Timestamp::from_unix_parts(slot.div_euclid(1000), 0)?;
        if active {
            let mut previous = slot;
            for following in self.after_with_floor(at, Some(slot))?.take(2) {
                if following.saturating_sub(previous) < MIN_INTERVAL_MS {
                    return Err(DomainError::validation(ValidationReason::InvalidQuery));
                }
                previous = following;
            }
        }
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
    active: bool,
) -> DomainResult<()> {
    let calendar = Calendar::parse(cron, zone)?;
    if let Some(slot) = slot {
        calendar.validate_slot(slot, active)?;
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
        assert!(calendar.validate_slot(fold, true).is_err());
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
        assert!(cal.validate_slot(slot, true).is_ok());

        // Degenerate spring-forward DST gap scan stays bounded (hits MAX_CALENDAR_SCAN_CANDIDATES
        // across 60 candidates/year x 75 years = 4500 > 4096 inside the 2nd-Sunday gap and stops).
        let gap_cal = Calendar::parse("0 * 2 8-14 3 Sun *", "America/New_York").unwrap();
        let start = Timestamp::parse("2026-03-08T06:00:00Z").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(gap_cal.next_ms(start).unwrap(), None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "DST gap scan must remain bounded"
        );

        // Historical sub-minute offset jump (`Africa/Monrovia`, 1972-01-07):
        // civil `23:59:30` (-00:44:30) = 00:44:00Z and `00:44:30` (+00:00) = 00:44:30Z
        // are only 30s apart. Both `validate_slot` and `next_ms_after_slot` skip
        // 00:44:30Z and advance to 00:45:30Z so creation and claim stay consistent.
        let monrovia = Calendar::parse("30 * * * * * *", "Africa/Monrovia").unwrap();
        let slot_42 = Timestamp::parse("1972-01-07T00:42:00Z").unwrap();
        let slot_43 = Timestamp::parse("1972-01-07T00:43:00Z").unwrap();
        let slot_44 = Timestamp::parse("1972-01-07T00:44:00Z").unwrap();
        assert!(
            monrovia
                .validate_slot(slot_42.unix_seconds() * 1000, true)
                .is_ok()
        );
        assert!(
            monrovia
                .validate_slot(slot_43.unix_seconds() * 1000, true)
                .is_ok()
        );
        assert!(
            monrovia
                .validate_slot(slot_44.unix_seconds() * 1000, true)
                .is_ok()
        );
        assert_eq!(
            compute_next_slot("30 * * * * * *", "Africa/Monrovia", slot_44, slot_44),
            Ok(Some(Timestamp::parse("1972-01-07T00:45:30Z").unwrap()))
        );
    }
}

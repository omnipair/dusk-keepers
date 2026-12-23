//! Change-only log lines for expected skips.
//!
//! Expected skips repeat every pass, so printing each one would bury the log.
//! Printing none hides why a keeper never acts unless someone reads /healthz.
//! A skip is printed once, when its candidate's outcome changes.
use crate::runtime::execution::AttemptReport;
use keeper_core::{OutcomeStatus, ReasonCode};
use std::collections::BTreeMap;

/// Longest part of a skip detail one log line carries.
const DETAIL_CHARS: usize = 160;

/// What one candidate came to on a pass: status, reason, and the detail with
/// its numbers masked, so a moving price or slot is not a change.
pub(crate) type SkipState = (OutcomeStatus, ReasonCode, String);

/// The snake_case name a reason has in health output and logs.
pub(crate) fn reason_name(reason: ReasonCode) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// Log lines for the skips that changed since the last pass.
///
/// `previous` becomes this pass's states, so a candidate this pass did not
/// report is dropped and prints again when it returns. Simulation rejections
/// are left out: they are printed on every pass elsewhere.
pub(crate) fn changed_skips(
    previous: &mut BTreeMap<String, SkipState>,
    reports: &[AttemptReport],
) -> Vec<String> {
    let mut current = BTreeMap::new();
    let mut lines = Vec::new();
    for report in reports {
        let key = format!("{} {}", report.position, report.debt_mint);
        let state = (
            report.status,
            report.reason,
            detail_class(report.detail.as_deref().unwrap_or("-")),
        );
        if report.status == OutcomeStatus::Skipped
            && report.reason != ReasonCode::SimulationRejected
            && previous.get(&key) != Some(&state)
        {
            lines.push(format!(
                "keeper skipped position={} reason={} detail={}",
                report.position,
                reason_name(report.reason),
                one_line(report.detail.as_deref().unwrap_or("-"))
            ));
        }
        current.insert(key, state);
    }
    *previous = current;
    lines
}

fn detail_class(detail: &str) -> String {
    let mut class = String::with_capacity(detail.len());
    for c in detail.chars() {
        if !c.is_ascii_digit() {
            class.push(c);
        } else if !class.ends_with('#') {
            class.push('#');
        }
    }
    class
}

fn one_line(detail: &str) -> String {
    detail
        .chars()
        .take(DETAIL_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(
        position: &str,
        status: OutcomeStatus,
        reason: ReasonCode,
        detail: &str,
    ) -> AttemptReport {
        AttemptReport {
            position: position.into(),
            debt_mint: "mint".into(),
            status,
            reason,
            race: None,
            signature: None,
            detail: Some(detail.into()),
        }
    }

    fn bounds(position: &str, detail: &str) -> AttemptReport {
        report(
            position,
            OutcomeStatus::Skipped,
            ReasonCode::BoundsNotMet,
            detail,
        )
    }

    #[test]
    fn prints_a_skip_only_when_its_reason_or_detail_class_changes() {
        let mut seen = BTreeMap::new();
        let first = changed_skips(&mut seen, &[bounds("order1", "limit 101 below price 120")]);
        assert_eq!(
            first,
            [
                "keeper skipped position=order1 reason=bounds_not_met detail=limit 101 below price 120"
            ]
        );
        // Same reason and wording with new numbers: silent.
        assert!(
            changed_skips(&mut seen, &[bounds("order1", "limit 101 below price 125")]).is_empty()
        );
        // New wording: printed once.
        assert_eq!(
            changed_skips(
                &mut seen,
                &[bounds("order1", "order needs a configured lookup table")]
            )
            .len(),
            1
        );
        // New reason: printed once.
        let stale = report(
            "order1",
            OutcomeStatus::Skipped,
            ReasonCode::StateChanged,
            "fees changed",
        );
        assert_eq!(
            changed_skips(&mut seen, std::slice::from_ref(&stale)).len(),
            1
        );
        assert!(changed_skips(&mut seen, &[stale]).is_empty());
    }

    #[test]
    fn a_candidate_missing_from_a_pass_prints_again_when_it_returns() {
        let mut seen = BTreeMap::new();
        changed_skips(
            &mut seen,
            &[bounds("order1", "limit 1"), bounds("order2", "limit 2")],
        );
        assert!(changed_skips(&mut seen, &[bounds("order2", "limit 2")]).is_empty());
        assert!(!seen.contains_key("order1 mint"));
        assert_eq!(
            changed_skips(&mut seen, &[bounds("order1", "limit 1")]).len(),
            1
        );
    }

    #[test]
    fn executions_and_rejections_are_tracked_but_not_printed_here() {
        let mut seen = BTreeMap::new();
        changed_skips(&mut seen, &[bounds("order1", "limit 1")]);
        let executed = report(
            "order1",
            OutcomeStatus::Executed,
            ReasonCode::Confirmed,
            "sent",
        );
        let rejected = report(
            "order2",
            OutcomeStatus::Skipped,
            ReasonCode::SimulationRejected,
            "custom program error",
        );
        assert!(changed_skips(&mut seen, &[executed, rejected]).is_empty());
        // After an execution the same skip is news again.
        assert_eq!(
            changed_skips(&mut seen, &[bounds("order1", "limit 1")]).len(),
            1
        );
    }

    #[test]
    fn a_long_or_multiline_detail_stays_one_bounded_line() {
        let mut seen = BTreeMap::new();
        let detail = format!("first\nsecond {}", "x".repeat(400));
        let lines = changed_skips(&mut seen, &[bounds("order1", &detail)]);
        let printed = lines[0].split_once("detail=").unwrap().1;
        assert_eq!(printed.chars().count(), DETAIL_CHARS);
        assert!(!lines[0].contains('\n'));
    }
}

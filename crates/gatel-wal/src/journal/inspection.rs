//! Bounded diagnostic rendering. No credentials, paths or source text.
use super::transaction::Decision;
use super::transaction::recovery::{Disposition, Inspection, Reason};

/// Inspect existing storage without initializing or repairing any files.
pub fn inspect(
    directory: &std::path::Path,
    instance: &str,
    registry: &gatel_plan::Registry,
) -> std::io::Result<(String, u8)> {
    let mut journal = super::transaction::Journal::open_existing(directory, instance)?;
    Ok(report(&journal.inspect_recovery(registry)?))
}

pub fn report(inspection: &Inspection) -> (String, u8) {
    let (state, code) = match inspection.disposition {
        Disposition::Uninitialized => ("uninitialized", 1),
        Disposition::CheckpointCurrent => ("checkpoint-current", 0),
        Disposition::CheckpointWithRejectedIntent => ("checkpoint-with-rejected-intent", 0),
        Disposition::Reconcile(reason) => (
            match reason {
                Reason::IncompleteTail => "reconcile-incomplete-tail",
                Reason::UnknownOutcome => "reconcile-unknown-outcome",
                Reason::MissingCheckpoint => "reconcile-missing-checkpoint",
                Reason::AppliedAfterCheckpoint => "reconcile-applied-after-checkpoint",
            },
            1,
        ),
    };
    let decision = match inspection.decision {
        None => "none",
        Some(Decision::Applied) => "applied",
        Some(Decision::Rejected) => "rejected",
    };
    let optional = |value: Option<u64>| value.map_or_else(|| "none".into(), |n| n.to_string());
    let checkpoint = inspection.checkpoint.as_ref();
    let count = |value: Option<usize>| value.map_or_else(|| "none".into(), |n| n.to_string());
    let serving_sources = count(checkpoint.map(|c| c.sources.sources().count()));
    let observed_sources = count(checkpoint.map(|c| c.observed.sources().count()));
    let empty_observed_sources =
        count(checkpoint.map(|c| c.observed.sources().filter(|s| s.nodes.is_empty()).count()));
    // A validated checkpoint guarantees equal source revisions have identical
    // full content. A difference still does not imply failed configuration:
    // comment-only NoOp and newly registered empty contributions also differ.
    let observed_differs = checkpoint.map_or_else(
        || "none".into(),
        |c| (c.sources.revs() != c.observed.revs()).to_string(),
    );
    (
        format!(
            "state={state}\njournal_sequence={}\ncheckpoint_sequence={}\nlatest_intent_sequence={}\napplied_intent_sequence={}\nlatest_decision={decision}\nincomplete_tail={}\ncheckpoint_serving_sources={serving_sources}\ncheckpoint_observed_sources={observed_sources}\ncheckpoint_empty_observed_sources={empty_observed_sources}\ncheckpoint_observed_differs={observed_differs}\n",
            inspection.journal_sequence,
            optional(
                inspection
                    .checkpoint
                    .as_ref()
                    .map(|c| c.metadata.journal_sequence)
            ),
            optional(inspection.latest.as_ref().map(|i| i.sequence)),
            optional(inspection.applied.as_ref().map(|i| i.sequence)),
            inspection.incomplete_tail,
        ),
        code,
    )
}

#[cfg(test)]
mod inspection_tests;

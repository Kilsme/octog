// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! One bounded, read-only pass over the startup snapshot (RFC 0095, part B).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{StreamExt, stream};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::contracts::models::{
    OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome,
};
use crate::contracts::ports::OperationReviewRequest;
use crate::contracts::reconciliation::{
    Candidate, Evidence, ExternalBinding, LookupError, SideEffectVerifier, Verification,
};
use crate::kernel::json_digest::canonical_sha256;
use crate::runtime::operation_review_host::OperationReviewHostError;

/// Hard limit on both the selected snapshot and the number of queries per boot.
pub const MAX_LOOKUPS: usize = 32;
const MAX_CONCURRENT: usize = 4;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const PASS_TIMEOUT: Duration = Duration::from_secs(10);

/// Normalized tool name to trusted verifier ID and its resolved implementation.
pub type Bindings = BTreeMap<String, (String, Arc<dyn SideEffectVerifier>)>;

/// A separate capability from the verifier, held only by the runtime.
#[async_trait::async_trait]
pub trait ReviewSubmitter: Send + Sync {
    /// Validates through the review host, then rechecks eligibility and the original
    /// binding inside the same transaction that persists the review.
    async fn submit(
        &self,
        binding: ExternalBinding,
        review: OperationReviewRequest,
    ) -> Result<(), OperationReviewHostError>;
}

/// Runs at most one query per operation. No query is detached. Cancellation drops pending
/// reads and stops dispatch while already-started review transactions finish atomically.
pub async fn run(
    candidates: Vec<Candidate>,
    bindings: Bindings,
    submitter: Arc<dyn ReviewSubmitter>,
    cancel: CancellationToken,
) {
    run_pass(
        candidates,
        &bindings,
        submitter.as_ref(),
        &cancel,
        |operation_id, verifier_id, verdict| {
            tracing::warn!(operation_id, verifier_id, verdict);
        },
    )
    .await;
}

async fn run_pass(
    candidates: Vec<Candidate>,
    bindings: &Bindings,
    submitter: &dyn ReviewSubmitter,
    cancel: &CancellationToken,
    mut report: impl FnMut(&str, &str, &'static str),
) {
    let deadline = Instant::now() + PASS_TIMEOUT;
    let mut seen = HashSet::new();
    let work = candidates
        .into_iter()
        .take(MAX_LOOKUPS)
        .filter(|c| seen.insert(c.operation_id.clone()))
        .filter_map(|candidate| {
            let (id, verifier) = bindings.get(&candidate.tool_name)?;
            Some(async move {
                let operation = candidate.operation_id.clone();
                let result = check(
                    candidate,
                    id,
                    verifier.as_ref(),
                    submitter,
                    cancel,
                    deadline,
                )
                .await;
                (operation, id, result)
            })
        });
    let mut running = stream::iter(work).buffer_unordered(MAX_CONCURRENT);
    while let Some((operation, id, result)) = running.next().await {
        if let Err(category) = result {
            report(operation.as_str(), id, category);
        }
    }
}

async fn check(
    candidate: Candidate,
    verifier_id: &str,
    verifier: &dyn SideEffectVerifier,
    submitter: &dyn ReviewSubmitter,
    cancel: &CancellationToken,
    pass_deadline: Instant,
) -> Result<(), &'static str> {
    // An unproven key is not even a query candidate. Only safe identifiers may reach logs.
    if cancel.is_cancelled()
        || Instant::now() >= pass_deadline
        || !safe_id(candidate.operation_id.as_str())
        || !safe_id(verifier_id)
        || candidate.idempotency_key.trim().is_empty()
    {
        return Ok(());
    }
    let Some(binding) = verifier.binding(&candidate) else {
        return Ok(());
    };
    if binding.candidate != candidate
        || binding.transmitted_key != candidate.idempotency_key
        || binding.account.trim().is_empty()
        || binding.target.trim().is_empty()
    {
        return Ok(());
    }

    let now = Instant::now();
    if cancel.is_cancelled() || now >= pass_deadline {
        return Ok(());
    }
    let deadline = (now + LOOKUP_TIMEOUT).min(pass_deadline);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("cancelled"),
        _ = tokio::time::sleep_until(deadline) => return Err("timeout"),
        result = verifier.lookup(&binding) => result,
    };
    // A reader may return ready in the same poll that crosses the deadline.
    if Instant::now() >= deadline {
        return Err("timeout");
    }
    let response = result.map_err(|e| match e {
        LookupError::Timeout => "timeout",
        _ => "query_failed",
    })?;
    let outcome = verdict(&binding, &response).ok_or("inconclusive")?;
    let review = review_request(&response, verifier_id, outcome).ok_or("review_unavailable")?;
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    if Instant::now() >= pass_deadline {
        return Err("timeout");
    }
    submitter
        .submit(binding, review)
        .await
        .map_err(|_| "review_rejected")
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= OperationReviewRequest::MAX_BOUNDARY_VALUE_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

fn verdict(binding: &ExternalBinding, response: &Verification) -> Option<OperationReviewOutcome> {
    if &response.binding != binding
        || !response.authorized
        || !response.healthy
        || !response.complete
    {
        return None;
    }
    match &response.evidence {
        Evidence::Success {
            external_id,
            id_verified: true,
            matches: 1,
            final_receipt: true,
        } if !external_id.trim().is_empty() => Some(OperationReviewOutcome::ConfirmedSuccess),
        Evidence::Absent {
            authoritative: true,
            exact: true,
            full_window: true,
            visibility_elapsed: true,
            processing_excluded: true,
            expiry_excluded: true,
            deletion_excluded: true,
            late_effects_excluded: true,
        } => Some(OperationReviewOutcome::ConfirmedFailure),
        _ => None,
    }
}

fn review_request(
    response: &Verification,
    verifier_id: &str,
    outcome: OperationReviewOutcome,
) -> Option<OperationReviewRequest> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).ok()?;
    let review_id = OperationReviewId::new(format!("auto-{:032x}", u128::from_be_bytes(nonce)));
    let binding = &response.binding;
    let candidate = &binding.candidate;
    // An ordered JSON tuple binds the entire proof to the unpredictable review ID.
    // Only the digest crosses into audit records, never the receipt or the external key.
    let proof = serde_json::to_value((
        "octog.review.v1",
        &review_id,
        verifier_id,
        (
            &candidate.operation_id,
            &candidate.task_id,
            &candidate.attempt_id,
            &candidate.tool_name,
            &candidate.args_hash,
            candidate.created_at_millis,
            candidate.suspension_seq,
        ),
        (&binding.account, &binding.target, &binding.transmitted_key),
        response.authorized,
        response.healthy,
        response.complete,
        &response.evidence,
    ))
    .ok()?;
    let reviewed_at_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()?;
    let digest = canonical_sha256(&proof);
    Some(OperationReviewRequest {
        review_id,
        operation_id: candidate.operation_id.clone(),
        task_id: candidate.task_id.clone(),
        reviewer: format!("system:{verifier_id}"),
        reviewed_at_millis,
        outcome,
        evidence_type: OperationReviewEvidenceType::ReadOnlyExternalQuery,
        evidence_ref: format!("sha256:{digest}"),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::contracts::models::{AttemptId, OperationId, TaskId};
    use crate::contracts::reconciliation::LookupError;

    use super::*;

    fn candidate(i: usize) -> Candidate {
        Candidate {
            operation_id: OperationId::new(format!("op-{i}")),
            task_id: TaskId::new(format!("task-{i}")),
            attempt_id: AttemptId::new("attempt"),
            tool_name: "publish".into(),
            args_hash: "digest".into(),
            idempotency_key: "transmitted-key".into(),
            created_at_millis: 1,
            suspension_seq: 1,
        }
    }

    fn original(candidate: &Candidate) -> ExternalBinding {
        ExternalBinding {
            candidate: candidate.clone(),
            account: "account".into(),
            target: "destination".into(),
            transmitted_key: "transmitted-key".into(),
        }
    }

    fn success(binding: &ExternalBinding) -> Verification {
        Verification {
            binding: binding.clone(),
            authorized: true,
            healthy: true,
            complete: true,
            evidence: Evidence::Success {
                external_id: "receipt".into(),
                id_verified: true,
                matches: 1,
                final_receipt: true,
            },
        }
    }

    #[test]
    fn proof_must_match_the_entire_original_binding() {
        let expected = original(&candidate(1));
        let mut response = success(&expected);
        assert_eq!(
            verdict(&expected, &response),
            Some(OperationReviewOutcome::ConfirmedSuccess)
        );
        for alter in [
            |b: &mut ExternalBinding| b.account.push('x'),
            |b: &mut ExternalBinding| b.target.push('x'),
            |b: &mut ExternalBinding| b.transmitted_key.push('x'),
            |b: &mut ExternalBinding| b.candidate.operation_id = OperationId::new("other"),
            |b: &mut ExternalBinding| b.candidate.task_id = TaskId::new("other"),
            |b: &mut ExternalBinding| b.candidate.attempt_id = AttemptId::new("other"),
            |b: &mut ExternalBinding| b.candidate.tool_name.push('x'),
            |b: &mut ExternalBinding| b.candidate.args_hash.push('x'),
            |b: &mut ExternalBinding| b.candidate.idempotency_key.push('x'),
        ] {
            response.binding = expected.clone();
            alter(&mut response.binding);
            assert!(verdict(&expected, &response).is_none());
        }
    }

    #[test]
    fn every_absence_condition_is_required_independently() {
        let expected = original(&candidate(1));
        for missing in 0..=11 {
            let response = Verification {
                binding: expected.clone(),
                authorized: missing != 0,
                healthy: missing != 1,
                complete: missing != 2,
                evidence: Evidence::Absent {
                    authoritative: missing != 3,
                    exact: missing != 4,
                    full_window: missing != 5,
                    visibility_elapsed: missing != 6,
                    processing_excluded: missing != 7,
                    expiry_excluded: missing != 8,
                    deletion_excluded: missing != 9,
                    late_effects_excluded: missing != 10,
                },
            };
            assert_eq!(
                verdict(&expected, &response),
                (missing == 11).then_some(OperationReviewOutcome::ConfirmedFailure)
            );
        }
    }

    #[derive(Default)]
    struct Script {
        calls: AtomicUsize,
        active: AtomicUsize,
        peak: AtomicUsize,
        delay_ms: u64,
        last_wave_ms: Option<u64>,
        result: Option<Result<Verification, LookupError>>,
    }

    struct Active<'a>(&'a AtomicUsize);
    impl Drop for Active<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl SideEffectVerifier for Script {
        fn binding(&self, candidate: &Candidate) -> Option<ExternalBinding> {
            Some(original(candidate))
        }

        async fn lookup(&self, binding: &ExternalBinding) -> Result<Verification, LookupError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            let _active = Active(&self.active);
            self.peak.fetch_max(active, Ordering::SeqCst);
            let delay = if n >= 20 {
                self.last_wave_ms.unwrap_or(self.delay_ms)
            } else {
                self.delay_ms
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            self.result.clone().unwrap_or_else(|| Ok(success(binding)))
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<OperationReviewRequest>>);

    #[async_trait::async_trait]
    impl ReviewSubmitter for Recorder {
        async fn submit(
            &self,
            binding: ExternalBinding,
            review: OperationReviewRequest,
        ) -> Result<(), OperationReviewHostError> {
            let candidate = binding.candidate;
            assert_eq!(binding.transmitted_key, candidate.idempotency_key);
            assert_eq!(candidate.operation_id, review.operation_id);
            assert_eq!(candidate.task_id, review.task_id);
            review.validate().unwrap();
            assert_eq!(review.reviewer, "system:fixture");
            assert_eq!(
                review.evidence_type,
                OperationReviewEvidenceType::ReadOnlyExternalQuery
            );
            assert!(review.evidence_ref.starts_with("sha256:"));
            assert!(!review.evidence_ref.contains("receipt"));
            self.0.lock().unwrap().push(review);
            Ok(())
        }
    }

    fn bindings(script: Arc<Script>) -> Bindings {
        let mut bindings = Bindings::new();
        bindings.insert("publish".into(), ("fixture".into(), script));
        bindings
    }

    #[tokio::test(start_paused = true)]
    async fn failed_and_inconclusive_lookups_report_once_without_reviewing() {
        let expected = original(&candidate(1));
        let mut truncated = success(&expected);
        truncated.complete = false;
        let mut empty = success(&expected);
        empty.evidence = Evidence::Inconclusive;
        let mut ambiguous = success(&expected);
        if let Evidence::Success { matches, .. } = &mut ambiguous.evidence {
            *matches = 2;
        }
        let mut forged = success(&expected);
        if let Evidence::Success { id_verified, .. } = &mut forged.evidence {
            *id_verified = false;
        }
        for (result, reason) in [
            (Err(LookupError::Timeout), "timeout"),
            (Err(LookupError::Forbidden), "query_failed"),
            (Err(LookupError::Unauthorized), "query_failed"),
            (Err(LookupError::Captcha), "query_failed"),
            (Err(LookupError::Server), "query_failed"),
            (Err(LookupError::Malformed), "query_failed"),
            (Err(LookupError::Selector), "query_failed"),
            (Err(LookupError::Transport), "query_failed"),
            (Ok(truncated), "inconclusive"),
            (Ok(empty), "inconclusive"),
            (Ok(ambiguous), "inconclusive"),
            (Ok(forged), "inconclusive"),
        ] {
            let script = Arc::new(Script {
                result: Some(result),
                ..Default::default()
            });
            let recorder = Recorder::default();
            let mut diagnostics = Vec::new();
            run_pass(
                vec![candidate(1)],
                &bindings(script.clone()),
                &recorder,
                &CancellationToken::new(),
                |operation, verifier, category| {
                    assert_eq!(operation, "op-1");
                    assert_eq!(verifier, "fixture");
                    diagnostics.push(category);
                },
            )
            .await;
            assert_eq!(diagnostics, [reason]);
            assert_eq!(script.calls.load(Ordering::SeqCst), 1);
            assert!(recorder.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn caps_both_unique_dispatches_and_live_queries() {
        for n in [3, 4, 5, 31, 32, 33] {
            let script = Arc::new(Script {
                delay_ms: 1,
                ..Default::default()
            });
            let recorder = Arc::new(Recorder::default());
            run(
                (0..n).map(candidate).collect(),
                bindings(script.clone()),
                recorder.clone(),
                CancellationToken::new(),
            )
            .await;
            assert_eq!(script.peak.load(Ordering::SeqCst), n.min(4));
            assert_eq!(script.calls.load(Ordering::SeqCst), n.min(32));
            assert_eq!(script.active.load(Ordering::SeqCst), 0);
            assert_eq!(recorder.0.lock().unwrap().len(), n.min(32));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn duplicates_and_unproven_keys_cannot_trigger_lookups() {
        let script = Arc::new(Script::default());
        let mut other = candidate(2);
        other.idempotency_key = "unsent".into();
        run(
            vec![candidate(1), candidate(1), other],
            bindings(script.clone()),
            Arc::new(Recorder::default()),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(script.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn both_deadlines_reject_on_equality_and_drop_late_queries() {
        // Five complete waves of four queries leave exactly one second for the last wave.
        for (delay_ms, last_wave_ms, n, accepted) in [
            (1999, None, 1, 1),
            (2000, None, 1, 0),
            (2001, None, 1, 0),
            (1800, Some(999), 24, 24),
            (1800, Some(1000), 32, 20),
            (1800, Some(1001), 32, 20),
        ] {
            let script = Arc::new(Script {
                delay_ms,
                last_wave_ms,
                ..Default::default()
            });
            let recorder = Recorder::default();
            let mut diagnostics = Vec::new();
            let start = Instant::now();
            run_pass(
                (0..n).map(candidate).collect(),
                &bindings(script.clone()),
                &recorder,
                &CancellationToken::new(),
                |operation, verifier, category| {
                    assert!(operation.starts_with("op-"));
                    assert_eq!(verifier, "fixture");
                    diagnostics.push(category);
                },
            )
            .await;
            assert!(start.elapsed() <= Duration::from_secs(10));
            assert_eq!(script.calls.load(Ordering::SeqCst), n.min(24));
            assert_eq!(script.active.load(Ordering::SeqCst), 0);
            assert_eq!(recorder.0.lock().unwrap().len(), accepted);
            assert_eq!(diagnostics, vec!["timeout"; n.min(24) - accepted]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_drops_every_lookup_without_starting_another_wave() {
        let script = Arc::new(Script {
            delay_ms: 1000,
            ..Default::default()
        });
        let recorder = Arc::new(Recorder::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(
            (0..32).map(candidate).collect(),
            bindings(script.clone()),
            recorder.clone(),
            cancel.clone(),
        ));
        tokio::task::yield_now().await;
        assert_eq!(script.active.load(Ordering::SeqCst), 4);
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(script.active.load(Ordering::SeqCst), 0);
        assert_eq!(script.calls.load(Ordering::SeqCst), 4);
        assert!(recorder.0.lock().unwrap().is_empty());
    }
}

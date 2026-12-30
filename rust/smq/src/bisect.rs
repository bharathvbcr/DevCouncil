//! Binary-search batch bisection engine.
//!
//! Isolates failing culprit PR(s) within a batch while recovering healthy PRs
//! so a single bad PR never blocks compatible PRs from landing.

use anyhow::Result;

/// Verdict for evaluating a subset of targets in a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalVerdict {
    /// Speculative merge and tests passed.
    Pass,
    /// Speculative merge conflicted or tests failed.
    Fail { reason: String },
}

/// One isolated culprit target with its failure diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Culprit {
    pub target: String,
    pub reason: String,
}

/// Result of evaluating (and if needed bisecting) a batch of targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BisectResult {
    /// Targets verified clean and safe to land.
    pub passing: Vec<String>,
    /// Targets isolated as individually failing.
    pub culprits: Vec<Culprit>,
    /// Targets deferred due to cross-PR interaction failure (neither half failed alone).
    pub deferred: Vec<String>,
    /// Whether binary-search bisection was triggered.
    pub bisected: bool,
    /// Number of subset evaluations performed.
    pub evaluations: usize,
}

/// Evaluates `targets` as a single batch first; if that fails, bisects with binary search
/// to isolate culprit targets and recover passing subsets.
pub fn evaluate_or_bisect<F>(targets: &[String], mut eval: F) -> Result<BisectResult>
where
    F: FnMut(&[String]) -> Result<EvalVerdict>,
{
    if targets.is_empty() {
        return Ok(BisectResult {
            passing: Vec::new(),
            culprits: Vec::new(),
            deferred: Vec::new(),
            bisected: false,
            evaluations: 0,
        });
    }

    let mut evaluations = 1;
    match eval(targets)? {
        EvalVerdict::Pass => Ok(BisectResult {
            passing: targets.to_vec(),
            culprits: Vec::new(),
            deferred: Vec::new(),
            bisected: false,
            evaluations,
        }),
        EvalVerdict::Fail { reason } => {
            if targets.len() == 1 {
                return Ok(BisectResult {
                    passing: Vec::new(),
                    culprits: vec![Culprit {
                        target: targets[0].clone(),
                        reason,
                    }],
                    deferred: Vec::new(),
                    bisected: false,
                    evaluations,
                });
            }

            let mut passing = Vec::new();
            let mut culprits = Vec::new();
            let mut deferred = Vec::new();

            bisect_failed_slice(
                targets,
                &mut eval,
                &mut passing,
                &mut culprits,
                &mut deferred,
                &mut evaluations,
            )?;

            Ok(BisectResult {
                passing,
                culprits,
                deferred,
                bisected: true,
                evaluations,
            })
        }
    }
}

/// Recursively bisects a slice known to have failed as a whole.
fn bisect_failed_slice<F>(
    slice: &[String],
    eval: &mut F,
    passing: &mut Vec<String>,
    culprits: &mut Vec<Culprit>,
    deferred: &mut Vec<String>,
    evaluations: &mut usize,
) -> Result<()>
where
    F: FnMut(&[String]) -> Result<EvalVerdict>,
{
    debug_assert!(slice.len() >= 2);
    let mid = slice.len() / 2;
    let left = &slice[..mid];
    let right = &slice[mid..];

    *evaluations += 1;
    let left_verdict = eval(left)?;
    *evaluations += 1;
    let right_verdict = eval(right)?;

    match (left_verdict, right_verdict) {
        (EvalVerdict::Pass, EvalVerdict::Pass) => {
            // Interaction failure between `left` and `right`: each passes on base alone,
            // but fails when combined. Land `left` (FIFO priority) and defer `right`
            // for the next queue cycle without falsely blaming either PR.
            passing.extend(left.iter().cloned());
            deferred.extend(right.iter().cloned());
        }
        (EvalVerdict::Pass, EvalVerdict::Fail { reason }) => {
            passing.extend(left.iter().cloned());
            if right.len() == 1 {
                culprits.push(Culprit {
                    target: right[0].clone(),
                    reason,
                });
            } else {
                bisect_failed_slice(right, eval, passing, culprits, deferred, evaluations)?;
            }
        }
        (EvalVerdict::Fail { reason }, EvalVerdict::Pass) => {
            if left.len() == 1 {
                culprits.push(Culprit {
                    target: left[0].clone(),
                    reason,
                });
            } else {
                bisect_failed_slice(left, eval, passing, culprits, deferred, evaluations)?;
            }
            passing.extend(right.iter().cloned());
        }
        (
            EvalVerdict::Fail {
                reason: left_reason,
            },
            EvalVerdict::Fail {
                reason: right_reason,
            },
        ) => {
            if left.len() == 1 {
                culprits.push(Culprit {
                    target: left[0].clone(),
                    reason: left_reason,
                });
            } else {
                bisect_failed_slice(left, eval, passing, culprits, deferred, evaluations)?;
            }
            if right.len() == 1 {
                culprits.push(Culprit {
                    target: right[0].clone(),
                    reason: right_reason,
                });
            } else {
                bisect_failed_slice(right, eval, passing, culprits, deferred, evaluations)?;
            }
        }
    }

    Ok(())
}

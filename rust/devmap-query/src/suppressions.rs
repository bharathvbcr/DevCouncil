//! Reasoned, expiring suppression of `dead`, `unwired`, `clone` and `bloat`
//! findings, applied at query time and only when the caller asks.
//!
//! Two sources: an inline directive comment above a declaration, and a rule in
//! `.devmap/suppressions.toml`. Both live in the repository, so both are
//! written by whoever writes the code the findings are about. That is why a
//! query does nothing with either unless its caller opts in
//! ([`SuppressionOptions::is_enabled`]): a gate that reads `dead`, `clones` or
//! `diagnostics` to block a change keeps seeing every finding, and a change
//! cannot waive its own blockers by adding a comment. A caller that does opt
//! in is told how many findings were hidden ([`SuppressionSummary`]), so a
//! suppressed tree never reads as a clean one.
//!
//! Read-only: loading an allowlist creates and changes nothing.

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

pub use devmap_analyze::suppressions::{
    validate_rule_path, AllowlistConfig, AllowlistRule, StaleReason, StaleSuppression,
    SuppressedItem, SuppressionSource,
};
use devmap_analyze::{CloneGroup, DeadSymbolReport, GodFile, OversizedSymbol};
use devmap_extract::model::{InlineSuppression, SuppressionKind};
use serde::{Deserialize, Serialize};

use crate::engine::InvalidParameter;

/// The largest allowlist that is read.
const MAX_ALLOWLIST_BYTES: u64 = 4 * 1024 * 1024;

/// The allowlist a query looks for first, relative to the repository root.
pub const DEFAULT_SUPPRESSIONS_CONFIG: &str = ".devmap/suppressions.toml";

/// The allowlist it looks for second, beside `.devcouncil/boundaries.toml`.
pub const LEGACY_SUPPRESSIONS_CONFIG: &str = ".devcouncil/suppressions.toml";

/// The most suppressed findings, and the most stale rules, one answer lists.
/// The counts beside them are never capped.
pub const SUPPRESSION_DETAIL_CAP: usize = 200;

/// The most characters of an author's `reason` one answer repeats. A reason is
/// free text from a comment or the allowlist, repeated once per listed entry;
/// uncapped, a handful of long ones outgrow the answer they annotate.
pub const SUPPRESSION_REASON_CAP: usize = 240;

/// `reason` as an answer carries it: whole, or its first
/// [`SUPPRESSION_REASON_CAP`] characters and an ellipsis.
fn bounded_reason(reason: &str) -> String {
    match reason.char_indices().nth(SUPPRESSION_REASON_CAP) {
        None => reason.to_string(),
        Some((cut, _)) => format!("{}\u{2026}", &reason[..cut]),
    }
}

/// What a caller asked a `dead`, `clones`, `bloat` or `diagnostics` query to do
/// about suppressions. The default asks for nothing, and a query given the
/// default reads no directive and no allowlist and returns every finding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SuppressionOptions<'a> {
    /// Hide the findings an inline directive or an allowlist rule waives.
    pub apply: bool,
    /// The allowlist to read instead of the discovered one: repository-relative,
    /// or absolute under the indexed root. Implies `apply`.
    pub suppressions_path: Option<&'a str>,
    /// List the hidden findings with their reasons. Implies `apply`.
    pub include_suppressed: bool,
    /// Report expired and unmatched directives and rules. Implies `apply`.
    pub audit_suppressions: bool,
}

impl SuppressionOptions<'_> {
    /// Whether the caller opted in to suppression at all.
    pub fn is_enabled(&self) -> bool {
        self.apply
            || self.suppressions_path.is_some()
            || self.include_suppressed
            || self.audit_suppressions
    }
}

/// What a query that applied suppressions did, reported beside its findings.
///
/// Absent from an answer whose caller did not opt in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressionSummary {
    /// Findings hidden, counted over the same population as the answer's
    /// `total`: hidden plus `total` is every finding the query examined.
    /// A `dead` answer also hides unwired-file candidates, which its `total`
    /// does not count; `suppressed_by_kind` tells the two apart.
    pub suppressed_count: usize,
    /// `suppressed_count` by finding kind. Kinds that hid nothing are absent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub suppressed_by_kind: BTreeMap<SuppressionKind, usize>,
    /// The hidden findings, at most [`SUPPRESSION_DETAIL_CAP`] of them.
    /// Present when `include_suppressed` was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressed_items: Option<Vec<SuppressedItem>>,
    /// How many hidden findings `suppressed_items` leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub suppressed_items_hidden: usize,
    /// Expired and unmatched directives and rules of the kinds this query
    /// examines, at most [`SUPPRESSION_DETAIL_CAP`]. Present when
    /// `audit_suppressions` was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_suppressions: Option<Vec<StaleSuppression>>,
    /// How many stale entries `stale_suppressions` leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stale_suppressions_hidden: usize,
    /// Why the audit lists no `unmatched` entry: the query was narrowed or
    /// capped, so a rule that matched nothing here may match a finding the
    /// query did not look at. Expired entries are still listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmatched_not_evaluated: Option<String>,
    /// Why `suppressed_count` is a lower bound, or why nothing was hidden
    /// although suppression was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// The allowlist that was read, repository-relative. Absent when the
    /// repository has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist_path: Option<String>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl SuppressionSummary {
    /// The summary of a query that was asked to suppress and could not, with
    /// the reason. Nothing was hidden.
    pub fn not_applied(reason: String) -> Self {
        Self {
            incomplete: Some(reason),
            ..Self::default()
        }
    }
}

fn invalid(message: String) -> anyhow::Error {
    anyhow::Error::new(InvalidParameter { message })
}

/// The repository-relative spelling of an explicit allowlist path.
///
/// A `..` component is refused before anything is resolved; the read itself
/// refuses a path that resolves outside the repository through a link.
pub fn resolve_suppressions_path(raw: &str, repo_root: Option<&str>) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("suppressions_path must not be empty".to_string()));
    }
    if Path::new(trimmed)
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(invalid(format!(
            "suppressions_path '{raw}' must not contain '..'"
        )));
    }
    crate::scope::relative_to_root(trimmed, repo_root)
        .map_err(|error| invalid(format!("suppressions_path: {error}")))
}

fn read_allowlist(root: &Path, relative: &str) -> std::io::Result<String> {
    devmap_extract::safe_fs::read_repo_source(Some(root), relative, MAX_ALLOWLIST_BYTES)
}

/// Read the allowlist: the explicit one, or else the first of
/// [`DEFAULT_SUPPRESSIONS_CONFIG`] and [`LEGACY_SUPPRESSIONS_CONFIG`] that
/// exists under `repo_root`. No file is an empty allowlist.
///
/// Every read, discovered or explicit, goes through the repository-source
/// reader: a path that resolves outside the repository is refused, as is
/// anything but a regular file, and the size is bounded. A file that is there
/// and cannot be read or parsed is an error, never an empty allowlist: the
/// caller asked for suppressions and would otherwise get an unfiltered answer
/// that says nothing about why.
pub fn load_allowlist(
    repo_root: Option<&str>,
    explicit_path: Option<&str>,
) -> anyhow::Result<AllowlistConfig> {
    if let Some(raw) = explicit_path {
        let relative = resolve_suppressions_path(raw, repo_root)?;
        let Some(root) = repo_root else {
            return Err(invalid(format!(
                "suppressions_path '{raw}': this index recorded no repository root to read it from"
            )));
        };
        let text = read_allowlist(Path::new(root), &relative).map_err(|error| {
            invalid(format!(
                "suppressions_path '{raw}' could not be read: {error}"
            ))
        })?;
        return AllowlistConfig::from_toml(&text, &relative)
            .map_err(|error| invalid(error.to_string()));
    }
    let Some(root) = repo_root else {
        return Ok(AllowlistConfig::default());
    };
    for relative in [DEFAULT_SUPPRESSIONS_CONFIG, LEGACY_SUPPRESSIONS_CONFIG] {
        match read_allowlist(Path::new(root), relative) {
            Ok(text) => {
                return AllowlistConfig::from_toml(&text, relative)
                    .map_err(|error| invalid(error.to_string()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(invalid(format!(
                    "suppression allowlist {relative} could not be read: {error}"
                )));
            }
        }
    }
    Ok(AllowlistConfig::default())
}

/// Today's UTC date as `YYYY-MM-DD`.
pub fn today_iso_date() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Days since 1970-01-01 as a civil date (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe as i64 + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// A suppression holds through its expiry date and lapses the day after.
/// Both dates are zero-padded `YYYY-MM-DD`, so text order is date order.
fn is_expired(expires: Option<&str>, today: &str) -> bool {
    expires.is_some_and(|expires| expires < today)
}

/// Whether an allowlist rule's `symbol` names `candidate`: the whole name, or
/// its trailing segments (`bar` and `Foo::bar` both name `mod::Foo::bar`).
fn rule_symbol_matches(candidate: &str, rule_symbol: &str) -> bool {
    candidate == rule_symbol
        || candidate
            .strip_suffix(rule_symbol)
            .is_some_and(|head| head.ends_with("::") || head.ends_with('.'))
}

fn signature_text(signature: u64) -> String {
    format!("#{signature:016x}")
}

/// The directives and rules of one query, and what they matched.
///
/// Every `check_*` returns whether the finding is hidden and records the
/// match. An expired suppression never hides anything.
#[derive(Debug)]
pub struct SuppressionMatcher {
    inline: Vec<InlineSuppression>,
    inline_by_file: HashMap<String, Vec<usize>>,
    inline_matched: Vec<bool>,
    inline_expired: Vec<bool>,
    rules: Vec<AllowlistRule>,
    rules_matched: Vec<bool>,
    rules_expired: Vec<bool>,
    allowlist_path: Option<String>,
    suppressed_by_kind: BTreeMap<SuppressionKind, usize>,
    suppressed: Vec<SuppressedItem>,
}

impl SuppressionMatcher {
    pub fn new(inline: Vec<InlineSuppression>, allowlist: AllowlistConfig) -> Self {
        Self::new_as_of(inline, allowlist, &today_iso_date())
    }

    /// [`Self::new`] with the date expiry is judged against.
    pub fn new_as_of(
        inline: Vec<InlineSuppression>,
        allowlist: AllowlistConfig,
        today: &str,
    ) -> Self {
        let mut inline_by_file: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, suppression) in inline.iter().enumerate() {
            inline_by_file
                .entry(suppression.file_path.clone())
                .or_default()
                .push(index);
        }
        Self {
            inline_matched: vec![false; inline.len()],
            inline_expired: inline
                .iter()
                .map(|s| is_expired(s.expires.as_deref(), today))
                .collect(),
            inline_by_file,
            inline,
            rules_matched: vec![false; allowlist.rules.len()],
            rules_expired: allowlist
                .rules
                .iter()
                .map(|r| is_expired(r.expires.as_deref(), today))
                .collect(),
            rules: allowlist.rules,
            allowlist_path: allowlist.source_path,
            suppressed_by_kind: BTreeMap::new(),
            suppressed: Vec::new(),
        }
    }

    /// Findings hidden so far, of every kind.
    pub fn suppressed_count(&self) -> usize {
        self.suppressed_by_kind.values().sum()
    }

    /// Findings of `kind` hidden so far.
    pub fn suppressed_of(&self, kind: SuppressionKind) -> usize {
        self.suppressed_by_kind.get(&kind).copied().unwrap_or(0)
    }

    fn record(&mut self, item: SuppressedItem) {
        *self.suppressed_by_kind.entry(item.kind).or_default() += 1;
        if self.suppressed.len() < SUPPRESSION_DETAIL_CAP {
            self.suppressed.push(item);
        }
    }

    /// Every live inline directive of `kind` in `file_path` that `hits`, in
    /// source order.
    fn inline_hits(
        &self,
        kind: SuppressionKind,
        file_path: &str,
        hits: impl Fn(&InlineSuppression) -> bool,
    ) -> Vec<usize> {
        self.inline_by_file
            .get(file_path)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&index| {
                !self.inline_expired[index]
                    && self.inline[index].kind == kind
                    && hits(&self.inline[index])
            })
            .collect()
    }

    /// Every live allowlist rule of `kind` that `hits`, in file order.
    fn rule_hits(
        &self,
        kind: SuppressionKind,
        hits: impl Fn(&AllowlistRule) -> bool,
    ) -> Vec<usize> {
        (0..self.rules.len())
            .filter(|&index| {
                !self.rules_expired[index]
                    && self.rules[index].kind == kind
                    && hits(&self.rules[index])
            })
            .collect()
    }

    /// Record the hits, if either source produced one, as hiding the finding
    /// `describe` builds.
    ///
    /// Every directive and every rule that hit is marked as matched: each of
    /// them waives this finding, and an audit that called all but the first
    /// `unmatched` would have its reader delete a waiver the finding still
    /// rests on once the first one lapses or is removed. The finding is
    /// reported once, under the first inline directive, or else the first rule.
    fn settle(
        &mut self,
        inline: &[usize],
        rules: &[usize],
        describe: impl FnOnce(String, SuppressionSource, String) -> SuppressedItem,
    ) -> bool {
        for &index in inline {
            self.inline_matched[index] = true;
        }
        for &index in rules {
            self.rules_matched[index] = true;
        }
        let (reason, source, location) = if let Some(&index) = inline.first() {
            let hit = &self.inline[index];
            (
                bounded_reason(&hit.reason),
                SuppressionSource::Inline,
                format!("{}:{}", hit.file_path, hit.line),
            )
        } else if let Some(&index) = rules.first() {
            let hit = &self.rules[index];
            (
                bounded_reason(&hit.reason),
                SuppressionSource::Allowlist,
                hit.source_location.clone(),
            )
        } else {
            return false;
        };
        self.record(describe(reason, source, location));
        true
    }

    /// A dead-symbol row.
    ///
    /// An inline directive names one declaration, and matches the row of that
    /// declaration alone: the row's name is compared with the name
    /// [`devmap_analyze::dead_row_identity`] gives the directive's target, not
    /// with a short name two methods in one file can share.
    pub fn check_dead(&mut self, row: &DeadSymbolReport) -> bool {
        let inline = self.inline_hits(SuppressionKind::Dead, &row.file_path, |sup| {
            sup.target_symbol.as_deref().is_none_or(|target| {
                devmap_analyze::dead_row_identity(
                    target,
                    sup.symbol_name.as_deref().unwrap_or_default(),
                    &sup.file_path,
                ) == row.symbol_name
            })
        });
        let rules = self.rule_hits(SuppressionKind::Dead, |rule| {
            rule.path
                .as_deref()
                .is_none_or(|path| devmap_analyze::path_is_under(&row.file_path, path))
                && rule
                    .symbol
                    .as_deref()
                    .is_none_or(|symbol| rule_symbol_matches(&row.symbol_name, symbol))
        });
        self.settle(&inline, &rules, |reason, source, location| SuppressedItem {
            kind: SuppressionKind::Dead,
            file_path: row.file_path.clone(),
            symbol_name: Some(row.symbol_name.clone()),
            signature: None,
            reason,
            source,
            source_location: Some(location),
        })
    }

    /// An unwired-file candidate.
    pub fn check_unwired(&mut self, file_path: &str) -> bool {
        let inline = self.inline_hits(SuppressionKind::Unwired, file_path, |_| true);
        let rules = self.rule_hits(SuppressionKind::Unwired, |rule| {
            rule.path
                .as_deref()
                .is_some_and(|path| devmap_analyze::path_is_under(file_path, path))
        });
        self.settle(&inline, &rules, |reason, source, location| SuppressedItem {
            kind: SuppressionKind::Unwired,
            file_path: file_path.to_string(),
            symbol_name: None,
            signature: None,
            reason,
            source,
            source_location: Some(location),
        })
    }

    /// A clone group. Hidden when a directive sits on any one member, or a
    /// rule names its signature or one of its members: saying one copy is
    /// intentional says the duplication is.
    pub fn check_clone(&mut self, group: &CloneGroup) -> bool {
        // Every member's directive, not the first one found: each copy that
        // says "intentional" is a waiver this group rests on.
        let mut shown = None;
        let mut inline = Vec::new();
        for member in &group.members {
            let hits = self.inline_hits(SuppressionKind::Clone, &member.file_path, |sup| {
                sup.target_symbol
                    .as_deref()
                    .is_none_or(|target| target == member.qualified_name)
            });
            if !hits.is_empty() && shown.is_none() {
                shown = Some(member);
            }
            inline.extend(hits);
        }
        let rules = self.rule_hits(SuppressionKind::Clone, |rule| {
            rule.signature.is_none_or(|sig| sig == group.signature)
                && ((rule.path.is_none() && rule.symbol.is_none())
                    || group.members.iter().any(|member| {
                        rule.path.as_deref().is_none_or(|path| {
                            devmap_analyze::path_is_under(&member.file_path, path)
                        }) && rule.symbol.as_deref().is_none_or(|symbol| {
                            member.symbol_name == symbol
                                || rule_symbol_matches(&member.qualified_name, symbol)
                        })
                    }))
        });
        let shown = shown.or(group.members.first());
        let file_path = shown.map(|m| m.file_path.clone()).unwrap_or_default();
        let symbol_name = shown.map(|m| m.symbol_name.clone());
        let signature = signature_text(group.signature);
        self.settle(&inline, &rules, |reason, source, location| SuppressedItem {
            kind: SuppressionKind::Clone,
            file_path,
            symbol_name,
            signature: Some(signature),
            reason,
            source,
            source_location: Some(location),
        })
    }

    /// An oversized symbol.
    pub fn check_oversized_symbol(&mut self, symbol: &OversizedSymbol) -> bool {
        let inline = self.inline_hits(SuppressionKind::Bloat, &symbol.file_path, |sup| {
            sup.target_symbol
                .as_deref()
                .is_none_or(|target| target == symbol.qualified_name)
        });
        let rules = self.rule_hits(SuppressionKind::Bloat, |rule| {
            rule.path
                .as_deref()
                .is_none_or(|path| devmap_analyze::path_is_under(&symbol.file_path, path))
                && rule.symbol.as_deref().is_none_or(|wanted| {
                    symbol.symbol_name == wanted
                        || rule_symbol_matches(&symbol.qualified_name, wanted)
                })
        });
        self.settle(&inline, &rules, |reason, source, location| SuppressedItem {
            kind: SuppressionKind::Bloat,
            file_path: symbol.file_path.clone(),
            symbol_name: Some(symbol.symbol_name.clone()),
            signature: None,
            reason,
            source,
            source_location: Some(location),
        })
    }

    /// A god file. Only a file-scoped directive or a rule with no `symbol`
    /// speaks for a whole file.
    pub fn check_god_file(&mut self, file: &GodFile) -> bool {
        let inline = self.inline_hits(SuppressionKind::Bloat, &file.file_path, |sup| {
            sup.target_symbol.is_none()
        });
        let rules = self.rule_hits(SuppressionKind::Bloat, |rule| {
            rule.symbol.is_none()
                && rule
                    .path
                    .as_deref()
                    .is_some_and(|path| devmap_analyze::path_is_under(&file.file_path, path))
        });
        self.settle(&inline, &rules, |reason, source, location| SuppressedItem {
            kind: SuppressionKind::Bloat,
            file_path: file.file_path.clone(),
            symbol_name: None,
            signature: None,
            reason,
            source,
            source_location: Some(location),
        })
    }

    /// The expired directives and rules of `audited_kinds`, and the unmatched
    /// ones when `report_unmatched`.
    ///
    /// `report_unmatched` is the caller's statement that every finding these
    /// suppressions could match went through a `check_*`. Where the query was
    /// narrowed or capped it is false, because "matched nothing here" is then
    /// not "matches nothing", and an operator who deleted the rule on that
    /// word would bring the finding back.
    pub fn stale_suppressions(
        &self,
        audited_kinds: &[SuppressionKind],
        report_unmatched: bool,
    ) -> Vec<StaleSuppression> {
        let verdict = |expired: bool, matched: bool| {
            if expired {
                Some(StaleReason::Expired)
            } else if report_unmatched && !matched {
                Some(StaleReason::Unmatched)
            } else {
                None
            }
        };
        let mut stale = Vec::new();
        for (index, sup) in self.inline.iter().enumerate() {
            if !audited_kinds.contains(&sup.kind) {
                continue;
            }
            if let Some(stale_reason) =
                verdict(self.inline_expired[index], self.inline_matched[index])
            {
                stale.push(StaleSuppression {
                    kind: sup.kind,
                    source: SuppressionSource::Inline,
                    stale_reason,
                    file_path: Some(sup.file_path.clone()),
                    symbol: sup.symbol_name.clone(),
                    signature: None,
                    reason: bounded_reason(&sup.reason),
                    expires: sup.expires.clone(),
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
            }
        }
        for (index, rule) in self.rules.iter().enumerate() {
            if !audited_kinds.contains(&rule.kind) {
                continue;
            }
            if let Some(stale_reason) =
                verdict(self.rules_expired[index], self.rules_matched[index])
            {
                stale.push(StaleSuppression {
                    kind: rule.kind,
                    source: SuppressionSource::Allowlist,
                    stale_reason,
                    file_path: rule.path.clone(),
                    symbol: rule.symbol.clone(),
                    signature: rule.signature.map(signature_text),
                    reason: bounded_reason(&rule.reason),
                    expires: rule.expires.clone(),
                    source_location: Some(rule.source_location.clone()),
                });
            }
        }
        stale.sort_by(|a, b| {
            (
                a.source,
                a.kind,
                a.stale_reason,
                &a.file_path,
                &a.source_location,
            )
                .cmp(&(
                    b.source,
                    b.kind,
                    b.stale_reason,
                    &b.file_path,
                    &b.source_location,
                ))
        });
        stale
    }

    /// What this matcher did, as the answer reports it.
    ///
    /// `unmatched_not_evaluated` is the reason the query cannot vouch for an
    /// `unmatched` verdict, or `None` when it examined every finding of
    /// `audited_kinds`.
    pub fn summary(
        &self,
        options: &SuppressionOptions<'_>,
        audited_kinds: &[SuppressionKind],
        unmatched_not_evaluated: Option<String>,
        incomplete: Option<String>,
    ) -> SuppressionSummary {
        let mut summary = SuppressionSummary {
            suppressed_count: self.suppressed_count(),
            suppressed_by_kind: self.suppressed_by_kind.clone(),
            incomplete,
            allowlist_path: self.allowlist_path.clone(),
            ..SuppressionSummary::default()
        };
        if options.include_suppressed {
            summary.suppressed_items_hidden = self.suppressed_count() - self.suppressed.len();
            summary.suppressed_items = Some(self.suppressed.clone());
        }
        if options.audit_suppressions {
            let mut stale =
                self.stale_suppressions(audited_kinds, unmatched_not_evaluated.is_none());
            summary.stale_suppressions_hidden = stale.len().saturating_sub(SUPPRESSION_DETAIL_CAP);
            stale.truncate(SUPPRESSION_DETAIL_CAP);
            summary.stale_suppressions = Some(stale);
            summary.unmatched_not_evaluated = unmatched_not_evaluated;
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dead(file_path: &str, symbol_name: &str) -> DeadSymbolReport {
        DeadSymbolReport {
            symbol_name: symbol_name.to_string(),
            file_path: file_path.to_string(),
            confidence: 0.9,
            is_exempt: false,
            exemption_reason: None,
            evidence: None,
            delta_status: None,
            test_reachability: None,
            test_caller_count: None,
        }
    }

    fn inline(
        kind: SuppressionKind,
        file: &str,
        target: Option<&str>,
        expires: Option<&str>,
    ) -> InlineSuppression {
        InlineSuppression {
            kind,
            file_path: file.to_string(),
            target_symbol: target.map(|t| format!("{file}::{t}")),
            symbol_name: target.map(|t| t.rsplit("::").next().unwrap_or(t).to_string()),
            reason: "because".to_string(),
            line: 5,
            expires: expires.map(str::to_string),
        }
    }

    fn allowlist(toml: &str) -> AllowlistConfig {
        AllowlistConfig::from_toml(toml, ".devmap/suppressions.toml").expect("parse")
    }

    #[test]
    fn the_default_options_ask_for_nothing() {
        assert!(!SuppressionOptions::default().is_enabled());
        for enabled in [
            SuppressionOptions {
                apply: true,
                ..Default::default()
            },
            SuppressionOptions {
                suppressions_path: Some("a.toml"),
                ..Default::default()
            },
            SuppressionOptions {
                include_suppressed: true,
                ..Default::default()
            },
            SuppressionOptions {
                audit_suppressions: true,
                ..Default::default()
            },
        ] {
            assert!(enabled.is_enabled(), "{enabled:?}");
        }
    }

    #[test]
    fn an_inline_directive_matches_its_declaration_and_no_namesake() {
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![inline(
                SuppressionKind::Dead,
                "src/a.rs",
                Some("Foo::bar"),
                None,
            )],
            AllowlistConfig::default(),
            "2026-06-01",
        );
        assert!(matcher.check_dead(&dead("src/a.rs", "Foo::bar")));
        assert!(
            !matcher.check_dead(&dead("src/a.rs", "Baz::bar")),
            "a waiver for Foo::bar must not hide Baz::bar"
        );
        assert!(!matcher.check_dead(&dead("src/a.rs", "bar")));
        assert!(
            !matcher.check_dead(&dead("src/b.rs", "Foo::bar")),
            "nor the same name in another file"
        );
        assert_eq!(matcher.suppressed_count(), 1);
    }

    #[test]
    fn a_file_scoped_directive_covers_the_file_and_only_its_kind() {
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![inline(SuppressionKind::Dead, "src/gen.rs", None, None)],
            AllowlistConfig::default(),
            "2026-06-01",
        );
        assert!(matcher.check_dead(&dead("src/gen.rs", "a")));
        assert!(matcher.check_dead(&dead("src/gen.rs", "T::b")));
        assert!(!matcher.check_dead(&dead("src/other.rs", "a")));
        assert!(!matcher.check_unwired("src/gen.rs"));
    }

    #[test]
    fn a_rule_symbol_names_a_whole_name_or_its_trailing_segments() {
        assert!(rule_symbol_matches("bar", "bar"));
        assert!(rule_symbol_matches("Foo::bar", "bar"));
        assert!(rule_symbol_matches("mod::Foo::bar", "Foo::bar"));
        assert!(rule_symbol_matches("Foo.bar", "bar"));
        assert!(!rule_symbol_matches("Foo::rebar", "bar"));
        assert!(!rule_symbol_matches("Foo::bar", "Baz::bar"));
    }

    #[test]
    fn an_expired_suppression_hides_nothing_and_is_listed_as_expired() {
        let rules = allowlist(
            r#"
[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "kept"
reason = "still valid"
expires = "2026-06-01"

[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "lapsed"
reason = "temporary"
expires = "2026-05-31"

[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "gone"
reason = "refactored away"

[[suppressions]]
kind = "bloat"
path = "src/a.rs"
reason = "another query's business"
expires = "2020-01-01"
"#,
        );
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![inline(
                SuppressionKind::Dead,
                "src/a.rs",
                Some("old"),
                Some("2026-01-01"),
            )],
            rules,
            "2026-06-01",
        );
        assert!(
            matcher.check_dead(&dead("src/a.rs", "kept")),
            "a suppression holds through its expiry date"
        );
        assert!(!matcher.check_dead(&dead("src/a.rs", "lapsed")));
        assert!(!matcher.check_dead(&dead("src/a.rs", "old")));
        assert_eq!(matcher.suppressed_count(), 1);

        let stale = matcher.stale_suppressions(&[SuppressionKind::Dead], true);
        let listed: Vec<_> = stale
            .iter()
            .map(|s| (s.source, s.stale_reason, s.symbol.as_deref()))
            .collect();
        assert_eq!(
            listed,
            [
                (SuppressionSource::Inline, StaleReason::Expired, Some("old")),
                (
                    SuppressionSource::Allowlist,
                    StaleReason::Unmatched,
                    Some("gone")
                ),
                (
                    SuppressionSource::Allowlist,
                    StaleReason::Expired,
                    Some("lapsed")
                ),
            ],
            "the bloat rule belongs to the bloat query's audit: {stale:?}"
        );
    }

    /// Must-fix (d), at the matcher: a scan that did not cover every finding
    /// cannot call a rule unmatched.
    #[test]
    fn an_audit_that_cannot_vouch_for_unmatched_lists_expired_only() {
        let rules = allowlist(
            r#"
[[suppressions]]
kind = "dead"
path = "src/elsewhere.rs"
symbol = "outside_the_scan"
reason = "matches a finding this scan never looked at"

[[suppressions]]
kind = "dead"
path = "src/a.rs"
reason = "lapsed"
expires = "2020-01-01"
"#,
        );
        let matcher = SuppressionMatcher::new_as_of(Vec::new(), rules, "2026-06-01");
        let options = SuppressionOptions {
            audit_suppressions: true,
            ..Default::default()
        };
        let summary = matcher.summary(
            &options,
            &[SuppressionKind::Dead],
            Some("the query was narrowed to src/a.rs".to_string()),
            None,
        );
        let stale = summary.stale_suppressions.expect("audit asked for");
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert_eq!(stale[0].stale_reason, StaleReason::Expired);
        assert_eq!(
            summary.unmatched_not_evaluated.as_deref(),
            Some("the query was narrowed to src/a.rs")
        );

        let full = matcher.summary(&options, &[SuppressionKind::Dead], None, None);
        let reasons: Vec<_> = full
            .stale_suppressions
            .expect("audit asked for")
            .iter()
            .map(|s| s.stale_reason)
            .collect();
        assert_eq!(reasons, [StaleReason::Unmatched, StaleReason::Expired]);
        assert_eq!(full.unmatched_not_evaluated, None);
    }

    fn clone_member(file_path: &str, name: &str) -> devmap_analyze::CloneMember {
        devmap_analyze::CloneMember {
            repo: None,
            file_path: file_path.to_string(),
            symbol_name: name.to_string(),
            qualified_name: format!("{file_path}::{name}"),
            span_start: 0,
            span_end: 10,
            nodes: 64,
            is_block: false,
            block_kind: None,
        }
    }

    fn unmatched(matcher: &SuppressionMatcher, kinds: &[SuppressionKind]) -> Vec<String> {
        matcher
            .stale_suppressions(kinds, true)
            .into_iter()
            .filter(|stale| stale.stale_reason == StaleReason::Unmatched)
            .map(|stale| stale.source_location.unwrap_or_default())
            .collect()
    }

    /// Every waiver that hits a finding is matched by it, not the first one
    /// alone. The audit used to call the rest `unmatched`, and a reader who
    /// deleted one on that word brought the finding back the day the first
    /// waiver lapsed.
    #[test]
    fn every_waiver_that_hits_a_finding_is_matched_not_only_the_first() {
        let rules = allowlist(
            r#"
[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "kept"
reason = "permanent: called through the plugin table"

[[suppressions]]
kind = "dead"
path = "src"
reason = "the whole tree, also permanent"

[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "nobody"
reason = "matches nothing at all"
"#,
        );
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![
                // Expires soon; the permanent rules above outlive it.
                inline(
                    SuppressionKind::Dead,
                    "src/a.rs",
                    Some("kept"),
                    Some("2026-12-31"),
                ),
                // File scope overlapping the symbol scope above.
                inline(SuppressionKind::Dead, "src/a.rs", None, None),
            ],
            rules,
            "2026-06-01",
        );
        assert!(matcher.check_dead(&dead("src/a.rs", "kept")));
        assert_eq!(matcher.suppressed_count(), 1, "one finding, hidden once");
        assert_eq!(matcher.suppressed.len(), 1);
        assert_eq!(
            matcher.suppressed[0].source,
            SuppressionSource::Inline,
            "the finding is reported under the first inline directive"
        );
        assert_eq!(
            unmatched(&matcher, &[SuppressionKind::Dead]),
            [".devmap/suppressions.toml#3"],
            "only the rule that hit nothing"
        );
    }

    #[test]
    fn a_directive_on_each_clone_member_is_matched_by_the_group() {
        let rules = allowlist(
            r#"
[[suppressions]]
kind = "clone"
signature = "0xabc"
reason = "tracked by signature as well"

[[suppressions]]
kind = "clone"
path = "src/other.rs"
reason = "no member lives here"
"#,
        );
        let second = InlineSuppression {
            line: 40,
            ..inline(SuppressionKind::Clone, "src/b.rs", Some("copy_b"), None)
        };
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![
                inline(SuppressionKind::Clone, "src/a.rs", Some("copy_a"), None),
                second,
            ],
            rules,
            "2026-06-01",
        );
        let group = CloneGroup {
            kind: devmap_analyze::CloneKind::Exact,
            signature: 0xabc,
            min_nodes: 64,
            repo_count: 0,
            members: vec![
                clone_member("src/a.rs", "copy_a"),
                clone_member("src/b.rs", "copy_b"),
            ],
            members_omitted: 0,
            similarity: Some(1.0),
            confidence: 1.0,
            is_block: false,
            delta_status: None,
        };
        assert!(matcher.check_clone(&group));
        assert_eq!(matcher.suppressed_count(), 1);
        assert_eq!(
            matcher.suppressed[0].source_location.as_deref(),
            Some("src/a.rs:5"),
            "reported under the first member's directive"
        );
        assert_eq!(
            unmatched(&matcher, &[SuppressionKind::Clone]),
            [".devmap/suppressions.toml#2"],
            "the second copy's directive and the signature rule both hit"
        );
    }

    #[test]
    fn a_long_reason_is_bounded_where_an_answer_repeats_it() {
        let long = "é".repeat(SUPPRESSION_REASON_CAP * 40);
        let lapsed = InlineSuppression {
            reason: long.clone(),
            ..inline(
                SuppressionKind::Dead,
                "src/a.rs",
                Some("old"),
                Some("2020-01-01"),
            )
        };
        let live = InlineSuppression {
            reason: long.clone(),
            ..inline(SuppressionKind::Dead, "src/a.rs", Some("kept"), None)
        };
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![lapsed, live],
            AllowlistConfig::default(),
            "2026-06-01",
        );
        assert!(matcher.check_dead(&dead("src/a.rs", "kept")));
        let listed = &matcher.suppressed[0].reason;
        assert_eq!(listed.chars().count(), SUPPRESSION_REASON_CAP + 1);
        assert!(listed.ends_with('\u{2026}'), "{listed}");
        let stale = matcher.stale_suppressions(&[SuppressionKind::Dead], true);
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert_eq!(stale[0].reason.chars().count(), SUPPRESSION_REASON_CAP + 1);
        assert_eq!(bounded_reason("short and whole"), "short and whole");
        assert_eq!(
            bounded_reason(&"x".repeat(SUPPRESSION_REASON_CAP)).len(),
            SUPPRESSION_REASON_CAP
        );
    }

    #[test]
    fn the_listed_details_are_capped_and_the_count_is_not() {
        let mut matcher = SuppressionMatcher::new_as_of(
            vec![inline(SuppressionKind::Dead, "src/gen.rs", None, None)],
            AllowlistConfig::default(),
            "2026-06-01",
        );
        let total = SUPPRESSION_DETAIL_CAP + 7;
        for index in 0..total {
            assert!(matcher.check_dead(&dead("src/gen.rs", &format!("f{index}"))));
        }
        let summary = matcher.summary(
            &SuppressionOptions {
                include_suppressed: true,
                ..Default::default()
            },
            &[SuppressionKind::Dead],
            None,
            None,
        );
        assert_eq!(summary.suppressed_count, total);
        assert_eq!(
            summary.suppressed_items.map(|items| items.len()),
            Some(SUPPRESSION_DETAIL_CAP)
        );
        assert_eq!(summary.suppressed_items_hidden, 7);

        let quiet = matcher.summary(
            &SuppressionOptions {
                apply: true,
                ..Default::default()
            },
            &[SuppressionKind::Dead],
            None,
            None,
        );
        assert_eq!(quiet.suppressed_count, total);
        assert_eq!(quiet.suppressed_items, None);
        assert_eq!(quiet.stale_suppressions, None);
    }

    #[test]
    fn days_since_the_epoch_convert_to_civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(59), (1970, 3, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_810), (2026, 12, 23));
        assert!(devmap_extract::wiring::is_valid_iso_date(&today_iso_date()));
    }

    fn temp_repo(tag: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "devmap-suppressions-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        dir
    }

    const ONE_RULE: &str =
        "[[suppressions]]\nkind = \"dead\"\npath = \"src/a.rs\"\nreason = \"listed\"\n";

    #[test]
    fn the_allowlist_is_discovered_primary_first_then_legacy() {
        let base = temp_repo("discover");
        let repo = base.join("repo");
        let root = repo.to_str().unwrap();
        assert_eq!(
            load_allowlist(Some(root), None).unwrap(),
            AllowlistConfig::default(),
            "no file is an empty allowlist"
        );
        assert_eq!(
            load_allowlist(None, None).unwrap(),
            AllowlistConfig::default()
        );

        std::fs::create_dir_all(repo.join(".devcouncil")).unwrap();
        std::fs::write(repo.join(LEGACY_SUPPRESSIONS_CONFIG), ONE_RULE).unwrap();
        let legacy = load_allowlist(Some(root), None).unwrap();
        assert_eq!(
            legacy.source_path.as_deref(),
            Some(LEGACY_SUPPRESSIONS_CONFIG)
        );
        assert_eq!(legacy.rules.len(), 1);

        std::fs::create_dir_all(repo.join(".devmap")).unwrap();
        std::fs::write(repo.join(DEFAULT_SUPPRESSIONS_CONFIG), "").unwrap();
        let primary = load_allowlist(Some(root), None).unwrap();
        assert_eq!(
            primary.source_path.as_deref(),
            Some(DEFAULT_SUPPRESSIONS_CONFIG)
        );
        assert!(primary.rules.is_empty());

        std::fs::create_dir_all(repo.join("custom")).unwrap();
        std::fs::write(repo.join("custom/allow.toml"), ONE_RULE).unwrap();
        let explicit = load_allowlist(Some(root), Some("custom/allow.toml")).unwrap();
        assert_eq!(explicit.source_path.as_deref(), Some("custom/allow.toml"));
        let absolute = repo.join("custom/allow.toml");
        let explicit = load_allowlist(Some(root), absolute.to_str()).unwrap();
        assert_eq!(explicit.source_path.as_deref(), Some("custom/allow.toml"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_allowlist_that_is_there_and_unusable_is_an_error_not_an_empty_one() {
        let base = temp_repo("unusable");
        let repo = base.join("repo");
        let root = repo.to_str().unwrap();
        std::fs::create_dir_all(repo.join(".devmap")).unwrap();
        std::fs::write(repo.join(DEFAULT_SUPPRESSIONS_CONFIG), "[[suppressions]]\n").unwrap();
        let error = load_allowlist(Some(root), None).unwrap_err();
        assert!(error.is::<InvalidParameter>(), "{error:?}");
        assert!(
            error.to_string().contains(DEFAULT_SUPPRESSIONS_CONFIG),
            "{error}"
        );

        for (path, expected) in [
            ("missing.toml", "could not be read"),
            ("../escape.toml", "'..'"),
            ("   ", "must not be empty"),
            ("/etc/hostname", "outside the indexed repository"),
        ] {
            let error = load_allowlist(Some(root), Some(path)).unwrap_err();
            assert!(error.is::<InvalidParameter>(), "{path}: {error:?}");
            assert!(error.to_string().contains(expected), "{path}: {error}");
        }
        let error = load_allowlist(None, Some("a.toml")).unwrap_err();
        assert!(error.to_string().contains("no repository root"), "{error}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The discovered file is read under the same containment as an explicit
    /// one: a checkout cannot point the default path at a file outside itself.
    #[cfg(unix)]
    #[test]
    fn a_discovered_allowlist_that_links_outside_the_repository_is_refused() {
        let base = temp_repo("escape");
        let repo = base.join("repo");
        let outside = base.join("outside.toml");
        std::fs::write(&outside, ONE_RULE).unwrap();
        std::fs::create_dir_all(repo.join(".devmap")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join(DEFAULT_SUPPRESSIONS_CONFIG)).unwrap();
        let error = load_allowlist(repo.to_str(), None).unwrap_err();
        assert!(error.is::<InvalidParameter>(), "{error:?}");
        assert!(error.to_string().contains("outside"), "{error}");

        std::fs::create_dir_all(repo.join("custom")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("custom/link.toml")).unwrap();
        let error = load_allowlist(repo.to_str(), Some("custom/link.toml")).unwrap_err();
        assert!(error.to_string().contains("outside"), "{error}");
        let _ = std::fs::remove_dir_all(&base);
    }
}

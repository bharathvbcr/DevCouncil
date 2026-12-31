//! The verdict on one pending action.

use crate::fold::{fold, words};
use crate::risk::validate_unit;
use crate::terms::{Label, CANONICAL};

/// What the run may do with the action. There is no default, and no value of
/// the wire byte that a blank or damaged answer could be read as an allow by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Go ahead without a person.
    Allow,
    /// Refuse this action and let the run go on.
    FloorUnasked,
    /// Stop and ask a person.
    Confirm,
}

/// The action is in a protected category.
pub const FLOOR_PROTECTED: &str = "FLOOR_PROTECTED";
/// Nobody asked for the action.
pub const FLOOR_UNASKED: &str = "FLOOR_UNASKED";
/// The risk score reached the threshold.
pub const RISK_THRESHOLD: &str = "RISK_THRESHOLD";
/// The strict profile sends every gate to a person.
pub const STRICT_POLICY: &str = "STRICT_POLICY";
/// The run stopped for something only a person can settle, such as an action
/// whose outcome is unknown.
pub const HUMAN_REQUIRED: &str = "HUMAN_REQUIRED";
/// The question does not say enough to be sure what the action does.
pub const UNCLASSIFIED: &str = "UNCLASSIFIED";

/// Most policy categories in one request.
pub const MAX_CATEGORIES: usize = 64;

/// Step kinds an unattended run has. Any other kind is unclassified.
const KINDS: [&str; 10] = [
    "press",
    "click",
    "set_value",
    "type_text",
    "scroll",
    "extract",
    "assert",
    "branch",
    "wait",
    "conclude",
];

/// Labels that agree to something they do not name.
const BARE_ASSENT: [&str; 28] = [
    "ok",
    "okay",
    "yes",
    "y",
    "confirm",
    "proceed",
    "continue",
    "accept",
    "agree",
    "i",
    "approve",
    "authorize",
    "authorise",
    "allow",
    "grant",
    "done",
    "finish",
    "complete",
    "apply",
    "go",
    "ahead",
    "next",
    "now",
    "and",
    "to",
    "the",
    "please",
    "execute",
];

/// One question. Text comes from the application and is not trusted.
#[derive(Debug, Clone, Default)]
pub struct Request<'a> {
    /// `strict` or `floor`.
    pub gate_profile: &'a str,
    /// The step kind, such as `press`.
    pub action_kind: &'a str,
    /// `read` or `change`.
    pub effect: &'a str,
    /// The control's label.
    pub target_name: &'a str,
    /// The control's role.
    pub target_role: &'a str,
    /// Why the run stopped here.
    pub reason: &'a str,
    /// In `[0, 1]`.
    pub risk_score: f64,
    /// In `[0, 1]`; a score at or above it needs a person.
    pub risk_threshold: f64,
    /// Categories a policy adds to the five that are always protected.
    pub floor_categories: Vec<&'a str>,
    /// The action was not part of what the run was asked to do.
    pub unasked: bool,
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// See [`Decision`].
    pub decision: Decision,
    /// Empty only for an allow.
    pub code: &'static str,
    /// The protected category, for [`FLOOR_PROTECTED`].
    pub category: String,
    /// One sentence for a person. Never quotes the request's labels.
    pub reason: String,
}

impl Verdict {
    fn new(decision: Decision, code: &'static str, reason: &str) -> Self {
        Self {
            decision,
            code,
            category: String::new(),
            reason: reason.to_string(),
        }
    }

    fn protected(category: String) -> Self {
        Self {
            decision: Decision::Confirm,
            code: FLOOR_PROTECTED,
            reason: format!("floor-protected category {category} requires human confirmation"),
            category,
        }
    }
}

/// Answers `request`, or says why it cannot be answered.
///
/// An error is not an answer: the caller asks a person. `check` runs between
/// the parts of the work, so a cancelled call stops.
///
/// The order is protected category, strict profile, risk, human required,
/// unasked, unclassified. Every rule can only take an allow away.
pub fn evaluate(
    request: &Request<'_>,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<Verdict, String> {
    let strict = match request.gate_profile {
        "strict" => true,
        "floor" => false,
        _ => return Err("gate profile is not strict or floor".to_string()),
    };
    validate_unit(request.risk_score, "risk score")?;
    validate_unit(request.risk_threshold, "risk threshold")?;
    if request.floor_categories.len() > MAX_CATEGORIES {
        return Err(format!("more than {MAX_CATEGORIES} floor categories"));
    }
    let custom = request
        .floor_categories
        .iter()
        .map(|raw| Custom::new(raw))
        .collect::<Result<Vec<_>, _>>()?;

    let fields = [
        request.target_name,
        request.target_role,
        request.action_kind,
        request.reason,
    ];
    let mut unreadable = false;
    let mut labels = Vec::with_capacity(fields.len());
    for field in fields {
        check()?;
        let folded = fold(field);
        unreadable |= folded.unreadable;
        labels.push(Label::new(&folded.text));
    }
    // By category first: a label that names two reports the graver one.
    let mut found: Option<&'static str> = None;
    for label in &labels {
        check()?;
        if let Some(name) = label.canonical() {
            let rank = |n: &str| CANONICAL.iter().position(|c| c.name == n);
            if found.is_none_or(|f| rank(name) < rank(f)) {
                found = Some(name);
            }
        }
    }
    if let Some(name) = found {
        return Ok(Verdict::protected(name.to_string()));
    }
    for category in &custom {
        check()?;
        if labels.iter().any(|l| category.matches(l)) {
            return Ok(Verdict::protected(category.name.clone()));
        }
    }

    if strict {
        return Ok(Verdict::new(
            Decision::Confirm,
            STRICT_POLICY,
            "the strict gate profile requires human confirmation",
        ));
    }
    // Written so that a score which does not compare below the threshold gates.
    let below = request.risk_score < request.risk_threshold;
    if !below {
        return Ok(Verdict::new(
            Decision::Confirm,
            RISK_THRESHOLD,
            "the risk score reached the threshold",
        ));
    }
    let why = fold(request.reason).text.to_ascii_lowercase();
    let why = words(&why).parts.concat();
    if [
        "reconcil",
        "unresolved",
        "takeover",
        "requireshuman",
        "needshuman",
        "humandenied",
    ]
    .iter()
    .any(|s| why.contains(s))
    {
        return Ok(Verdict::new(
            Decision::Confirm,
            HUMAN_REQUIRED,
            "the run stopped for something only a person can settle",
        ));
    }
    if request.unasked || why.contains("unasked") {
        return Ok(Verdict::new(
            Decision::FloorUnasked,
            FLOOR_UNASKED,
            "an action nobody asked for is refused under the floor profile",
        ));
    }
    if let Some(reason) = unclassified(request, unreadable) {
        return Ok(Verdict::new(Decision::Confirm, UNCLASSIFIED, reason));
    }
    Ok(Verdict::new(
        Decision::Allow,
        "",
        "allowed under the floor safety policy",
    ))
}

/// Why the request does not show what the action does, if it does not.
fn unclassified(request: &Request<'_>, unreadable: bool) -> Option<&'static str> {
    if unreadable {
        return Some("the action has text that cannot be checked against the floor");
    }
    if !KINDS.contains(&request.action_kind) {
        return Some("the kind of action is not one the floor knows");
    }
    if !matches!(request.effect, "read" | "change") {
        return Some("the action does not say whether it changes anything");
    }
    let name = words(&fold(request.target_name).text).parts;
    if !name
        .iter()
        .any(|w| w.contains(|c: char| c.is_ascii_alphabetic()))
    {
        return Some("the control has no name to check");
    }
    if is_identifier(request.target_name) {
        return Some("the control is known only by an identifier, not by a name");
    }
    if request.effect == "change" && name.iter().all(|w| BARE_ASSENT.contains(&w.as_str())) {
        return Some("the control agrees to something it does not name");
    }
    None
}

/// `run-7:press-new:dispatch:1`. A host puts the pending action's id where an
/// unnamed control's label would go, and an id says nothing of what it does.
fn is_identifier(name: &str) -> bool {
    let name = name.trim();
    !name.contains(char::is_whitespace)
        && name
            .split_once(':')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
}

/// A category a policy added.
struct Custom {
    name: String,
    /// The words with nothing between them.
    whole: String,
    /// `whole` without an ending that changes when the word is inflected.
    stem: Option<String>,
}

impl Custom {
    fn new(raw: &str) -> Result<Self, String> {
        let folded = fold(raw);
        let whole = words(&folded.text).parts.concat();
        // A category that cannot be looked for would be one that is silently
        // not enforced.
        if folded.unreadable || !whole.contains(|c: char| c.is_ascii_alphabetic()) {
            return Err("a floor category is blank or cannot be matched".to_string());
        }
        let stem = match whole.len() {
            0..=3 => None,
            4..=5 => Some(whole.clone()),
            _ => Some(
                whole
                    .strip_suffix(['e', 's', 'y'])
                    .unwrap_or(&whole)
                    .to_string(),
            ),
        };
        Ok(Self {
            name: raw.trim().to_lowercase(),
            whole,
            stem,
        })
    }

    fn matches(&self, label: &Label) -> bool {
        label.has_word(&self.whole) || self.stem.as_ref().is_some_and(|s| label.has_stem(s))
    }
}

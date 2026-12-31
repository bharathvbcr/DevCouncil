//! The floor: what an unattended run may never do without a person.
//!
//! [`verdict::evaluate`] answers one pending UI action with allow, confirm or
//! floor_unasked. Five categories always need a person, whatever a policy says:
//! send, delete, purchase, payment and credential. Everything that is wrong
//! with a question is an `Err`, and the caller reads an error as "ask a
//! person": there is no input for which a failure becomes an allow.
//!
//! The matcher reads names that somebody else wrote (the labels of a UI). It
//! resists case, spacing, look-alike letters, invisible characters, digits for
//! letters and the synonyms in [`terms`]. A list of words is finite, so an action
//! that changes something is allowed only when [`routine`] knows every word of
//! its label, and text that cannot be read (another script, an unnamed control,
//! an action kind it does not know) is not allowed either: both go to a person
//! as [`verdict::UNCLASSIFIED`]. An action that says it only reads is held to
//! [`terms`] alone.
//!
//! Errors and reasons never repeat the text they are about, because a label or
//! a header can hold a secret.

pub mod fold;
pub mod frame;
pub mod redact;
pub mod risk;
pub mod routine;
pub mod terms;
pub mod verdict;

pub use frame::{evaluate_frame, redact_auth_frame, validate_risk_frame};
pub use redact::redact_authorization;
pub use risk::validate_unit;
pub use verdict::{evaluate, Decision, Request, Verdict};

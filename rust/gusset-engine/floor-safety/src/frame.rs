//! The bytes that cross from Go, and back.
//!
//! Integers are little-endian. A text is `u32 length | bytes`. Every frame
//! starts with [`VERSION`] and is consumed exactly: a short frame, a byte left
//! over, a length past its cap, another version or invalid UTF-8 is an error.
//!
//! ```text
//! evaluate      request  version | unasked u8 | risk_score f64 | risk_threshold f64
//!                        | profile | kind | effect | name | role | reason
//!                        | count u32 | category{count}
//!               answer   version | decision u8 | code | category | reason
//! validate risk request  version | value f64          answer  version | 1
//! redact        request  version | value              answer  version | redacted
//! ```

use crate::redact::redact_authorization;
use crate::risk::validate_unit;
use crate::verdict::{evaluate, Decision, Request, MAX_CATEGORIES};

/// The only version of these frames.
pub const VERSION: u8 = 1;
/// Longest label, reason, kind, role or profile, in bytes.
pub const MAX_FIELD: usize = 4096;
/// Longest policy category, in bytes.
pub const MAX_CATEGORY: usize = 256;
/// Longest header value, in bytes.
pub const MAX_HEADER: usize = 64 << 10;

/// Decision bytes. Zero is none of them, so a blank answer is not a decision.
pub const CONFIRM: u8 = 1;
/// See [`CONFIRM`].
pub const UNASKED: u8 = 2;
/// See [`CONFIRM`].
pub const ALLOW: u8 = 3;
/// The one answer to a valid risk value.
pub const VALID: u8 = 1;

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(input: &'a [u8]) -> Result<Self, String> {
        let mut r = Self { rest: input };
        match r.byte("version")? {
            VERSION => Ok(r),
            _ => Err("unsupported frame version".to_string()),
        }
    }

    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], String> {
        let (head, rest) = self
            .rest
            .split_at_checked(n)
            .ok_or_else(|| format!("truncated {what}"))?;
        self.rest = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self, what: &str) -> Result<[u8; N], String> {
        self.take(N, what)?
            .try_into()
            .map_err(|_| format!("truncated {what}"))
    }

    fn byte(&mut self, what: &str) -> Result<u8, String> {
        self.array::<1>(what).map(|[b]| b)
    }

    fn count(&mut self, what: &str, max: usize) -> Result<usize, String> {
        let n = u32::from_le_bytes(self.array(what)?);
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= max)
            .ok_or_else(|| format!("{what} exceeds {max}"))
    }

    fn number(&mut self, what: &str) -> Result<f64, String> {
        Ok(f64::from_le_bytes(self.array(what)?))
    }

    fn text(&mut self, what: &str, max: usize) -> Result<&'a str, String> {
        let n = self.count(what, max)?;
        std::str::from_utf8(self.take(n, what)?).map_err(|_| format!("{what} is not valid UTF-8"))
    }

    fn end(self) -> Result<(), String> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err("frame length does not equal its headers".to_string())
        }
    }
}

fn put(out: &mut Vec<u8>, text: &str) -> Result<(), String> {
    let n = u32::try_from(text.len()).map_err(|_| "answer is too long".to_string())?;
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

/// Decodes one evaluate request, answers it and encodes the verdict.
pub fn evaluate_frame(
    input: &[u8],
    check: impl FnMut() -> Result<(), String>,
) -> Result<Vec<u8>, String> {
    let mut r = Reader::new(input)?;
    let unasked = match r.byte("unasked flag")? {
        0 => false,
        1 => true,
        _ => return Err("unasked flag is not 0 or 1".to_string()),
    };
    let mut request = Request {
        unasked,
        risk_score: r.number("risk score")?,
        risk_threshold: r.number("risk threshold")?,
        gate_profile: r.text("gate profile", MAX_FIELD)?,
        action_kind: r.text("action kind", MAX_FIELD)?,
        effect: r.text("effect", MAX_FIELD)?,
        target_name: r.text("target name", MAX_FIELD)?,
        target_role: r.text("target role", MAX_FIELD)?,
        reason: r.text("reason", MAX_FIELD)?,
        floor_categories: Vec::new(),
    };
    for _ in 0..r.count("floor category count", MAX_CATEGORIES)? {
        request
            .floor_categories
            .push(r.text("floor category", MAX_CATEGORY)?);
    }
    r.end()?;
    let verdict = evaluate(&request, check)?;
    let decision = match verdict.decision {
        Decision::Allow => ALLOW,
        Decision::FloorUnasked => UNASKED,
        Decision::Confirm => CONFIRM,
    };
    let mut out = vec![VERSION, decision];
    put(&mut out, verdict.code)?;
    put(&mut out, &verdict.category)?;
    put(&mut out, &verdict.reason)?;
    Ok(out)
}

/// Decodes one risk value; an invalid one is an error.
pub fn validate_risk_frame(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = Reader::new(input)?;
    let value = r.number("risk value")?;
    r.end()?;
    validate_unit(value, "risk threshold")?;
    Ok(vec![VERSION, VALID])
}

/// Decodes one header value and answers it redacted.
pub fn redact_auth_frame(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = Reader::new(input)?;
    let value = r.text("authorization value", MAX_HEADER)?;
    r.end()?;
    let mut out = vec![VERSION];
    put(&mut out, &redact_authorization(value))?;
    Ok(out)
}

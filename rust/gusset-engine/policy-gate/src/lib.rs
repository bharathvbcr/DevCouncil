//! What answers on the `jarvis.policy_gate` opcode.
//!
//! The Rust crate Jarvis ships for this (`desktop/crates/jarvis-policy-gate`)
//! lives in Jarvis's repository, and the umbrella archive cannot depend on it:
//! Jarvis depends on DevCouncil. So the umbrella has its own implementation of
//! the same frames, with no dependency in either direction. The frame format
//! is the contract between the two. The verdicts differ: this scan reads the
//! shell's grammar, so it denies much that Jarvis's word matching lets through
//! (`(rm -rf /)`, `bash -c`), and it does not deny a destructive command that is
//! only quoted text, which Jarvis's sometimes does.
//!
//! ```text
//! request  op u8 | length u32le | UTF-8 text, nothing else
//! op 1, scan a shell command:   answer  0                                (nothing found)
//!                                       1 | fail_closed u8 | length | reason
//! op 2, split text for typing:  answer  count u32le | (length | chunk){count}
//! ```

pub mod deny;
mod lex;
pub mod typing;

pub use deny::{
    scan_shell_command, scan_shell_command_with_budget, DenyDecision, DEFAULT_MAX_STEPS,
};
pub use typing::{clusters, type_chunks, TYPE_CHUNK};

/// 32-bit FNV-1a of a component's name, never 0 (0 is the global handler).
///
/// How a component outside this repository gets an opcode without a registry:
/// Jarvis computes its own the same way.
pub const fn component_opcode(namespace: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    let mut rest = namespace.as_bytes();
    while let [first, tail @ ..] = rest {
        hash = (hash ^ *first as u32).wrapping_mul(0x0100_0193);
        rest = tail;
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

/// The opcode [`policy_gate_frame`] is registered on.
pub const OPCODE_JARVIS_POLICY_GATE: u32 = component_opcode("jarvis.policy_gate");

/// Scan a shell command.
pub const OP_SCAN_SHELL: u8 = 1;
/// Split text for typing.
pub const OP_TYPE_CHUNKS: u8 = 2;

/// Longest text to split. A command has its own cap, which is a denial.
pub const MAX_TYPE_TEXT: usize = 1 << 20;

/// Answers one request; see the crate documentation for the bytes. `check` runs
/// during a scan, so a caller that has gone away does not keep its worker.
pub fn policy_gate_frame(
    input: &[u8],
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<Vec<u8>, String> {
    let (&[op, a, b, c, d], text) = input
        .split_first_chunk::<5>()
        .ok_or("policy_gate: truncated frame header")?;
    if usize::try_from(u32::from_le_bytes([a, b, c, d])) != Ok(text.len()) {
        return Err("policy_gate: frame length mismatch".to_string());
    }
    let text = std::str::from_utf8(text).map_err(|_| "policy_gate: text is not valid UTF-8")?;
    match op {
        OP_SCAN_SHELL => {
            let decision = deny::scan(text, DEFAULT_MAX_STEPS, &mut check)?;
            let mut out = vec![u8::from(decision.denied)];
            if decision.denied {
                out.push(u8::from(decision.fail_closed));
                put(&mut out, decision.reason)?;
            }
            Ok(out)
        }
        OP_TYPE_CHUNKS => {
            if text.len() > MAX_TYPE_TEXT {
                return Err(format!("policy_gate: text exceeds {MAX_TYPE_TEXT} bytes"));
            }
            let chunks = type_chunks(text);
            let mut out = Vec::with_capacity(4 + chunks.len() * 4 + text.len());
            put_len(&mut out, chunks.len())?;
            for chunk in chunks {
                put(&mut out, chunk)?;
            }
            Ok(out)
        }
        _ => Err("policy_gate: unknown operation".to_string()),
    }
}

fn put_len(out: &mut Vec<u8>, n: usize) -> Result<(), String> {
    let n = u32::try_from(n).map_err(|_| "policy_gate: answer is too long")?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

fn put(out: &mut Vec<u8>, text: &str) -> Result<(), String> {
    put_len(out, text.len())?;
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn frame(op: u8, text: &[u8]) -> Vec<u8> {
        let mut f = vec![op];
        f.extend_from_slice(&(text.len() as u32).to_le_bytes());
        f.extend_from_slice(text);
        f
    }

    /// Jarvis's crates compute these; a change here would split the two.
    #[test]
    fn opcodes_are_the_ones_jarvis_computes() {
        assert_eq!(OPCODE_JARVIS_POLICY_GATE, 0x3dad_e29a);
        assert_eq!(component_opcode("jarvis.safety"), 0x1171_9f1c);
    }

    #[test]
    fn frames_answer_both_operations() {
        assert_eq!(
            policy_gate_frame(&frame(1, b"echo hi"), || Ok(())).unwrap(),
            [0]
        );
        let out = policy_gate_frame(&frame(1, b"rm -rf /"), || Ok(())).unwrap();
        assert_eq!(out[..2], [1, 0]);
        assert_eq!(out[2..6], ((out.len() - 6) as u32).to_le_bytes());
        let out = policy_gate_frame(&frame(2, "a".repeat(25).as_bytes()), || Ok(())).unwrap();
        assert_eq!(out[..8], [2, 0, 0, 0, 20, 0, 0, 0]);
    }

    #[test]
    fn malformed_frames_are_errors_that_quote_nothing() {
        let good = frame(1, b"echo SECRET");
        for cut in 0..good.len() {
            assert!(
                policy_gate_frame(&good[..cut], || Ok(())).is_err(),
                "prefix of {cut} bytes"
            );
        }
        assert!(policy_gate_frame(&[&good[..], b"x"].concat(), || Ok(())).is_err());
        assert!(policy_gate_frame(&frame(0, b""), || Ok(())).is_err());
        assert!(policy_gate_frame(&frame(3, b""), || Ok(())).is_err());
        let err = policy_gate_frame(&frame(1, b"SECRET\xff"), || Ok(())).unwrap_err();
        assert!(!err.contains("SECRET"), "{err}");
        assert!(policy_gate_frame(&frame(2, &vec![b'a'; MAX_TYPE_TEXT + 1]), || Ok(())).is_err());
    }
}

//! Typing a call chain's receiver one hop at a time.
//!
//! The extractor writes a receiver as a short path of names
//! (`cfg.flag.debug` for `cfg.flag("x").debug(false)`), and that text drops
//! what a chain sometimes needs:
//!
//! * whether a hop was called. A builder often has a field and a method of one
//!   name, and `debug` read as the field ends the chain on an `Option`;
//! * everything past 64 characters, where the text is cut and marked `…`;
//! * its own form: below sixteen levels of syntax, and inside a macro, the text
//!   is source with its argument lists (`b.m1(1).m2`, `run()`).
//!
//! The file's calls carry the missing part. Every call of one chain starts at
//! the same byte, so the calls that start where a call starts and end before it
//! are the hops of its receiver, in order. [`CallChains`] reads them;
//! [`Resolver::chain_receiver_type`] types them.
//!
//! No rule here answers with the type the chain is rooted at because a hop
//! failed. A hop keeps that type only when something says so: its written return
//! type, `Clone`, or (see [`Resolver::untyped_fluent_type`]) a dynamic language
//! where the whole chain consists of methods that one type declares. A method
//! that an item-level macro hides from the index gives no type; the call after
//! it is bound only when one method in the repository has its name
//! ([`Resolver::rust_method_of_untyped_chain`]).

use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap};

use devmap_extract::model::{
    ExtractedCall, ExtractedReference, Extraction, LocalBinding, SymbolKind, RUST_CONTAINER_SLOTS,
};
use devmap_extract::rustsig;

use super::receiver_types::ChainReceiverOutcome;
use super::{LangFamily, Resolver};

/// Most hops followed. A longer chain is typed as one whose text was cut.
const MAX_HOPS: usize = 256;

/// Most readings carried at once for hops that may be a field or a call.
const MAX_READINGS: usize = 4;

/// Most calls of one macro compared to tell its fields from its methods.
const MAX_MACRO_CALLS: usize = 64;

/// The mark `bound_receiver_text` leaves on a receiver it cut.
const CUT: char = '\u{2026}';

/// What `Option` and `Result` answer themselves. A chain whose text was cut
/// lost its `?` marks, and any other method on one of them was called on what
/// it holds.
const RUST_OPTION_RESULT_METHODS: &[&str] = &[
    "and",
    "and_then",
    "as_deref",
    "as_deref_mut",
    "as_mut",
    "as_ref",
    "clone",
    "cloned",
    "copied",
    "err",
    "expect",
    "expect_err",
    "filter",
    "flatten",
    "get_or_insert",
    "get_or_insert_with",
    "insert",
    "inspect",
    "inspect_err",
    "into_iter",
    "is_err",
    "is_err_and",
    "is_none",
    "is_none_or",
    "is_ok",
    "is_ok_and",
    "is_some",
    "is_some_and",
    "iter",
    "iter_mut",
    "map",
    "map_err",
    "map_or",
    "map_or_else",
    "ok",
    "ok_or",
    "ok_or_else",
    "or",
    "or_else",
    "replace",
    "take",
    "take_if",
    "transpose",
    "unwrap",
    "unwrap_err",
    "unwrap_or",
    "unwrap_or_default",
    "unwrap_or_else",
    "xor",
    "zip",
];

/// Hand out what an `Option` or `Result` holds.
const RUST_UNWRAPPING_METHODS: &[&str] = &[
    "expect",
    "unwrap",
    "unwrap_or",
    "unwrap_or_default",
    "unwrap_or_else",
];

/// Return an `Option` or `Result` that holds the same type, by value or by
/// reference.
const RUST_WRAPPER_KEEPING_METHODS: &[&str] = &[
    "as_mut",
    "as_ref",
    "clone",
    "cloned",
    "copied",
    "filter",
    "inspect",
    "inspect_err",
    "map_err",
    "ok",
    "ok_or",
    "ok_or_else",
    "or",
    "or_else",
    "take",
];

/// One member of a chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChainHop {
    name: String,
    /// `Some(true)` when a call of it was seen, `None` when the text does not
    /// say, `Some(false)` when it is a field.
    called: Option<bool>,
    /// How many `?` follow it.
    tries: u8,
    /// The text is cut before it: a `?` in front of it would not show.
    unseen: bool,
}

/// A receiver as hops, the first being its root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ReceiverHops {
    hops: Vec<ChainHop>,
    /// Hops are missing at the end.
    cut: bool,
    /// The text is cut after the last hop: a `?` behind it would not show.
    unseen_end: bool,
}

impl ReceiverHops {
    /// Read a receiver's text. `None` for text that is not a path of names and
    /// calls, such as an index, an operator or a literal.
    pub(super) fn parse(family: LangFamily, text: &str) -> Option<Self> {
        let (body, cut) = match text.strip_suffix(CUT) {
            Some(body) => (body, true),
            None => (text, false),
        };
        let rust = family == LangFamily::Rust;
        let mut hops: Vec<ChainHop> = Vec::new();
        let mut current: Option<ChainHop> = None;
        // The name in `current` has ended: only a separator may follow.
        let mut closed = false;
        let mut at = 0;
        while at < body.len() {
            let rest = &body[at..];
            let ch = rest.chars().next()?;
            if rest.starts_with("::<") {
                let Some(length) = balanced_length(&rest[2..], '<', '>', rust) else {
                    if !cut {
                        return None;
                    }
                    // Cut inside the type arguments: the name is whole.
                    closed = true;
                    break;
                };
                current.as_ref()?;
                at += 2 + length;
                continue;
            }
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | ':') {
                if closed {
                    return None;
                }
                current
                    .get_or_insert_with(|| ChainHop {
                        name: String::new(),
                        called: None,
                        tries: 0,
                        unseen: false,
                    })
                    .name
                    .push(ch);
                at += 1;
                continue;
            }
            if ch.is_whitespace() {
                let next = rest.trim_start();
                let joins = next.is_empty()
                    || next.starts_with(['.', '?'])
                    || next.starts_with("->")
                    || current.is_none();
                if !joins {
                    return None;
                }
                at = body.len() - next.len();
                continue;
            }
            match ch {
                '(' => {
                    let hop = current.as_mut()?;
                    if closed {
                        return None;
                    }
                    hop.called = Some(true);
                    closed = true;
                    let Some(length) = balanced_length(rest, '(', ')', rust) else {
                        if !cut {
                            return None;
                        }
                        break;
                    };
                    at += length;
                }
                '?' if rust => {
                    let hop = current.as_mut()?;
                    hop.tries = hop.tries.saturating_add(1);
                    closed = true;
                    at += 1;
                }
                // `a?.b`, `a!.b`, Kotlin's `a!!.b`: optional chaining and a
                // non-null assertion do not change which type declares the
                // member.
                '?' | '!'
                    if rest[1..].starts_with(['.', '-'])
                        || rest.len() == 1
                        || (family == LangFamily::Kotlin && rest.starts_with("!!")) =>
                {
                    current.as_ref()?;
                    closed = true;
                    at += 1;
                }
                '.' | '-' => {
                    at += if ch == '.' {
                        1
                    } else if rest.starts_with("->") {
                        2
                    } else {
                        return None;
                    };
                    hops.push(current.take()?);
                    closed = false;
                }
                _ => return None,
            }
        }
        match current.take() {
            // A cut name is a part of a name.
            Some(_) if cut && !closed => {}
            Some(hop) => hops.push(hop),
            None if cut => {}
            None => return None,
        }
        // `.await` changes neither the written return type nor what a `?`
        // after it unwraps.
        if rust {
            let mut kept: Vec<ChainHop> = Vec::with_capacity(hops.len());
            for hop in hops {
                match kept.last_mut() {
                    Some(previous) if hop.name == "await" && hop.called.is_none() => {
                        previous.tries = previous.tries.saturating_add(hop.tries);
                    }
                    _ => kept.push(hop),
                }
            }
            hops = kept;
        }
        let named = |hop: &ChainHop| {
            hop.name
                .split("::")
                .all(|part| Resolver::is_plain_ident(part.strip_prefix('$').unwrap_or(part)))
        };
        (!hops.is_empty() && hops.iter().all(named)).then_some(Self {
            hops,
            cut,
            unseen_end: false,
        })
    }

    /// Add what `seen`, a later receiver of the same chain, says. `false` when
    /// the two are not one chain.
    fn absorb(&mut self, seen: &Self) -> bool {
        if !seen.cut && self.hops.len() > seen.hops.len() {
            return false;
        }
        for (index, hop) in seen.hops.iter().enumerate() {
            match self.hops.get_mut(index) {
                Some(known) if known.name == hop.name => {
                    known.tries = known.tries.max(hop.tries);
                    known.unseen = false;
                }
                Some(_) => return false,
                None => self.hops.push(hop.clone()),
            }
        }
        true
    }

    /// Whether the hops both know carry the same names.
    fn agrees_with(&self, other: &Self) -> bool {
        self.hops
            .iter()
            .zip(&other.hops)
            .all(|(left, right)| left.name == right.name)
    }

    pub(super) fn is_cut(text: &str) -> bool {
        text.ends_with(CUT)
    }
}

/// The length of the balanced group `text` starts with, brackets included.
/// Brackets inside a quoted string do not count, nor does the `>` of `->`.
fn balanced_length(text: &str, open: char, close: char, rust: bool) -> Option<usize> {
    let mut depth = 0usize;
    let mut previous = ' ';
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == open {
            depth += 1;
        } else if ch == close && !(ch == '>' && previous == '-') {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index + ch.len_utf8());
            }
        } else if matches!(ch, '"' | '`') {
            skip_quoted(&mut chars, ch)?;
        } else if ch == '\'' {
            // A quoted text, or a Rust lifetime, which has no closing quote
            // before the next bracket or comma.
            let mut ahead = chars.clone();
            let lifetime = rust
                && chars
                    .as_str()
                    .split_once('\'')
                    .is_none_or(|(inside, _)| inside.len() > 1 && inside.contains([',', '>', ' ']));
            if !lifetime && skip_quoted(&mut ahead, ch).is_some() {
                chars = ahead;
            }
        }
        previous = ch;
    }
    None
}

fn skip_quoted(chars: &mut std::str::CharIndices<'_>, quote: char) -> Option<()> {
    while let Some((_, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
        } else if ch == quote {
            return Some(());
        }
    }
    None
}

/// The calls of one file by where they start and end, built on the first
/// receiver that needs them.
pub(super) struct CallChains<'a> {
    ext: &'a Extraction,
    family: LangFamily,
    /// `(end, call)` for every call that starts at a byte, innermost first.
    by_start: OnceCell<HashMap<usize, Vec<(usize, usize)>>>,
    /// `(end, start)` for every call, by end.
    by_end: OnceCell<Vec<(usize, usize)>>,
    /// `(start, name, receiver)` for every field read whose receiver was cut.
    cut_reads: OnceCell<Vec<(usize, &'a str, &'a str)>>,
}

impl<'a> CallChains<'a> {
    pub(super) fn new(ext: &'a Extraction, family: LangFamily) -> Self {
        Self {
            ext,
            family,
            by_start: OnceCell::new(),
            by_end: OnceCell::new(),
            cut_reads: OnceCell::new(),
        }
    }

    /// The hops of the receiver `text` of the call spanning `start..end`.
    ///
    /// `None` when no call of the chain is recorded: a receiver that calls
    /// nothing, or a cut one inside a macro.
    pub(super) fn receiver(&self, start: usize, end: usize, text: &str) -> Option<ReceiverHops> {
        let by_start = self.by_start.get_or_init(|| {
            let mut map: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
            for (index, call) in self.ext.calls.iter().enumerate() {
                map.entry(call.span.start_byte)
                    .or_default()
                    .push((call.span.end_byte, index));
            }
            for calls in map.values_mut() {
                calls.sort_unstable();
            }
            map
        });
        let mut known = ReceiverHops::default();
        let mut previous_end = start;
        let inner = by_start.get(&start)?;
        if inner
            .first()
            .is_some_and(|(inner_end, _)| *inner_end >= end)
        {
            return self.receiver_in_macro(inner, end, text);
        }
        for &(inner_end, index) in inner.iter().take_while(|(inner_end, _)| *inner_end < end) {
            if inner_end == previous_end {
                return None;
            }
            let call = &self.ext.calls[index];
            let seen = match call.receiver_expr.as_deref() {
                Some(text) => ReceiverHops::parse(self.family, text)?,
                None => ReceiverHops::default(),
            };
            if !known.absorb(&seen) {
                return None;
            }
            if seen.cut {
                known
                    .hops
                    .extend(self.fields_read(previous_end, inner_end, &known));
            }
            let unseen = seen.cut && known.hops.len() > seen.hops.len();
            known.hops.push(ChainHop {
                name: call.callee_name.clone(),
                called: Some(true),
                tries: 0,
                unseen,
            });
            if known.hops.len() > MAX_HOPS {
                known.cut = true;
                return Some(known);
            }
            previous_end = inner_end;
        }
        if previous_end == start {
            return None;
        }
        let seen = ReceiverHops::parse(self.family, text)?;
        if !known.absorb(&seen) {
            return None;
        }
        if seen.cut {
            known
                .hops
                .extend(self.fields_read(previous_end, end, &known));
            known.unseen_end = known.hops.len() > seen.hops.len();
        }
        Some(known)
    }

    /// The hops of a receiver inside a macro, whose calls all carry the macro's
    /// own span. A hop was called when one of them has its name and the hops
    /// before it for a receiver.
    fn receiver_in_macro(
        &self,
        calls: &[(usize, usize)],
        end: usize,
        text: &str,
    ) -> Option<ReceiverHops> {
        let mut known = ReceiverHops::parse(self.family, text)?;
        let in_macro = calls.iter().filter(|(call_end, _)| *call_end == end);
        if known.cut || in_macro.clone().count() > MAX_MACRO_CALLS {
            return None;
        }
        let mut found = false;
        for &(_, index) in in_macro {
            let call = &self.ext.calls[index];
            let before = match call.receiver_expr.as_deref() {
                Some(receiver) => ReceiverHops::parse(self.family, receiver),
                None => Some(ReceiverHops::default()),
            };
            let Some(before) = before.filter(|before| !before.cut) else {
                continue;
            };
            let at = before.hops.len();
            if known.agrees_with(&before)
                && known
                    .hops
                    .get(at)
                    .is_some_and(|hop| hop.name == call.callee_name)
            {
                known.hops[at].called = Some(true);
                found = true;
            }
        }
        found.then_some(known)
    }

    /// The hops of the receiver `text` of a field read at `at`: the chain whose
    /// last call ends just before it, with only the fields in between.
    fn receiver_of_read(&self, at: usize, text: &str) -> Option<ReceiverHops> {
        let by_end = self.by_end.get_or_init(|| {
            let mut calls: Vec<(usize, usize)> = self
                .ext
                .calls
                .iter()
                .map(|call| (call.span.end_byte, call.span.start_byte))
                .collect();
            calls.sort_unstable();
            calls
        });
        let last = by_end.partition_point(|(end, _)| *end <= at);
        let (end, start) = *by_end.get(last.checked_sub(1)?)?;
        let chain = self.receiver(start, at, text)?;
        // `b.a(); b.a.x`: a call that ends elsewhere is not this receiver's.
        let fields = chain.hops.iter().rev();
        let written: usize = fields
            .take_while(|hop| hop.called != Some(true))
            .map(|hop| 1 + hop.name.len() + usize::from(hop.tries))
            .sum();
        let last_tries = chain
            .hops
            .iter()
            .rfind(|hop| hop.called == Some(true))
            .map_or(0, |hop| usize::from(hop.tries));
        (chain.cut || ReceiverHops::is_cut(text) || at == end + last_tries + written + 1)
            .then_some(chain)
    }

    /// Fields read between two calls of a chain, where the text no longer
    /// shows them.
    fn fields_read(&self, after: usize, before: usize, known: &ReceiverHops) -> Vec<ChainHop> {
        let reads = self.cut_reads.get_or_init(|| {
            let mut reads: Vec<(usize, &str, &str)> = self
                .ext
                .references
                .iter()
                .filter_map(|reference| {
                    let receiver = reference.receiver_expr.as_deref()?;
                    ReceiverHops::is_cut(receiver).then_some((
                        reference.span.start_byte,
                        reference.name.as_str(),
                        receiver,
                    ))
                })
                .collect();
            reads.sort_unstable();
            reads
        });
        let first = reads.partition_point(|(start, ..)| *start < after);
        reads[first..]
            .iter()
            .take_while(|(start, ..)| *start < before)
            .filter(|(_, _, receiver)| {
                ReceiverHops::parse(self.family, receiver)
                    .is_some_and(|receiver| receiver.agrees_with(known))
            })
            .map(|(_, name, _)| ChainHop {
                name: (*name).to_string(),
                called: Some(false),
                tries: 0,
                unseen: true,
            })
            .collect()
    }
}

/// A value's written type, and the place that text is written in, which is
/// where the names in it are looked up. Outside Rust the text is a type's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HopValue {
    pub(super) raw: String,
    file: String,
    scope: Option<String>,
}

impl HopValue {
    pub(super) fn at(file: &str, scope: Option<&str>, raw: String) -> Self {
        Self {
            raw,
            file: file.to_string(),
            scope: scope.map(str::to_string),
        }
    }

    /// The same place, another type.
    fn with(&self, raw: impl Into<String>) -> Self {
        Self {
            raw: raw.into(),
            ..self.clone()
        }
    }

    /// What is left after the `?` marks written behind `hop`.
    fn after_tries(self, hop: &ChainHop) -> Option<Self> {
        let raw = (0..hop.tries)
            .try_fold(self.raw.as_str(), |ty, _| {
                rustsig::peel_result_or_option(ty)
            })?
            .to_string();
        Some(self.with(raw))
    }

    /// What a method called `member` is called on, when a `?` before it may
    /// have been cut away: the value inside an `Option` or `Result` that has no
    /// such method.
    fn before_unseen(self, member: &str) -> Self {
        if RUST_OPTION_RESULT_METHODS.contains(&member) {
            return self;
        }
        let mut ty = self.raw.as_str();
        while let Some(inner) = rustsig::peel_result_or_option(ty) {
            ty = inner;
        }
        self.with(ty)
    }
}

/// Every reading of a chain still possible, without duplicates.
fn readings(types: impl IntoIterator<Item = HopValue>) -> Option<Vec<HopValue>> {
    let mut kept: Vec<HopValue> = Vec::new();
    for ty in types {
        if !kept.contains(&ty) {
            kept.push(ty);
        }
    }
    (!kept.is_empty() && kept.len() <= MAX_READINGS).then_some(kept)
}

/// How far a chain could be typed.
enum ChainType {
    Known(String),
    /// A call that could not be typed has the name of a field of the type it
    /// was called on. A reading of the text alone takes that field for it.
    CallNamedLikeAField,
    /// A method that is not indexed because an item-level macro declares it was
    /// called on this type. The type is what the chain yields if that method,
    /// like most that are chained, returns its receiver's.
    PastMacroMethod {
        ty: String,
        named_like_a_field: bool,
    },
    Unknown,
}

/// The names written `name(..)` in the item-level macros of a Rust file, where
/// a declared function and a called one look the same.
pub(super) fn item_macro_names(ext: &Extraction) -> BTreeSet<&str> {
    ext.calls
        .iter()
        .filter(|call| call.caller_symbol.is_none() && call.receiver_expr.is_none())
        .map(|call| call.callee_name.as_str())
        .collect()
}

impl Resolver {
    /// What the receiver `text` of `call` is, from the text, or from the calls
    /// it consists of where the text does not say enough.
    pub(super) fn call_receiver_outcome(
        &self,
        ext: &Extraction,
        call: &ExtractedCall,
        text: &str,
        binding: Option<&LocalBinding>,
        chains: &CallChains<'_>,
    ) -> Option<ChainReceiverOutcome> {
        let file = ext.file_path.as_str();
        let scope = call.caller_symbol.as_deref();
        let from_text = || self.receiver_type_outcome(file, scope, text, binding);
        // Rust: a field and a method of one type can share a name, and the text
        // reads the field. The calls say which it is.
        if chains.family == LangFamily::Rust && text.contains('.') && !ReceiverHops::is_cut(text) {
            let Some(chain) = chains.receiver(call.span.start_byte, call.span.end_byte, text)
            else {
                return from_text();
            };
            let callee = Some(call.callee_name.as_str());
            return match self.typed_chain(chains.family, file, scope, &chain, binding, callee) {
                ChainType::Known(ty) => Some(ChainReceiverOutcome::Resolved(ty)),
                ChainType::Unknown => from_text(),
                ChainType::CallNamedLikeAField => match from_text() {
                    Some(ChainReceiverOutcome::Resolved(_)) => None,
                    unread => unread,
                },
                ChainType::PastMacroMethod {
                    ty,
                    named_like_a_field,
                } => match from_text() {
                    Some(resolved @ ChainReceiverOutcome::Resolved(_)) if !named_like_a_field => {
                        Some(resolved)
                    }
                    _ => Some(ChainReceiverOutcome::UninferredHop {
                        last_type: Some(ty),
                        failed_step: text.to_string(),
                    }),
                },
            };
        }
        let from_calls = || {
            let chain = chains.receiver(call.span.start_byte, call.span.end_byte, text)?;
            Some(self.chain_receiver_type(file, scope, &chain, binding, Some(&call.callee_name)))
        };
        let read = if ReceiverHops::is_cut(text) {
            match from_calls() {
                Some(ty) => ty,
                // Inside a macro the text is all there is.
                None => return from_text(),
            }
        } else {
            match from_text() {
                resolved @ Some(ChainReceiverOutcome::Resolved(_)) => return resolved,
                unread => match from_calls().flatten() {
                    Some(ty) => Some(ty),
                    None => return unread,
                },
            }
        };
        Some(match read {
            Some(ty) => ChainReceiverOutcome::Resolved(ty),
            None => ChainReceiverOutcome::UninferredHop {
                last_type: None,
                failed_step: text.to_string(),
            },
        })
    }

    /// The method of a call whose receiver chain could not be typed, where
    /// something other than that type names it.
    pub(super) fn rust_method_of_untyped_chain(
        &self,
        ext: &Extraction,
        call: &ExtractedCall,
        text: &str,
        binding: Option<&LocalBinding>,
        chains: &CallChains<'_>,
    ) -> Option<(String, String)> {
        self.rust_blanket_method_after_chain(ext, call, text, binding)
            .or_else(|| self.rust_method_past_macro_method(ext, call, text, binding, chains))
    }

    /// The only method of its name in the repository, on the type a chain keeps
    /// if the macro-declared methods in it return their receiver's
    /// (`builder.hidden_by_cfg().on_poll()`).
    fn rust_method_past_macro_method(
        &self,
        ext: &Extraction,
        call: &ExtractedCall,
        text: &str,
        binding: Option<&LocalBinding>,
        chains: &CallChains<'_>,
    ) -> Option<(String, String)> {
        let mut named =
            self.symbol_index_get(&call.callee_name)?
                .iter()
                .filter(|(_, kind, family, _)| {
                    *family == LangFamily::Rust
                        && matches!(kind, SymbolKind::Method | SymbolKind::Function)
                });
        let &(target_file, _, _, target_symbol) = named.next()?;
        if named.next().is_some() {
            return None;
        }
        let target_file = self.resolve_path(target_file);
        let target_symbol = self.resolve_str(target_symbol);
        let file = ext.file_path.as_str();
        let scope = call.caller_symbol.as_deref();
        let chain = chains.receiver(call.span.start_byte, call.span.end_byte, text)?;
        let callee = Some(call.callee_name.as_str());
        match self.typed_chain(chains.family, file, scope, &chain, binding, callee) {
            ChainType::PastMacroMethod { ty, .. }
                if self.declaring_type_of(target_file, target_symbol) == Some(ty.as_str()) =>
            {
                Some((target_file.to_string(), target_symbol.to_string()))
            }
            _ => None,
        }
    }

    /// The method a blanket impl (`impl<T: Token> TokenExt for T`) supplies to a
    /// call whose receiver chain could not be typed.
    ///
    /// Such an impl answers for a value of any type, so what the chain hands out
    /// does not decide it. The chain is still required to start at a value of a
    /// known type that has no `callee` of its own; nothing else says that the
    /// name is not another library's.
    fn rust_blanket_method_after_chain(
        &self,
        ext: &Extraction,
        call: &ExtractedCall,
        text: &str,
        binding: Option<&LocalBinding>,
    ) -> Option<(String, String)> {
        let file = ext.file_path.as_str();
        let scope = call.caller_symbol.as_deref();
        let method = call.callee_name.as_str();
        if !self.rust_blanket_methods.contains_key(method) {
            return None;
        }
        let root = Self::path_root(text);
        let root_type = if Self::receiver_is_self(root) {
            self.declaring_type_of(file, scope?)?.to_string()
        } else {
            self.receiver_type_for(file, scope, root, binding.filter(|b| b.name == root))?
        };
        if self.type_methods_contains(LangFamily::Rust, &root_type, method) {
            return None;
        }
        self.rust_blanket_method(file, Some(call.span.start_byte), scope, method)
            .cloned()
    }

    /// The type of a member read's receiver: see [`Self::call_receiver_outcome`].
    pub(super) fn read_receiver_type(
        &self,
        ext: &Extraction,
        read: &ExtractedReference,
        text: &str,
        binding: Option<&LocalBinding>,
        chains: &CallChains<'_>,
    ) -> Option<String> {
        let file = ext.file_path.as_str();
        let scope = read.enclosing_symbol.as_deref();
        let from_text = || self.receiver_type_for(file, scope, text, binding);
        let cut = ReceiverHops::is_cut(text);
        if !cut && (chains.family != LangFamily::Rust || !text.contains('.')) {
            return from_text();
        }
        let Some(chain) = chains.receiver_of_read(read.span.start_byte, text) else {
            return from_text();
        };
        let name = Some(read.name.as_str());
        match self.typed_chain(chains.family, file, scope, &chain, binding, name) {
            ChainType::Known(ty) => Some(ty),
            ChainType::CallNamedLikeAField
            | ChainType::PastMacroMethod {
                named_like_a_field: true,
                ..
            } => None,
            _ if cut => self.untyped_fluent_type(chains.family, file, scope, &chain, binding),
            _ => from_text(),
        }
    }

    /// The type of the value a chain's receiver yields, on which `callee` is
    /// used next, or `None` when a hop has no known type.
    ///
    /// Where hops are missing at the end, the answer is the root's type if
    /// every hop that is known returned it, and nothing otherwise.
    pub(super) fn chain_receiver_type(
        &self,
        file: &str,
        scope: Option<&str>,
        chain: &ReceiverHops,
        binding: Option<&LocalBinding>,
        callee: Option<&str>,
    ) -> Option<String> {
        let family = self.family_of_file(file)?;
        match self.typed_chain(family, file, scope, chain, binding, callee) {
            ChainType::Known(ty) => Some(ty),
            _ => self.untyped_fluent_type(family, file, scope, chain, binding),
        }
    }

    fn typed_chain(
        &self,
        family: LangFamily,
        file: &str,
        scope: Option<&str>,
        chain: &ReceiverHops,
        binding: Option<&LocalBinding>,
        callee: Option<&str>,
    ) -> ChainType {
        // Swift reads its chains with their visibility rules.
        if family == LangFamily::Swift || chain.hops.len() > MAX_HOPS + 1 {
            return ChainType::Unknown;
        }
        let rust = family == LangFamily::Rust;
        let nominal = |current: &[HopValue]| -> Option<String> {
            let mut types = current.iter().filter_map(|value| {
                if rust {
                    Self::admissible_nominal_type_for(Some(family), &value.raw)
                } else {
                    Some(value.raw.clone())
                }
            });
            let first = types.next()?;
            types.all(|other| other == first).then_some(first)
        };
        let Some((mut current, taken)) = self.chain_root(family, file, scope, chain, binding)
        else {
            return ChainType::Unknown;
        };
        let root_type = nominal(&current);
        let mut past_macro_method = false;
        let mut named_like_a_field = false;
        for (index, hop) in chain.hops.iter().enumerate().skip(taken) {
            let used_next = match chain.hops.get(index + 1) {
                Some(hop) => Some(hop.name.as_str()),
                None => callee.filter(|_| !chain.cut),
            };
            let next = readings(current.iter().flat_map(|value| {
                if rust {
                    self.rust_hop_types(value, hop, used_next)
                } else {
                    self.nominal_hop_types(family, value, hop)
                }
            }));
            let Some(next) = next else {
                named_like_a_field |= rust
                    && hop.called == Some(true)
                    && current
                        .iter()
                        .any(|value| self.rust_field_reading(value, &hop.name).is_some());
                let in_macro = rust
                    && hop.called == Some(true)
                    && nominal(&current)
                        .is_some_and(|ty| self.rust_item_macro_declares(&ty, &hop.name));
                if in_macro {
                    past_macro_method = true;
                    continue;
                }
                return if named_like_a_field {
                    ChainType::CallNamedLikeAField
                } else {
                    ChainType::Unknown
                };
            };
            current = next;
            if chain.cut && nominal(&current) != root_type {
                return ChainType::Unknown;
            }
        }
        if let Some(callee) = callee.filter(|_| rust && chain.unseen_end) {
            current = current
                .into_iter()
                .map(|value| value.before_unseen(callee))
                .collect();
        }
        match nominal(&current) {
            Some(ty) if past_macro_method => ChainType::PastMacroMethod {
                ty,
                named_like_a_field,
            },
            Some(ty) => ChainType::Known(ty),
            None => ChainType::Unknown,
        }
    }

    /// Whether `method`, which `type_name` is not known to declare, is written
    /// in an item-level macro of a file that declares that type.
    fn rust_item_macro_declares(&self, type_name: &str, method: &str) -> bool {
        !self.type_methods_contains(LangFamily::Rust, type_name, method)
            && self.rust_item_macro_names.get(method).is_some_and(|files| {
                files
                    .iter()
                    .any(|file| self.declares_type_at(Some(file), type_name))
            })
    }

    /// The type of a chain's root and how many hops that took: a value, a
    /// function's result, or `Type.new` / `module.function`, which are two.
    fn chain_root(
        &self,
        family: LangFamily,
        file: &str,
        scope: Option<&str>,
        chain: &ReceiverHops,
        binding: Option<&LocalBinding>,
    ) -> Option<(Vec<HopValue>, usize)> {
        let root = chain.hops.first()?;
        let binding = binding.filter(|binding| binding.name == root.name);
        if family == LangFamily::Rust {
            let value = self
                .rust_eval_expr_raw_type(file, scope, &root.name, binding, 0)
                .or_else(|| self.receiver_type_for(file, scope, &root.name, binding))
                .map(|raw| {
                    self.rust_enrich_bare_container_binding(file, scope, &root.name, binding, raw)
                });
            if let Some(value) = value {
                // A function's return type is written where the function is.
                let declared_in = (root.called == Some(true) && binding.is_none())
                    .then(|| self.rust_called_function(file, scope, &root.name))
                    .flatten();
                let value = match &declared_in {
                    Some((file, function)) => HopValue::at(file, Some(function), value),
                    None => HopValue::at(file, scope, value),
                };
                return Some((vec![value.after_tries(root)?], 1));
            }
            let second = chain.hops.get(1).filter(|_| root.tries == 0)?;
            let names_a_type = root
                .name
                .rsplit("::")
                .next()
                .is_some_and(|last| last.starts_with(|c: char| c.is_ascii_uppercase()));
            let value = (names_a_type && root.name != "Self")
                .then(|| self.rust_method_reading(file, scope, &root.name, &second.name))
                .flatten()
                .or_else(|| {
                    let path = format!("{}.{}", root.name, second.name);
                    self.rust_eval_expr_raw_type(file, scope, &path, None, 0)
                        .map(|raw| HopValue::at(file, scope, raw))
                })?;
            return Some((vec![value.after_tries(second)?], 2));
        }
        // A called root is a function's result, which the text the ladder has
        // already read cannot tell from a value of that name.
        if root.called == Some(true) {
            return None;
        }
        let value = if Self::receiver_is_self(&root.name) {
            self.declaring_type_of(file, scope?)?.to_string()
        } else {
            self.receiver_type_for(file, scope, &root.name, binding)?
        };
        Some((vec![HopValue::at(file, scope, value)], 1))
    }

    /// The written types `hop` can have on a Rust value, on which `used_next`
    /// is used.
    fn rust_hop_types(
        &self,
        value: &HopValue,
        hop: &ChainHop,
        used_next: Option<&str>,
    ) -> Vec<HopValue> {
        let unwrapped;
        let value = if hop.unseen {
            unwrapped = value.clone().before_unseen(&hop.name);
            &unwrapped
        } else {
            value
        };
        let reads_field = self.rust_call_reads_its_field(value, &hop.name, used_next);
        let field = (hop.called != Some(true) || reads_field)
            .then(|| self.rust_field_reading(value, &hop.name))
            .flatten();
        let called = (hop.called != Some(false)
            && !(reads_field && field.is_some())
            && !Self::is_rust_tuple_index(&hop.name))
        .then(|| self.rust_called_member(value, &hop.name, hop.called == Some(true)))
        .flatten();
        [field, called]
            .into_iter()
            .flatten()
            .filter_map(|ty| ty.after_tries(hop))
            .collect()
    }

    /// Whether a call `value.name()` is taken for an accessor of the field
    /// `name`, if there is one, because it gives no type of its own: the type has
    /// no such method, so a macro made it from the field
    /// (`unsafe_pinned!(io: Io)`), or the method returns an associated type
    /// (`fn config(&self) -> &Self::Config`).
    ///
    /// A method in an item-level macro can be any method, so there the field's
    /// type has to declare what is used on it next.
    fn rust_call_reads_its_field(
        &self,
        value: &HopValue,
        name: &str,
        used_next: Option<&str>,
    ) -> bool {
        let Some(owner) = Self::admissible_nominal_type_for(Some(LangFamily::Rust), &value.raw)
        else {
            return false;
        };
        if self.rust_item_macro_declares(&owner, name) {
            return self
                .rust_field_reading(value, name)
                .and_then(|field| {
                    Self::admissible_nominal_type_for(Some(LangFamily::Rust), &field.raw)
                })
                .zip(used_next)
                .is_some_and(|(ty, used_next)| {
                    self.type_methods_contains(LangFamily::Rust, &ty, used_next)
                        || self.type_fields_contains(LangFamily::Rust, &ty, used_next)
                });
        }
        let owner = owner.rsplit("::").next().unwrap_or(&owner);
        self.type_methods_get(LangFamily::Rust, owner, name)
            .is_none_or(|hits| {
                hits.iter().all(|&hit| {
                    self.return_type_of_method(hit)
                        .is_some_and(|written| written.contains("Self::"))
                })
            })
    }

    fn rust_field_reading(&self, value: &HopValue, field: &str) -> Option<HopValue> {
        let owner = Self::admissible_nominal_type_for(Some(LangFamily::Rust), &value.raw)?;
        let raw = self.rust_field_raw_type_through(&value.file, &owner, field)?;
        if !matches!(raw.as_str(), "Option" | "Mutex" | "RwLock") {
            return Some(value.with(raw));
        }
        // What the container holds is filed under a slot of its own.
        let (_, slot) = RUST_CONTAINER_SLOTS
            .iter()
            .find(|(container, _)| *container == raw)?;
        let held = self.rust_field_raw_type_through(&value.file, &owner, &format!("{field}{slot}"));
        Some(value.with(held.map_or(raw.clone(), |held| format!("{raw}<{held}>"))))
    }

    /// Whether several types share the name of `type_path` and every one's
    /// `method` returns the type that declares it. Which of them was called
    /// then does not matter: the value keeps its type.
    fn rust_namesakes_return_their_type(&self, type_path: &str, method: &str) -> bool {
        let name = type_path.rsplit("::").next().unwrap_or(type_path);
        self.type_methods_get(LangFamily::Rust, name, method)
            .is_some_and(|hits| {
                hits.len() > 1
                    && hits.iter().all(|&hit| {
                        self.return_type_of_method(hit)
                            .and_then(|written| rustsig::value_type(written, false))
                            .is_some_and(|value| value == "Self" || value == name)
                    })
            })
    }

    /// The written type of `value.member()`. `seen` says that a call of it was
    /// seen, and not only a name that can be a field's.
    pub(super) fn rust_called_member(
        &self,
        value: &HopValue,
        member: &str,
        seen: bool,
    ) -> Option<HopValue> {
        if let Some(held) = rustsig::peel_result_or_option(&value.raw) {
            let outer = rustsig::outer_type_name(&value.raw).unwrap_or("");
            if !self.rust_prelude_type_is_shadowed(outer) {
                if RUST_UNWRAPPING_METHODS.contains(&member) {
                    return Some(value.with(held));
                }
                if RUST_WRAPPER_KEEPING_METHODS.contains(&member) {
                    return Some(value.with(format!("Option<{held}>")));
                }
            }
        }
        let lock_outer = match member {
            "lock" => Some("Mutex"),
            "read" | "write" => Some("RwLock"),
            _ => None,
        };
        if let Some(outer) = lock_outer {
            if !self.rust_prelude_type_is_shadowed(outer) {
                if let Some(held) = rustsig::peel_lock_container(&value.raw, outer) {
                    return Some(value.with(format!("Result<{held}>")));
                }
            }
        }
        if let Some(base) = Self::rust_nominal_type_path(&value.raw)
            .or_else(|| Self::admissible_nominal_type_for(Some(LangFamily::Rust), &value.raw))
        {
            if let Some(ty) =
                self.rust_method_reading(&value.file, value.scope.as_deref(), &base, member)
            {
                return Some(ty);
            }
            if self.rust_namesakes_return_their_type(&base, member) {
                return Some(value.clone());
            }
            // What a library trait gives a type that has no method of the
            // name: a type that writes its own has just answered.
            let bare = base.rsplit("::").next().unwrap_or(&base);
            if !self.type_methods_contains(LangFamily::Rust, bare, member) {
                // `Clone`, `ToOwned` of a `Clone` type, `Iterator` and `Read`.
                // `by_ref` is also what syntax trees call a field, which is not
                // indexed when a macro declares the struct.
                if matches!(member, "clone" | "to_owned") || (seen && member == "by_ref") {
                    return Some(value.clone());
                }
                // `service.ready().await?.call(..)`: the service itself.
                if matches!(member, "ready" | "ready_oneshot")
                    && self
                        .rust_external_import_module(&value.file, "ServiceExt")
                        .is_some_and(|module| module.starts_with("tower"))
                {
                    return Some(value.with(format!("Result<{}>", value.raw)));
                }
            }
        }
        Self::rust_iterator_member(&value.raw, member).map(|raw| value.with(raw))
    }

    /// What a standard iterator method returns on `impl Iterator<Item = T>`:
    /// an `Option<T>`, or an iterator over the same items.
    fn rust_iterator_member(raw: &str, member: &str) -> Option<String> {
        let mut ty = raw.trim().trim_start_matches('&').trim_start();
        ty = ty.strip_prefix("mut ").unwrap_or(ty).trim_start();
        ty = devmap_extract::deref::strip_deref_transparent(ty);
        let bounds = ty
            .strip_prefix("impl ")
            .or_else(|| ty.strip_prefix("dyn "))?;
        let (head, rest) = bounds.split_once('<')?;
        if !matches!(
            head.rsplit("::").next()?.trim(),
            "Iterator" | "DoubleEndedIterator" | "ExactSizeIterator"
        ) {
            return None;
        }
        let length = balanced_length(&bounds[head.len()..], '<', '>', true)?;
        let item = rest[..length - 2]
            .trim()
            .strip_prefix("Item")?
            .trim_start()
            .strip_prefix('=')?
            .trim();
        match member {
            "next" | "next_back" | "nth" | "nth_back" | "last" | "find" | "max" | "min"
            | "max_by" | "min_by" | "max_by_key" | "min_by_key" => Some(format!("Option<{item}>")),
            "by_ref" | "chain" | "filter" | "fuse" | "inspect" | "peekable" | "rev" | "skip"
            | "skip_while" | "step_by" | "take" | "take_while" => Some(ty.to_string()),
            _ => None,
        }
    }

    /// The nominal types `hop` can have on a value of type `base`, outside Rust.
    fn nominal_hop_types(
        &self,
        family: LangFamily,
        value: &HopValue,
        hop: &ChainHop,
    ) -> Vec<HopValue> {
        let (file, scope, base) = (&value.file, value.scope.as_deref(), &value.raw);
        let mut found = Vec::new();
        if hop.called != Some(true) {
            found.extend(self.field_type_through(file, scope, base, &hop.name));
        }
        if hop.called != Some(false) {
            found.extend(if family == LangFamily::JsTs {
                self.ts_fluent_method_return_nominal_type(file, scope, base, &hop.name)
            } else {
                self.method_return_nominal_type(family, file, scope, base, &hop.name)
            });
        }
        found.into_iter().map(|ty| value.with(ty)).collect()
    }

    /// The type of a fluent chain in a language where a method need not write
    /// what it returns (`b.a().a().end()` with `a() { return this }`).
    ///
    /// The evidence is the chain: two or more methods in a row, each declared by
    /// the type the chain is rooted at, none of them writing another return
    /// type. A method that handed out some other object would need that object's
    /// type to declare the next one as well. One such hop is no evidence.
    /// Nothing checks the last hop that way: `b.a().other().end()` is still
    /// answered with the root's type when `other` returns something else unsaid.
    fn untyped_fluent_type(
        &self,
        family: LangFamily,
        file: &str,
        scope: Option<&str>,
        chain: &ReceiverHops,
        binding: Option<&LocalBinding>,
    ) -> Option<String> {
        if !matches!(
            family,
            LangFamily::JsTs | LangFamily::Python | LangFamily::Ruby | LangFamily::Php
        ) || chain.hops.len() < 3
        {
            return None;
        }
        let (readings, 1) = self.chain_root(family, file, scope, chain, binding)? else {
            return None;
        };
        let [HopValue { raw: root, .. }] = readings.as_slice() else {
            return None;
        };
        chain.hops[1..]
            .iter()
            .all(|hop| {
                hop.called != Some(false)
                    && self.method_may_return_its_receiver(family, file, scope, root, &hop.name)
            })
            .then(|| root.clone())
    }

    /// Whether `base` has one `method`, and it writes either no return type or
    /// `base` itself.
    fn method_may_return_its_receiver(
        &self,
        family: LangFamily,
        file: &str,
        scope: Option<&str>,
        base: &str,
        method: &str,
    ) -> bool {
        let declared = match self.type_methods_get(family, base, method) {
            Some(&[(file, symbol)]) => Some((
                self.resolve_path(file).to_string(),
                self.resolve_str(symbol).to_string(),
            )),
            Some(_) => None,
            None => self
                .inherited_method(family, base, method)
                .map(|(file, symbol, _)| (file, symbol)),
        };
        let Some(declared) = declared else {
            return false;
        };
        !self.return_types.contains_key(&declared)
            || self
                .method_return_nominal_type(family, file, scope, base, method)
                .is_some_and(|ty| ty == base)
    }
}

//! Shared byte budgets, structural array-cutting, and declarative tool
//! retry-guidance registry for DevMap CLI and MCP responses.
//!
//! A tool or CLI result that is merely *large* should not cost its caller the
//! answer or flood an agent context window. This crate shortens JSON payloads
//! by cutting eligible arrays, never by dropping keys: every facet of a payload
//! survives, a list keeps a prefix of its elements, its sibling counts
//! (`shown`, `returned`, `hidden`) and truncation flags (`truncated`,
//! `{key}_truncated`, `has_more`) are updated to stay consistent
//! (`shown + hidden == total`), and the payload gains [`TRUNCATION_KEY`]
//! describing what was cut along with tool-accurate `retry_guidance`.
//!
//! Cursor-paginated lists with opaque cursors (or cursors that cannot safely
//! roll back to a kept integer `id`) are never cut and instead fail with a
//! refusal naming `limit`.

use std::collections::HashMap;
use std::io;

use serde_json::{json, Map, Value};

/// Room the JSON-RPC response envelope around a tool result takes: `jsonrpc`,
/// `resultType`, `_meta`, the content block wrapper, and `isError`. The request
/// `id` is measured separately.
pub const ENVELOPE_RESERVE_BYTES: usize = 512;

/// Default maximum compact JSON byte size for a modern MCP tool result
/// (~16k tokens at 4 bytes/token). Both `content[0].text` and
/// `structuredContent` serialize the exact same fitted payload so text-only
/// and structured MCP hosts see identical data within context budgets.
pub const DEFAULT_MCP_RESULT_BYTES: usize = 64 * 1024;

/// Alias for [`DEFAULT_MCP_RESULT_BYTES`], retained for callers referencing the
/// historical text-mirror cap.
pub const TEXT_MIRROR_BYTES: usize = DEFAULT_MCP_RESULT_BYTES;

/// Default maximum byte size for `devmap --json` CLI output when the caller
/// does not pass `--max-json-bytes`.
pub const DEFAULT_CLI_JSON_BYTES: usize = 256 * 1024;

/// The top-level key a cut payload gains, describing the cut.
pub const TRUNCATION_KEY: &str = "result_truncation";

/// Rounds of cutting before a payload is given up on. Each round removes at
/// least the overshoot, so a payload that is still too big after this many has
/// nothing left that cutting a list can shorten.
const MAX_ROUNDS: usize = 64;

/// Bytes each round cuts beyond the overshoot, for the marker it adds and the
/// counts it rewrites.
const MARKER_SLACK_BYTES: usize = 512;

/// Cut lists the marker describes one by one, and the bytes each entry takes.
/// The rest are counted in `arrays_total`.
pub const MARKER_ENTRIES: usize = 64;
const MARKER_ENTRY_BYTES: usize = 96;

/// Declarative narrowing-parameter specification for one MCP tool or CLI
/// command.
///
/// Owned by the transport surface (`devmap-serve` MCP tool definitions or
/// `devmap-cli` command definitions) and passed directly into
/// `devmap-wire-budget` helpers so no surface can cite a parameter (such as
/// `budget` on `devmap_cypher` or `devmap_blast`) that the tool does not
/// accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolBudgetSpec {
    /// Canonical tool or CLI command name.
    pub name: &'static str,
    /// Narrowing parameters or CLI flags accepted by this tool/command.
    pub narrowing_params: &'static [&'static str],
    /// Optional extra explanation for fan-out or special sizing behavior.
    pub note: Option<&'static str>,
}

/// Human-readable retry guidance derived directly from `spec`.
pub fn retry_guidance(spec: Option<&ToolBudgetSpec>) -> String {
    if let Some(spec) = spec {
        let params = spec
            .narrowing_params
            .iter()
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        match (params.is_empty(), spec.note) {
            (false, Some(note)) => format!("{note} Narrow the request using {params}."),
            (false, None) => format!("Narrow the request using {params}."),
            (true, Some(note)) => note.to_string(),
            (true, None) => "Ask for less (a narrower argument or a smaller limit).".to_string(),
        }
    } else {
        "Ask for less (a narrower argument or a smaller limit).".to_string()
    }
}

/// Bytes one token of a caller's `budget` buys, as the query engine charges it.
pub const BYTES_PER_BUDGET_TOKEN: usize = 4;

/// The largest `budget` a request may carry; a refusal never suggests more.
pub const MAX_CALLER_BUDGET_TOKENS: usize = 100_000;

/// [`retry_guidance`] for a payload refused by the limit the caller's own
/// `budget` sets, `needed` bytes long.
///
/// Nothing in such a payload can be cut, so a smaller `budget` only refuses it
/// again. The way out is a larger one, or a narrower question.
fn raise_budget_guidance(spec: Option<&ToolBudgetSpec>, needed: usize) -> String {
    // With room for the attribution a transport adds after this measurement.
    let enough = (needed + ENVELOPE_RESERVE_BYTES).div_ceil(BYTES_PER_BUDGET_TOKEN);
    let Some(spec) = spec.filter(|spec| spec.narrowing_params.contains(&"budget")) else {
        return retry_guidance(spec);
    };
    let others = spec
        .narrowing_params
        .iter()
        .filter(|param| **param != "budget")
        .map(|param| format!("`{param}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let raise = if enough <= MAX_CALLER_BUDGET_TOKENS {
        format!("Raise `budget` to {enough} or more; a smaller `budget` is refused the same way")
    } else {
        "No `budget` is large enough".to_string()
    };
    match (others.is_empty(), spec.note) {
        (true, None) => format!("{raise}."),
        (false, None) => format!("{raise}. Or ask for less with {others}."),
        (true, Some(note)) => format!("{raise}. {note}"),
        (false, Some(note)) => format!("{raise}. Or ask for less with {others}. {note}"),
    }
}

/// Format a hard refusal for a response that exceeds `limit` bytes and cannot
/// be shortened, citing the tool's real narrowing parameters from `spec` while
/// preserving `tool` (such as a `waylode_codeintel_*` alias) as the reported
/// tool name.
pub fn format_oversized_refusal(
    tool: &str,
    spec: Option<&ToolBudgetSpec>,
    measured: usize,
    limit: usize,
) -> String {
    let guidance = retry_guidance(spec);
    format!(
        "{tool} produced {measured} bytes, over the {limit}-byte limit on a single result. \
         Nothing is being sent: this server refuses to write a frame larger than it would agree \
         to read, and a truncated answer is worse than none because a cut list reads exactly like \
         a complete one. {guidance}"
    )
}

/// What a JSON-RPC response with request `id` may spend on one tool result,
/// given the transport's `max_frame_bytes`.
pub fn tool_budget_for_frame(max_frame_bytes: usize, id: &Value) -> usize {
    let id_bytes = serde_json::to_string(id).map_or(0, |text| text.len());
    max_frame_bytes.saturating_sub(id_bytes + ENVELOPE_RESERVE_BYTES)
}

/// Bytes `text` takes as a JSON string, quotes included.
///
/// The frame is measured on the wire, where a quote, a backslash or a control
/// character grows two to six times. A budget on raw length is not a budget.
pub fn escaped_len(text: &str) -> usize {
    2 + text.bytes().map(byte_cost).sum::<usize>()
}

/// Bytes one byte of text takes inside a JSON string, as `serde_json` writes
/// it: a quote, a backslash and the named control characters take two, any
/// other control character six, everything else (every byte of a multi-byte
/// character included) one.
fn byte_cost(byte: u8) -> usize {
    match byte {
        b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
        0..=0x1f => 6,
        _ => 1,
    }
}

/// [`byte_cost`] summed over the bytes of one character.
fn char_cost(character: char) -> usize {
    if character.is_ascii() {
        byte_cost(character as u8)
    } else {
        character.len_utf8()
    }
}

/// The longest prefix of `text`, ending on a character boundary, that takes at
/// most `budget` bytes inside a JSON string.
pub fn escaped_prefix(text: &str, budget: usize) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += char_cost(character);
        if used > budget {
            return &text[..index];
        }
    }
    text
}

/// What an MCP tool result is sent as.
#[derive(Debug, Clone, PartialEq)]
pub struct Fitted {
    /// The text block: compact JSON identical to `structured` in modern mode.
    pub text: String,
    /// `structuredContent`, present in modern mode only.
    pub structured: Option<Value>,
}

/// Fit `payload` into `budget` wire bytes without tool-specific retry guidance.
///
/// Equivalent to `fit_for_tool(None, modern, payload, budget)`.
pub fn fit(modern: bool, payload: Value, budget: usize) -> Result<Fitted, String> {
    fit_for_tool(None, modern, payload, budget)
}

/// Fit `payload` into `budget` wire bytes for `tool`, using
/// [`DEFAULT_MCP_RESULT_BYTES`] as the default single-copy payload limit in
/// modern mode.
///
/// * **Legacy** (`modern` false): the text is the only copy and gets the whole
///   budget; it is shortened only as far as cutting the payload requires.
/// * **Modern** (`modern` true): a single canonical `Value` is fitted to
///   [`DEFAULT_MCP_RESULT_BYTES`] (and to `budget` across both wire copies),
///   and both `text` and `structuredContent` are rendered from that same fitted
///   value.
///
/// `Err` is the message of a tool execution error: the payload is too large and
/// holds no list left to cut, or what is left is a page (a list beside a
/// `next_cursor`) whose cursor cannot follow a cut.
pub fn fit_for_tool(
    spec: Option<&ToolBudgetSpec>,
    modern: bool,
    payload: Value,
    budget: usize,
) -> Result<Fitted, String> {
    fit_for_tool_with_limit(spec, modern, payload, budget, DEFAULT_MCP_RESULT_BYTES)
}

/// Fit `payload` for `tool` under both a total `wire_budget` (counting both
/// wire copies in modern mode) and a single-copy `payload_limit` (compact JSON
/// bytes in modern mode).
///
/// Both `content[0].text` and `structuredContent` are always rendered from the
/// exact same fitted `Value`. If the payload cannot be shortened to the active
/// limit, returns `Err` with a tool-accurate refusal message rather than an
/// empty text stub.
pub fn fit_for_tool_with_limit(
    spec: Option<&ToolBudgetSpec>,
    modern: bool,
    payload: Value,
    wire_budget: usize,
    payload_limit: usize,
) -> Result<Fitted, String> {
    let compact = serde_json::to_string(&payload)
        .map_err(|error| format!("result could not be serialized: {error}"))?;
    if !modern {
        if escaped_len(&compact) <= wire_budget {
            return Ok(Fitted {
                text: compact,
                structured: None,
            });
        }
        let original = compact.len();
        drop(compact);
        let cut = truncate(spec, payload, original, wire_budget, escaped_compact_len)
            .map_err(|refusal| refusal_message(spec, &refusal, original, wire_budget, false))?;
        return Ok(Fitted {
            text: to_compact(&cut)?,
            structured: None,
        });
    }

    let original = compact.len();
    let initial_wire = escaped_len(&compact) + original;
    if original <= payload_limit && initial_wire <= wire_budget {
        return Ok(Fitted {
            text: compact,
            structured: Some(payload),
        });
    }
    drop(compact);

    // When `wire_budget / 2 <= payload_limit`, fitting `modern_wire_len <=
    // wire_budget` automatically implies `compact_len < wire_budget / 2 <=
    // payload_limit` (since `escaped_compact_len(v) > compact_len(v)`), and
    // keeps any refusal message citing `wire_budget`. Otherwise fit the single
    // canonical payload to `payload_limit` first, then enforce `wire_budget`
    // in case JSON escaping pushes the combined wire size over the frame cap.
    let mut fitted = payload;
    if payload_limit < wire_budget / 2 && compact_len(&fitted) > payload_limit {
        fitted = truncate(spec, fitted, original, payload_limit, compact_len)
            .map_err(|refusal| refusal_message(spec, &refusal, original, payload_limit, true))?;
    }
    if modern_wire_len(&fitted) > wire_budget {
        fitted = truncate(spec, fitted, original, wire_budget, modern_wire_len)
            .map_err(|refusal| refusal_message(spec, &refusal, original, wire_budget, false))?;
    }

    Ok(Fitted {
        text: to_compact(&fitted)?,
        structured: Some(fitted),
    })
}

/// Combined wire size of a single canonical `Value` sent in both
/// `content[0].text` (as a JSON-escaped string) and `structuredContent`.
fn modern_wire_len(value: &Value) -> usize {
    escaped_compact_len(value) + compact_len(value)
}

/// Fit a single compact JSON value (such as `devmap --json` CLI output) into
/// `max_bytes`.
///
/// If the compact serialized JSON is already within `max_bytes`, returns
/// `payload` untouched. Otherwise trims eligible arrays, updates sibling
/// counts/flags (`shown`, `returned`, `hidden`, `truncated`), and attaches
/// `result_truncation` with `retry_guidance`.
pub fn fit_json(
    spec: Option<&ToolBudgetSpec>,
    payload: Value,
    max_bytes: usize,
) -> Result<Value, String> {
    let original = compact_len(&payload);
    if original <= max_bytes {
        return Ok(payload);
    }
    truncate(spec, payload, original, max_bytes, compact_len)
        .map_err(|refusal| refusal_message(spec, &refusal, original, max_bytes, true))
}

fn to_compact(value: &Value) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| format!("result could not be serialized: {error}"))
}

/// Counts what is written, keeping nothing.
struct Counter(usize);

impl io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// [`Counter`], counting each byte as it costs inside a JSON string.
struct EscapedCounter(usize);

impl io::Write for EscapedCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.iter().map(|byte| byte_cost(*byte)).sum::<usize>();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The compact serialized size of `value`.
pub fn compact_len(value: &Value) -> usize {
    let mut counter = Counter(0);
    // A `Value` always serializes; the counter cannot fail.
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// The size of `value`'s compact text as a JSON string on the wire.
pub fn escaped_compact_len(value: &Value) -> usize {
    let mut counter = EscapedCounter(2);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// One list that was cut, for the `arrays` member of [`TRUNCATION_KEY`].
struct Cut {
    pointer: String,
    kept: usize,
    total: usize,
}

/// The lists cut so far, in the order they were first cut, indexed by pointer
/// so recording a cut of a list already cut is a lookup, not a scan.
#[derive(Default)]
struct Cuts {
    list: Vec<Cut>,
    index: HashMap<String, usize>,
}

impl Cuts {
    fn record(&mut self, pointer: &str, kept: usize, total: usize) {
        match self.index.get(pointer) {
            Some(at) => self.list[*at].kept = kept,
            None => {
                self.index.insert(pointer.to_string(), self.list.len());
                self.list.push(Cut {
                    pointer: pointer.to_string(),
                    kept,
                    total,
                });
            }
        }
    }
}

/// `payload` with lists cut until `measure(payload) <= limit`.
fn truncate(
    spec: Option<&ToolBudgetSpec>,
    mut payload: Value,
    original: usize,
    limit: usize,
    measure: fn(&Value) -> usize,
) -> Result<Value, Refusal> {
    let mut cuts = Cuts::default();
    let mut paged_left_alone = false;
    for _ in 0..MAX_ROUNDS {
        let size = measure(&payload);
        if size <= limit {
            return Ok(payload);
        }
        let mut cut_any = false;
        // The overshoot is in `measure`'s bytes, which count the payload twice
        // and escaped; `cut_list` counts plain ones. Compared as they are, one
        // long list falls short and the short lists beside it are cut to nothing.
        let mut need = ((size - limit) * compact_len(&payload)).div_ceil(size) + MARKER_SLACK_BYTES;
        for (floor, min_len) in [(1, 2), (0, 1)] {
            let (lists, left_alone) = cuttable_lists(&payload, min_len, floor);
            paged_left_alone |= left_alone;
            if floor == 1 {
                need += MARKER_ENTRY_BYTES * lists.len().min(MARKER_ENTRIES);
            }
            for pointer in lists {
                if need == 0 {
                    break;
                }
                let removed = cut_list(&mut payload, &pointer, need, floor, &mut cuts);
                cut_any |= removed > 0;
                need = need.saturating_sub(removed);
            }
            if need == 0 {
                break;
            }
        }
        if !cut_any {
            break;
        }
        describe_cuts(spec, &mut payload, limit, original, &cuts.list);
    }
    if measure(&payload) <= limit {
        return Ok(payload);
    }
    Err(if paged_left_alone {
        Refusal::Paged
    } else {
        Refusal::NothingToCut
    })
}

/// Why a payload could not be brought under its budget.
enum Refusal {
    /// It holds no list left to cut.
    NothingToCut,
    /// What remains is a page whose cursor cannot be kept honest across a cut.
    Paged,
}

/// The message of the tool execution error for a payload that cannot be cut
/// down: what it weighs, what it may, and what the caller can do. `raisable` is
/// whether a larger `budget` lifts the limit, which it never does for the
/// frame's own.
fn refusal_message(
    spec: Option<&ToolBudgetSpec>,
    refusal: &Refusal,
    original: usize,
    budget: usize,
    raisable: bool,
) -> String {
    let prefix = match spec {
        Some(spec) => format!("{} result", spec.name),
        None => "tool result".to_string(),
    };
    let guidance = if raisable {
        raise_budget_guidance(spec, original)
    } else {
        retry_guidance(spec)
    };
    match refusal {
        Refusal::NothingToCut => {
            format!(
                "{prefix} is {original} bytes and cannot be shortened to its {budget} byte \
                 budget: it holds no list left to cut. {guidance}"
            )
        }
        Refusal::Paged => format!(
            "{prefix} is {original} bytes, over its {budget} byte budget, and it is a page whose \
             cursor cannot be moved without skipping rows, so it is not cut. {guidance}"
        ),
    }
}

/// Whether the cursor beside a list can follow a cut of it: numeric, with an
/// integer `id` on every element, so it can be moved to the last kept one.
fn cursor_can_follow(cursor: &Value, items: &[Value]) -> bool {
    (cursor.is_i64() || cursor.is_u64()) && has_row_ids(items)
}

/// Whether a list is a list of rows, each with an integer `id`.
fn has_row_ids(items: &[Value]) -> bool {
    !items.is_empty()
        && items
            .iter()
            .all(|item| item.get("id").is_some_and(Value::is_i64))
}

/// Whether `value` contains any array with at least `min_len` elements.
fn has_array_at_least(value: &Value, min_len: usize) -> bool {
    match value {
        Value::Array(items) if items.len() >= min_len => true,
        Value::Array(items) => items.iter().any(|item| has_array_at_least(item, min_len)),
        Value::Object(members) => members
            .values()
            .any(|item| has_array_at_least(item, min_len)),
        _ => false,
    }
}

/// JSON pointers to the lists with at least `min_len` elements that are not
/// inside another such list, largest (by serialized bytes) first, and whether a
/// list was left out because it is a page whose cursor cannot follow a cut.
fn cuttable_lists(root: &Value, min_len: usize, floor: usize) -> (Vec<String>, bool) {
    struct Walk {
        min_len: usize,
        floor: usize,
        found: Vec<(usize, String)>,
        left_alone: bool,
    }
    fn walk(value: &Value, pointer: &mut String, state: &mut Walk) {
        match value {
            // Not descended into: cutting it shortens whatever is inside.
            Value::Array(items) if items.len() >= state.min_len => {
                state.found.push((compact_len(value), pointer.clone()));
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let mark = pointer.len();
                    pointer.push('/');
                    pointer.push_str(&index.to_string());
                    walk(item, pointer, state);
                    pointer.truncate(mark);
                }
            }
            Value::Object(members) => {
                let cursor = members.get("next_cursor");
                // A cursor names the last row of one list. With two lists whose
                // rows both carry ids it cannot be told which, and moving it for
                // one would skip rows of the other's page: neither is cut.
                let id_lists = members
                    .values()
                    .filter(|member| matches!(member, Value::Array(items) if has_row_ids(items)))
                    .count();
                let cursor_followable = cursor.is_some_and(|c| {
                    state.floor >= 1 && id_lists == 1 && (c.is_i64() || c.is_u64())
                });
                if cursor.is_some() && !cursor_followable {
                    // Any non-followable `next_cursor` (such as a structured
                    // `BlastBandCursor`, an opaque token, or a numeric cursor
                    // without a unique direct id-bearing list) protects every
                    // array in its subtree so trimming nested lists like
                    // `layers.items` or `layers.items[*].nodes` cannot drift
                    // from `next_cursor`.
                    if members.iter().any(|(key, item)| {
                        !(pointer.is_empty() && key == TRUNCATION_KEY)
                            && has_array_at_least(item, state.min_len)
                    }) {
                        state.left_alone = true;
                    }
                    return;
                }
                for (key, item) in members {
                    if pointer.is_empty() && key == TRUNCATION_KEY {
                        continue;
                    }
                    if let (Value::Array(items), Some(cursor)) = (item, cursor) {
                        if items.len() >= state.min_len
                            && !(state.floor >= 1
                                && id_lists <= 1
                                && cursor_can_follow(cursor, items))
                        {
                            state.left_alone = true;
                            continue;
                        }
                    }
                    let mark = pointer.len();
                    pointer.push('/');
                    pointer.push_str(&key.replace('~', "~0").replace('/', "~1"));
                    walk(item, pointer, state);
                    pointer.truncate(mark);
                }
            }
            _ => {}
        }
    }
    let mut state = Walk {
        min_len,
        floor,
        found: Vec::new(),
        left_alone: false,
    };
    walk(root, &mut String::new(), &mut state);
    state.found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    (
        state
            .found
            .into_iter()
            .map(|(_, pointer)| pointer)
            .collect(),
        state.left_alone,
    )
}

/// Whether `items` is an `EvidencePack`-style `files` array whose parent
/// `shown`/`hidden`/`total` counters count nested `units` entries rather than
/// file entries.
fn is_unit_counted_files(key: &str, items: &[Value]) -> bool {
    key == "files"
        && !items.is_empty()
        && items
            .iter()
            .all(|item| item.get("units").is_some_and(Value::is_array))
}

fn sum_file_units(items: &[Value]) -> usize {
    items
        .iter()
        .filter_map(|item| item.get("units").and_then(Value::as_array))
        .map(Vec::len)
        .sum()
}

/// Update generic unprefixed `shown`, `returned`, and `hidden` counters on
/// `parent`. Keeps `shown + hidden == total` when numeric `total` is present,
/// or increments `hidden` by `dropped` otherwise.
fn update_generic_counts(parent: &mut Map<String, Value>, kept: usize, dropped: usize) {
    for count in ["shown", "returned"] {
        if parent.get(count).is_some_and(Value::is_number) {
            parent.insert(count.into(), json!(kept));
        }
    }
    if parent.get("hidden").is_some_and(Value::is_number) {
        let new_hidden = if let Some(total) = parent.get("total").and_then(Value::as_u64) {
            total.saturating_sub(kept as u64)
        } else {
            let prev_hidden = parent.get("hidden").and_then(Value::as_u64).unwrap_or(0);
            prev_hidden.saturating_add(dropped as u64)
        };
        parent.insert("hidden".into(), json!(new_hidden));
    }
}

/// Update numeric `{key}_shown`, `{key}_returned`, `{key}_hidden`, and
/// `{key}_truncated` counters on `parent` when present. Returns `true` if the
/// cut array owns any numeric prefixed counter (so generic unprefixed counters
/// must not be clobbered).
fn update_prefixed_counts(
    parent: &mut Map<String, Value>,
    key: &str,
    keep: usize,
    dropped: usize,
) -> bool {
    let key_shown = format!("{key}_shown");
    let key_returned = format!("{key}_returned");
    let key_hidden = format!("{key}_hidden");
    let key_total = format!("{key}_total");
    let key_truncated = format!("{key}_truncated");

    let has_prefixed = [&key_shown, &key_returned, &key_hidden, &key_truncated]
        .iter()
        .any(|field| parent.get(*field).is_some_and(Value::is_number));
    if !has_prefixed {
        return false;
    }

    for field in [&key_shown, &key_returned] {
        if parent.get(field).is_some_and(Value::is_number) {
            parent.insert(field.clone(), json!(keep));
        }
    }
    if parent.get(&key_hidden).is_some_and(Value::is_number) {
        let new_hidden = if let Some(total) = parent.get(&key_total).and_then(Value::as_u64) {
            total.saturating_sub(keep as u64)
        } else {
            let prev_hidden = parent.get(&key_hidden).and_then(Value::as_u64).unwrap_or(0);
            prev_hidden.saturating_add(dropped as u64)
        };
        parent.insert(key_hidden, json!(new_hidden));
    }
    if parent.get(&key_truncated).is_some_and(Value::is_number) {
        let prev_truncated = parent
            .get(&key_truncated)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        parent.insert(
            key_truncated,
            json!(prev_truncated.saturating_add(dropped as u64)),
        );
    }
    true
}

/// When `cuttable_lists` descends into `/files/<idx>/units` (for instance, a
/// single-file `EvidencePack`), reconcile the ancestor `EvidencePack`'s
/// unit-counted `shown`/`returned`/`hidden` and `truncated` fields.
fn reconcile_evidence_pack_ancestor(root: &mut Value, parent_pointer: &str, dropped_units: usize) {
    let Some((files_pointer, index_str)) = parent_pointer.rsplit_once('/') else {
        return;
    };
    if index_str.is_empty() || !index_str.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }
    let Some((ancestor_pointer, array_key)) = files_pointer.rsplit_once('/') else {
        return;
    };
    if array_key != "files" {
        return;
    }
    let Some(Value::Object(ancestor)) = root.pointer_mut(ancestor_pointer) else {
        return;
    };
    let Some(Value::Array(files)) = ancestor.get("files") else {
        return;
    };
    if !is_unit_counted_files("files", files) {
        return;
    }
    let kept_units = sum_file_units(files);
    update_generic_counts(ancestor, kept_units, dropped_units);
    if ancestor.get("truncated").is_some_and(Value::is_boolean) {
        ancestor.insert("truncated".into(), json!(true));
    }
}

/// Cut the list at `pointer` to the longest prefix that removes at least
/// `overshoot` bytes (or down to `floor` elements), and bring its parent's
/// counts (`shown`, `returned`, `hidden`, `{key}_*`) and flags into line.
/// Returns the bytes removed.
fn cut_list(
    root: &mut Value,
    pointer: &str,
    overshoot: usize,
    floor: usize,
    cuts: &mut Cuts,
) -> usize {
    let (parent_pointer, raw_key) = pointer.rsplit_once('/').unwrap_or(("", pointer));
    let key = raw_key.replace("~1", "/").replace("~0", "~");

    let Some(Value::Array(items)) = root.pointer_mut(pointer) else {
        return 0;
    };
    let before = items.len();
    let mut keep = before;
    let mut removed = 0;
    while keep > floor && removed < overshoot {
        keep -= 1;
        removed += compact_len(&items[keep]) + 1;
    }
    let unit_counted_files = is_unit_counted_files(&key, items);
    let (kept_units, dropped_units) = if unit_counted_files {
        (
            sum_file_units(&items[..keep]),
            sum_file_units(&items[keep..]),
        )
    } else {
        (keep, before - keep)
    };
    items.truncate(keep);
    let last_id = items
        .last()
        .and_then(|item| item.get("id"))
        .and_then(Value::as_i64);

    cuts.record(pointer, keep, before);

    let removed_bytes = removed;
    if keep == before {
        return removed_bytes;
    }
    let dropped = before - keep;
    if let Some(Value::Object(parent)) = root.pointer_mut(parent_pointer) {
        if !update_prefixed_counts(parent, &key, keep, dropped) {
            if unit_counted_files {
                update_generic_counts(parent, kept_units, dropped_units);
            } else if parent.get("reads").is_some_and(Value::is_array)
                && parent.get("writes").is_some_and(Value::is_array)
            {
                if key == "reads" || key == "writes" {
                    let reads_len = parent
                        .get("reads")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let writes_len = parent
                        .get("writes")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    update_generic_counts(parent, reads_len + writes_len, dropped);
                }
            } else if parent.get("unused_exports").is_some_and(Value::is_array)
                && parent.get("active_exports").is_some_and(Value::is_array)
            {
                // `devmap_workspace_dead`: `shown` is the sum of both export lists.
                if key == "unused_exports" || key == "active_exports" {
                    let unused_len = parent
                        .get("unused_exports")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let active_len = parent
                        .get("active_exports")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    update_generic_counts(parent, unused_len + active_len, dropped);
                }
            } else {
                let array_count = parent.values().filter(|value| value.is_array()).count();
                if array_count <= 1 || matches!(key.as_str(), "items" | "subsystems") {
                    update_generic_counts(parent, keep, dropped);
                }
            }
        }
        // Flags that already say "more exists" say it now, whatever they said.
        for flag in ["truncated".to_string(), format!("{key}_truncated")] {
            if parent.get(&flag).is_some_and(Value::is_boolean) {
                parent.insert(flag, json!(true));
            }
        }
        // A cursor says where the next page starts, and the rows this cut dropped
        // are the next page's first, so a numeric cursor naming the last row of the
        // page is moved back to the last row that is left.
        if let (Some(id), Some(cursor)) = (last_id, parent.get_mut("next_cursor")) {
            *cursor = json!(id);
            for flag in ["has_more", "truncated"] {
                if parent.get(flag).is_some_and(Value::is_boolean) {
                    parent.insert(flag.into(), json!(true));
                }
            }
        }
    }
    if key == "units" {
        reconcile_evidence_pack_ancestor(root, parent_pointer, dropped);
    }
    removed_bytes
}

/// Write [`TRUNCATION_KEY`] and the top-level `truncated` flag.
///
/// `arrays` lists the first [`MARKER_ENTRIES`] cut lists; `arrays_total` is how
/// many were cut, so a long list of cuts is a counted sample, not a silent one.
fn describe_cuts(
    spec: Option<&ToolBudgetSpec>,
    payload: &mut Value,
    limit: usize,
    original: usize,
    cuts: &[Cut],
) {
    let Value::Object(root) = payload else {
        return;
    };
    let arrays: Vec<Value> = cuts
        .iter()
        .take(MARKER_ENTRIES)
        .map(|cut| json!({ "pointer": cut.pointer, "kept": cut.kept, "total": cut.total }))
        .collect();
    root.insert(
        TRUNCATION_KEY.into(),
        json!({
            "budget_bytes": limit,
            "original_bytes": original,
            "arrays": arrays,
            "arrays_total": cuts.len(),
            "retry_guidance": retry_guidance(spec),
        }),
    );
    set_truncated(root);
}

fn set_truncated(root: &mut Map<String, Value>) {
    if root.get("truncated").is_none_or(Value::is_boolean) {
        root.insert("truncated".into(), json!(true));
    }
    if root.get("complete").is_some_and(Value::is_boolean) {
        root.insert("complete".into(), json!(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(count: usize, size: usize) -> Vec<Value> {
        (0..count)
            .map(|id| json!({ "id": id + 1, "blob": "r".repeat(size) }))
            .collect()
    }

    fn wire(fitted: &Fitted) -> usize {
        escaped_len(&fitted.text) + fitted.structured.as_ref().map_or(0, compact_len)
    }

    const SEARCH_SPEC: ToolBudgetSpec = ToolBudgetSpec {
        name: "devmap_search",
        narrowing_params: &["budget", "paths", "languages", "kinds"],
        note: None,
    };

    const CYPHER_SPEC: ToolBudgetSpec = ToolBudgetSpec {
        name: "devmap_cypher",
        narrowing_params: &["limit"],
        note: None,
    };

    const BLAST_SPEC: ToolBudgetSpec = ToolBudgetSpec {
        name: "devmap_blast",
        narrowing_params: &["depth"],
        note: None,
    };

    const STATUS_SPEC: ToolBudgetSpec = ToolBudgetSpec {
        name: "devmap_status",
        narrowing_params: &["summary"],
        note: None,
    };

    const NEIGHBORS_SPEC: ToolBudgetSpec = ToolBudgetSpec {
        name: "devmap_neighbors",
        narrowing_params: &["budget", "targets", "depth", "min_confidence", "min_rung"],
        note: Some(
            "devmap_neighbors spends its budget once per target and once per direction, so the \
             number you passed was multiplied by up to 32; lower `budget`, or ask about fewer \
             targets.",
        ),
    };

    const ROUTES_CLI_SPEC: ToolBudgetSpec = ToolBudgetSpec {
        name: "routes",
        narrowing_params: &["--filter", "--max-json-bytes"],
        note: None,
    };

    #[test]
    fn trimming_flips_existing_complete_flag_to_false() {
        let payload = json!({
            "change": "cmd/manvi/refresh.go:307",
            "impacted": rows(20, 200),
            "complete": true,
        });
        let trimmed = fit_json(Some(&BLAST_SPEC), payload, 1200).expect("must fit");
        assert_eq!(trimmed["truncated"], json!(true));
        assert_eq!(trimmed["complete"], json!(false));
        assert!(trimmed[TRUNCATION_KEY].is_object());
    }

    #[test]
    fn shown_plus_hidden_equals_total_after_trimming() {
        let payload = json!({
            "items": rows(60, 1000),
            "shown": 60,
            "hidden": 40,
            "total": 100,
            "truncated": true,
        });
        let fitted = fit_for_tool(Some(&SEARCH_SPEC), true, payload, 25_000).unwrap();
        let structured = fitted.structured.unwrap();
        let kept = structured["items"].as_array().unwrap().len() as u64;
        assert!(kept < 60, "expected items to be trimmed");
        assert_eq!(structured["shown"].as_u64().unwrap(), kept);
        assert_eq!(structured["total"].as_u64().unwrap(), 100);
        assert_eq!(
            structured["shown"].as_u64().unwrap() + structured["hidden"].as_u64().unwrap(),
            structured["total"].as_u64().unwrap(),
            "shown + hidden must equal total: {structured}"
        );
        assert_eq!(structured["truncated"], true);
    }

    #[test]
    fn hidden_recalculates_when_total_is_absent() {
        let payload = json!({
            "items": rows(40, 1000),
            "shown": 40,
            "hidden": 5,
            "truncated": false,
        });
        let fitted = fit_json(Some(&SEARCH_SPEC), payload, 12_000).unwrap();
        let kept = fitted["items"].as_array().unwrap().len() as u64;
        assert!(kept < 40);
        assert_eq!(fitted["shown"].as_u64().unwrap(), kept);
        assert_eq!(fitted["hidden"].as_u64().unwrap(), 5 + (40 - kept));
        assert_eq!(fitted["truncated"], true);
    }

    #[test]
    fn modern_mode_unifies_text_and_structured_within_64kib_default() {
        // 400+ KiB payload with a cuttable `items` array.
        let payload = json!({
            "ok": true,
            "items": rows(110, 4_000),
            "shown": 110,
            "hidden": 0,
            "total": 110,
            "truncated": false,
        });
        assert!(compact_len(&payload) > 400 * 1024);
        let fitted =
            fit_for_tool(Some(&SEARCH_SPEC), true, payload, 4 * 1024 * 1024 - 1000).unwrap();
        assert!(
            fitted.text.len() <= DEFAULT_MCP_RESULT_BYTES,
            "text was {} bytes (limit {DEFAULT_MCP_RESULT_BYTES})",
            fitted.text.len()
        );
        let parsed_text: Value = serde_json::from_str(&fitted.text).unwrap();
        let structured = fitted.structured.unwrap();
        assert_eq!(
            parsed_text, structured,
            "content[0].text and structuredContent must serialize the exact same fitted payload"
        );
        assert!(compact_len(&structured) <= DEFAULT_MCP_RESULT_BYTES);
        assert!(structured["items"].as_array().unwrap().len() < 110);
        assert_eq!(structured["truncated"], true);
        assert!(structured[TRUNCATION_KEY].is_object());
    }

    #[test]
    fn modern_mode_refuses_uncuttable_or_opaque_cursor_payloads_without_stub() {
        // 300+ KiB payload with an opaque string `next_cursor`.
        let paged = json!({
            "has_more": true,
            "next_cursor": "opaque-cursor-token",
            "returned": 80,
            "items": rows(80, 4_000),
        });
        assert!(compact_len(&paged) > 300 * 1024);
        let paged_err = fit_for_tool(Some(&SEARCH_SPEC), true, paged, 4 * 1024 * 1024)
            .expect_err("opaque cursor payload over 64 KiB must return Err, not a text stub");
        assert!(paged_err.contains("`budget`"), "{paged_err}");
        assert!(paged_err.contains("`paths`"), "{paged_err}");
        assert!(!paged_err.contains("`limit`"), "{paged_err}");
        assert!(!paged_err.contains("read structuredContent"), "{paged_err}");

        // 300 KiB payload with no cuttable arrays.
        let uncuttable = json!({
            "verdict": "fail",
            "giant": "z".repeat(310 * 1024),
        });
        let uncuttable_err = fit_for_tool(Some(&SEARCH_SPEC), true, uncuttable, 4 * 1024 * 1024)
            .expect_err("uncuttable payload over 64 KiB must return Err, not a text stub");
        assert!(uncuttable_err.contains("`budget`"), "{uncuttable_err}");
        assert!(uncuttable_err.contains("`paths`"), "{uncuttable_err}");
        assert!(
            !uncuttable_err.contains("read structuredContent"),
            "{uncuttable_err}"
        );
    }

    #[test]
    fn explicit_payload_limit_allows_larger_unified_responses_within_wire_budget() {
        let payload = json!({
            "items": rows(60, 4_000),
            "shown": 60,
            "hidden": 0,
            "total": 60,
            "truncated": false,
        });
        // Explicit 160 KiB payload limit inside an 8 MiB wire budget.
        let explicit_limit = 160 * 1024;
        let wire_budget = 8 * 1024 * 1024 - ENVELOPE_RESERVE_BYTES;
        let fitted = fit_for_tool_with_limit(
            Some(&SEARCH_SPEC),
            true,
            payload,
            wire_budget,
            explicit_limit,
        )
        .unwrap();
        assert!(wire(&fitted) <= wire_budget);
        let parsed_text: Value = serde_json::from_str(&fitted.text).unwrap();
        let structured = fitted.structured.unwrap();
        assert_eq!(parsed_text, structured);
        assert!(fitted.text.len() > DEFAULT_MCP_RESULT_BYTES);
        assert!(fitted.text.len() <= explicit_limit);
    }

    #[test]
    fn opaque_cursor_page_is_refused_with_limit_guidance() {
        for (has_more, cursor) in [
            (json!(true), json!("opaque")),
            (json!(false), json!("opaque")),
            (json!(false), Value::Null),
        ] {
            let tasks = json!({
                "has_more": has_more,
                "next_cursor": cursor,
                "returned": 40,
                "tasks": rows(40, 2000),
            });
            for modern in [true, false] {
                let message = fit(modern, tasks.clone(), 20_000)
                    .expect_err("opaque cursor page must be refused");
                assert!(message.contains("smaller limit"), "{message}");
                assert!(message.contains("20000"), "{message}");
            }
        }
    }

    #[test]
    fn numeric_cursor_rolls_back_to_last_kept_row() {
        let payload = json!({
            "returned": 50,
            "truncated": false,
            "next_cursor": 50,
            "events": rows(50, 2000),
        });
        let structured = fit(true, payload, 30_000).unwrap().structured.unwrap();
        let kept = structured["events"].as_array().unwrap();
        assert_eq!(structured["next_cursor"], kept.last().unwrap()["id"]);
        assert_eq!(structured["truncated"], true);
    }

    #[test]
    fn tool_retry_guidance_cites_real_parameters() {
        let cypher = json!({ "rows": rows(50, 1000), "shown": 50, "total": 50 });
        let trimmed = fit_for_tool(Some(&CYPHER_SPEC), true, cypher, 15_000)
            .unwrap()
            .structured
            .unwrap();
        let guidance = trimmed[TRUNCATION_KEY]["retry_guidance"].as_str().unwrap();
        assert!(guidance.contains("`limit`"), "{guidance}");
        assert!(!guidance.contains("`budget`"), "{guidance}");

        let blast_refusal =
            format_oversized_refusal("devmap_blast", Some(&BLAST_SPEC), 9_000_000, 8_388_608);
        assert!(blast_refusal.contains("`depth`"), "{blast_refusal}");
        assert!(!blast_refusal.contains("`budget`"), "{blast_refusal}");

        let status_refusal =
            format_oversized_refusal("devmap_status", Some(&STATUS_SPEC), 9_000_000, 8_388_608);
        assert!(status_refusal.contains("`summary`"), "{status_refusal}");

        let neighbors_refusal = format_oversized_refusal(
            "devmap_neighbors",
            Some(&NEIGHBORS_SPEC),
            9_000_000,
            8_388_608,
        );
        assert!(
            neighbors_refusal.contains("per target"),
            "{neighbors_refusal}"
        );
        assert!(
            neighbors_refusal.contains("`budget`"),
            "{neighbors_refusal}"
        );

        // Alias tool names are preserved in the refusal text while using the
        // canonical descriptor's guidance.
        let alias_refusal = format_oversized_refusal(
            "waylode_codeintel_neighbors",
            Some(&NEIGHBORS_SPEC),
            9_000_000,
            8_388_608,
        );
        assert!(
            alias_refusal.starts_with("waylode_codeintel_neighbors produced"),
            "{alias_refusal}"
        );
        assert!(alias_refusal.contains("per target"), "{alias_refusal}");
        assert!(alias_refusal.contains("`budget`"), "{alias_refusal}");

        // Generic fallback when no spec is supplied.
        let generic = retry_guidance(None);
        assert!(generic.contains("Ask for less"), "{generic}");
    }

    #[test]
    fn fit_json_bounds_single_copy_cli_output() {
        let payload = json!({
            "routes": rows(80, 500),
            "shown": 80,
            "hidden": 0,
            "total": 80,
            "truncated": false,
        });
        let fitted = fit_json(Some(&ROUTES_CLI_SPEC), payload, 8_000).unwrap();
        assert!(compact_len(&fitted) <= 8_000);
        let kept = fitted["routes"].as_array().unwrap().len() as u64;
        assert_eq!(fitted["shown"].as_u64().unwrap(), kept);
        assert_eq!(fitted["hidden"].as_u64().unwrap(), 80 - kept);
        assert_eq!(fitted["truncated"], true);
        let guidance = fitted[TRUNCATION_KEY]["retry_guidance"].as_str().unwrap();
        assert!(guidance.contains("`--filter`"), "{guidance}");
        assert!(guidance.contains("`--max-json-bytes`"), "{guidance}");
    }

    #[test]
    fn wire_size_never_exceeds_budget_across_split_points() {
        for count in [2, 3, 7, 64, 200] {
            for budget in [3_000, 10_000, 100_000] {
                let payload = json!({
                    "items": rows(count, 700),
                    "shown": count,
                    "hidden": 0,
                    "total": count,
                    "truncated": false,
                });
                match fit_for_tool(Some(&SEARCH_SPEC), true, payload, budget) {
                    Ok(fitted) => {
                        assert!(wire(&fitted) <= budget, "{count} rows, {budget}");
                        let structured = fitted.structured.unwrap();
                        let shown = structured["shown"].as_u64().unwrap();
                        let hidden = structured["hidden"].as_u64().unwrap();
                        assert_eq!(shown + hidden, count as u64);
                    }
                    Err(message) => assert!(message.contains("budget"), "{message}"),
                }
            }
        }
    }

    #[test]
    fn access_and_writers_compact_payloads_trim_without_items_array() {
        const ACCESS_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_access",
            narrowing_params: &["budget", "depth", "limit"],
            note: None,
        };
        const WRITERS_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_writers",
            narrowing_params: &["budget", "depth", "limit"],
            note: None,
        };

        let access_payload = json!({
            "target": "Counter",
            "resolution": "Available",
            "reads": rows(40, 600),
            "writes": rows(20, 600),
            "writers": rows(20, 600),
            "read_count": 40,
            "write_count": 20,
            "writer_count": 20,
            "shown": 60,
            "total": 60,
            "hidden": 0,
            "truncated": false,
            "walk_incomplete": Value::Null,
            "unrecorded_sites": 0,
            "tokens_used": 100,
        });
        let fitted_access = fit_for_tool(Some(&ACCESS_SPEC), true, access_payload, 20_000).unwrap();
        assert!(wire(&fitted_access) <= 20_000);
        let structured_access = fitted_access.structured.unwrap();
        assert_eq!(structured_access["truncated"], true);
        assert!(structured_access[TRUNCATION_KEY].is_object());
        let reads_kept = structured_access["reads"].as_array().unwrap().len() as u64;
        let writes_kept = structured_access["writes"].as_array().unwrap().len() as u64;
        let writers_kept = structured_access["writers"].as_array().unwrap().len() as u64;
        assert!(
            reads_kept < 40 || writes_kept < 20 || writers_kept < 20,
            "expected at least one of reads/writes/writers to be trimmed"
        );
        assert_eq!(
            structured_access["shown"].as_u64().unwrap(),
            reads_kept + writes_kept,
            "devmap_access shown must equal reads.len() + writes.len(): {structured_access}"
        );
        assert_eq!(
            structured_access["shown"].as_u64().unwrap()
                + structured_access["hidden"].as_u64().unwrap(),
            structured_access["total"].as_u64().unwrap(),
            "devmap_access shown + hidden must equal total: {structured_access}"
        );

        // When only `writers` is large enough to be cut on devmap_access,
        // `shown` and `hidden` (which count reads + writes) must remain intact.
        let writers_heavy_access = json!({
            "target": "Counter",
            "resolution": "Available",
            "reads": rows(3, 50),
            "writes": rows(2, 50),
            "writers": rows(60, 800),
            "read_count": 3,
            "write_count": 2,
            "writer_count": 60,
            "shown": 5,
            "total": 8,
            "hidden": 3,
            "truncated": true,
            "walk_incomplete": Value::Null,
            "unrecorded_sites": 0,
            "tokens_used": 100,
        });
        let fitted_writers_heavy =
            fit_for_tool(Some(&ACCESS_SPEC), true, writers_heavy_access, 20_000).unwrap();
        let structured_wh = fitted_writers_heavy.structured.unwrap();
        assert!(structured_wh["writers"].as_array().unwrap().len() < 60);
        assert_eq!(structured_wh["reads"].as_array().unwrap().len(), 3);
        assert_eq!(structured_wh["writes"].as_array().unwrap().len(), 2);
        assert_eq!(structured_wh["shown"].as_u64().unwrap(), 5);
        assert_eq!(structured_wh["hidden"].as_u64().unwrap(), 3);
        assert_eq!(structured_wh["total"].as_u64().unwrap(), 8);

        let writers_payload = json!({
            "target": "Counter",
            "resolution": "Available",
            "writers": rows(50, 600),
            "writer_count": 50,
            "shown": 50,
            "total": 50,
            "hidden": 0,
            "truncated": false,
            "walk_incomplete": Value::Null,
            "unrecorded_sites": 0,
            "tokens_used": 100,
        });
        let fitted_writers =
            fit_for_tool(Some(&WRITERS_SPEC), true, writers_payload, 15_000).unwrap();
        assert!(wire(&fitted_writers) <= 15_000);
        let structured_writers = fitted_writers.structured.unwrap();
        let kept = structured_writers["writers"].as_array().unwrap().len() as u64;
        assert!(kept < 50);
        assert_eq!(structured_writers["shown"].as_u64().unwrap(), kept);
        assert_eq!(structured_writers["hidden"].as_u64().unwrap(), 50 - kept);
        assert_eq!(structured_writers["truncated"], true);
        assert!(structured_writers[TRUNCATION_KEY].is_object());
    }

    #[test]
    fn workspace_dead_trimming_recomputes_summed_shown() {
        let payload = json!({
            "unused_exports": rows(30, 600),
            "active_exports": rows(40, 600),
            "unavailable": [],
            "shown": 70,
            "total": 90,
            "truncated": false,
        });
        let structured = fit_json(None, payload, 15_000).unwrap();
        let unused = structured["unused_exports"].as_array().unwrap().len() as u64;
        let active = structured["active_exports"].as_array().unwrap().len() as u64;
        assert!(
            (1..30).contains(&unused) && (1..40).contains(&active),
            "expected both export lists to be partly trimmed: {unused} + {active}"
        );
        assert_eq!(structured["shown"].as_u64().unwrap(), unused + active);
        assert_eq!(structured["total"].as_u64().unwrap(), 90);
        assert_eq!(structured["truncated"], true);
    }

    #[test]
    fn workspace_dead_trimming_non_owner_array_preserves_shown() {
        let payload = json!({
            "unused_exports": rows(2, 50),
            "active_exports": rows(3, 50),
            "unavailable": rows(60, 800),
            "shown": 5,
            "total": 5,
            "truncated": false,
        });
        let structured = fit_json(None, payload, 20_000).unwrap();
        assert!(structured["unavailable"].as_array().unwrap().len() < 60);
        assert_eq!(structured["unused_exports"].as_array().unwrap().len(), 2);
        assert_eq!(structured["active_exports"].as_array().unwrap().len(), 3);
        assert_eq!(structured["shown"].as_u64().unwrap(), 5);
        assert_eq!(structured["total"].as_u64().unwrap(), 5);
    }

    #[test]
    fn architecture_payload_reconciles_edges_and_subsystem_counters() {
        const ARCH_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_architecture",
            narrowing_params: &["budget", "max_edges"],
            note: None,
        };
        let payload = json!({
            "generation_id": 1,
            "layers": rows(12, 300),
            "subsystems": rows(5, 200),
            "edges": rows(40, 800),
            "shown": 5,
            "hidden": 0,
            "total": 5,
            "truncated": false,
            "total_layers": 12,
            "edges_shown": 40,
            "edges_hidden": 10,
            "edges_total": 50,
            "edges_truncated": true,
        });
        let fitted = fit_for_tool(Some(&ARCH_SPEC), true, payload, 15_000).unwrap();
        assert!(wire(&fitted) <= 15_000);
        let structured = fitted.structured.unwrap();
        let subs_kept = structured["subsystems"].as_array().unwrap().len() as u64;
        let edges_kept = structured["edges"].as_array().unwrap().len() as u64;
        assert!(edges_kept < 40, "expected edges to be trimmed");
        assert_eq!(
            structured["edges_shown"].as_u64().unwrap(),
            edges_kept,
            "edges_shown must match kept edges: {structured}"
        );
        assert_eq!(
            structured["edges_hidden"].as_u64().unwrap(),
            50 - edges_kept,
            "edges_hidden must equal edges_total - edges_shown: {structured}"
        );
        assert_eq!(structured["edges_truncated"], true);
        assert_eq!(
            structured["shown"].as_u64().unwrap(),
            subs_kept,
            "shown must match subsystems count, not edges or layers: {structured}"
        );
        assert!(structured["shown"].as_u64().unwrap() <= 5);
        assert_eq!(
            structured["shown"].as_u64().unwrap() + structured["hidden"].as_u64().unwrap(),
            5,
            "shown + hidden must equal total: {structured}"
        );
        assert_eq!(structured["truncated"], true);

        // When `layers` (a secondary array) is trimmed, `shown`/`hidden`
        // (which count `subsystems`) must not be clobbered.
        let layers_heavy = json!({
            "generation_id": 1,
            "layers": rows(40, 800),
            "subsystems": rows(5, 100),
            "edges": rows(3, 100),
            "shown": 5,
            "hidden": 2,
            "total": 7,
            "truncated": true,
            "total_layers": 40,
            "edges_shown": 3,
            "edges_hidden": 0,
            "edges_total": 3,
            "edges_truncated": false,
        });
        let fitted_layers = fit_for_tool(Some(&ARCH_SPEC), true, layers_heavy, 15_000).unwrap();
        let structured_layers = fitted_layers.structured.unwrap();
        assert!(structured_layers["layers"].as_array().unwrap().len() < 40);
        assert_eq!(structured_layers["subsystems"].as_array().unwrap().len(), 5);
        assert_eq!(structured_layers["shown"].as_u64().unwrap(), 5);
        assert_eq!(structured_layers["hidden"].as_u64().unwrap(), 2);
        assert_eq!(structured_layers["edges_shown"].as_u64().unwrap(), 3);
    }

    #[test]
    fn ask_evidence_payload_reconciles_unit_counted_files_and_ranked_files() {
        const ASK_EVIDENCE_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_ask_evidence",
            narrowing_params: &["budget", "paths"],
            note: None,
        };
        let files: Vec<Value> = (0..10)
            .map(|i| {
                json!({
                    "file_path": format!("src/mod_{i}.rs"),
                    "role": "implementation",
                    "score": 1.0,
                    "units": rows(3, 600),
                })
            })
            .collect();
        let payload = json!({
            "files": files,
            "ranked_files": rows(25, 300),
            "related_tests": {
                "items": rows(4, 100),
                "shown": 4,
                "hidden": 0,
                "total": 4,
                "truncated": false,
            },
            "shown": 30,
            "hidden": 10,
            "total": 40,
            "truncated": true,
            "tokens_used": 500,
            "resolution": "Available",
        });
        let fitted = fit_for_tool(Some(&ASK_EVIDENCE_SPEC), true, payload, 20_000).unwrap();
        assert!(wire(&fitted) <= 20_000);
        let structured = fitted.structured.unwrap();
        let kept_files = structured["files"].as_array().unwrap();
        assert!(kept_files.len() < 10, "expected files to be trimmed");
        let kept_units: u64 = kept_files
            .iter()
            .map(|f| f["units"].as_array().unwrap().len() as u64)
            .sum();
        assert_eq!(
            structured["shown"].as_u64().unwrap(),
            kept_units,
            "shown must equal total units across kept files: {structured}"
        );
        assert_eq!(
            structured["shown"].as_u64().unwrap() + structured["hidden"].as_u64().unwrap(),
            40,
            "shown + hidden must equal total: {structured}"
        );

        // When only `ranked_files` is trimmed, `shown`/`hidden` (which count
        // units across `files`) must stay untouched.
        let ranked_heavy = json!({
            "files": [{
                "file_path": "src/a.rs",
                "role": "implementation",
                "score": 1.0,
                "units": rows(3, 80),
            }, {
                "file_path": "src/b.rs",
                "role": "implementation",
                "score": 0.8,
                "units": rows(2, 80),
            }],
            "ranked_files": rows(50, 800),
            "related_tests": {
                "items": [],
                "shown": 0,
                "hidden": 0,
                "total": 0,
                "truncated": false,
            },
            "shown": 5,
            "hidden": 3,
            "total": 8,
            "truncated": true,
            "tokens_used": 200,
            "resolution": "Available",
        });
        let fitted_ranked =
            fit_for_tool(Some(&ASK_EVIDENCE_SPEC), true, ranked_heavy, 15_000).unwrap();
        let structured_ranked = fitted_ranked.structured.unwrap();
        assert!(structured_ranked["ranked_files"].as_array().unwrap().len() < 50);
        assert_eq!(structured_ranked["shown"].as_u64().unwrap(), 5);
        assert_eq!(structured_ranked["hidden"].as_u64().unwrap(), 3);

        // Single-file EvidencePack where cuttable_lists descends into `/files/0/units`.
        let single_file_payload = json!({
            "files": [{
                "file_path": "src/big.rs",
                "role": "implementation",
                "score": 1.0,
                "units": rows(25, 600),
            }],
            "related_tests": {
                "items": [],
                "shown": 0,
                "hidden": 0,
                "total": 0,
                "truncated": false,
            },
            "shown": 25,
            "hidden": 5,
            "total": 30,
            "truncated": false,
            "tokens_used": 500,
            "resolution": "Available",
        });
        let fitted_single =
            fit_for_tool(Some(&ASK_EVIDENCE_SPEC), true, single_file_payload, 12_000).unwrap();
        assert!(wire(&fitted_single) <= 12_000);
        let structured_single = fitted_single.structured.unwrap();
        let single_units = structured_single["files"][0]["units"]
            .as_array()
            .unwrap()
            .len() as u64;
        assert!(single_units < 25, "expected /files/0/units to be trimmed");
        assert_eq!(structured_single["shown"].as_u64().unwrap(), single_units);
        assert_eq!(
            structured_single["hidden"].as_u64().unwrap(),
            30 - single_units
        );
        assert_eq!(structured_single["truncated"], true);
    }

    #[test]
    fn diagnostics_dead_symbols_payload_reconciles_dead_clusters_truncated() {
        const DIAG_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_diagnostics",
            narrowing_params: &["budget", "check"],
            note: None,
        };
        let payload = json!({
            "check": "dead_symbols",
            "items": rows(10, 200),
            "dead_clusters": rows(40, 800),
            "dead_clusters_truncated": 2,
            "unreachable_files": rows(20, 300),
            "shown": 10,
            "hidden": 5,
            "total": 15,
            "truncated": true,
        });
        let fitted = fit_for_tool(Some(&DIAG_SPEC), true, payload, 15_000).unwrap();
        assert!(wire(&fitted) <= 15_000);
        let structured = fitted.structured.unwrap();
        let items_kept = structured["items"].as_array().unwrap().len() as u64;
        let clusters_kept = structured["dead_clusters"].as_array().unwrap().len() as u64;
        assert!(clusters_kept < 40, "expected dead_clusters to be trimmed");
        assert_eq!(
            structured["dead_clusters_truncated"].as_u64().unwrap(),
            2 + (40 - clusters_kept),
            "dead_clusters_truncated must increment by dropped clusters: {structured}"
        );
        assert_eq!(
            structured["shown"].as_u64().unwrap(),
            items_kept,
            "shown must match items count, not dead_clusters or unreachable_files: {structured}"
        );
        assert_eq!(
            structured["shown"].as_u64().unwrap() + structured["hidden"].as_u64().unwrap(),
            15,
            "shown + hidden must equal total: {structured}"
        );
        assert_eq!(structured["truncated"], true);

        // Multi-round cut (tight budget forcing floor=1 then floor=0) plus
        // secondary `unreachable_files` trimming must keep counters exact.
        let tight_payload = json!({
            "check": "dead_symbols",
            "items": rows(4, 100),
            "dead_clusters": rows(15, 900),
            "dead_clusters_truncated": 3,
            "unreachable_files": rows(30, 600),
            "shown": 4,
            "hidden": 6,
            "total": 10,
            "truncated": true,
        });
        let fitted_tight = fit_json(Some(&DIAG_SPEC), tight_payload, 1_800).unwrap();
        assert!(compact_len(&fitted_tight) <= 1_800);
        let tight_items = fitted_tight["items"].as_array().unwrap().len() as u64;
        let tight_clusters = fitted_tight["dead_clusters"].as_array().unwrap().len() as u64;
        assert!(tight_clusters < 15);
        assert_eq!(
            fitted_tight["dead_clusters_truncated"].as_u64().unwrap(),
            3 + (15 - tight_clusters)
        );
        assert_eq!(fitted_tight["shown"].as_u64().unwrap(), tight_items);
        assert_eq!(
            fitted_tight["shown"].as_u64().unwrap() + fitted_tight["hidden"].as_u64().unwrap(),
            10
        );
    }

    #[test]
    fn structured_next_cursor_protects_nested_layers_items_and_nodes() {
        let nodes_d1: Vec<Value> = (0..50)
            .map(|i| {
                json!(format!(
                    "src/very_long_module_path/caller_{i:03}::handler_{i:03}"
                ))
            })
            .collect();
        let nodes_d2: Vec<Value> = (0..25)
            .map(|i| {
                json!(format!(
                    "src/very_long_module_path/outer_{i:03}::entry_{i:03}"
                ))
            })
            .collect();

        // Direct BlastRadius object with nested `layers.items[*].nodes` and structured `next_cursor`.
        let blast_radius = json!({
            "seeds": ["core.py::hub"],
            "seeds_total": 1,
            "unmatched_targets": [],
            "layers": {
                "items": [
                    {
                        "depth": 1,
                        "nodes": nodes_d1,
                        "node_count": 120,
                        "nodes_omitted": 70,
                    },
                    {
                        "depth": 2,
                        "nodes": nodes_d2,
                        "node_count": 25,
                        "nodes_omitted": 0,
                    }
                ],
                "shown": 2,
                "total": 2,
                "truncated": false,
            },
            "total_impacted": 145,
            "nodes_omitted": 70,
            "next_cursor": {
                "depth": 1,
                "after_symbol": "src/very_long_module_path/caller_049::handler_049",
                "page_limit": 50,
                "generation_id": 7,
            }
        });

        // `cuttable_lists` must not expose `layers/items` or `layers/items/*/nodes` at either floor.
        for (floor, min_len) in [(1, 2), (0, 1)] {
            let (lists, left_alone) = cuttable_lists(&blast_radius, min_len, floor);
            assert!(
                lists.is_empty(),
                "nested arrays under structured next_cursor must not be cuttable (floor={floor}): {lists:?}"
            );
            assert!(
                left_alone,
                "protected nested arrays must set left_alone=true (floor={floor})"
            );
        }

        // Wrapped inside a LayeredImpact-shaped response: outer `items` may be cut,
        // while `blast_radius.layers.items` and nested `nodes` remain untouched.
        let layered_impact = json!({
            "items": rows(40, 200),
            "shown": 40,
            "hidden": 0,
            "total": 40,
            "truncated": false,
            "blast_radius": blast_radius.clone(),
        });
        let radius_bytes = compact_len(&blast_radius);
        // Budget large enough for `blast_radius` plus a trimmed outer `items` list,
        // but smaller than the full payload.
        let fitted = fit_json(Some(&BLAST_SPEC), layered_impact, radius_bytes + 2_500)
            .expect("outer non-paged items should trim while blast_radius stays intact");
        assert_eq!(
            fitted["blast_radius"]["layers"]["items"], blast_radius["layers"]["items"],
            "blast_radius.layers.items and nested nodes must not be cut"
        );
        assert_eq!(
            fitted["blast_radius"]["next_cursor"], blast_radius["next_cursor"],
            "next_cursor must remain intact"
        );
        assert!(
            fitted["items"].as_array().unwrap().len() < 40,
            "outer non-paged items should have been trimmed to fit"
        );

        // When even `blast_radius` alone exceeds the budget, `fit_json` must refuse
        // with Refusal::Paged rather than trimming `layers.items` or `nodes`.
        let err = fit_json(Some(&BLAST_SPEC), blast_radius, 500).expect_err(
            "oversized paged blast_radius must refuse instead of cutting nested layers",
        );
        assert!(
            err.contains("cursor cannot be moved without skipping rows"),
            "expected Refusal::Paged, got: {err}"
        );
    }

    /// A page refused by the caller's own `budget` cannot be answered under a
    /// smaller one, so the refusal names one that works and never says to lower it.
    #[test]
    fn a_refusal_by_the_callers_budget_names_a_budget_that_works() {
        const SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_blast",
            narrowing_params: &["budget", "depth"],
            note: None,
        };
        let page = json!({
            "impacted": rows(60, 200).into_iter().map(|mut row| {
                row.as_object_mut().unwrap().remove("id");
                row
            }).collect::<Vec<_>>(),
            "next_cursor": {"depth": 1, "after_symbol": "z"},
        });
        let refusal = fit_json(Some(&SPEC), page.clone(), 800).unwrap_err();
        let named: usize = refusal
            .split_once("Raise `budget` to ")
            .and_then(|(_, rest)| rest.split_once(' '))
            .and_then(|(number, _)| number.parse().ok())
            .unwrap_or_else(|| panic!("no budget named: {refusal}"));
        assert!(refusal.contains("ask for less with `depth`"), "{refusal}");
        assert!(fit_json(Some(&SPEC), page.clone(), named * BYTES_PER_BUDGET_TOKEN).is_ok());

        // Past the largest budget a request may carry, only narrowing is left.
        let refusal = refusal_message(Some(&SPEC), &Refusal::Paged, 9_000_000, 800, true);
        assert!(!refusal.contains("Raise"), "{refusal}");
        assert!(refusal.contains("`depth`"), "{refusal}");

        // The frame's own limit does not move with `budget`.
        let refusal = fit_for_tool(Some(&SPEC), true, page, 800).unwrap_err();
        assert!(!refusal.contains("Raise"), "{refusal}");
    }

    #[test]
    fn paged_refusal_guidance_names_tool_narrowing_params_never_limit() {
        const DEVMAP_BLAST_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_blast",
            narrowing_params: &["budget", "depth"],
            note: None,
        };
        const DEVMAP_IMPACT_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_impact",
            narrowing_params: &["budget", "depth", "min_rung"],
            note: None,
        };
        const DEVMAP_AFFECTED_SPEC: ToolBudgetSpec = ToolBudgetSpec {
            name: "devmap_affected_tests",
            narrowing_params: &["budget", "targets", "depth", "min_confidence"],
            note: None,
        };

        let paged_payload = json!({
            "blast_radius": {
                "seeds": ["core.py::hub"],
                "layers": {
                    "items": [{
                        "depth": 1,
                        "nodes": (0..60).map(|i| format!("pkg/mod/caller_{i:03}::fn_{i:03}")).collect::<Vec<_>>(),
                        "node_count": 120,
                        "nodes_omitted": 60,
                    }],
                    "shown": 1,
                    "total": 1,
                    "truncated": false,
                },
                "total_impacted": 120,
                "nodes_omitted": 60,
                "next_cursor": {
                    "depth": 1,
                    "after_symbol": "pkg/mod/caller_059::fn_059",
                    "page_limit": 60,
                    "generation_id": 3,
                }
            }
        });

        for (spec, expected_params) in [
            (&DEVMAP_BLAST_SPEC, &["`budget`", "`depth`"][..]),
            (
                &DEVMAP_IMPACT_SPEC,
                &["`budget`", "`depth`", "`min_rung`"][..],
            ),
            (
                &DEVMAP_AFFECTED_SPEC,
                &["`budget`", "`targets`", "`depth`", "`min_confidence`"][..],
            ),
        ] {
            let err = fit_json(Some(spec), paged_payload.clone(), 400)
                .expect_err("oversized paged payload must be refused");
            assert!(
                err.contains(spec.name),
                "refusal should name {}: {err}",
                spec.name
            );
            assert!(
                !err.contains("limit"),
                "refusal for {} must never mention `limit`: {err}",
                spec.name
            );
            for param in expected_params {
                assert!(
                    err.contains(param),
                    "refusal for {} must mention {param}: {err}",
                    spec.name
                );
            }
        }
    }
}

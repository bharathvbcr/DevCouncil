//! The MCP-only shape of an answer.
//!
//! The CLI, the socket protocol and MCP share one engine and one JSON payload.
//! A program reads the first two; a model pays for every byte of the third. So
//! the payload is reshaped here, after dispatch and on the MCP path alone: rows
//! gain the line a reader opens, lists are cut to what the caller's `budget`
//! really buys, and a sentence the answer already carries is not sent twice.
//!
//! Nothing here may make a partial answer read as a whole one. A cut moves
//! `shown` / `hidden` / `truncated` with it, and `walk_incomplete` stays on
//! every envelope that carries it.

use crate::protocol::IpcCommand;
use devmap_query::stacked::StackedStore;
use devmap_query::{Cancel, BYTES_PER_TOKEN};
use devmap_store::Store;
use devmap_wire_budget::compact_len;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Rows of `files` and of `tests` a blast answer lists. Both are roll-ups of
/// the walk, nearest first, and neither is what `next_cursor` pages.
const BLAST_ROLLUP_ROWS: usize = 50;

/// Rows a roll-up keeps however small the budget, so the list still names what
/// the change is closest to.
const BLAST_ROLLUP_FLOOR: usize = 5;

/// Files listed in `ask_evidence`'s `ranked_files`. `files` holds the evidence;
/// this only says where to look next.
const RANKED_FILE_ROWS: usize = 10;

/// What to do to one command's payload, read from the request before dispatch
/// consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnswerShape {
    /// Edge rows, cut until the whole answer fits `budget` tokens.
    Edges { budget: u32 },
    /// Edge rows where `budget` buys each list separately (`neighbors`).
    EdgesPerList { budget: u32 },
    /// One path between two symbols: every edge the engine returned, or none.
    Path,
    /// A diff's blast radius under an optional caller budget.
    Blast { budget: Option<u32> },
    /// An evidence pack.
    Evidence,
    /// Nothing beyond the shared clean-up.
    Plain,
    /// Left as the engine wrote it: the server was asked for full answers.
    Full,
}

impl AnswerShape {
    /// The shape of `command`'s answer.
    ///
    /// Takes the budget out of a `blast` request: dispatch would apply it to
    /// the untrimmed report and refuse, because the report is a page and its
    /// roll-ups are not lists the byte budgeter may cut. [`shape`] applies it
    /// after the roll-ups are trimmed.
    pub(crate) fn of(command: &mut IpcCommand) -> Self {
        match command {
            IpcCommand::Trace { to: Some(_), .. } => Self::Path,
            IpcCommand::Impact { budget, .. }
            | IpcCommand::Trace { budget, .. }
            | IpcCommand::Deps { budget, .. }
            | IpcCommand::Explore { budget, .. } => Self::Edges { budget: *budget },
            IpcCommand::Neighbors { budget, .. } => Self::EdgesPerList { budget: *budget },
            IpcCommand::Blast { budget, .. } => Self::Blast {
                budget: budget.take(),
            },
            IpcCommand::AskEvidence { .. } => Self::Evidence,
            _ => Self::Plain,
        }
    }
}

/// Reshape `value`, whose top-level `index_state` is already stamped.
pub(crate) fn shape(
    value: &mut Value,
    shape: AnswerShape,
    store: &Store,
    stacked: Option<&StackedStore>,
    cancel: &Cancel,
) -> anyhow::Result<()> {
    if shape == AnswerShape::Full {
        return Ok(());
    }
    reword_depth_stop(value);
    drop_repeats(value);
    match shape {
        AnswerShape::Edges { budget } => {
            fit_edges(value, budget_bytes(budget));
            add_lines(value, store, stacked, cancel)?;
        }
        AnswerShape::EdgesPerList { budget } => {
            for pointer in edge_lists(value) {
                cut_edge_list(value, &pointer, budget_bytes(budget));
            }
            add_lines(value, store, stacked, cancel)?;
        }
        // The engine already withholds a path its own charge finds too dear, and
        // a prefix of one ends at a symbol nobody asked about. So no edge is cut
        // here, and `tokens_used` says what the path really costs.
        AnswerShape::Path => {
            for pointer in edge_lists(value) {
                keep_rows(value, &pointer, usize::MAX);
            }
            add_lines(value, store, stacked, cancel)?;
        }
        AnswerShape::Blast { budget } => {
            refuse_unresolved_change(value)?;
            let limit = budget.map_or(devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES, budget_bytes);
            add_lines(value, store, stacked, cancel)?;
            trim_rollups(value, limit);
            *value = crate::protocol::apply_optional_budget("devmap_blast", value.take(), budget)?;
        }
        AnswerShape::Evidence => cap_ranked_files(value),
        AnswerShape::Plain | AnswerShape::Full => {}
    }
    Ok(())
}

/// Say of a walk that stopped at `depth` how far it went, where the engine's
/// sentence reports a walk that fell short of finishing.
///
/// The field stays, because the list is still not the full blast radius. The
/// words are the same whether the depth was asked for or was the default, so an
/// omitted argument answers exactly as its published default does.
fn reword_depth_stop(value: &mut Value) {
    const BEFORE: &str = "the walk did not complete: stopped at depth ";
    const AFTER: &str = "; the result is a lower bound, not the full blast radius";
    each_object(value, 0, &mut |map, _| {
        for key in ["walk_incomplete", "message", "reason"] {
            let Some(Value::String(text)) = map.get_mut(key) else {
                continue;
            };
            let Some((head, rest)) = text.split_once(BEFORE) else {
                continue;
            };
            let Some((depth, tail)) = rest.split_once(AFTER) else {
                continue;
            };
            // Any other cause in between (a visit cap) is a walk that did fall
            // short, and keeps its sentence.
            let hops = match depth.parse::<u32>() {
                Ok(1) => "direct edges only (`depth` 1)".to_string(),
                Ok(hops) => format!("{hops} hops only (`depth` {hops})"),
                Err(_) => continue,
            };
            *text = format!("{head}{hops}; anything further out was not walked{tail}");
        }
    });
}

// `devmap_wire_budget` stands alone and spells these itself, to name a budget
// that works when it refuses one. They have to be the engine's.
const _: () = assert!(
    devmap_wire_budget::BYTES_PER_BUDGET_TOKEN == BYTES_PER_TOKEN as usize
        && devmap_wire_budget::MAX_CALLER_BUDGET_TOKENS == devmap_query::MAX_TOKEN_BUDGET as usize
);

fn budget_bytes(tokens: u32) -> usize {
    (tokens as usize).saturating_mul(BYTES_PER_TOKEN as usize)
}

/// Call `visit` on every object in `value`, outermost first. `depth` 0 is the
/// answer itself.
fn each_object(
    value: &mut Value,
    depth: usize,
    visit: &mut impl FnMut(&mut Map<String, Value>, usize),
) {
    match value {
        Value::Object(map) => {
            visit(map, depth);
            for child in map.values_mut() {
                each_object(child, depth + 1, visit);
            }
        }
        Value::Array(items) => {
            for child in items {
                each_object(child, depth + 1, visit);
            }
        }
        _ => {}
    }
}

fn is_edge_row(map: &Map<String, Value>) -> bool {
    map.contains_key("source_symbol")
        && map.contains_key("target_symbol")
        && map.contains_key("edge_kind")
}

/// Remove what the answer already says: index health on an inner envelope that
/// equals the outer one, the text of a caveat `walk_incomplete` beside it
/// already spells out, and an edge row's unset fields.
///
/// A caveat keeps its `kind` and `category`, so `honesty` is never empty while
/// something is wrong. An inner envelope whose health differs keeps its own, and
/// a stale index says so on every part, as it does on every other surface.
fn drop_repeats(value: &mut Value) {
    const HEALTH: [&str; 3] = ["index_state", "recovery_action", "source_freshness"];
    let Some(object) = value.as_object() else {
        return;
    };
    let outer: Vec<(&str, Value)> = HEALTH
        .into_iter()
        .filter_map(|key| object.get(key).map(|held| (key, held.clone())))
        .filter(|(_, held)| held.get("fresh") != Some(&json!(false)))
        .collect();
    each_object(value, 0, &mut |map, depth| {
        if is_edge_row(map) {
            map.retain(|_, field| !field.is_null());
            return;
        }
        if depth > 0 {
            for (key, held) in &outer {
                if map.get(*key) == Some(held) {
                    map.remove(*key);
                }
            }
        }
        let Some(told) = map
            .get("walk_incomplete")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let caveats = map
            .get_mut("honesty")
            .and_then(|honesty| honesty.get_mut("caveats"))
            .and_then(Value::as_array_mut);
        for caveat in caveats
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            let repeated = caveat
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| told.contains(message));
            if repeated {
                caveat.remove("message");
            }
        }
    });
}

/// JSON pointers of every list of edge rows in `value`.
fn edge_lists(value: &Value) -> Vec<String> {
    fn walk(value: &Value, pointer: &str, found: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let at = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                    match child {
                        Value::Array(rows)
                            if rows
                                .first()
                                .and_then(Value::as_object)
                                .is_some_and(is_edge_row) =>
                        {
                            found.push(at);
                        }
                        _ => walk(child, &at, found),
                    }
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    walk(child, &format!("{pointer}/{index}"), found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, "", &mut found);
    found
}

/// Bytes `add_lines` puts on one row, charged when the row is priced.
const LINE_BYTES: usize = r#","source_line":100000"#.len();

fn row_bytes(row: &Value) -> usize {
    compact_len(row) + 1 + LINE_BYTES
}

/// Cut the answer's edge lists until all of it fits `limit` bytes.
///
/// The engine charges a flat rate per edge that a real row costs several times
/// over, so the page it returns outruns the budget it was asked for. The rows
/// are already ranked, so a cut keeps the head. What other parts of the answer
/// left unspent goes to the edges, shared so that no list is emptied to spare
/// another: every list keeps its first row whatever the budget.
fn fit_edges(value: &mut Value, limit: usize) {
    let lists = edge_lists(value);
    let costs: Vec<Vec<usize>> = lists
        .iter()
        .map(|pointer| {
            value
                .pointer(pointer)
                .and_then(Value::as_array)
                .map(|rows| rows.iter().map(row_bytes).collect())
                .unwrap_or_default()
        })
        .collect();
    let rows: usize = costs.iter().flatten().sum();
    let unpriced: usize = costs.iter().map(|list| list.len() * LINE_BYTES).sum();
    let rest = (compact_len(value) + unpriced).saturating_sub(rows);
    let mut left = limit.saturating_sub(rest);
    let mut keep: Vec<usize> = vec![0; lists.len()];
    // One row to each list per round, in answer order, until nothing fits.
    loop {
        let mut added = false;
        for (kept, list) in keep.iter_mut().zip(&costs) {
            let Some(cost) = list.get(*kept) else {
                continue;
            };
            if *cost <= left || *kept == 0 {
                left = left.saturating_sub(*cost);
                *kept += 1;
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    for (pointer, kept) in lists.iter().zip(keep) {
        keep_rows(value, pointer, kept);
    }
}

/// Cut one edge list to `limit` bytes of rows, keeping at least the first.
fn cut_edge_list(value: &mut Value, pointer: &str, limit: usize) {
    let Some(rows) = value.pointer(pointer).and_then(Value::as_array) else {
        return;
    };
    let mut spent = 0usize;
    let fits = rows
        .iter()
        .take_while(|row| {
            spent += row_bytes(row);
            spent <= limit
        })
        .count();
    keep_rows(value, pointer, fits.max(1));
}

/// Keep the first `keep` rows at `pointer` and make the envelope around them
/// say so.
fn keep_rows(value: &mut Value, pointer: &str, keep: usize) {
    let Some((parent, key)) = pointer.rsplit_once('/') else {
        return;
    };
    let Some(envelope) = value.pointer_mut(parent).and_then(Value::as_object_mut) else {
        return;
    };
    let Some(rows) = envelope.get_mut(key).and_then(Value::as_array_mut) else {
        return;
    };
    let dropped = rows.len().saturating_sub(keep) as u64;
    rows.truncate(keep);
    let spent: usize = rows.iter().map(row_bytes).sum();
    let count =
        |envelope: &Map<String, Value>, field: &str| envelope.get(field).and_then(Value::as_u64);
    if dropped > 0 {
        if let Some(shown) = count(envelope, "shown") {
            envelope.insert("shown".into(), json!(shown.saturating_sub(dropped)));
        }
        let hidden = count(envelope, "hidden").unwrap_or(0);
        envelope.insert("hidden".into(), json!(hidden + dropped));
        envelope.insert("truncated".into(), json!(true));
    }
    if envelope.contains_key("tokens_used") {
        envelope.insert(
            "tokens_used".into(),
            json!(spent.div_ceil(BYTES_PER_TOKEN as usize)),
        );
    }
    if dropped > 0 {
        if let Some(root) = value.as_object_mut() {
            if root.get("truncated").is_some_and(Value::is_boolean) {
                root.insert("truncated".into(), json!(true));
            }
        }
    }
}

/// Give each caller row the line its symbol starts on: `source_line` on an edge
/// row, `line` on a blast row. A row whose line is not known gets none.
fn add_lines(
    value: &mut Value,
    store: &Store,
    stacked: Option<&StackedStore>,
    cancel: &Cancel,
) -> anyhow::Result<()> {
    fn named(map: &Map<String, Value>) -> Option<(&'static str, String, String)> {
        let (field, file, symbol) = if is_edge_row(map) {
            ("source_line", "source_file", "source_symbol")
        } else if map.contains_key("qualified_name")
            && map.contains_key("file_path")
            && map.contains_key("distance")
        {
            ("line", "file_path", "qualified_name")
        } else {
            return None;
        };
        Some((
            field,
            map.get(file)?.as_str()?.to_owned(),
            map.get(symbol)?.as_str()?.to_owned(),
        ))
    }

    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    each_object(value, 0, &mut |map, _| {
        if let Some((_, file, symbol)) = named(map) {
            wanted.entry(file).or_default().insert(symbol);
        }
    });
    let lines = devmap_query::definition_lines::definition_lines(store, stacked, &wanted, cancel)?;
    each_object(value, 0, &mut |map, _| {
        if let Some((field, file, symbol)) = named(map) {
            if let Some(line) = lines.get(&(file, symbol)) {
                map.insert(field.into(), json!(line));
            }
        }
    });
    Ok(())
}

/// Turn "the change could not be read" into an error.
///
/// The report says so itself, in the last of a dozen empty lists; an answer
/// with no changed file, seed or caller reads as a change that reaches nothing.
fn refuse_unresolved_change(value: &Value) -> anyhow::Result<()> {
    let unread = value
        .get("unavailable")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|row| {
            matches!(
                row.get("kind").and_then(Value::as_str),
                Some("change_unreadable" | "git_unavailable")
            )
        });
    let nothing_read = value
        .get("changed_files")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if let (Some(row), true) = (unread, nothing_read) {
        let change = value.get("change").and_then(Value::as_str).unwrap_or("");
        let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
        anyhow::bail!(
            "the change `{change}` could not be read, so its blast radius is unknown, not empty: \
             {reason}. Pass `since` a revision this checkout has, or `at` a location."
        );
    }
    Ok(())
}

/// Cut a blast report's `files` and `tests` roll-ups to their nearest rows, and
/// further, down to a floor, while the report is over `limit` bytes.
///
/// `files_total` and `tests_total` say how many there were, always.
fn trim_rollups(value: &mut Value, limit: usize) {
    let Some(report) = value.as_object_mut() else {
        return;
    };
    let rows = |report: &Map<String, Value>, key: &str| {
        report
            .get(key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    for key in ["files", "tests"] {
        let total = rows(report, key);
        report.insert(format!("{key}_total"), json!(total));
    }
    let mut keep = BLAST_ROLLUP_ROWS;
    loop {
        for key in ["files", "tests"] {
            if let Some(list) = report.get_mut(key).and_then(Value::as_array_mut) {
                if list.len() > keep {
                    list.truncate(keep);
                    report.insert("truncated".into(), json!(true));
                }
            }
        }
        if keep <= BLAST_ROLLUP_FLOOR
            || report
                .iter()
                .map(|(key, field)| key.len() + 4 + compact_len(field))
                .sum::<usize>()
                <= limit
        {
            return;
        }
        keep = (keep / 2).max(BLAST_ROLLUP_FLOOR);
    }
}

/// Keep the head of `ask_evidence`'s file ranking and count the rest.
fn cap_ranked_files(value: &mut Value) {
    let Some(pack) = value.as_object_mut() else {
        return;
    };
    let Some(ranked) = pack.get_mut("ranked_files").and_then(Value::as_array_mut) else {
        return;
    };
    let total = ranked.len();
    ranked.truncate(RANKED_FILE_ROWS);
    pack.insert("ranked_files_total".into(), json!(total));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_edge(i: usize) -> Value {
        json!({
            "source_file": format!("caller_{i}.py"),
            "source_symbol": format!("caller_{i}.py::fn_{i}"),
            "target_file": "core.py",
            "target_symbol": "core.py::hub",
            "edge_kind": "Calls",
            "confidence": 1.0,
        })
    }

    #[test]
    fn keep_rows_propagates_truncated_to_root_when_nested_rows_dropped() {
        let mut value = json!({
            "truncated": false,
            "neighbors": [{
                "callers": {
                    "items": [sample_edge(0), sample_edge(1), sample_edge(2)],
                    "shown": 3,
                    "hidden": 0,
                    "total": 3,
                    "truncated": false,
                    "tokens_used": 75,
                }
            }]
        });

        keep_rows(&mut value, "/neighbors/0/callers/items", 1);

        let callers = &value["neighbors"][0]["callers"];
        assert_eq!(callers["items"].as_array().unwrap().len(), 1);
        assert_eq!(callers["shown"], json!(1));
        assert_eq!(callers["hidden"], json!(2));
        assert_eq!(callers["truncated"], json!(true));
        assert_eq!(value["truncated"], json!(true));
    }

    #[test]
    fn keep_rows_leaves_root_truncated_unchanged_when_nothing_dropped() {
        for initial in [false, true] {
            let mut value = json!({
                "truncated": initial,
                "neighbors": [{
                    "callers": {
                        "items": [sample_edge(0), sample_edge(1)],
                        "shown": 2,
                        "hidden": 0,
                        "total": 2,
                        "truncated": false,
                        "tokens_used": 50,
                    }
                }]
            });

            keep_rows(&mut value, "/neighbors/0/callers/items", 5);

            assert_eq!(value["neighbors"][0]["callers"]["truncated"], json!(false));
            assert_eq!(value["truncated"], json!(initial));
        }
    }

    #[test]
    fn keep_rows_does_not_add_root_truncated_when_absent() {
        let mut value = json!({
            "neighbors": [{
                "callers": {
                    "items": [sample_edge(0), sample_edge(1)],
                    "shown": 2,
                    "hidden": 0,
                    "total": 2,
                    "truncated": false,
                    "tokens_used": 50,
                }
            }]
        });

        keep_rows(&mut value, "/neighbors/0/callers/items", 1);

        assert_eq!(value["neighbors"][0]["callers"]["truncated"], json!(true));
        assert!(value.get("truncated").is_none());
    }
}

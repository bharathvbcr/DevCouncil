//! Taking the text of string literals out of a store before it is exported.
//!
//! What an archive must not carry is what a program says, not how it is built:
//! names, paths, spans and edges stay, and so do the paths code is wired by
//! (an import, a route), less any credential in them. Everything a literal
//! says goes, with the prose around it (docstrings, signatures, diagnostics).
//!
//! Every table has an entry in [`TABLES`]. One that has none stops the export:
//! a relation added later must be decided on before it can leave the machine.

use anyhow::{bail, Context, Result};
use devmap_extract::quoted::withhold_string_contents;
use devmap_extract::secret::{withhold_values_json, WITHHELD_LITERAL_VALUE};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use crate::db::{payload_digest, Store};
use crate::payload_codec::{compress_document, decode_value};
use crate::seed::{sidecar, SQLITE_SIDECARS};

/// What a stripped document's extractor identity ends in. A build reads such a
/// file again instead of reusing its document; a reader does not mind.
pub(crate) const STRIPPED: &str = ":stripped";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Names, paths, spans, counts and hashes.
    Kept,
    /// Rewritten without its literals by a function of this module.
    Rewritten,
    /// Holds literals, or could be read back into them, and is made again from
    /// the source when it is needed.
    Emptied,
}

use Fate::{Emptied, Kept, Rewritten};

/// What becomes of every table of the current schema. The full-text indexes
/// are named by their virtual table; SQLite's own shadow tables follow it.
const TABLES: &[(&str, Fate)] = &[
    ("ask_body_fts", Emptied),
    ("ask_fts", Rewritten),
    ("breaking_file_decl_cache", Emptied),
    ("breaking_range_verdict_cache", Emptied),
    ("build_history", Kept),
    ("clone_block_rows", Kept),
    ("delta_file_state", Emptied),
    ("delta_patch_meta", Emptied),
    ("delta_patch_prior_payloads", Emptied),
    ("delta_resolution_meta", Emptied),
    ("delta_resolver_patches", Emptied),
    ("digest_rows", Kept),
    ("edge_facts", Kept),
    ("extraction_cache", Emptied),
    ("extraction_retry", Emptied),
    ("file_payloads", Rewritten),
    ("file_rows", Kept),
    ("fts_integrity_watermark", Kept),
    ("generation_analysis_meta", Kept),
    ("generation_coverage_gaps", Rewritten),
    ("generation_dead_symbols", Rewritten),
    ("generation_edge_snapshots", Kept),
    ("generation_file_coupling", Kept),
    ("generation_file_subsystems", Kept),
    ("generation_god_nodes", Kept),
    ("generation_import_cycles", Kept),
    ("generation_intel_meta", Kept),
    ("generation_layers", Kept),
    ("generation_package_deps", Kept),
    ("generation_package_members", Kept),
    ("generation_packages", Kept),
    ("generation_scoped_attribution_buckets", Emptied),
    ("generation_status_summary", Kept),
    ("generation_subsystem_edges", Kept),
    ("generation_subsystems", Kept),
    ("generation_summary_snapshots", Emptied),
    ("generations", Rewritten),
    ("ledger_rows", Rewritten),
    ("ledger_text_shapes", Rewritten),
    ("ledger_texts", Kept),
    ("literal_rows", Emptied),
    ("literal_values", Emptied),
    ("nodes_fts", Kept),
    ("nodes_fts_map", Kept),
    ("paths", Kept),
    ("payload_nodes", Kept),
    ("payload_route_sites", Rewritten),
    ("payload_routes", Rewritten),
    ("pending_paths", Kept),
    ("pending_state", Kept),
    ("reader_compat", Kept),
    ("seed_rebind", Kept),
    ("symbol_text_sweep", Kept),
    ("symbol_texts", Rewritten),
];

/// Take the text of string literals out of the staged snapshot at `staged`.
///
/// The rows are rewritten, and the file is then written anew, so no page keeps
/// what a row held. The finished file is gone through a second time: it
/// replaces the snapshot only if there was nothing left to take out.
pub fn strip_staged_literals(staged: &Path) -> Result<()> {
    let vacuumed = sidecar(staged, ".vacuumed");
    let _ = std::fs::remove_file(&vacuumed);
    let mut conn = Connection::open(staged).with_context(|| {
        format!(
            "cannot open staged store {} to strip literals",
            staged.display()
        )
    })?;
    conn.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA secure_delete = ON;")?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    rewrite(&tx)?;
    // A literal relation that is no longer the tables above would still answer.
    for relation in ["payload_literals", "generation_literals"] {
        let answers: bool = tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {relation})"),
            [],
            |row| row.get(0),
        )?;
        if answers {
            bail!("literal scrub left rows in `{relation}`; the archive was not written");
        }
    }
    if let Some(table) = undecided_table(&tx)? {
        bail!("table `{table}` is not known to be free of literals; the archive was not written");
    }
    Store::retire_symbol_texts(&tx, true)?;
    for index in ["ask_fts", "ask_body_fts"] {
        tx.execute(
            &format!("INSERT INTO {index}({index}) VALUES('optimize')"),
            [],
        )?;
    }
    tx.commit()?;
    let target = vacuumed
        .to_str()
        .context("vacuumed staged store path is not valid UTF-8")?;
    conn.execute("VACUUM INTO ?1", [target])
        .with_context(|| format!("VACUUM INTO {target} failed after literal scrubbing"))?;
    conn.close().map_err(|(_, error)| error)?;

    let left = {
        let mut finished = Connection::open(&vacuumed)?;
        let tx = finished.transaction()?;
        // Rolled back on drop: this pass only counts.
        rewrite(&tx)?
    };
    if left > 0 {
        let _ = std::fs::remove_file(&vacuumed);
        bail!("{left} row(s) still held literals after the scrub; the archive was not written");
    }

    for suffix in SQLITE_SIDECARS {
        let _ = std::fs::remove_file(sidecar(staged, suffix));
    }
    let _ = std::fs::remove_file(staged);
    std::fs::rename(&vacuumed, staged).with_context(|| {
        format!(
            "failed to replace staged store {} with vacuumed copy",
            staged.display()
        )
    })
}

/// A table that [`TABLES`] says nothing about.
fn undecided_table(conn: &Connection) -> Result<Option<String>> {
    let mut tables = conn.prepare(
        "SELECT name FROM sqlite_master
          WHERE type = 'table' AND name NOT LIKE 'sqlite!_%' ESCAPE '!'
          ORDER BY name",
    )?;
    let mut rows = tables.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let shadowed = ["_data", "_idx", "_content", "_docsize", "_config"]
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix))
            .filter(|index| index.ends_with("_fts"))
            .unwrap_or(&name);
        if !TABLES.iter().any(|(table, _)| *table == shadowed) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Apply [`TABLES`] and return how many rows changed: none, for a store that
/// has been through this.
fn rewrite(conn: &Connection) -> Result<usize> {
    let mut changed = 0;
    for (table, fate) in TABLES {
        if *fate == Emptied && *table != "ask_body_fts" {
            changed += conn.execute(&format!("DELETE FROM {table}"), [])?;
        }
    }
    // Emptied by value: a symbol without a row here reads as a damaged index.
    changed += conn.execute("UPDATE ask_body_fts SET body = '' WHERE body <> ''", [])?;
    changed += conn.execute(
        "UPDATE ask_fts SET docstring = '' WHERE docstring <> ''",
        [],
    )?;
    changed += conn.execute(
        "UPDATE file_payloads SET analyzer_version = analyzer_version || ?1
          WHERE substr(analyzer_version, -length(?1)) <> ?1",
        [STRIPPED],
    )?;
    let mut said = HashMap::new();
    changed += rewrite_payloads(conn, &mut said)?;
    changed += rewrite_routes(conn)?;
    changed += rewrite_receivers(conn)?;
    changed += rewrite_ledger_reasons(conn)?;
    changed += rewrite_dead_reasons(conn, &said)?;
    changed += rewrite_gaps(conn)?;
    Ok(changed)
}

/// Every payload document, and in `said` each annotation whose text changed:
/// a verdict stored elsewhere may repeat it.
fn rewrite_payloads(conn: &Connection, said: &mut HashMap<String, String>) -> Result<usize> {
    let mut changed = 0;
    let ids = conn
        .prepare("SELECT payload_id FROM file_payloads")?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut read = conn.prepare(
        "SELECT parse_outcome_json, engine_json, extraction_json, entry_wiring_json
           FROM file_payloads WHERE payload_id = ?1",
    )?;
    let mut write = conn.prepare(
        "UPDATE file_payloads
            SET parse_outcome_json = ?2, extraction_json = ?3, payload_digest = ?4,
                entry_wiring_json = ?5
          WHERE payload_id = ?1",
    )?;
    for id in ids {
        let (outcome, engine, document, entries) = read.query_row([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                decode_value(row.get_ref(2)?, "file_payloads.extraction_json")?.into_owned(),
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut parsed: Value = serde_json::from_str(&document).with_context(|| {
            format!("failed to parse file_payloads row {id} during literal scrub")
        })?;
        let mut parsed_outcome: Value = serde_json::from_str(&outcome)?;
        // The entry points' annotations, repeated beside the document.
        let mut entries = entries
            .map(|entries| serde_json::from_str::<Value>(&entries))
            .transpose()?;
        let mut touched = withhold_document(&mut parsed, said)
            | withhold_strings(&mut parsed_outcome, &mut first_line);
        for entry in items_of(entries.as_mut()) {
            touched |= entry.get_mut("details").is_some_and(|details| {
                withhold_strings(details, &mut |text| said.get(text).cloned())
            });
        }
        if touched {
            let document = serde_json::to_string(&parsed)?;
            let outcome = serde_json::to_string(&parsed_outcome)?;
            let digest = payload_digest(&outcome, &engine, &document);
            changed += write.execute(params![
                id,
                outcome,
                compress_document(&document)?,
                digest.as_slice(),
                entries.map(|entries| entries.to_string()),
            ])?;
        }
    }
    Ok(changed)
}

/// Take the literals out of one extraction document, by the rule for a secret
/// file, and with them the prose that surrounds code.
fn withhold_document(document: &mut Value, said: &mut HashMap<String, String>) -> bool {
    let path = document["file_path"].as_str().unwrap_or("").to_string();
    let Some(fields) = document.as_object_mut() else {
        return false;
    };
    let mut changed = fields.remove("source_code").is_some();
    for list in ["literals", "diagnostics"] {
        if let Some(Value::Array(items)) = fields.get_mut(list) {
            changed |= !items.is_empty();
            items.clear();
        }
    }
    for symbol in items_of(fields.get_mut("symbols")) {
        if let Some(symbol) = symbol.as_object_mut() {
            changed |= symbol.remove("docstring").is_some();
            changed |= symbol.remove("signature").is_some();
        }
    }
    let details = |document: &mut Value| -> Vec<String> {
        items_of(document.get_mut("wiring"))
            .map(|note| note["details"].as_str().unwrap_or("").to_string())
            .collect()
    };
    let before = details(document);
    changed |= withhold_values_json(&path, document);
    for (old, kept) in before.into_iter().zip(details(document)) {
        if old != kept {
            said.insert(old, kept);
        }
    }
    changed
}

fn items_of(list: Option<&mut Value>) -> std::slice::IterMut<'_, Value> {
    list.and_then(Value::as_array_mut)
        .map(|items| items.iter_mut())
        .unwrap_or_default()
}

/// Replace every string value under `value` that `withhold` has another text
/// for.
fn withhold_strings(value: &mut Value, withhold: &mut impl FnMut(&str) -> Option<String>) -> bool {
    match value {
        Value::String(text) => match withhold(text) {
            Some(kept) => {
                *text = kept;
                true
            }
            None => false,
        },
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| {
            withhold_strings(item, withhold) | changed
        }),
        Value::Object(fields) => fields.values_mut().fold(false, |changed, item| {
            withhold_strings(item, withhold) | changed
        }),
        _ => false,
    }
}

/// A message's first line, if there is more: parsers put the source line they
/// stopped at below it.
fn first_line(text: &str) -> Option<String> {
    let (first, _) = text.split_once('\n')?;
    Some(first.trim_end().to_string())
}

fn rewrite_routes(conn: &Connection) -> Result<usize> {
    let mut changed = conn.execute(
        "UPDATE payload_route_sites SET url = ?1 WHERE url <> ?1",
        [WITHHELD_LITERAL_VALUE],
    )?;
    let chains = conn
        .prepare(
            "SELECT r.payload_id, r.ord_in_file, p.language, r.middleware_json
               FROM payload_routes r JOIN file_payloads p USING (payload_id)
              WHERE r.middleware_json IS NOT NULL",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<(i64, i64, String, String)>>>()?;
    let mut write = conn.prepare(
        "UPDATE payload_routes SET middleware_json = ?3
          WHERE payload_id = ?1 AND ord_in_file = ?2",
    )?;
    for (payload, ord, language, chain) in chains {
        let mut chain: Value = serde_json::from_str(&chain)?;
        if withhold_strings(&mut chain, &mut |text| withheld(&language, text)) {
            changed += write.execute(params![payload, ord, chain.to_string()])?;
        }
    }
    Ok(changed)
}

fn withheld(language: &str, text: &str) -> Option<String> {
    match withhold_string_contents(language, text) {
        Cow::Owned(kept) => Some(kept),
        Cow::Borrowed(_) => None,
    }
}

/// The receivers of the unresolved ledger. Their texts are shared with names,
/// so a changed one is stored beside the old and only these rows are pointed
/// at it.
fn rewrite_receivers(conn: &Connection) -> Result<usize> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.file_language;
         DROP TABLE IF EXISTS temp.kept_receiver;
         CREATE TEMP TABLE file_language (file_id INTEGER PRIMARY KEY, language TEXT NOT NULL);
         INSERT OR IGNORE INTO file_language
             SELECT file_id, language FROM file_payloads ORDER BY payload_id DESC;
         INSERT OR IGNORE INTO file_language SELECT DISTINCT source_file_id, '' FROM ledger_rows;
         CREATE TEMP TABLE kept_receiver (
             language TEXT NOT NULL, old_id INTEGER NOT NULL, new_id INTEGER NOT NULL,
             PRIMARY KEY (language, old_id)) WITHOUT ROWID;",
    )?;
    let receivers = conn
        .prepare(
            "SELECT DISTINCT f.language, u.receiver_id, t.text
               FROM ledger_rows u
               JOIN file_language f ON f.file_id = u.source_file_id
               JOIN symbol_texts t ON t.id = u.receiver_id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(String, i64, String)>>>()?;
    let mut point = conn.prepare("INSERT INTO kept_receiver VALUES (?1, ?2, ?3)")?;
    for (language, old, text) in receivers {
        let Some(kept) = withheld(&language, &text) else {
            continue;
        };
        point.execute(params![language, old, symbol_id(conn, &kept)?])?;
    }
    let changed = conn.execute(
        "UPDATE ledger_rows SET receiver_id = k.new_id
           FROM file_language f, kept_receiver k
          WHERE f.file_id = ledger_rows.source_file_id
            AND k.language = f.language AND k.old_id = ledger_rows.receiver_id",
        [],
    )?;
    conn.execute_batch("DROP TABLE temp.file_language; DROP TABLE temp.kept_receiver;")?;
    Ok(changed)
}

/// The ledger reasons that quote an expression of the source, and the callee of
/// those that are named after a literal. Each keeps a text of its own, so no
/// two become one row.
fn rewrite_ledger_reasons(conn: &Connection) -> Result<usize> {
    /// Reasons made of an expression or a literal, by how they begin.
    const DISPATCH: &str = "dynamic_dispatch: ";
    const MIDDLEWARE: &str = "route middleware ";
    const KEPT: &str = "<withheld ";
    let shapes = conn
        .prepare("SELECT id, head FROM ledger_text_shapes")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    let mut write =
        conn.prepare("UPDATE ledger_text_shapes SET head = ?2, mid = '', tail = '' WHERE id = ?1")?;
    let mut rename = conn.prepare(
        "UPDATE ledger_rows SET callee_id = ?2
          WHERE callee_id <> ?2
            AND reason_id IN (SELECT id FROM ledger_texts WHERE shape_id = ?1)",
    )?;
    let mut changed = 0;
    for (id, head) in shapes {
        let says = |family: &str| head.find(family).map(|at| at + family.len());
        // A quoted text with a quoted text in it is an expression, too.
        let nested = || head.find(r#"\\\""#).and(says("reason: \""));
        let Some(at) = says(DISPATCH).or_else(|| says(MIDDLEWARE)).or_else(nested) else {
            continue;
        };
        if head[at..].starts_with(KEPT) {
            continue;
        }
        changed += write.execute(params![id, format!("{}{KEPT}{id}>\" }}", &head[..at])])?;
        if head.contains(DISPATCH) {
            rename.execute(params![id, symbol_id(conn, WITHHELD_LITERAL_VALUE)?])?;
        }
    }
    Ok(changed)
}

/// The dictionary's id for `text`, added if it is new.
fn symbol_id(conn: &Connection, text: &str) -> rusqlite::Result<i64> {
    let known = conn
        .prepare_cached("SELECT id FROM symbol_texts WHERE text = ?1")?
        .query_row([text], |row| row.get(0))
        .optional()?;
    match known {
        Some(id) => Ok(id),
        None => conn
            .prepare_cached("INSERT INTO symbol_texts (text) VALUES (?1)")?
            .insert([text]),
    }
}

/// Verdicts that repeat an annotation, in their rows and in the analysis
/// document beside them.
fn rewrite_dead_reasons(conn: &Connection, said: &HashMap<String, String>) -> Result<usize> {
    let mut withhold = |reason: &str| {
        said.get(reason).cloned().or_else(|| {
            said.iter()
                .find(|(old, _)| reason.contains(old.as_str()))
                .map(|(old, kept)| reason.replace(old.as_str(), kept))
        })
    };
    let mut changed = 0;
    let reasons = conn
        .prepare(
            "SELECT DISTINCT exemption_reason FROM generation_dead_symbols
              WHERE exemption_reason IS NOT NULL",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for reason in reasons {
        if let Some(kept) = withhold(&reason) {
            changed += conn.execute(
                "UPDATE generation_dead_symbols SET exemption_reason = ?2
                  WHERE exemption_reason = ?1",
                params![reason, kept],
            )?;
        }
    }
    let analyses = conn
        .prepare("SELECT id, analysis_json FROM generations")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    for (id, analysis) in analyses {
        let mut analysis: Value = serde_json::from_str(&analysis)?;
        let mut touched = false;
        for dead in items_of(analysis.get_mut("dead_symbols")) {
            touched |= withhold_strings(dead, &mut withhold);
        }
        if touched {
            changed += conn.execute(
                "UPDATE generations SET analysis_json = ?2 WHERE id = ?1",
                params![id, analysis.to_string()],
            )?;
        }
    }
    Ok(changed)
}

fn rewrite_gaps(conn: &Connection) -> Result<usize> {
    let mut changed = 0;
    let reasons = conn
        .prepare("SELECT DISTINCT reason FROM generation_coverage_gaps")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for reason in reasons {
        if let Some(kept) = first_line(&reason) {
            changed += conn.execute(
                "UPDATE generation_coverage_gaps SET reason = ?2 WHERE reason = ?1",
                params![reason, kept],
            )?;
        }
    }
    Ok(changed)
}

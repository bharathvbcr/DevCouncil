//! The `routes` / `shape-check` / `api-impact` views, end to end.
//!
//! The unit tests in `devmap_query::api_routes` cover the logic. These prove
//! the two properties that only exist once a real index and a real process are
//! in the picture: that a route the resolver bound is actually visible to the
//! CLI, and that a scan which did not finish cannot reach a caller looking like
//! one that did.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

/// A repository with one Flask route, its handler, and one client that calls it.
fn fixture(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-api-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("api")).unwrap();
    std::fs::create_dir_all(root.join("web")).unwrap();
    // `@app.get`, so the verb is named by the decorator itself. Flask's
    // classic `@app.route(..., methods=[...])` is bound too and is covered by
    // the graph tests; keeping this fixture on the simpler shape means a
    // failure here is a failure of the view, not of the extractor.
    std::fs::write(
        root.join("api/server.py"),
        "from fastapi import FastAPI\n\
         app = FastAPI()\n\
         \n\
         @app.get('/api/users/{uid}')\n\
         def get_user(uid):\n\
         \x20   return {'name': 'x', 'email': 'y'}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("web/client.js"),
        "async function load(id) {\n\
        \x20 const res = await fetch(`/api/users/${id}`);\n\
        \x20 const data = await res.json();\n\
        \x20 return data.name;\n\
         }\n",
    )
    .unwrap();
    root
}

fn run(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(devmap())
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        // A walk cancelled at the default 30 ms, as on a busy host, cannot say
        // that a store is stale.
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "60000")
        .output()
        .expect("devmap invocation")
}

fn build(root: &Path) {
    let output = run(root, &["--progress", "never", "build", "."]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn json(output: &std::process::Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "not JSON ({err}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn a_route_the_resolver_bound_is_visible_with_its_handler_and_its_caller() {
    let root = fixture("bound");
    build(&root);

    let mapped = json(&run(&root, &["routes", ".", "--json"]));
    let routes = mapped["routes"].as_array().expect("routes array");
    assert!(!routes.is_empty(), "no routes: {mapped}");

    let route = &routes[0];
    assert_eq!(route["verb"], "GET");
    assert_eq!(route["path"], "/api/users/{uid}");
    assert_eq!(route["normalized_path"], "/api/users/*");
    assert_eq!(route["handlers"][0]["name"], "get_user");
    // Resolved by id, not by name: both endpoints of the `routes_to` edge are
    // node identities now, so the handler is found without a name lookup that
    // two same-named functions could make ambiguous.
    assert_eq!(route["handlers"][0]["resolution"], "id");
    // The declaring file and the node's own id, which the row is keyed on:
    // two files serving one verb and path are two rows, not one merged one.
    assert_eq!(route["file"], "api/server.py");
    assert_eq!(route["id"], "api/server.py::GET /api/users/{uid}");
    assert_eq!(route["line"], 4);

    // The caller, and the verb that finds it.
    //
    // Both endpoints of the `routes_to` edge are node identities now — the
    // source is `api/server.py::GET /api/users/{uid}` — so anything that reads
    // the verb out of that string instead of off the route node produces
    // `API/SERVER.PY::GET`, which `verbs_compatible` matches against no client
    // verb at all. The route then reports no consumers while the scan reports
    // itself complete, which is the one answer this view must never give.
    // Checked by mutation: replacing the node read with the raw id fails
    // exactly here.
    let consumers = route["consumers"].as_array().expect("consumers array");
    assert_eq!(
        consumers.len(),
        1,
        "the client in web/client.js calls this route: {route}"
    );
    assert!(consumers[0]["path"]
        .as_str()
        .unwrap_or_default()
        .ends_with("client.js"));

    // The framework is the route node's, no longer dropped at the store
    // boundary. FastAPI has no middleware producer, so its middleware is
    // unknown — null, never `[]` — and nothing in this repository claims the
    // capability.
    assert_eq!(
        route["framework"], "fastapi/flask",
        "the route node carries the framework the resolver knew: {route}"
    );
    assert!(route["middleware"].is_null());
    assert_eq!(mapped["capabilities"]["framework_available"], true);
    assert_eq!(mapped["capabilities"]["middleware_available"], false);
    assert_eq!(
        mapped["capabilities"]["routes_without_a_route_node"], 0,
        "a freshly built generation has a node for every route it bound"
    );

    // The scan reached both files and says what "complete" covers.
    assert_eq!(mapped["scan"]["complete"], true);
    assert!(mapped["scan"]["scope"]
        .as_str()
        .unwrap()
        .contains("not the whole working tree"));

    let _ = std::fs::remove_dir_all(&root);
}

/// Route middleware, end to end: extracted, bound to a `registers` edge,
/// stored, and read back by `devmap routes` — for an Express app and a chi
/// router. The Express route runs the router's `use` and its own inline
/// middleware, in that order; the Go route runs its router's `Use`.
#[test]
fn express_and_go_routes_report_their_middleware() {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "devmap-api-middleware-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("server")).unwrap();
    std::fs::create_dir_all(root.join("gosvc")).unwrap();
    std::fs::write(
        root.join("server/auth.js"),
        "function requireAuth(req, res, next) { next(); }\nmodule.exports = { requireAuth };\n",
    )
    .unwrap();
    std::fs::write(
        root.join("server/app.js"),
        "const express = require('express');\n\
         const { requireAuth } = require('./auth');\n\
         const app = express();\n\
         app.use(requireAuth);\n\
         app.get('/api/items', audit, listItems);\n\
         function audit(req, res, next) { next(); }\n\
         function listItems(req, res) { res.json({ items: [] }); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("gosvc/routes.go"),
        "package gosvc\n\n\
         import (\n\t\"net/http\"\n\n\t\"github.com/go-chi/chi/v5\"\n)\n\n\
         func Routes(r chi.Router) {\n\
         \tr.Use(Authenticate)\n\
         \tr.Get(\"/api/orders\", ListOrders)\n\
         }\n\n\
         func Authenticate(next http.Handler) http.Handler { return next }\n\n\
         func ListOrders(w http.ResponseWriter, req *http.Request) {}\n",
    )
    .unwrap();
    build(&root);

    let mapped = json(&run(&root, &["routes", ".", "--json"]));
    let route = |path: &str| {
        mapped["routes"]
            .as_array()
            .expect("routes array")
            .iter()
            .find(|route| route["path"] == path)
            .unwrap_or_else(|| panic!("no route {path}: {mapped}"))
            .clone()
    };
    let bound = |route: &serde_json::Value| -> Vec<(String, String, String)> {
        route["middleware"]
            .as_array()
            .unwrap_or_else(|| panic!("a producer ran, so middleware is a list: {route}"))
            .iter()
            .map(|entry| {
                (
                    entry["name"].as_str().unwrap_or_default().to_string(),
                    entry["scope"].as_str().unwrap_or_default().to_string(),
                    entry["symbol"]["path"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    };

    let items = route("/api/items");
    assert_eq!(items["framework"], "express", "{items}");
    assert_eq!(items["handlers"][0]["name"], "listItems", "{items}");
    assert_eq!(
        bound(&items),
        [
            (
                "requireAuth".into(),
                "router".into(),
                "server/auth.js".into()
            ),
            ("audit".into(), "route".into(), "server/app.js".into()),
        ],
        "{items}"
    );

    let orders = route("/api/orders");
    assert_eq!(orders["framework"], "chi", "{orders}");
    assert_eq!(orders["handlers"][0]["name"], "ListOrders", "{orders}");
    assert_eq!(
        bound(&orders),
        [(
            "Authenticate".into(),
            "router".into(),
            "gosvc/routes.go".into()
        )],
        "{orders}"
    );

    assert_eq!(
        mapped["capabilities"]["middleware_available"], true,
        "{mapped}"
    );
    assert_eq!(
        mapped["capabilities"]["routes_with_middleware"], 2,
        "{mapped}"
    );

    // The edges themselves made it through the store: the view above could
    // have resolved names some other way, `cypher` reads the edge kind.
    let edges = json(&run(
        &root,
        &[
            "--json",
            "cypher",
            "MATCH (a)-[r:registers]->(b) RETURN a, b",
        ],
    ));
    assert_eq!(edges["ok"], true, "{edges}");
    assert_eq!(edges["total"], 3, "three middleware bindings: {edges}");

    let impact = json(&run(&root, &["api-impact", "/api/items", ".", "--json"]));
    assert_eq!(impact["middleware"], items["middleware"], "{impact}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_scan_that_stopped_early_cannot_report_a_route_as_uncalled() {
    let root = fixture("budget");
    build(&root);

    let full = json(&run(
        &root,
        &["api-impact", "/api/users/{uid}", ".", "--json"],
    ));
    assert_eq!(full["found"], true);
    assert_eq!(full["scan"]["complete"], true);

    // The same question with the scan cut short. Whatever it finds, it must not
    // reach a risk band that reads as "safe to change".
    let starved = json(&run(
        &root,
        &[
            "api-impact",
            "/api/users/{uid}",
            ".",
            "--max-files",
            "0",
            "--json",
        ],
    ));
    assert_eq!(starved["scan"]["complete"], false);
    assert_eq!(starved["scan"]["files_read"], 0);
    assert_eq!(starved["consumers"].as_array().unwrap().len(), 0);
    assert_eq!(
        starved["risk"], "unknown",
        "an unfinished scan with no caller found must not report a risk band \
         that a finished one would earn"
    );
    assert!(starved["risk_reason"]
        .as_str()
        .unwrap()
        .contains("not evidence"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn shape_check_separates_agreement_from_having_nothing_to_compare() {
    let root = fixture("shape");
    build(&root);

    let checked = json(&run(&root, &["shape-check", ".", "--json"]));
    let checks = checked["checks"].as_array().expect("checks");
    assert!(!checks.is_empty(), "no checks: {checked}");

    // Every verdict is one of the four the module defines, and none of them is
    // a bare boolean that conflates "agrees" with "nothing was read".
    for check in checks {
        let verdict = check["verdict"].as_str().unwrap_or("");
        assert!(
            matches!(
                verdict,
                "agrees" | "agrees_on_what_was_scanned" | "mismatch" | "no_consumer_keys"
            ),
            "unexpected verdict {verdict:?}"
        );
        if verdict == "no_consumer_keys" {
            assert_eq!(check["mismatch"], false);
            assert!(
                check["consumer_keys"].as_array().unwrap().is_empty(),
                "a route with keys to compare must not report having none"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_text_output_names_the_scan_when_it_did_not_finish() {
    let root = fixture("text");
    build(&root);

    let quiet = run(&root, &["routes", "."]);
    let text = String::from_utf8_lossy(&quiet.stdout);
    assert!(
        !text.contains("scan incomplete"),
        "a complete scan must not warn: {text}"
    );

    let starved = run(&root, &["routes", ".", "--max-files", "0"]);
    let text = String::from_utf8_lossy(&starved.stdout);
    assert!(
        text.contains("scan incomplete") && text.contains("lower bounds"),
        "an incomplete scan must say so in the human output too: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cli_json_route_shape_and_impact_stamp_stale_and_degraded_index_state() {
    let root = fixture("health-stamp");
    build(&root);

    // 1. Healthy fresh store reports ready without recovery_action.
    for args in [
        &["routes", ".", "--json"][..],
        &["shape-check", ".", "--json"][..],
        &["api-impact", "/api/users/{uid}", ".", "--json"][..],
    ] {
        let out = json(&run(&root, args));
        assert_eq!(
            out["index_state"], "ready",
            "healthy store for {args:?} must report ready: {out}"
        );
        assert!(
            out.get("recovery_action").is_none(),
            "healthy store for {args:?} must omit recovery_action: {out}"
        );
    }

    // 2. Modify an indexed source file -> stale store must report stale + recovery_action.
    let mut existing = std::fs::read_to_string(root.join("api/server.py")).unwrap();
    existing.push_str("\n# modified after build\n");
    std::fs::write(root.join("api/server.py"), existing).unwrap();

    for args in [
        &["routes", ".", "--json"][..],
        &["shape-check", ".", "--json"][..],
        &["api-impact", "/api/users/{uid}", ".", "--json"][..],
    ] {
        let out = json(&run(&root, args));
        assert_eq!(
            out["index_state"], "stale",
            "stale store for {args:?} must report stale: {out}"
        );
        assert!(
            out["recovery_action"].is_object() && out["recovery_action"]["command"].is_string(),
            "stale store for {args:?} must include recovery_action: {out}"
        );
    }

    // 3. Damage nodes_fts -> degraded store must report degraded + recovery_action.
    let db = devmap_query::paths::store_path(&root);
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute("DELETE FROM nodes_fts", []).unwrap();
    drop(raw);

    for args in [
        &["routes", ".", "--json"][..],
        &["shape-check", ".", "--json"][..],
        &["api-impact", "/api/users/{uid}", ".", "--json"][..],
    ] {
        let out = json(&run(&root, args));
        assert_eq!(
            out["index_state"], "degraded",
            "degraded store for {args:?} must report degraded: {out}"
        );
        assert!(
            out["recovery_action"].is_object() && out["recovery_action"]["command"].is_string(),
            "degraded store for {args:?} must include recovery_action: {out}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

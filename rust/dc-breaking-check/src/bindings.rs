//! Which handlers a file binds to its routes.

use std::path::Path;

use devmap_extract::frameworks::{call_arguments, extract_framework_routes};
use devmap_extract::languages::{detect_language, is_test_path};
use devmap_extract::model::ExtractedRoute;
use devmap_extract::secret::is_secret_path;
use devmap_query::api_routes::{normalize_route_path, verbs_compatible};
use serde_json::Value;

use crate::returns::HandlerText;

/// A route as a file registers it.
#[derive(Clone, Debug)]
pub struct Binding {
    verb: String,
    path: String,
    /// The handler by the name it is declared with. Empty when the registration
    /// does not name one, as for `(req, res) => ..` and `wrap(handler)`.
    pub handler: String,
    /// The module that the file imports the handler from.
    module: Option<String>,
    /// What the registration passes after the path.
    pub arguments: HandlerText,
    /// Whether a function is written out in `arguments`.
    pub is_inline: bool,
}

impl Binding {
    /// Whether this is the route of `row`, a row of the route map.
    pub fn is_for(&self, row: &Value) -> bool {
        let verb = row["verb"].as_str().unwrap_or("ANY");
        row["normalized_path"] == self.path.as_str()
            && (verbs_compatible(verb, &self.verb) || verbs_compatible(&self.verb, verb))
    }

    pub fn same_handler(&self, other: &Self) -> bool {
        (&self.handler, &self.module) == (&other.handler, &other.module)
    }

    pub fn is_imported(&self) -> bool {
        self.module.is_some()
    }

    /// Whether this names `handler` within an expression, as `wrap(handler)` does.
    pub fn wraps(&self, handler: &str) -> bool {
        self.handler.is_empty() && self.arguments.words.contains(handler)
    }
}

/// The routes that `source`, the text of the file at `path`, registers.
pub fn bindings(path: &str, source: &str) -> Vec<Binding> {
    // As in the index, a test registers no route. A secret file is not read.
    if is_test_path(path) || is_secret_path(path) {
        return Vec::new();
    }
    let language = detect_language(Path::new(path));
    let scanned = extract_framework_routes(language, source).unwrap_or_default();
    if scanned.is_empty() {
        return Vec::new();
    }
    read(path, source, scanned)
}

/// The parsed file has no route that is only in a comment, and has the imports.
#[cfg(feature = "parse")]
fn read(path: &str, source: &str, _: Vec<ExtractedRoute>) -> Vec<Binding> {
    let file = devmap_extract::extract_file(path, source);
    let mut bindings = Vec::from_iter(file.routes.into_iter().map(|r| binding(path, source, r)));
    for binding in &mut bindings {
        let imported = file.imports.iter().find_map(|import| {
            let locals = import.local_names.iter().chain(&import.alias);
            let at = locals.clone().position(|name| *name == binding.handler)?;
            Some((import.imported_names.get(at), &import.module_specifier))
        });
        if let Some((name, module)) = imported {
            binding.module = Some(module.clone());
            if let Some(name) = name.filter(|name| !matches!(name.as_str(), "default" | "*")) {
                binding.handler = name.clone();
            }
        }
    }
    bindings
}

#[cfg(not(feature = "parse"))]
fn read(path: &str, source: &str, scanned: Vec<ExtractedRoute>) -> Vec<Binding> {
    let routes = scanned.into_iter();
    routes.map(|r| binding(path, source, r)).collect()
}

fn binding(path: &str, source: &str, route: ExtractedRoute) -> Binding {
    let arguments = call_arguments(source, route.span.end_byte).map_or("", |(text, _)| text);
    let function = ["=>", "function", "func("];
    Binding {
        verb: route.http_method,
        path: normalize_route_path(&route.path_pattern),
        handler: route.handler_name,
        module: None,
        arguments: HandlerText::read(path, arguments),
        is_inline: function.iter().any(|sign| arguments.contains(sign)),
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;

    #[test]
    fn a_binding_names_its_handler_and_where_it_comes_from() {
        for (import, handler, module) in [
            ("import { me } from './a';", "me", Some("./a")),
            ("import { you as me } from './a';", "you", Some("./a")),
            ("import { x, me } from './b';", "me", Some("./b")),
            ("const { me } = require('./a');", "me", Some("./a")),
            ("import me from './a';", "me", Some("./a")),
            ("function me() {}", "me", None),
        ] {
            let text = format!("{import}\n// app.get('/a', x);\napp.get('/a', auth, me);\n");
            let found = bindings("s.ts", &text);
            assert_eq!(found.len(), 1, "{import}");
            assert_eq!(found[0].handler, handler, "{import}");
            assert_eq!(found[0].module.as_deref(), module, "{import}");
            assert!(!found[0].is_inline && !found[0].wraps("me"));
        }
        let wrapped = bindings("s.ts", "app.get('/a', wrap(me));");
        assert!(wrapped[0].wraps("me") && !wrapped[0].wraps("you"));
        let inline = bindings("s.ts", "app.get('/a', (q, s) => s.json({ b: 1 }));");
        assert_eq!(inline[0].handler, "");
        assert!(inline[0].is_inline && inline[0].arguments.can_return("b"));
    }
}

//! Which handlers a file binds to its routes.

use std::collections::BTreeMap;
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
    /// What comes before the name, as `users` in `users.show`.
    #[cfg(feature = "parse")]
    receiver: String,
    /// The module that the file imports the handler from.
    pub module: Option<String>,
    /// The handler as `module` names it, which is not how a default import does.
    export: String,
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
        (&self.export, &self.module) == (&other.export, &other.module)
    }

    /// Spells the module as `file_key` does, for a registration in the file at
    /// `path`. `earlier` has the key that a renamed file had before.
    pub fn resolve(&mut self, path: &str, earlier: &BTreeMap<String, String>) {
        self.module = self.module.take().map(|module| {
            let key = module_key(path, &module);
            earlier.get(&key).cloned().unwrap_or(key)
        });
    }

    /// Whether this names `handler` within an expression, as `wrap(handler)` does.
    pub fn wraps(&self, handler: &str) -> bool {
        self.handler.is_empty() && self.arguments.words.contains(handler)
    }
}

/// The path of a file as an import of it can spell it.
pub fn file_key(path: &str) -> String {
    let scripts = [
        ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".py",
    ];
    let end = scripts.iter().find_map(|end| path.strip_suffix(end));
    let key = end.unwrap_or(path);
    let package = ["/index", "/__init__"];
    let package = package.iter().find_map(|end| key.strip_suffix(end));
    package.unwrap_or(key).to_string()
}

/// The `file_key` that `module` names in the file at `path`. One that is not
/// relative can lack the first folders.
fn module_key(path: &str, module: &str) -> String {
    let (ups, rest) = if path.ends_with(".py") {
        let rest = module.trim_start_matches('.');
        (module.len() - rest.len(), rest.replace('.', "/"))
    } else {
        let first = module.split('/').next();
        (
            usize::from(matches!(first, Some("." | ".."))),
            module.into(),
        )
    };
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.truncate(if ups == 0 {
        0
    } else {
        parts.len().saturating_sub(ups)
    });
    for part in rest.split('/') {
        match part {
            "" | "." | "@" | "~" => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    file_key(&parts.join("/"))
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
        // The part that an import can bring in, and what is reached through it.
        let whole = format!("{}.{}", binding.receiver, binding.handler);
        let whole = whole.trim_start_matches('.');
        let imported = file.imports.iter().find_map(|import| {
            let module = import.module_specifier.as_str();
            if binding.receiver == module {
                return Some((module, None, binding.handler.as_str()));
            }
            let (root, rest) = whole.split_once('.').unwrap_or((whole, ""));
            let mut locals = import.local_names.iter().chain(&import.alias);
            let name = import
                .imported_names
                .get(locals.position(|name| name == root)?);
            let name = name.filter(|name| !matches!(name.as_str(), "default" | "*"));
            Some((module, name, rest))
        });
        let Some((module, name, rest)) = imported else {
            continue;
        };
        let name = name.map_or("", String::as_str);
        let export = format!("{name}.{rest}");
        let mut export = export.trim_matches('.');
        let mut module = module.to_string();
        // Python imports a module by name from its package.
        if let Some((package, name)) = export.rsplit_once('.').filter(|_| path.ends_with(".py")) {
            let dot = if module.ends_with('.') { "" } else { "." };
            module = format!("{module}{dot}{package}");
            export = name;
        }
        if let Some(name) = export.rsplit('.').next().filter(|name| !name.is_empty()) {
            binding.handler = name.to_string();
        }
        binding.export = export.to_string();
        binding.module = Some(module);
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
    // A function that is written out here has a name of no account.
    let mut handler = route.handler_name;
    if arguments.contains(&format!("function {handler}(")) {
        handler.clear();
    }
    Binding {
        verb: route.http_method,
        path: normalize_route_path(&route.path_pattern),
        #[cfg(feature = "parse")]
        receiver: receiver(arguments, &handler).to_string(),
        module: None,
        export: handler.clone(),
        handler,
        arguments: HandlerText::read(path, arguments),
        is_inline: function.iter().any(|sign| arguments.contains(sign)),
    }
}

/// What `arguments` reach `handler` through.
#[cfg(feature = "parse")]
fn receiver<'a>(arguments: &'a str, handler: &str) -> &'a str {
    if handler.is_empty() {
        return "";
    }
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    let mut found = arguments.rmatch_indices(handler).filter_map(|(at, _)| {
        let before = arguments[..at].strip_suffix('.')?;
        // Asked first: only the match that is returned is scanned backwards.
        if arguments[at + handler.len()..].starts_with(is_part) {
            return None;
        }
        let start = before.rfind(|c| !is_part(c) && c != '.');
        let start = start.map_or(0, |at| {
            at + before[at..].chars().next().map_or(1, char::len_utf8)
        });
        Some(&before[start..])
    });
    found.next().unwrap_or("")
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

    /// The handler and the module of the one route of `text`.
    fn origin(path: &str, text: &str, earlier: &[(&str, &str)]) -> String {
        let earlier = earlier.iter().map(|(a, b)| (a.to_string(), b.to_string()));
        let mut found = bindings(path, text);
        found[0].resolve(path, &earlier.collect());
        let module = found[0].module.as_deref().unwrap_or("-");
        format!("{} {module}", found[0].export)
    }

    #[test]
    fn one_handler_is_known_however_it_is_imported() {
        for (import, handler, expected) in [
            ("import { me } from './h';", "me", "me a/h"),
            ("import { me as x } from './h.js';", "x", "me a/h"),
            ("import * as h from '../a/h/index';", "h.me", "me a/h"),
            ("const h = require('./h');", "h.me", "me a/h"),
            ("import { me } from '../b/moved';", "me", "me a/h"),
            ("import { one } from './h';", "one.me", "one.me a/h"),
            ("import me from './h';", "me", " a/h"),
            ("import you from './h';", "you", " a/h"),
            ("import { me } from '@/a/h';", "me", "me a/h"),
            ("", "h.me", "me -"),
            ("", "function me(q, s) {}", " -"),
        ] {
            let text = format!("{import}\napp.get('/a', 'é', {handler});\n");
            let found = origin("a/s.ts", &text, &[("b/moved", "a/h")]);
            assert_eq!(found, expected, "{import} {handler}");
        }
        for (import, handler, expected) in [
            ("from . import views", "views.me", "me a/views"),
            ("from .views import me", "me", "me a/views"),
            ("from ..a import views as v", "v.me", "me a/views"),
            ("import a.views", "a.views.me", "me a/views"),
            ("import a.views as v", "v.Me.as_view()", "Me a/views"),
        ] {
            let text = format!(
                "from django.urls import path\n{import}\nurlpatterns = [path('a', {handler})]\n"
            );
            assert_eq!(origin("a/urls.py", &text, &[]), expected, "{import}");
        }
    }
}

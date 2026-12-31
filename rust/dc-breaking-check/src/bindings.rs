//! Which handlers a file binds to its routes.

use std::collections::BTreeMap;
use std::path::Path;

use devmap_extract::frameworks::{call_arguments, extract_framework_routes};
use devmap_extract::languages::{detect_language, is_test_path};
#[cfg(feature = "parse")]
use devmap_extract::model::ExtractedImport;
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
    receiver: String,
    /// The class of the object before the name, when this file makes it, as
    /// `const users = new Users()` does.
    pub class: Option<String>,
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

    /// Whether nothing comes before the name.
    pub fn is_bare(&self) -> bool {
        self.receiver.is_empty()
    }

    /// Whether a module exports what has the handler and not the handler itself.
    pub fn is_member(&self) -> bool {
        self.export.contains('.')
    }

    /// The name that a module has to export for this handler: that of the class or the
    /// object that has it, or its own.
    pub fn exported_name(&self) -> &str {
        match self.export.split('.').next() {
            Some("") | None => "default",
            Some(root) => root,
        }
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
    let mut classes = BTreeMap::new();
    for binding in &mut bindings {
        // The part that an import can bring in, and what is reached through it.
        let whole = format!("{}.{}", binding.receiver, binding.handler);
        let whole = whole.trim_start_matches('.');
        let Some((module, name, rest)) = imported(path, &file.imports, &binding.receiver, whole)
        else {
            let receiver = binding.receiver.as_str();
            if receiver.is_empty() || receiver.contains('.') {
                continue;
            }
            if classes.len() < MAX_OBJECTS || classes.contains_key(receiver) {
                let class = classes.entry(receiver.to_string());
                let class = class.or_insert_with(|| class_of(path, source, receiver));
                if let Some(class) = class.clone() {
                    binding.reach_through(path, &file.imports, &class);
                }
            }
            continue;
        };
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
        class: None,
        receiver: receiver(arguments, &handler).to_string(),
        module: None,
        export: handler.clone(),
        handler,
        arguments: HandlerText::read(path, arguments),
        is_inline: function.iter().any(|sign| arguments.contains(sign)),
    }
}

/// How many objects of one file are looked up. Each one is searched for in all of it.
#[cfg(feature = "parse")]
const MAX_OBJECTS: usize = 64;

/// The module that `whole`, a name with what is reached through it, is imported from,
/// the name it has there, and what is reached through that. The name is empty for a
/// default import and for a module as a whole.
#[cfg(feature = "parse")]
fn imported<'a>(
    path: &str,
    imports: &'a [ExtractedImport],
    receiver: &str,
    whole: &'a str,
) -> Option<(&'a str, &'a str, &'a str)> {
    let (root, rest) = whole.split_once('.').unwrap_or((whole, ""));
    imports.iter().find_map(|import| {
        let module = import.module_specifier.as_str();
        if !receiver.is_empty() && receiver == module {
            return Some((module, "", whole.rsplit('.').next()?));
        }
        // Go takes the name from the path when the import gives none.
        if path.ends_with(".go") && import.alias.is_none() {
            return (root == go_name(module) && !rest.is_empty()).then_some((module, "", rest));
        }
        let mut locals = import.local_names.iter().chain(&import.alias);
        let name = import
            .imported_names
            .get(locals.position(|name| name == root)?);
        let name = name.filter(|name| !matches!(name.as_str(), "default" | "*"));
        Some((module, name.map_or("", String::as_str), rest))
    })
}

/// The name of a Go package by its import path, where `v2` is only a version.
#[cfg(feature = "parse")]
fn go_name(module: &str) -> &str {
    let mut parts = module.rsplit('/');
    let last = parts.next().unwrap_or("");
    let version = last.strip_prefix('v').unwrap_or("");
    let is_version = !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit());
    match parts.next().filter(|_| is_version) {
        Some(before) => before,
        None => last,
    }
}

#[cfg(feature = "parse")]
impl Binding {
    /// Takes the handler for a method of `class`, as this file names it.
    fn reach_through(&mut self, path: &str, imports: &[ExtractedImport], class: &str) {
        let mut name = class.to_string();
        if let Some((module, exported, rest)) = imported(path, imports, "", class) {
            self.module = Some(module.to_string());
            name = format!("{exported}.{rest}").trim_matches('.').to_string();
        }
        self.export = format!("{name}.{}", self.handler);
        // A default export has its name in its own file.
        let own = name.rsplit('.').next().filter(|name| !name.is_empty());
        self.class = own.map(str::to_string);
    }
}

/// The class that `object` is made of, when every value that `source` gives to a name
/// like it is made of that one.
#[cfg(feature = "parse")]
fn class_of(path: &str, source: &str, object: &str) -> Option<String> {
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    // Python calls the class, and Go writes the value out.
    let open = if path.ends_with(".go") { '{' } else { '(' };
    let is_script = !path.ends_with(".go") && !path.ends_with(".py");
    let mut found: Option<&str> = None;
    for (at, _) in source.match_indices(object) {
        let after = &source[at + object.len()..];
        if source[..at].ends_with(|c| is_part(c) || c == '.') || after.starts_with(is_part) {
            continue;
        }
        let mut after = after.trim_start();
        // `users: Users = ..` and `users := ..`
        if let Some(rest) = after
            .strip_prefix(':')
            .filter(|rest| !rest.starts_with('='))
        {
            let end = rest.find(['=', '\n', ',', ')', ';']).unwrap_or(rest.len());
            after = &rest[end..];
        }
        let after = after.strip_prefix(':').unwrap_or(after);
        let Some(value) = after.strip_prefix('=') else {
            continue;
        };
        if value.starts_with(['=', '>']) {
            continue;
        }
        let value = value.trim_start();
        let is_new = value.strip_prefix("new ").map(str::trim_start);
        let value = is_new.unwrap_or(value.trim_start_matches('&'));
        let end = value.find(|c: char| !is_part(c) && c != '.');
        let (class, rest) = value.split_at(end.unwrap_or(value.len()));
        let own = class.rsplit('.').next().unwrap_or("");
        let is_class = !is_script && own.starts_with(char::is_uppercase);
        let is_made = is_new.is_some() || (is_class && rest.starts_with(open));
        if !is_made || own.is_empty() || found.is_some_and(|found| found != class) {
            return None;
        }
        found = Some(class);
    }
    found.map(str::to_string)
}

/// A name that a file passes on.
#[derive(Clone, Debug)]
pub struct Reexport {
    /// `*` for all that `module` exports.
    pub exported: String,
    /// The name it has where it comes from. `*` for the module as a whole.
    pub name: String,
    /// As `file_key` spells it. `None` for another name in the same file.
    pub module: Option<String>,
}

/// What `source`, the text of the file at `path`, exports and does not declare.
#[cfg(feature = "parse")]
pub fn reexports(path: &str, source: &str) -> Vec<Reexport> {
    let file = devmap_extract::extract_file(path, source);
    let passed_on = |exported: &str, name: &str, module: Option<&str>| Reexport {
        exported: exported.to_string(),
        name: name.to_string(),
        module: module.map(|module| module_key(path, module)),
    };
    // The names that the imports bring in, with the name each one has there.
    let mut brought = Vec::new();
    for import in &file.imports {
        let module = import.module_specifier.as_str();
        let names = import.local_names.iter().zip(&import.imported_names);
        brought.extend(names.map(|(local, name)| (local.as_str(), name.as_str(), module)));
        if let Some(alias) = import
            .alias
            .as_deref()
            .filter(|_| import.imported_names.is_empty())
        {
            let name = if path.ends_with(".py") {
                "*"
            } else {
                "default"
            };
            brought.push((alias, name, module));
        }
    }
    // Every name that a Python file imports can be imported from it.
    if path.ends_with(".py") {
        let all = brought.into_iter();
        return all
            .map(|(local, name, module)| passed_on(local, name, Some(module)))
            .collect();
    }
    let mut found = Vec::new();
    for export in &file.exports {
        let (exported, module) = (export.exported_name.as_str(), &export.module_specifier);
        let name = export.local_name.as_deref().unwrap_or("*");
        if module.is_some() {
            found.push(passed_on(exported, name, module.as_deref()));
        } else if let Some((_, name, module)) = brought.iter().find(|(local, ..)| *local == name) {
            found.push(passed_on(exported, name, Some(module)));
        } else if exported != name {
            found.push(passed_on(exported, name, None));
        }
    }
    found
}

/// Without the parser no binding has a module to follow.
#[cfg(not(feature = "parse"))]
pub fn reexports(_: &str, _: &str) -> Vec<Reexport> {
    Vec::new()
}

/// The path that a `go.mod` gives to its module.
pub fn go_module(text: &str) -> Option<&str> {
    let mut lines = text.lines().map(str::trim_start);
    let path = lines.find_map(|line| {
        let rest = line.strip_prefix("module")?;
        rest.starts_with([' ', '\t', '"', '`']).then_some(rest)
    })?;
    let path = path.split_whitespace().next()?;
    Some(path.trim_matches(['"', '`']))
}

/// What `arguments` reach `handler` through.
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

    #[test]
    fn a_method_of_an_object_is_looked_up_in_the_class_it_is_made_of() {
        let users = "import { Users } from './users';\nconst users = new Users(db);";
        for (setup, handler, expected) in [
            (users, "users.me", "Users.me ./users Users"),
            (
                "import * as u from './users';\nconst users: u.Users = new u.Users();",
                "users.me",
                "Users.me ./users Users",
            ),
            (
                "import U from './users';\nlet users = new U();",
                "users.me",
                ".me ./users -",
            ),
            (
                "class Users {}\nconst users = new Users();",
                "users.me",
                "Users.me - Users",
            ),
            ("const é = new Users();", "é.me", "Users.me - Users"),
            // It is not known what the object is made of.
            ("const users = make();", "users.me", "me - -"),
            ("const users = Users;", "users.me", "me - -"),
            ("const users = Users();", "users.me", "me - -"),
            (
                "let users = new Users();\nusers = new Teams();",
                "users.me",
                "me - -",
            ),
            (
                "let users = new Users();\nusers = other;",
                "users.me",
                "me - -",
            ),
            // These say nothing about it.
            (
                "const users = new Users();\nif (users == x) y.users = 1;\nmyusers = 2;",
                "users.me",
                "Users.me - Users",
            ),
        ] {
            let text = format!("{setup}\napp.get('/a', {handler});\n");
            let found = bindings("s.ts", &text);
            let (module, class) = (found[0].module.as_deref(), found[0].class.as_deref());
            let found = format!(
                "{} {} {}",
                found[0].export,
                module.unwrap_or("-"),
                class.unwrap_or("-")
            );
            assert_eq!(found, expected, "{setup}");
        }
    }

    #[test]
    fn a_go_handler_comes_from_the_package_that_its_name_leads_to() {
        for (import, setup, handler, expected) in [
            (
                "\"x.com/shop/users\"",
                "",
                "users.Me",
                "Me x.com/shop/users -",
            ),
            ("\"x.com/users/v2\"", "", "users.Me", "Me x.com/users/v2 -"),
            (
                "u \"x.com/shop/users\"",
                "",
                "u.Me",
                "Me x.com/shop/users -",
            ),
            ("u \"x.com/shop/users\"", "", "users.Me", "Me - -"),
            (
                "\"x.com/shop/users\"",
                "h := &users.H{DB: db}",
                "h.Me",
                "H.Me x.com/shop/users H",
            ),
            (
                "\"x.com/shop/users\"",
                "h := users.New(db)",
                "h.Me",
                "Me - -",
            ),
            ("\"x.com/shop/users\"", "", "Me", "Me - -"),
        ] {
            let text = format!(
                "package main\nimport (\n\t{import}\n)\nfunc main() {{\n\tr := gin.Default()\n\t{setup}\n\tr.GET(\"/a\", {handler})\n}}\n"
            );
            let found = bindings("main.go", &text);
            let (module, class) = (found[0].module.as_deref(), found[0].class.as_deref());
            let found = format!(
                "{} {} {}",
                found[0].export,
                module.unwrap_or("-"),
                class.unwrap_or("-")
            );
            assert_eq!(found, expected, "{import} {setup} {handler}");
        }
        for (text, module) in [
            ("// a\nmodule x.com/shop // b\n", Some("x.com/shop")),
            ("module \"x.com/shop\"\n", Some("x.com/shop")),
            ("modules x\ngo 1.27\n", None),
            ("", None),
        ] {
            assert_eq!(go_module(text), module, "{text}");
        }
    }

    #[test]
    fn a_file_passes_on_what_it_exports_and_does_not_declare() {
        let found = |path: &str, text: &str| {
            let all = reexports(path, text).into_iter();
            let all = all.map(|r| {
                format!(
                    "{} {} {}",
                    r.exported,
                    r.name,
                    r.module.unwrap_or("-".into())
                )
            });
            let mut all = Vec::from_iter(all);
            all.sort();
            all.join(", ")
        };
        for (text, expected) in [
            ("export { a, b as c } from './x';", "a a h/x, c b h/x"),
            (
                "export * from '../x';\nexport * as n from './y';",
                "* * x, n * h/y",
            ),
            (
                "import { a as b } from './x';\nexport { b, b as c };",
                "b a h/x, c a h/x",
            ),
            (
                "import d from './x';\nimport * as n from './y';\nexport { n };\nexport default d;",
                "default default h/x, n * h/y",
            ),
            (
                "function a() {}\nexport { a, a as b };\nexport default a;",
                "b a -, default a -",
            ),
            (
                "const { a } = require('./x');\nmodule.exports = { a };",
                "a a h/x",
            ),
        ] {
            assert_eq!(found("h/index.ts", text), expected, "{text}");
        }
        let text = "from .x import a, b as c\nfrom ..y import *\nimport app.z as z\n";
        assert_eq!(
            found("h/__init__.py", text),
            "* * y, a a h/x, c b h/x, z * app/z"
        );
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

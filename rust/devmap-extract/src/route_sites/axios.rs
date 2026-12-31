//! The fields of a body that a client reads off a response of axios.
//!
//! axios gives the body as `data`, so a field is two steps from the call, and only
//! the scopes of the names on the way tell whose `data` it is. So the file is
//! parsed, and the value of each call is followed to where it is read. A route
//! check can block for a field that is recorded here, and passes a break for one that
//! is not. So what the code shows to be no field is left out, and where the value goes
//! on through code that is not followed, the text around the call is asked as well.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use super::ScannedRouteSiteRow;
use crate::model::LineIndex;
use crate::syntax::{Node, Tree};

/// Longest file that is parsed a second time for this, in bytes.
const FILE_BYTES: usize = 512 * 1024;
/// Far more than a file of that size takes, for one the parser cannot get past.
const PARSE_TIME: Duration = Duration::from_secs(5);
/// Names and nodes that are looked at in one file, and names that are given on in a
/// row.
const FILE_STEPS: usize = 20_000_000;
const ALIASES: usize = 16;
/// Longer than the name of a function that is known here, in bytes.
const LONGEST_NAME: usize = 64;

/// Texts of a file that can change what a response of axios holds.
const CHANGES: [&str; 3] = ["interceptors.response", "transformResponse", "responseType"];

/// The verbs that a row can have.
const VERBS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

const FUNCTIONS: [&str; 6] = [
    "arrow_function",
    "function_expression",
    "function_declaration",
    "generator_function",
    "generator_function_declaration",
    "method_definition",
];

/// Gives the rows of a file that are calls of axios the fields that are followed off
/// the body. They take the place of what the text around a call seems to read, unless
/// the value is lost on the way: then they are added to it.
pub(super) fn add_body_fields(path: &str, text: &str, rows: &mut [ScannedRouteSiteRow]) {
    let is_changed = || CHANGES.iter().any(|change| text.contains(change));
    if rows.is_empty() || !text.contains("axios") || text.len() > FILE_BYTES || is_changed() {
        return;
    }
    let Some(tree) = parse(path, text) else {
        return;
    };
    let mut file = File::new(text, tree.root_node());
    let mut calls: HashMap<Site, Vec<Option<Fields>>> = HashMap::new();
    for (site, call) in file.calls() {
        let fields = file.body_fields(call);
        calls.entry(site).or_default().push(fields);
    }
    let mut sites: HashMap<Site, Vec<usize>> = HashMap::new();
    for (at, row) in rows.iter().enumerate() {
        let site = (row.line, row.verb.clone(), row.url.clone());
        sites.entry(site).or_default().push(at);
    }
    for (site, found) in calls {
        // The same request twice on a line is told apart by its order alone.
        let at = sites.remove(&site).unwrap_or_default();
        if at.len() != found.len() {
            continue;
        }
        for (at, fields) in at.into_iter().zip(found) {
            let Some(mut fields) = fields else {
                continue;
            };
            if fields.is_lost {
                let text = rows[at].accessed_keys.drain(..);
                let text = text.filter(|name| !fields.written.contains(name));
                fields.read.extend(text);
            }
            rows[at].accessed_keys = fields.read.into_iter().collect();
        }
    }
}

/// What a client does with the fields of one body.
struct Fields {
    read: BTreeSet<String>,
    /// The ones that the client writes itself, and does not read before that.
    written: BTreeSet<String>,
    /// The body goes to code that is not followed, which can read others.
    is_lost: bool,
}

/// The line, the verb and the URL of a request, as a row has them.
type Site = (usize, String, String);

fn parse(path: &str, text: &str) -> Option<Tree> {
    let language = crate::languages::detect_language(Path::new(path));
    if !["javascript", "typescript", "tsx"].contains(&language) {
        return None;
    }
    let (_, grammar) = crate::treesitter::grammar_for(language)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&grammar).ok()?;
    crate::treesitter::parse_until(&mut parser, text, Instant::now() + PARSE_TIME).0
}

/// What a value is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    /// The promise of a response, or of a body.
    Promise(bool),
    Response,
    Body,
}

/// What a method of a promise gives.
enum Chained<'t> {
    /// The call of the method, which is a promise of this.
    Given(Node<'t>, Value),
    /// Nothing of the response: it was followed in the function that got it.
    Dropped,
    /// Something that can be of the response.
    Lost,
}

/// What a name is at one place.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role<'t> {
    /// Declared, for the whole of a node.
    Declared(Node<'t>),
    Written,
    Read,
}

struct File<'t> {
    text: &'t str,
    root: Node<'t>,
    /// Where each name is, in the order of the text.
    names: HashMap<&'t str, Vec<(Node<'t>, Role<'t>)>>,
    steps: usize,
    /// Of the call that is followed: the fields read and where first, the ones that
    /// the client writes itself and where that first ends, what each value on the way
    /// is, the nodes where one goes on and is not followed, and whether the body is
    /// changed in a way that hides its fields.
    read: HashMap<String, usize>,
    written: HashMap<String, usize>,
    values: HashMap<u64, Value>,
    lost: HashSet<u64>,
    is_changed: bool,
    /// The grammar has the `await` of `await axios.get<User>(url)` inside the call.
    is_awaited: bool,
}

impl<'t> File<'t> {
    fn new(text: &'t str, root: Node<'t>) -> Self {
        let mut file = Self {
            text,
            root,
            names: HashMap::new(),
            steps: FILE_STEPS,
            read: HashMap::new(),
            written: HashMap::new(),
            values: HashMap::new(),
            lost: HashSet::new(),
            is_changed: false,
            is_awaited: false,
        };
        for node in nodes(root) {
            let is_name =
                ["identifier", "shorthand_property_identifier_pattern"].contains(&node.kind());
            if is_name && !is_type(node) {
                let role = role(node, &mut file.steps);
                let names = file.names.entry(file.text(node)).or_default();
                names.push((node, role));
            }
        }
        file
    }

    fn text(&self, node: Node<'t>) -> &'t str {
        node.text(self.text).unwrap_or_default()
    }

    /// The requests that axios answers, in the order of the file.
    fn calls(&self) -> Vec<(Site, Node<'t>)> {
        let lines = LineIndex::new(self.text);
        let mut clients = HashMap::new();
        let mut found = Vec::new();
        for call in nodes(self.root).filter(|node| node.kind() == "call_expression") {
            let Some((client, verb)) = self.method(call) else {
                continue;
            };
            // Asked first: the text of a client can be all that is before it.
            let is_name = match client.kind() {
                "member_expression" => client
                    .child_by_field_name("object")
                    .is_some_and(|object| object.kind() == "identifier"),
                kind => kind == "identifier",
            };
            if !is_name || !VERBS.contains(&self.text(verb)) {
                continue;
            }
            let is_axios = clients
                .entry(self.text(client))
                .or_insert_with(|| self.is_axios(client));
            if *is_axios {
                found.extend(self.url(call).map(|url| {
                    let line = lines.line_at(verb.start_byte()) as usize;
                    ((line, self.text(verb).to_ascii_uppercase(), url), call)
                }));
            }
        }
        found
    }

    fn url(&self, call: Node<'t>) -> Option<String> {
        let argument = call.child_by_field_name("arguments")?.named_child(0)?;
        let is_text = ["string", "template_string"].contains(&argument.kind());
        let text = self.text(argument);
        let url = text.get(1..text.len().checked_sub(1)?)?;
        is_text.then(|| url.trim().to_string())
    }

    /// What a call is made on, and the name of what is called.
    fn method(&self, call: Node<'t>) -> Option<(Node<'t>, Node<'t>)> {
        let mut function = call.child_by_field_name("function")?;
        if function.kind() == "await_expression" {
            function = function.named_child(0)?;
        }
        let is_member = function.kind() == "member_expression";
        let object = function.child_by_field_name("object")?;
        let property = function.child_by_field_name("property")?;
        is_member.then_some((object, property))
    }

    /// Whether `client` is axios, or a client that this file makes with it.
    fn is_axios(&self, client: Node<'t>) -> bool {
        if client.kind() == "member_expression" {
            let property = client.child_by_field_name("property");
            let object = client.child_by_field_name("object");
            return property.is_some_and(|name| self.text(name) == "default")
                && object.is_some_and(|object| self.is_library(object));
        }
        self.is_library(client) || self.is_made_by_axios(client)
    }

    /// Whether `client` is the library, and not a client of the same name.
    fn is_library(&self, client: Node<'t>) -> bool {
        let is_import = |name: Node<'t>| {
            let source = match self.declarator(name) {
                Some(declarator) => {
                    let call = declarator.child_by_field_name("value");
                    let call = call.filter(|call| {
                        let function = call.child_by_field_name("function");
                        function.is_some_and(|function| self.text(function) == "require")
                    });
                    call.and_then(|call| call.child_by_field_name("arguments")?.named_child(0))
                }
                None => ancestors(name)
                    .find(|node| node.kind() == "import_statement")
                    .and_then(|import| import.child_by_field_name("source")),
            };
            let source = source.map_or("", |source| self.text(source));
            source.trim_matches(['\'', '"']) == "axios"
        };
        self.text(client) == "axios" && self.is_always("axios", is_import)
    }

    fn is_made_by_axios(&self, client: Node<'t>) -> bool {
        let is_made = |name: Node<'t>| {
            let value = self
                .declarator(name)
                .filter(|made| is_field(*made, "name", name));
            let value = value.and_then(|made| made.child_by_field_name("value"));
            let made = value.and_then(|call| self.method(call));
            made.is_some_and(|(object, name)| {
                self.text(name) == "create" && self.is_library(object)
            })
        };
        let name = self.text(client);
        client.kind() == "identifier"
            && self.is_always(name, is_made)
            && self.declarations(name).next().is_some()
    }

    /// Whether `name` is nothing else in the file than what `is` says, and is given
    /// to no function that can change it.
    fn is_always(&self, name: &str, is: impl Fn(Node<'t>) -> bool) -> bool {
        self.places(name).iter().all(|(node, role)| match role {
            Role::Declared(_) => is(*node),
            Role::Written => false,
            Role::Read => node.parent().is_none_or(|node| node.kind() != "arguments"),
        })
    }

    fn places(&self, name: &str) -> &[(Node<'t>, Role<'t>)] {
        self.names.get(name).map_or(&[], Vec::as_slice)
    }

    fn declarations(&self, name: &str) -> impl Iterator<Item = (Node<'t>, Node<'t>)> + '_ {
        self.places(name)
            .iter()
            .filter_map(|(node, role)| match role {
                Role::Declared(scope) => Some((*node, *scope)),
                _ => None,
            })
    }

    /// The declaration with a value that `name` is in.
    fn declarator(&self, name: Node<'t>) -> Option<Node<'t>> {
        let mut nodes = ancestors(name).take_while(|node| !is_scope(*node));
        nodes.find(|node| node.kind() == "variable_declarator")
    }

    /// The fields that are followed off the body of `call`. `None` when the code
    /// around it does not parse or is too long, not when the value is lost.
    fn body_fields(&mut self, call: Node<'t>) -> Option<Fields> {
        if self.steps == 0 {
            return None;
        }
        self.read.clear();
        self.written.clear();
        self.values.clear();
        self.lost.clear();
        self.is_changed = false;
        let function = call.child_by_field_name("function")?;
        self.is_awaited = function.kind() == "await_expression";
        if scope_of(call)?.has_error() {
            return None;
        }
        self.follow(call, Value::Promise(false), ALIASES);
        if self.steps == 0 {
            return None;
        }
        let read = std::mem::take(&mut self.read);
        let mut written = std::mem::take(&mut self.written);
        written.retain(|name, end| read.get(name).is_none_or(|at| at >= end));
        let mut read: BTreeSet<String> = read.into_keys().collect();
        read.retain(|name| !self.is_changed && !written.contains_key(name));
        Some(Fields {
            read,
            written: written.into_keys().collect(),
            is_lost: self.is_changed || !self.lost.is_empty(),
        })
    }

    /// Notes that a value goes on from `node` and is not followed there.
    fn lose(&mut self, node: Node<'t>) {
        self.lost.insert(node.id());
    }

    /// Follows the value of `node` to where it is read.
    fn follow(&mut self, mut node: Node<'t>, mut value: Value, aliases: usize) {
        while let Some(parent) = node.parent() {
            if let Value::Promise(is_body) = value {
                let is_chained = parent.kind() == "member_expression";
                if self.is_awaited && !(is_chained && self.is_of_a_promise(parent)) {
                    value = awaited(is_body);
                }
            }
            self.values.insert(node.id(), value);
            match (parent.kind(), value) {
                (
                    "parenthesized_expression"
                    | "as_expression"
                    | "satisfies_expression"
                    | "non_null_expression",
                    _,
                ) => {}
                ("await_expression", Value::Promise(is_body)) => {
                    value = awaited(is_body);
                }
                ("member_expression", Value::Promise(_)) if is_field(parent, "object", node) => {
                    let (call, next) = match self.chained(parent, value, aliases) {
                        Chained::Given(call, next) => (call, next),
                        Chained::Dropped => return,
                        Chained::Lost => return self.lose(node),
                    };
                    node = call;
                    value = next;
                    continue;
                }
                ("variable_declarator", Value::Promise(_)) if is_field(parent, "value", node) => {
                    let name = parent.child_by_field_name("name");
                    match name.filter(|name| name.kind() == "identifier") {
                        Some(name) => self.variable(name, value, aliases),
                        None => self.lose(node),
                    }
                    return;
                }
                ("array", Value::Promise(is_body)) => {
                    self.steps = self.steps.saturating_sub(parent.child_count());
                    if self.steps == 0 {
                        return;
                    }
                    match self.name_of_all(parent, node) {
                        Some(name) => self.bind(name, awaited(is_body), aliases),
                        None => self.lose(node),
                    }
                    return;
                }
                (_, Value::Promise(_)) => {
                    if !is_dropped(parent, node) {
                        self.lose(node);
                    }
                    return;
                }
                // `r.data ?? {}`
                ("binary_expression", _) if is_field(parent, "left", node) => {
                    let operator = parent.child_by_field_name("operator");
                    let right = parent.child_by_field_name("right");
                    let is_default = operator.is_some_and(|o| ["??", "||"].contains(&o.kind()))
                        && right.is_some_and(|right| {
                            ["object", "array"].contains(&right.kind())
                                && right.named_child_count() == 0
                        });
                    if !is_default {
                        if !is_dropped(parent, node) {
                            self.lose(node);
                        }
                        return;
                    }
                }
                ("member_expression" | "subscript_expression", _)
                    if is_field(parent, "object", node) =>
                {
                    return self.member(parent, value, aliases);
                }
                ("variable_declarator", _) if is_field(parent, "value", node) => {
                    if let Some(name) = parent.child_by_field_name("name") {
                        self.bind(name, value, aliases);
                    }
                    return;
                }
                ("assignment_expression", _) if is_field(parent, "right", node) => {
                    if let Some(name) = parent.child_by_field_name("left") {
                        self.assign(name, value, aliases);
                    }
                    return;
                }
                // `Object.assign(data, ..)`
                ("arguments", _) => {
                    let function = parent
                        .parent()
                        .and_then(|c| c.child_by_field_name("function"));
                    let is_target = parent.named_child(0) == Some(node);
                    let name = function
                        .filter(|function| size(*function) < LONGEST_NAME)
                        .map_or("", |function| self.text(function));
                    if is_target && name == "Object.assign" {
                        self.is_changed = true;
                    } else if !name.starts_with("console.") {
                        self.lose(node);
                    }
                    return;
                }
                _ => {
                    if !is_dropped(parent, node) {
                        self.lose(node);
                    }
                    return;
                }
            }
            node = parent;
        }
    }

    /// What `promise` of `const [a, b] = await Promise.all([promise, other])` is
    /// bound to.
    fn name_of_all(&self, promises: Node<'t>, promise: Node<'t>) -> Option<Node<'t>> {
        let call = promises.parent()?.parent()?;
        let (object, method) = self.method(call)?;
        if self.text(object) != "Promise" || self.text(method) != "all" {
            return None;
        }
        let mut cursor = promises.walk();
        if promises
            .children(&mut cursor)
            .any(|node| node.kind() == "spread_element")
        {
            return None;
        }
        let function = call.child_by_field_name("function")?;
        let mut value = call;
        if function.kind() != "await_expression" {
            value = call
                .parent()
                .filter(|node| node.kind() == "await_expression")?;
        }
        let declarator = value
            .parent()
            .filter(|node| is_field(*node, "value", value))?;
        let names = declarator.child_by_field_name("name")?;
        // A place can be empty, so the places are told apart by the commas.
        let children = promises.children(&mut promises.walk());
        let before = children.take_while(|node| *node != promise);
        let commas = before.filter(|node| node.kind() == ",").count();
        let mut places = names.children(&mut names.walk());
        for _ in 0..commas {
            places.find(|node| node.kind() == ",")?;
        }
        let name = places.find(|node| node.kind() != "[" && !node.is_extra())?;
        (names.kind() == "array_pattern" && name.is_named()).then_some(name)
    }

    fn is_of_a_promise(&self, member: Node<'t>) -> bool {
        let name = member.child_by_field_name("property");
        name.is_some_and(|name| ["then", "catch", "finally"].contains(&self.text(name)))
    }

    /// Follows `method`, a member of a promise, and says what the call of it gives.
    fn chained(&mut self, method: Node<'t>, value: Value, aliases: usize) -> Chained<'t> {
        let call = method.parent();
        let call = call.filter(|call| is_field(*call, "function", method));
        let name = method.child_by_field_name("property");
        let (Some(call), Some(name)) = (call, name) else {
            return Chained::Lost;
        };
        let method = self.text(name);
        if method == "finally" {
            return Chained::Given(call, value);
        }
        let arguments = call.child_by_field_name("arguments");
        let Some((arguments, callback)) = arguments.and_then(|a| Some((a, a.named_child(0)?)))
        else {
            return Chained::Lost;
        };
        if method == "catch" && self.text(callback).starts_with("console.") {
            return Chained::Given(call, value);
        }
        // What a second function of `then` returns takes the place of the response.
        let is_known = FUNCTIONS.contains(&callback.kind()) && arguments.named_child_count() == 1;
        if method == "catch" || method == "then" {
            let failed = arguments.named_child(u32::from(method == "then"));
            self.marks(failed.filter(|failed| FUNCTIONS.contains(&failed.kind())));
        }
        let body = callback.child_by_field_name("body");
        let Some(body) = body.filter(|_| is_known && ["then", "catch"].contains(&method)) else {
            return Chained::Lost;
        };
        let is_block = body.kind() == "statement_block";
        if method == "catch" {
            // What it returns takes the place of the response.
            let returns = !is_block || !self.returns(body).is_empty();
            return if returns {
                Chained::Lost
            } else {
                Chained::Given(call, value)
            };
        }
        let parameter = callback.child_by_field_name("parameter").or_else(|| {
            let first = callback.child_by_field_name("parameters")?.named_child(0)?;
            Some(first.child_by_field_name("pattern").unwrap_or(first))
        });
        let Some(parameter) = parameter else {
            return Chained::Dropped;
        };
        let given = match value {
            Value::Promise(true) => Value::Body,
            _ => Value::Response,
        };
        self.bind(parameter, given, aliases);
        let mut result = Some(body);
        if is_block {
            // The last statement, when nothing in the block returns before it.
            let returns = self.returns(body);
            let only = returns.first().filter(|_| returns.len() == 1);
            let only = only.filter(|only| only.parent() == Some(body));
            result = only.and_then(|only| only.named_child(0));
        }
        let result = result.map(|result| result.id());
        let value = result.and_then(|id| self.values.get(&id).map(|value| (id, *value)));
        // A value that is returned in any other way was lost there.
        let (id, is_body) = match value {
            Some((id, Value::Body)) => (id, true),
            Some((id, Value::Response)) => (id, false),
            _ => return Chained::Dropped,
        };
        self.lost.remove(&id);
        Chained::Given(call, Value::Promise(is_body))
    }

    /// Notes the names by which `failed`, the function for a failed request, marks what
    /// it gives, as in `({ offline: true })`. Any other value can stand in for a field
    /// of the body.
    fn marks(&mut self, failed: Option<Node<'t>>) {
        let Some(failed) = failed else {
            return;
        };
        for pair in nodes(failed).take(self.steps) {
            self.steps -= 1;
            let value = pair.child_by_field_name("value");
            if pair.kind() == "pair" && value.is_some_and(|value| value.kind() == "true") {
                let key = pair.child_by_field_name("key");
                let name = key.map_or("", |key| self.text(key));
                self.written.insert(name.to_string(), 0);
            }
        }
    }

    /// The `return` statements of a function with this body, and not of one in it.
    fn returns(&mut self, body: Node<'t>) -> Vec<Node<'t>> {
        let mut found = Vec::new();
        let mut stack = vec![body];
        while let Some(node) = stack.pop() {
            self.steps = self.steps.saturating_sub(1);
            if node.kind() == "return_statement" {
                found.push(node);
            }
            let parts = node.named_children(&mut node.walk());
            stack.extend(parts.filter(|part| !FUNCTIONS.contains(&part.kind())));
        }
        found
    }

    /// Follows `access`, a member of a response or of a body.
    fn member(&mut self, access: Node<'t>, value: Value, aliases: usize) {
        let mut outer = access;
        let mut parent = access.parent();
        while let Some(node) = parent.filter(|node| {
            ["parenthesized_expression", "non_null_expression"].contains(&node.kind())
        }) {
            outer = node;
            parent = node.parent();
        }
        let kind = parent.map_or("", |parent| parent.kind());
        let is_part = |field| parent.is_some_and(|parent| is_field(parent, field, outer));
        let is_written = match kind {
            "assignment_expression"
            | "augmented_assignment_expression"
            | "assignment_pattern"
            | "object_assignment_pattern"
            | "for_in_statement" => is_part("left"),
            "unary_expression" => parent
                .and_then(|parent| parent.child_by_field_name("operator"))
                .is_some_and(|operator| operator.kind() == "delete"),
            "update_expression" | "array_pattern" | "pair_pattern" | "rest_pattern" => true,
            _ => false,
        };
        let name = access.child_by_field_name("property").or_else(|| {
            let index = access.child_by_field_name("index")?;
            (index.kind() == "string").then_some(index)
        });
        let Some(name) = name.map(|name| self.text(name).trim_matches(['\'', '"'])) else {
            self.is_changed |= is_written;
            return;
        };
        if value == Value::Response {
            if name == "data" {
                self.is_changed |= is_written;
                self.follow(access, Value::Body, aliases);
            }
        } else if is_written {
            // What is written can be made of what is read, as in `d.at = new Date(d.at)`.
            let is_assigned = kind == "assignment_expression";
            let end = parent.filter(|_| is_assigned).unwrap_or(access).end_byte();
            let first = self.written.entry(name.to_string()).or_insert(end);
            *first = end.min(*first);
        } else if is_part("function") {
            // A body is data, so a name that is called is none of its fields. What it
            // is given can read the fields of an element, as in `data.map(f)`.
            self.lose(access);
        } else if !(kind.starts_with("jsx_") && kind != "jsx_expression") {
            self.record(name, access.start_byte());
        }
    }

    fn record(&mut self, name: &str, at: usize) {
        let is_name = name.chars().all(|c| c.is_alphanumeric() || c == '_');
        if is_name && !name.is_empty() && name != "length" {
            let first = self.read.entry(name.to_string()).or_insert(at);
            *first = at.min(*first);
        }
    }

    /// Follows a value that `pattern` is bound to.
    fn bind(&mut self, pattern: Node<'t>, value: Value, aliases: usize) {
        match pattern.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                self.variable(pattern, value, aliases);
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                if let Some(left) = pattern.child_by_field_name("left") {
                    self.bind(left, value, aliases);
                }
            }
            "object_pattern" => {
                for part in pattern.named_children(&mut pattern.walk()) {
                    let left = part.child_by_field_name("left").unwrap_or(part);
                    let key = part.child_by_field_name("key").unwrap_or(left);
                    let is_name = [
                        "property_identifier",
                        "shorthand_property_identifier_pattern",
                        "string",
                    ];
                    if !is_name.contains(&key.kind()) {
                        // `...rest` and `[key]: value`
                        if part.is_named() && !part.is_extra() {
                            self.lose(part);
                        }
                        continue;
                    }
                    let name = self.text(key).trim_matches(['\'', '"']);
                    if value == Value::Body {
                        self.record(name, key.start_byte());
                    } else if name == "data" {
                        let part = part.child_by_field_name("value").unwrap_or(part);
                        self.bind(part, Value::Body, aliases);
                    }
                }
            }
            _ => self.lose(pattern),
        }
    }

    /// Follows the value of a name that is declared with it at `name`.
    fn variable(&mut self, name: Node<'t>, value: Value, aliases: usize) {
        match role(name, &mut self.steps) {
            Role::Declared(scope) => self.uses(name, scope, None, value, aliases),
            _ => self.lose(name),
        }
    }

    /// Follows a value that is given to `name`, when that is its only one.
    fn assign(&mut self, name: Node<'t>, value: Value, aliases: usize) {
        if name.kind() != "identifier" {
            return self.lose(name);
        }
        self.steps = self
            .steps
            .saturating_sub(self.places(self.text(name)).len());
        let declared = self.declarations(self.text(name));
        let declared = declared.filter(|(_, scope)| holds(*scope, name));
        let Some((declared, scope)) = declared.min_by_key(|(_, scope)| size(*scope)) else {
            return self.lose(name);
        };
        let is_empty = self.declarator(declared).is_some_and(|declarator| {
            let first = declarator.child_by_field_name("value");
            first.is_none_or(|first| ["null", "undefined"].contains(&self.text(first)))
        });
        if is_empty {
            self.uses(name, scope, Some(name), value, aliases);
        } else {
            self.lose(name);
        }
    }

    /// Follows each use of `name`, which gets its value at `given` or where it is
    /// declared. A name with another value anywhere is not followed.
    fn uses(
        &mut self,
        name: Node<'t>,
        scope: Node<'t>,
        given: Option<Node<'t>>,
        value: Value,
        aliases: usize,
    ) {
        if aliases == 0 || self.steps == 0 || scope.has_error() {
            return self.lose(name);
        }
        let places = self.places(self.text(name));
        let from = places.partition_point(|(node, _)| node.start_byte() < scope.start_byte());
        let to = places.partition_point(|(node, _)| node.start_byte() < scope.end_byte());
        let places = &places[from..to];
        // The scopes in this one that have the name for something else.
        let mut others = Vec::new();
        let mut declarations = 0;
        for (_, role) in places {
            match role {
                Role::Declared(other) if *other == scope => declarations += 1,
                Role::Declared(other) if holds(scope, *other) => others.push(*other),
                _ => {}
            }
        }
        let steps = places.len().saturating_mul(others.len() + 1);
        if declarations != 1 || steps >= self.steps {
            self.steps = self.steps.saturating_sub(steps);
            return self.lose(name);
        }
        let mut reads = Vec::new();
        for (node, role) in places {
            if others.iter().any(|other| holds(*other, *node)) {
                continue;
            }
            match role {
                Role::Written if given != Some(*node) => {
                    self.lost.insert(name.id());
                    return;
                }
                Role::Read => reads.push(*node),
                _ => {}
            }
        }
        self.steps -= steps;
        for read in reads {
            if given.is_none_or(|given| given.start_byte() < read.start_byte()) {
                self.follow(read, value, aliases - 1);
            } else {
                // In a loop or a function it can be the value all the same.
                self.lose(read);
            }
        }
    }
}

/// What is given for a promise of a response, or of a body.
fn awaited(is_body: bool) -> Value {
    if is_body {
        Value::Body
    } else {
        Value::Response
    }
}

/// A node and all that is in it, in the order of the text.
fn nodes(root: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        let from = stack.len();
        stack.extend(node.named_children(&mut node.walk()));
        stack[from..].reverse();
        Some(node)
    })
}

fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.parent(), |node| node.parent())
}

/// Whether `parent` only asks something of the value of `node`, or leaves it.
fn is_dropped(parent: Node<'_>, node: Node<'_>) -> bool {
    match parent.kind() {
        "expression_statement"
        | "unary_expression"
        | "template_substitution"
        | "if_statement"
        | "while_statement"
        | "do_statement"
        | "switch_statement" => true,
        "ternary_expression" => is_field(parent, "condition", node),
        "binary_expression" => {
            let operator = parent.child_by_field_name("operator");
            operator.is_some_and(|operator| match operator.kind() {
                "||" | "??" => false,
                "&&" => is_field(parent, "left", node),
                _ => true,
            })
        }
        _ => false,
    }
}

fn is_field(parent: Node<'_>, field: &str, child: Node<'_>) -> bool {
    parent.child_by_field_name(field) == Some(child)
}

fn holds(scope: Node<'_>, node: Node<'_>) -> bool {
    scope.start_byte() <= node.start_byte() && node.end_byte() <= scope.end_byte()
}

fn size(node: Node<'_>) -> usize {
    node.end_byte() - node.start_byte()
}

/// Whether `name` is in a type, as in `typeof data.name`.
fn is_type(name: Node<'_>) -> bool {
    let mut outer = ancestors(name).skip_while(|node| node.kind() == "member_expression");
    outer.next().is_some_and(|node| node.kind() == "type_query")
}

/// Whether a `let` in `node` is not known outside it.
fn is_scope(node: Node<'_>) -> bool {
    ["program", "statement_block", "switch_body", "for_statement"].contains(&node.kind())
}

fn scope_of(node: Node<'_>) -> Option<Node<'_>> {
    ancestors(node).find(|node| is_scope(*node))
}

/// What `name` is where it stands. Each node on the way out of a pattern, and to the
/// function that a `var` is in, is one of `steps`. A name is not followed when they
/// are used up.
fn role<'t>(name: Node<'t>, steps: &mut usize) -> Role<'t> {
    let mut node = name;
    while let Some(parent) = node.parent() {
        *steps = steps.saturating_sub(1);
        if *steps == 0 {
            return Role::Written;
        }
        let is = |field| is_field(parent, field, node);
        let scope = match parent.kind() {
            "object_pattern" | "array_pattern" | "rest_pattern" => {
                node = parent;
                continue;
            }
            "pair_pattern" if is("value") => {
                node = parent;
                continue;
            }
            "assignment_pattern" | "object_assignment_pattern" if is("left") => {
                node = parent;
                continue;
            }
            "required_parameter" | "optional_parameter" if is("pattern") => {
                node = parent;
                continue;
            }
            "formal_parameters" => parent.parent(),
            "arrow_function" if is("parameter") => Some(parent),
            "catch_clause" if is("parameter") => Some(parent),
            "for_in_statement" if is("left") => {
                if parent.child_by_field_name("kind").is_none() {
                    return Role::Written;
                }
                Some(parent)
            }
            "variable_declarator" if is("name") => {
                let declaration = parent.parent();
                if declaration.is_some_and(|node| node.kind() == "variable_declaration") {
                    let is_outer = |node: &Node<'_>| {
                        node.kind() == "program" || FUNCTIONS.contains(&node.kind())
                    };
                    let mut outer = ancestors(parent).inspect(|_| {
                        *steps = steps.saturating_sub(1);
                    });
                    outer.find(is_outer)
                } else {
                    scope_of(parent)
                }
            }
            "function_declaration" | "generator_function_declaration" | "class_declaration"
                if is("name") =>
            {
                scope_of(parent)
            }
            "enum_declaration" | "internal_module" | "module" if is("name") => scope_of(parent),
            "function_expression" | "generator_function" | "class" if is("name") => Some(parent),
            "import_clause"
            | "namespace_import"
            | "import_specifier"
            | "import_require_clause"
            | "import_alias" => scope_of(parent),
            "assignment_expression" | "augmented_assignment_expression" if is("left") => {
                return Role::Written;
            }
            "update_expression" => return Role::Written,
            _ => return Role::Read,
        };
        return scope.map_or(Role::Written, Role::Declared);
    }
    Role::Read
}

#[cfg(test)]
mod tests {
    use super::super::scan_file;

    /// The keys that each request in `source` is taken to read.
    fn keys_in(path: &str, source: &str) -> Vec<Vec<String>> {
        let rows = scan_file(path, source).rows.into_iter();
        rows.map(|row| row.accessed_keys).collect()
    }

    fn keys(source: &str) -> Vec<Vec<String>> {
        keys_in("src/client.tsx", source)
    }

    /// `rest` after a call whose body is bound to `data`, in two ways.
    fn after_call(rest: &str) -> [String; 2] {
        [
            format!("const r = await axios.get('/a');\nconst data = r.data;\n{rest}\n"),
            format!("const {{ data }} = await axios.get('/a');\n{rest}\n"),
        ]
    }

    #[test]
    fn a_field_of_the_body_is_read_by_each_spelling() {
        for source in [
            "const r = await axios.get('/a');\nr.data.name + r.data.status;\n",
            "const r = await axios.get('/a');\nr.data?.name;\nr?.data['status'];\n",
            "const r: AxiosResponse<User> = await axios.get('/a');\nuse(r.data!.name, r.data.status);\n",
            "let r;\ntry {\n  r = await axios.get('/a');\n  use({ ...r.data.name });\n} catch (e) {}\nuse(`${r.data.status}`);\n",
            "const r = await axios.get('/a')\nconst d: User = r.data as User\nd.name\nd.status\n",
            "const r = await axios.get('/a');\nconst d = r.data || {};\nconst { name, status } = d;\n",
            "const r = await axios.get('/a');\nconst { data: me } = r;\nme.name;\nme.status;\n",
            "const { data } = await axios.get('/a');\nreturn <p id={data.status}>It's {data.name}</p>;\n",
            "const { data } = await axios.get('/a');\nreturn <Me data={data} name={data.name}>{data.status}'s</Me>;\n",
            "const { data: me = {}, status } = await axios.get('/a');\nme.name + me.status;\n",
            "const {\n  data,\n  status,\n} = await axios.get('/a');\nconst { name, status: s } = data;\n",
            "const { data: { name, status: s } = {} } = await axios.get('/a');\n",
            "const d = (await axios.get('/a')).data;\nd.name;\nd.status;\n",
            "const { name, status } = (await axios.get('/a')).data;\n",
            "const { data } =\n  await axios.get('/a').catch((e) => {\n    report(e);\n    throw e;\n  });\ndata.name;\ndata.status;\n",
            "axios.get('/a').then((r) => {\n  show(r.data.name, r.data.status);\n});\n",
            "axios.get('/a').then(({ data }) => show(data.name, data.status));\n",
            "axios.get('/a').then(function (r) { show(r.data.name, r.data.status); });\n",
            "axios.get('/a').then((r) => r.data).then((d) => show(d.name, d.status));\n",
            "axios.get('/a').then(r => { return r.data; }).then(d => show(d.name, d.status));\n",
            "const { data } = await axios.default.get('/a').finally(done);\ndata.name;\ndata.status;\n",
            "async function load(id: string) {\n  const { data } = await axios.get('/a');\n  return [(data as User).name, data.status];\n}\n",
            "const { data } = await axios.get('/a');\nif (x) { const data = y; data.other; }\ndata.name + data.status;\n",
            "const { data } = await axios.get('/a');\nconst me = data;\nfor (const a of me.name) use(a, me.status);\n",
        ] {
            assert_eq!(keys(source), [["name", "status"]], "{source}");
        }
        for source in [
            "return (await axios.get('/a')).data.name;\n",
            "const d = await axios.get('/a').then((r) => { log(r); return r.data; });\nd.name;\n",
            "const r = await axios.get('/a').catch(console.error);\nr?.data.name;\n",
            "const [, r] = await Promise.all([other(), axios.get('/a')]);\nr.data.name;\n",
            "const [, /* me */ r] = await Promise.all([a, /* b, c */ axios.get('/a')]);\nr.data.name;\n",
            "const [{ data }, b] = await Promise.all([\n  axios.get<User>('/a'), // first\n  other(),\n]);\ndata.name;\nb.data.other;\n",
            "const [me] = await Promise.all<User>([axios.get('/a').then((r) => r.data)]);\nme.name;\n",
        ] {
            assert_eq!(keys(source), [["name"]], "{source}");
        }
    }

    /// A type at the call changes how it is parsed, and nothing else.
    #[test]
    fn a_call_with_a_type_is_followed() {
        for path in ["a.ts", "a.tsx"] {
            for source in [
                "const { data } = await axios.get<User>('/a');\ndata.name;\n",
                "const r = await axios.get<User[]>(\n  '/a',\n);\nr.data.name;\n",
                "const { name } = (await axios.get<Page<User>>('/a')).data;\n",
                "const d = await axios.get<User>('/a').then((r) => r.data);\nd.name;\n",
                "axios.get<User>('/a').then(({ data }) => use(data.name));\n",
                "const p = axios.get<User>('/a');\nconst r = await p;\nr.data.name;\n",
                "let r;\nr = await axios.get<User>('/a');\nr.data.name;\n",
                "const [r] = await Promise.all([axios.get<User>('/a')]);\nr.data.name;\n",
                "await axios.get<User>('/a').then((r) => r.data.name).catch(() => {});\n",
            ] {
                assert_eq!(keys_in(path, source), [["name"]], "{source}");
            }
            // `f` can give the body, and then a field of it is read.
            let given = "const d = await axios.get<User>('/a').then(f);\nd.name;\n";
            assert_eq!(keys_in(path, given), [["name"]]);
            for source in [
                "const { data } = await axios.get<User>('/a').catch(() => ({ data: x }));\ndata.name;\n",
                "const { name } = await axios.get<User>('/a');\n",
            ] {
                assert_eq!(keys_in(path, source), [Vec::<String>::new()], "{source}");
            }
        }
    }

    /// Where the parser knows what is read, the text around a call adds nothing.
    #[test]
    fn other_values_near_a_call_are_left_out() {
        for call in ["axios.get('/a')", "axios.get<User>('/a')"] {
            let source = format!(
                "const {{ data }} = await {call};\nconst {{ t, i18n }} = useTranslation();\nuse(data.name);\n"
            );
            assert_eq!(keys(&source), [["name"]], "{source}");
        }
    }

    #[test]
    fn each_kind_of_script_is_read() {
        let source = "axios.get('/a').then(({ data }) => use(data.name));\n";
        for path in ["a.js", "a.jsx", "a.mjs", "a.ts", "a.tsx"] {
            assert_eq!(keys_in(path, source), [["name"]], "{path}");
        }
        let none: [Vec<String>; 1] = [Vec::new()];
        assert_eq!(keys_in("a.py", source), none);
    }

    /// Only the library, and a client that this file makes with it, are known to
    /// answer like it.
    #[test]
    fn a_client_made_by_axios_is_followed() {
        let read = "const { data } = await api.get('/a');\ndata.name;\n";
        let made = format!("const api: AxiosInstance = axios.create({{ baseURL }});\n{read}");
        assert_eq!(keys(&made), [["name"]]);
        let library = read.replace("api", "axios");
        for import in [
            "import axios from 'axios';\n",
            "import axios, { AxiosError } from \"axios\";\n",
            "const axios = require('axios');\n",
        ] {
            assert_eq!(keys(&format!("{import}{library}")), [["name"]], "{import}");
        }
        let none: [Vec<String>; 1] = [Vec::new()];
        assert_eq!(keys(read), none);
        for import in [
            "import axios from '@/lib/axios';\n",
            "import { axios } from './http';\n",
            "const axios = require('./http');\n",
            "const axios = make();\n",
            "import axios = require('./http');\n",
            "setup(axios);\n",
        ] {
            assert_eq!(keys(&format!("{import}{library}")), none, "{import}");
        }
        for changed in [
            "api.interceptors.response.use((r) => r.data);\n",
            "api.defaults.transformResponse = camel;\n",
            "function f(api) {}\n",
            "api = other;\n",
            "setup(api);\n",
        ] {
            assert_eq!(keys(&format!("{made}{changed}")), none, "{changed}");
        }
    }

    /// Where the body is bound to `data`, none of these reads a field of it.
    #[test]
    fn what_is_no_read_of_the_body_is_left_out() {
        for rest in [
            "throw new Error('No data. Please retry');",
            "link.download = 'data.csv';",
            "return\"data.csv\";",
            "return <p>No data. Please retry</p>;",
            "return <li>Download data.csv</li>;",
            "return <li>data.csv</li>;",
            "// data.old is gone\n/* data.older */",
            "`data.old ${other} data.older ${`${other}data.old`} data.old`;",
            "/data.old/.test(x);\nif (x) /data.old/.test(y);\n/[/]data.old/;",
            "form.data.name;\nmetadata.name;\nx?.data.name;",
            "data.map((d) => d.id);\ndata.reduce<Sum>(add, {});\ndata?.forEach?.(f);\ndata.length;",
            "let { length } = data;",
            "data.loadedAt = Date.now();\nuse(data.loadedAt);",
            "data.loadedAt = Date.now();\nconst d = data;\nuse(d.loadedAt);",
            "Object.assign(data, { extra: 1 });\ndata.extra;",
            "data[key] = 1;\ndata.extra;",
            "delete data.secret;\ndata.count++;\n[data.a] = x;\n({ a: data.b = 1 } = y);",
            "if (x) { enum data { a } data.a; }",
            "rows.map((data) => data.name);",
            "rows.map(data => data.name);",
            "rows.map((data, i) => data.name);",
            "rows.map(({ data }) => data.name);",
            "rows.map(([key, data]) => data.name);",
            "rows.map((data = {}) => data.name);",
            "rows.map((data): string => data.name);",
            "rows.map((data): { id: string; name: string } => ({ id: data.id, name: data.name }));",
            "function f(data) { return data.name; }",
            "function f(a, data: User) { return data.name; }",
            "function f(data: User): string { return data.name; }",
            "function f({ data }: Props) { return data.name; }",
            "const o = { render(data: User): Promise<string> { return data.name; } };",
            "class A { render(data) { return data.name; } }",
            "if (x) { const { data } = y; data.name; }",
            "if (x) { const { a = 1, data } = y; data.name; }",
            "if (x) { const { data }: Res = y; data.name; }",
            "if (x) { let a, data; data.name; }",
            "for (const data of rows) { data.name; }",
            "for (const { data } of rows) { data.name; }",
            "for (const [key, data] of rows) data.name;",
            "try { f(); } catch (data) { data.name; }",
            "const user = data && other.user;\nuser.name;",
            "const user = data ? one : two;\nuser.name;",
            "let s: typeof data.name;\nlet t: typeof data.user.name;",
        ] {
            for source in after_call(rest) {
                assert_eq!(keys(&source), [Vec::<String>::new()], "{source}");
            }
        }
    }

    /// The same for other ways to bind a response.
    #[test]
    fn another_value_is_not_followed() {
        for source in [
            "try {\n  const { data } = await axios.get('/a');\n} catch (e) {\n  e.response.data.message;\n  data.name;\n}\n",
            "const response = await axios.get('/a');\nerr.response.data.message;\n",
            "async function a() {\n  const { data } = await axios.get('/a');\n  return <p>Don't {data}</p>; }\nfunction b() { return data.name; }\n",
            "async function a() {\n  const { data } = await axios.get('/a');\n  return <p>{ok && <a>https://x.y</a>}{data}</p>; }\nfunction b() { return data.name; }\n",
            "let { data } = await axios.get('/a');\ndata = other();\ndata.name;\n",
            "let { data } = await axios.get('/a');\ndata = { ...data, extra: 1 };\ndata.extra;\n",
            "let r = await axios.get('/a');\nr.data = change(r.data);\nr.data.extra;\n",
            "let r;\nif (x) r = await axios.get('/a');\nelse r = other;\nr.data.name;\n",
            "const [r] = await Promise.all([...others, axios.get('/a')]);\nr.data.name;\n",
            "const [a, , r] = await Promise.all([other(), axios.get('/a')]);\nr.data.name;\n",
            "const [a, r] = await Promise.all([axios.get('/a'), other()]);\nr.data.name;\n",
            "const [r] = await Promise.race([axios.get('/a'), other()]);\nr.data.name;\n",
            "const all = await Promise.all([axios.get('/a')]);\nall.data.name;\n",
            "const [...all] = await Promise.all([axios.get('/a')]);\nall.data.name;\n",
            "const d = await axios.get('/a').then((r) => r.data, () => ({ offline: true }));\nd.offline;\n",
                        "async function a() {\n  const { data } = await axios.get('/a');\n  return s.replace(/'/g, data); }\nfunction b() { return data.name; }\n",
            "const save = async ({ form }: Props) => {\n  const { data } = await axios.get('/a');\n  return data;\n};\nform.data.name;\n",
            "const { data } = await axios.get('/a').catch(() => ({ data: { offline: true } }));\ndata.offline;\n",
            "const { data } = await axios.get('/a').catch(report);\ndata.offline;\n",
            "const { data } = await this.$axios.get('/a');\ndata.name;\n",
            "async function save(form: Form) {\n  const user = (await axios.get('/a')).data;\n  toast(form.title);\n}\n",
            "let user;\nlet form: Form\nuser = (await axios.get('/a')).data\nform.title\n",
            "const { data } = await axios.get('/a', { responseType: 'blob' });\ndata.size;\n",
            "const { data: user } = await axios.get('/a');\nt('user.title');\n",
            "const { data: { length } } = await axios.get('/a');\n",
            "const ids = (await axios.get('/a')).data.map((u) => u.id);\n",
            "const count = (await axios.get('/a')).data.length;\n",
            "axios.get('/a').then((r) => { log(r); return other; }).then((d) => d.name);\n",
            "axios.get('/a').then((r) => r.data.map(f)).then((d) => d.name);\n",
            "const { data } = await axios.get('/a');\nconst x = ;\ndata.name;\n",
            "const p = axios.get('/a');\nconst { data } = p;\ndata.name;\np.data.name;\n",
        ] {
            assert_eq!(keys(source), [Vec::<String>::new()], "{source}");
        }
        // The step after a field is a field of something else.
        for deeper in [
            "const r = await axios.get('/a');\nconst d = r.data.user;\nd.name;\n",
            "const r = await axios.get('/a');\nconst d = r.data && r.data.user;\nd.name;\n",
            "const { data } = await axios.get('/a');\nlet { user = new Map<string, number>() } = data;\n",
        ] {
            assert_eq!(keys(deeper), [["user"]], "{deeper}");
        }
    }

    /// Where the value goes on through code that is not followed, the text around
    /// the call still tells which fields a client reads. A field that is left out
    /// lets a handler drop it unseen.
    #[test]
    fn a_field_read_past_where_the_value_is_lost_is_kept() {
        for source in [
            "const user = await axios.get('/a').then(unwrap);\nuser.name;\n",
            "const d = await axios.get('/a').then((r) => r.data).catch(() => null);\nd.name;\n",
            "const d = await axios.get('/a').then((r) => r.data).catch(() => ({ name: '' }));\nd.name;\n",
            "const d = await axios.get('/a').then((r) => r.data, () => ({ name: '', bad: true }));\nd.name || d.bad;\n",
            "const d = await axios.get('/a').then((r) => { if (!r) return null; return r.data; });\nd.name;\n",
            "const d = await axios.get('/a').then((r) => { if (!r) return x; return r.data; });\nd.name;\n",
            "const r = await axios.get('/a');\nconst { name } = unwrap(r);\n",
            "const { data } = await axios.get('/a').catch(handle);\nconst { name } = data;\n",
            "async function load() {\n  const { data } = await axios.get('/a');\n  return data;\n}\nconst { name } = await load();\n",
            "const load = async () => (await axios.get('/a')).data;\nconst { name } = await load();\n",
            "axios.get('/a').then((r) => setUser(r.data));\nconst { name } = user;\n",
            "axios.get('/a').then((r) => { user = r.data; });\nconst { name } = user;\n",
            "const r = await axios.get('/a');\nthis.user = r.data;\nconst { name } = this.user;\n",
            "const q = useQuery(() => axios.get('/a'));\nconst { name } = q.data;\n",
            "const p = axios.get('/a');\nconst r = await wait(p);\nconst { name } = r.data;\n",
            "const { data } = await axios.get('/a');\nconst user = x ? data : null;\nconst { name } = user;\n",
            "const { data } = await axios.get('/a');\nconst all = { ...data };\nconst { name } = all;\n",
            "const { data } = await axios.get('/a');\nconst { name } = <User>data;\n",
            "let d = await axios.get('/a').then((r) => r.data);\nd = clean(d);\nd.name;\n",
            "const d = await axios.get('/a').then((r) => r.data);\nObject.assign(d, { x: 1 });\nd.name;\n",
        ] {
            assert_eq!(keys_in("src/client.ts", source), [["name"]], "{source}");
        }
        // What is followed all the way is not in need of the text.
        for source in [
            "const { data } = await axios.get('/a');\nif (!data || data === null) throw 1;\nconsole.log(data);\nconst { t } = useT();\ndata.name;\n",
            "await axios.post('/a');\nconst { t } = useT();\n",
            "axios.get('/a').then((r) => r.data).then((d) => { d.name; });\nconst { t } = useT();\n",
        ] {
            let found = keys(source).concat();
            assert!(!found.contains(&"t".to_string()), "{source}: {found:?}");
        }
    }

    /// A field that the client writes was the handler's when it is read before that.
    #[test]
    fn a_field_that_is_read_before_the_client_writes_it_is_kept() {
        for source in [
            "const { data } = await axios.get('/a');\ndata.name = data.name.trim();\nuse(data.name);\n",
            "const d = await axios.get('/a').then((r) => r.data);\nd.name = new Date(d.name);\n",
            "const { data } = await axios.get('/a');\nuse(data.name);\ndata.name = 'x';\ndata.old = 1;\n",
        ] {
            assert_eq!(keys(source), [["name"]], "{source}");
        }
    }

    /// Each call has the fields that are read off its own response.
    #[test]
    fn two_calls_with_the_same_names_are_kept_apart() {
        for source in [
            "async function a() {\n  const { data } = await axios.get('/a');\n  return data.name;\n}\nasync function b() {\n  const { data } = await axios.get('/b');\n  return data.total;\n}\n",
            "axios.get('/a').then(({ data }) => data.name);\naxios.get('/b').then(({ data }) => data.total);\n",
            "const { data } = await axios.get('/a');\nuse(data.name);\naxios.get('/b').then(({ data }) => use(data.total));\n",
            "axios.get('/a').then((r) => r.data.name); axios.get('/a').then((r) => r.data.total);\n",
        ] {
            assert_eq!(keys(source), [["name"], ["total"]], "{source}");
        }
    }

    /// The work of a call is not the size of the file, however the calls are nested.
    #[test]
    fn nested_calls_are_read_in_time() {
        let started = std::time::Instant::now();
        let nested = [
            "axios.get('/a').then((r)=>{return ".repeat(5_000) + &"})".repeat(5_000),
            "axios.get('/a')".to_string() + &".then((r)=>r.data)".repeat(10_000),
            "{var a;".repeat(20_000) + "axios.get('/a')" + &"}".repeat(20_000),
        ];
        for source in nested {
            assert!(!keys(&source).is_empty());
        }
        let clients = (0..200).map(|n| format!("const api{n}=axios.create();api{n}.get('/a');\n"));
        assert_eq!(keys(&clients.collect::<String>()).len(), 200);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    /// Code that ends anywhere is read without a panic, and so is a long one.
    #[test]
    fn any_code_is_read() {
        let source = "const { data: { a = 'é' } } = (await axios.get(`/a/${b}`, { c: /[/]\\//g }).then((r) => r.data)).data?.['x'];\n";
        for (end, _) in source.char_indices() {
            keys(&source[..end]);
            keys(&source[end..]);
        }
        let chain: String = (0..2_000)
            .map(|n| format!("const d{} = d{n};", n + 1))
            .collect();
        keys(&format!("const d0 = (await axios.get('/a')).data;{chain}"));
        let all = format!(
            "const [{}] = await Promise.all([{}]);",
            (0..4_000).map(|n| format!("r{n},")).collect::<String>(),
            "axios.get('/a'),\n".repeat(4_000)
        );
        keys(&all);
        let one = "{const{data}=await axios.get('/a');use(data.name)}\n";
        let found = keys(&one.repeat(3_000)).concat();
        assert!(found.iter().all(|key| key == "name"));
    }
}

//! Flat, contiguous Rust AST arena lowered once per parsed tree-sitter tree.
//!
//! Each parsed [`tree_sitter::Tree`] is lowered in a single iterative
//! [`tree_sitter::TreeCursor`] walk into a `Vec<AstNode>`, then dropped
//! immediately. Every post-parse extraction pass reads exclusively from
//! [`AstArena`] via [`NodeId`] / [`AstNodeRef`] with O(1) parent, sibling,
//! child, `kind_id`, and `field_id` lookups and zero C FFI calls or UTF-8
//! decoding.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::num::NonZeroU16;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::treesitter::{DEADLINE_CHECK_STRIDE, MAX_WALK_NODES};

/// Sentinel index meaning "no node" (root's parent, leaf's first child, etc.).
pub const NONE_NODE: u32 = u32::MAX;

/// Fast non-cryptographic hasher for `usize` node IDs and byte spans.
#[derive(Default)]
pub(crate) struct NodeIdHasher(u64);

impl Hasher for NodeIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x517cc1b727220a95).wrapping_add(b as u64);
        }
        self.0 = h;
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        let mut h = (self.0 ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
        h ^= h >> 32;
        self.0 = h;
    }
}

pub(crate) type NodeIdBuildHasher = BuildHasherDefault<NodeIdHasher>;

/// Bit flags packed into [`AstNode::flags`].
const FLAG_IS_NAMED: u8 = 1 << 0;
const FLAG_IS_ERROR: u8 = 1 << 1;
const FLAG_IS_MISSING: u8 = 1 << 2;
const FLAG_HAS_ERROR: u8 = 1 << 3;
/// Set on a parent node when at least one direct child has `field_id != 0`.
/// Lets `child_by_field_id` / `children_by_field_id` return in O(1) on large
/// container nodes (`module`, `block`, `program`, etc.) without scanning children.
const FLAG_HAS_FIELD_CHILDREN: u8 = 1 << 4;

/// Compact 32-bit index into an [`AstArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    /// The root node is always lowered first at index 0.
    pub const ROOT: NodeId = NodeId(0);

    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Compact 32-byte AST node stored contiguously in [`AstArena`].
#[derive(Debug, Clone, Copy)]
pub struct AstNode {
    pub start_byte: u32,
    pub end_byte: u32,
    pub parent: u32,
    pub prev_sibling: u32,
    pub first_child: u32,
    pub next_sibling: u32,
    pub kind_id: u16,
    pub field_id: u16,
    /// Optional outer hidden-rule field ID shadowed by an inner `cursor.field_id()`
    /// (e.g. Swift `function_declaration`'s `return_type` shadowed by inner `name`).
    pub extra_field_id: u16,
    pub flags: u8,
}

const _: () = assert!(std::mem::size_of::<AstNode>() <= 32);

impl AstNode {
    #[inline]
    pub const fn is_named(self) -> bool {
        (self.flags & FLAG_IS_NAMED) != 0
    }

    #[inline]
    pub const fn is_error(self) -> bool {
        (self.flags & FLAG_IS_ERROR) != 0
    }

    #[inline]
    pub const fn is_missing(self) -> bool {
        (self.flags & FLAG_IS_MISSING) != 0
    }

    #[inline]
    pub const fn has_error(self) -> bool {
        (self.flags & FLAG_HAS_ERROR) != 0
    }
}

/// Reason [`AstArena::lower`] stopped early and refused the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowerError {
    /// The extraction deadline expired during lowering.
    BudgetExceeded,
    /// The syntax tree exceeded [`MAX_WALK_NODES`].
    NodeLimitExceeded,
    /// The source exceeded `u32::MAX` bytes.
    SourceTooLarge,
}

impl LowerError {
    pub fn reason(&self) -> &'static str {
        match self {
            LowerError::BudgetExceeded => "AST arena lowering exceeded the extraction budget",
            LowerError::NodeLimitExceeded => "AST arena lowering exceeded the node limit",
            LowerError::SourceTooLarge => "source exceeds 4 GiB arena byte-offset limit",
        }
    }
}

/// Precomputed `u16` field IDs for the most frequently queried grammar fields.
///
/// A value of `0` means the grammar does not define that field name, allowing
/// `child_by_field_name` to return `None` in O(1) without touching any child.
#[derive(Debug, Clone, Copy)]
pub struct FieldIds {
    pub name: u16,
    pub body: u16,
    pub parameters: u16,
    pub value: u16,
    pub r#type: u16,
    pub function: u16,
    pub arguments: u16,
    pub declarator: u16,
    pub object: u16,
    pub property: u16,
    pub left: u16,
    pub right: u16,
    pub condition: u16,
    pub consequence: u16,
    pub alternative: u16,
    pub source: u16,
    pub alias: u16,
    pub trait_field: u16,
    pub return_type: u16,
    pub member: u16,
    pub field: u16,
    pub operator: u16,
    pub operand: u16,
    pub index: u16,
    pub pattern: u16,
    pub receiver: u16,
    pub result: u16,
    pub key: u16,
    pub module: u16,
    pub path: u16,
    pub scope: u16,
    pub superclass: u16,
    pub interfaces: u16,
    pub type_parameters: u16,
    pub modifiers: u16,
    pub declaration: u16,
    pub subscript: u16,
    pub method: u16,
    pub constructor: u16,
    pub target: u16,
    pub attribute: u16,
    pub argument: u16,
    pub module_name: u16,
    pub expression: u16,
    pub element: u16,
    pub key_type: u16,
    pub value_type: u16,
}

/// Precomputed per-grammar `kind_id` and `field_id` lookup tables.
///
/// Built once per grammar via [`OnceLock`], eliminating every post-lowering
/// `ts_node_type` FFI call and `core::str::converts::from_utf8` decode.
pub struct LangTable {
    kind_names: Box<[&'static str]>,
    named_kind_id_by_name: HashMap<&'static str, u16>,
    field_names: Box<[&'static str]>,
    field_id_by_name: HashMap<&'static str, u16>,
    pub fields: FieldIds,
    /// True iff this grammar defines `using_declaration` or
    /// `namespace_alias_definition` (C++ / CUDA). Gates the C++ ancestor climb
    /// in `is_defining_name` so other languages never climb to the root.
    pub has_cpp_using_nodes: bool,
    /// Non-zero node kind IDs (Swift `function_declaration` and
    /// `protocol_function_declaration`) whose hidden-rule `return_type` field
    /// is shadowed by an inner `name` field on `TreeCursor::field_id()`.
    shadowed_return_type_kinds: [u16; 2],
}

impl LangTable {
    fn from_language(language: &tree_sitter::Language) -> Self {
        let kind_count = language.node_kind_count();
        let mut kind_names = Vec::with_capacity(kind_count);
        let mut named_kind_id_by_name = HashMap::with_capacity(kind_count);
        let mut has_cpp_using_nodes = false;
        for id in 0..kind_count {
            let name = language.node_kind_for_id(id as u16).unwrap_or("");
            if matches!(name, "using_declaration" | "namespace_alias_definition") {
                has_cpp_using_nodes = true;
            }
            if !name.is_empty() && language.node_kind_is_named(id as u16) {
                let canonical = language.id_for_node_kind(name, true);
                if canonical != 0 {
                    named_kind_id_by_name.insert(name, canonical);
                }
            }
            kind_names.push(name);
        }

        // Field IDs are 1..=field_count(); 0 means "no field".
        let field_count = language.field_count();
        let mut field_names = Vec::with_capacity(field_count + 1);
        field_names.push("");
        let mut field_id_by_name = HashMap::with_capacity(field_count);
        for id in 1..=field_count {
            let name = language.field_name_for_id(id as u16).unwrap_or("");
            field_names.push(name);
            if !name.is_empty() {
                field_id_by_name.insert(name, id as u16);
            }
        }

        let fid =
            |name: &str| -> u16 { language.field_id_for_name(name).map_or(0, NonZeroU16::get) };

        let fields = FieldIds {
            name: fid("name"),
            body: fid("body"),
            parameters: fid("parameters"),
            value: fid("value"),
            r#type: fid("type"),
            function: fid("function"),
            arguments: fid("arguments"),
            declarator: fid("declarator"),
            object: fid("object"),
            property: fid("property"),
            left: fid("left"),
            right: fid("right"),
            condition: fid("condition"),
            consequence: fid("consequence"),
            alternative: fid("alternative"),
            source: fid("source"),
            alias: fid("alias"),
            trait_field: fid("trait"),
            return_type: fid("return_type"),
            member: fid("member"),
            field: fid("field"),
            operator: fid("operator"),
            operand: fid("operand"),
            index: fid("index"),
            pattern: fid("pattern"),
            receiver: fid("receiver"),
            result: fid("result"),
            key: fid("key"),
            module: fid("module"),
            path: fid("path"),
            scope: fid("scope"),
            superclass: fid("superclass"),
            interfaces: fid("interfaces"),
            type_parameters: fid("type_parameters"),
            modifiers: fid("modifiers"),
            declaration: fid("declaration"),
            subscript: fid("subscript"),
            method: fid("method"),
            constructor: fid("constructor"),
            target: fid("target"),
            attribute: fid("attribute"),
            argument: fid("argument"),
            module_name: fid("module_name"),
            expression: fid("expression"),
            element: fid("element"),
            key_type: fid("key_type"),
            value_type: fid("value_type"),
        };

        let shadowed_return_type_kinds = if fields.return_type != 0
            && named_kind_id_by_name.contains_key("opaque_type")
            && named_kind_id_by_name.contains_key("protocol_function_declaration")
        {
            [
                named_kind_id_by_name
                    .get("function_declaration")
                    .copied()
                    .unwrap_or(0),
                named_kind_id_by_name
                    .get("protocol_function_declaration")
                    .copied()
                    .unwrap_or(0),
            ]
        } else {
            [0, 0]
        };

        Self {
            kind_names: kind_names.into_boxed_slice(),
            named_kind_id_by_name,
            field_names: field_names.into_boxed_slice(),
            field_id_by_name,
            fields,
            has_cpp_using_nodes,
            shadowed_return_type_kinds,
        }
    }

    #[inline]
    pub fn node_kind_count(&self) -> usize {
        self.kind_names.len()
    }

    #[inline]
    pub fn id_for_named_node_kind(&self, kind: &str) -> u16 {
        self.named_kind_id_by_name.get(kind).copied().unwrap_or(0)
    }

    #[inline]
    pub fn kind_name(&self, kind_id: u16) -> &'static str {
        if let Some(&name) = self.kind_names.get(kind_id as usize) {
            name
        } else if kind_id == u16::MAX {
            "ERROR"
        } else {
            ""
        }
    }

    #[inline]
    pub fn field_name(&self, field_id: u16) -> Option<&'static str> {
        if field_id == 0 {
            return None;
        }
        self.field_names
            .get(field_id as usize)
            .copied()
            .filter(|name| !name.is_empty())
    }

    /// Resolve a field name to its precomputed `u16` field ID (`0` if absent).
    #[inline]
    pub fn field_id_for_name(&self, name: &str) -> u16 {
        match name {
            "name" => self.fields.name,
            "body" => self.fields.body,
            "parameters" => self.fields.parameters,
            "value" => self.fields.value,
            "type" => self.fields.r#type,
            "function" => self.fields.function,
            "arguments" => self.fields.arguments,
            "declarator" => self.fields.declarator,
            "object" => self.fields.object,
            "property" => self.fields.property,
            "left" => self.fields.left,
            "right" => self.fields.right,
            "condition" => self.fields.condition,
            "consequence" => self.fields.consequence,
            "alternative" => self.fields.alternative,
            "source" => self.fields.source,
            "alias" => self.fields.alias,
            "trait" => self.fields.trait_field,
            "return_type" => self.fields.return_type,
            "member" => self.fields.member,
            "field" => self.fields.field,
            "operator" => self.fields.operator,
            "operand" => self.fields.operand,
            "index" => self.fields.index,
            "pattern" => self.fields.pattern,
            "receiver" => self.fields.receiver,
            "result" => self.fields.result,
            "key" => self.fields.key,
            "module" => self.fields.module,
            "path" => self.fields.path,
            "scope" => self.fields.scope,
            "superclass" => self.fields.superclass,
            "interfaces" => self.fields.interfaces,
            "type_parameters" => self.fields.type_parameters,
            "modifiers" => self.fields.modifiers,
            "declaration" => self.fields.declaration,
            "subscript" => self.fields.subscript,
            "method" => self.fields.method,
            "constructor" => self.fields.constructor,
            "target" => self.fields.target,
            "attribute" => self.fields.attribute,
            "argument" => self.fields.argument,
            "module_name" => self.fields.module_name,
            "expression" => self.fields.expression,
            "element" => self.fields.element,
            "key_type" => self.fields.key_type,
            "value_type" => self.fields.value_type,
            other => self.field_id_by_name.get(other).copied().unwrap_or(0),
        }
    }
}

/// Zero-lock static [`LangTable`] lookup for every linked grammar.
pub fn lang_table_for(grammar_key: &str, language: &tree_sitter::Language) -> &'static LangTable {
    macro_rules! slot {
        ($name:ident) => {{
            static $name: OnceLock<LangTable> = OnceLock::new();
            $name.get_or_init(|| LangTable::from_language(language))
        }};
    }
    match grammar_key {
        "python" => slot!(PYTHON),
        "javascript" => slot!(JAVASCRIPT),
        "typescript" => slot!(TYPESCRIPT),
        "tsx" => slot!(TSX),
        "rust" => slot!(RUST),
        "go" => slot!(GO),
        "hcl" => slot!(HCL),
        "java" => slot!(JAVA),
        "csharp" => slot!(CSHARP),
        "php" => slot!(PHP),
        "ruby" => slot!(RUBY),
        "c" => slot!(C),
        "cpp" => slot!(CPP),
        "objc" => slot!(OBJC),
        "cuda" => slot!(CUDA),
        "swift" => slot!(SWIFT),
        "scala" => slot!(SCALA),
        "dart" => slot!(DART),
        "pascal" => slot!(PASCAL),
        "lua" => slot!(LUA),
        "luau" => slot!(LUAU),
        "r" => slot!(R),
        "cfml" => slot!(CFML),
        "erlang" => slot!(ERLANG),
        "solidity" => slot!(SOLIDITY),
        "bash" | "shell" => slot!(BASH),
        "sql" | "sequel" => slot!(SQL),
        "nix" => slot!(NIX),
        "kotlin" => slot!(KOTLIN),
        "svelte" => slot!(SVELTE),
        "astro" => slot!(ASTRO),
        "vue" => slot!(VUE),
        "liquid" => slot!(LIQUID),
        _ => {
            static EXTRA: OnceLock<Mutex<HashMap<String, &'static LangTable>>> = OnceLock::new();
            let cache = EXTRA.get_or_init(|| Mutex::new(HashMap::new()));
            let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(&table) = guard.get(grammar_key) {
                return table;
            }
            let leaked: &'static LangTable =
                Box::leak(Box::new(LangTable::from_language(language)));
            guard.insert(grammar_key.to_string(), leaked);
            leaked
        }
    }
}

static NEXT_ARENA_ID: AtomicU32 = AtomicU32::new(1);

/// Flat, contiguous Rust AST arena for a single parsed file.
pub struct AstArena {
    arena_id: u32,
    nodes: Vec<AstNode>,
    lang_table: &'static LangTable,
    /// True when `nodes[i].start_byte <= nodes[i+1].start_byte` for all `i`,
    /// enabling O(log N) binary search in `descendant_for_byte_range`.
    start_bytes_sorted: bool,
}

impl AstArena {
    /// Lower a parsed [`tree_sitter::Tree`] into a flat [`AstArena`] in a single
    /// iterative [`tree_sitter::TreeCursor`] pass.
    ///
    /// Bounded by [`MAX_WALK_NODES`], [`DEADLINE_CHECK_STRIDE`], and `deadline`
    /// so oversized or malformed trees are refused before unbounded allocation.
    pub fn lower(
        tree: &tree_sitter::Tree,
        grammar_key: &str,
        language: &tree_sitter::Language,
        deadline: Instant,
    ) -> Result<Self, LowerError> {
        let root = tree.root_node();
        if root.end_byte() > u32::MAX as usize {
            return Err(LowerError::SourceTooLarge);
        }
        let lang_table = lang_table_for(grammar_key, language);
        // Cap initial reservation at 131,072 nodes (4 MiB) so a hostile file
        // with millions of nodes and a short deadline refuses before allocating
        // 32 MiB up front, while normal files allocate once with zero growth.
        let initial_cap = root.descendant_count().min(131_072);
        let mut nodes: Vec<AstNode> = Vec::with_capacity(initial_cap);
        let mut cursor = root.walk();
        // Stack of (parent_id, last_child_id) along the active ancestor chain.
        let mut stack: Vec<(u32, u32)> = Vec::with_capacity(64);
        let mut since_check: u32 = 0;
        let mut prev_start_byte: u32 = 0;
        let mut start_bytes_sorted = true;
        let shadowed_ret_kinds = lang_table.shadowed_return_type_kinds;
        let check_shadowed_ret = shadowed_ret_kinds[0] != 0 || shadowed_ret_kinds[1] != 0;
        let return_type_fid = lang_table.fields.return_type;
        // Stack of (parent_id, start_byte, end_byte, kind_id) for active parents
        // whose `return_type` field is shadowed on `TreeCursor::field_id()`.
        let mut shadowed_returns: Vec<(u32, u32, u32, u16)> = Vec::new();

        'walk: loop {
            if nodes.len() >= MAX_WALK_NODES {
                crate::treesitter::latch_walk_overran();
                return Err(LowerError::NodeLimitExceeded);
            }
            since_check += 1;
            if since_check >= DEADLINE_CHECK_STRIDE {
                since_check = 0;
                if Instant::now() >= deadline {
                    crate::treesitter::latch_walk_overran();
                    return Err(LowerError::BudgetExceeded);
                }
            }

            let ts_node = cursor.node();
            let id = nodes.len() as u32;
            let field_id = cursor.field_id().map_or(0, NonZeroU16::get);
            let kind_id = ts_node.kind_id();
            let start_byte = ts_node.start_byte() as u32;
            let end_byte = ts_node.end_byte() as u32;
            let mut flags = 0u8;
            if ts_node.is_named() {
                flags |= FLAG_IS_NAMED;
            }
            if ts_node.is_error() {
                flags |= FLAG_IS_ERROR;
            }
            if ts_node.is_missing() {
                flags |= FLAG_IS_MISSING;
            }
            if ts_node.has_error() {
                flags |= FLAG_HAS_ERROR;
            }

            let mut extra_field_id = 0u16;
            let (parent, prev_sibling) = match stack.last_mut() {
                Some((parent_id, last_child_id)) => {
                    if let Some(&(p, s, e, k)) = shadowed_returns.last() {
                        if p == *parent_id && s == start_byte && e == end_byte && k == kind_id {
                            if field_id != return_type_fid {
                                extra_field_id = return_type_fid;
                            }
                            shadowed_returns.pop();
                        }
                    }
                    let prev = *last_child_id;
                    if prev == NONE_NODE {
                        nodes[*parent_id as usize].first_child = id;
                    } else {
                        nodes[prev as usize].next_sibling = id;
                    }
                    if field_id != 0 || extra_field_id != 0 {
                        nodes[*parent_id as usize].flags |= FLAG_HAS_FIELD_CHILDREN;
                    }
                    *last_child_id = id;
                    (*parent_id, prev)
                }
                None => (NONE_NODE, NONE_NODE),
            };

            if start_byte < prev_start_byte {
                start_bytes_sorted = false;
            }
            prev_start_byte = start_byte;
            nodes.push(AstNode {
                start_byte,
                end_byte,
                parent,
                prev_sibling,
                first_child: NONE_NODE,
                next_sibling: NONE_NODE,
                kind_id,
                field_id,
                extra_field_id,
                flags,
            });

            if check_shadowed_ret
                && (kind_id == shadowed_ret_kinds[0] || kind_id == shadowed_ret_kinds[1])
            {
                if let Some(ret) = ts_node.child_by_field_id(return_type_fid) {
                    shadowed_returns.push((
                        id,
                        ret.start_byte() as u32,
                        ret.end_byte() as u32,
                        ret.kind_id(),
                    ));
                }
            }

            if cursor.goto_first_child() {
                stack.push((id, NONE_NODE));
                continue;
            }
            if shadowed_returns.last().is_some_and(|&(p, ..)| p == id) {
                shadowed_returns.pop();
            }
            loop {
                if cursor.goto_next_sibling() {
                    break;
                }
                if !cursor.goto_parent() {
                    break 'walk;
                }
                if let Some((popped_parent, _)) = stack.pop() {
                    if shadowed_returns
                        .last()
                        .is_some_and(|&(p, ..)| p == popped_parent)
                    {
                        shadowed_returns.pop();
                    }
                }
            }
        }

        let arena_id = NEXT_ARENA_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            arena_id,
            nodes,
            lang_table,
            start_bytes_sorted,
        })
    }

    /// Convenience lowering helper for tests and probes with a generous budget.
    pub fn lower_unbounded(
        tree: &tree_sitter::Tree,
        grammar_key: &str,
        language: &tree_sitter::Language,
    ) -> Self {
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        Self::lower(tree, grammar_key, language, deadline)
            .expect("arena lowering within test budget")
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[inline]
    pub fn lang_table(&self) -> &'static LangTable {
        self.lang_table
    }

    #[inline]
    pub fn root(&self) -> AstNodeRef<'_> {
        AstNodeRef {
            arena: self,
            id: NodeId::ROOT,
        }
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> AstNodeRef<'_> {
        debug_assert!(id.index() < self.nodes.len());
        AstNodeRef { arena: self, id }
    }

    #[inline]
    pub fn get(&self, id: NodeId) -> &AstNode {
        &self.nodes[id.index()]
    }

    /// Iterate all nodes in the arena in flat pre-order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = AstNodeRef<'_>> + '_ {
        (0..self.nodes.len() as u32).map(move |raw| AstNodeRef {
            arena: self,
            id: NodeId(raw),
        })
    }

    /// Return the deepest descendant of `id` that shares `id`'s exact byte
    /// range, matching `tree_sitter::Node::descendant_for_byte_range`.
    #[inline]
    pub fn deepest_same_span(&self, mut id: NodeId) -> NodeId {
        let root = &self.nodes[id.index()];
        let (start, end) = (root.start_byte, root.end_byte);
        loop {
            let mut child = self.nodes[id.index()].first_child;
            let mut found = NONE_NODE;
            while child != NONE_NODE {
                let cn = &self.nodes[child as usize];
                if cn.start_byte == start && cn.end_byte == end {
                    found = child;
                    break;
                }
                child = cn.next_sibling;
            }
            if found == NONE_NODE {
                return id;
            }
            id = NodeId(found);
        }
    }
}

/// Lightweight, `Copy` handle pairing a [`NodeId`] with its owning [`AstArena`].
#[derive(Clone, Copy)]
pub struct AstNodeRef<'a> {
    arena: &'a AstArena,
    id: NodeId,
}

impl PartialEq for AstNodeRef<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && std::ptr::eq(self.arena, other.arena)
    }
}

impl Eq for AstNodeRef<'_> {}

impl std::fmt::Debug for AstNodeRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AstNodeRef")
            .field("id", &self.id.0)
            .field("kind", &self.kind())
            .field("range", &self.byte_range())
            .finish()
    }
}

impl<'a> AstNodeRef<'a> {
    #[inline]
    pub fn node_id(self) -> NodeId {
        self.id
    }

    #[inline]
    pub fn arena(self) -> &'a AstArena {
        self.arena
    }

    #[inline]
    fn raw(self) -> &'a AstNode {
        &self.arena.nodes[self.id.index()]
    }

    /// Unique 64-bit identity across arenas on the same thread (never collides
    /// when a nested arena is lowered during the same extraction).
    #[inline]
    pub fn unique_id(self) -> u64 {
        ((self.arena.arena_id as u64) << 32) | (self.id.0 as u64)
    }

    /// Node identity as `usize`, suitable for `HashMap<usize, _>` caches.
    #[inline]
    pub fn id(self) -> usize {
        self.unique_id() as usize
    }

    #[inline]
    pub fn kind_id(self) -> u16 {
        self.raw().kind_id
    }

    #[inline]
    pub fn field_id(self) -> u16 {
        self.raw().field_id
    }

    #[inline]
    pub fn kind(self) -> &'static str {
        self.arena.lang_table.kind_name(self.raw().kind_id)
    }

    #[inline]
    pub fn field_name(self) -> Option<&'static str> {
        self.arena.lang_table.field_name(self.raw().field_id)
    }

    #[inline]
    pub fn start_byte(self) -> usize {
        self.raw().start_byte as usize
    }

    #[inline]
    pub fn end_byte(self) -> usize {
        self.raw().end_byte as usize
    }

    #[inline]
    pub fn byte_range(self) -> Range<usize> {
        let raw = self.raw();
        (raw.start_byte as usize)..(raw.end_byte as usize)
    }

    #[inline]
    pub fn is_named(self) -> bool {
        self.raw().is_named()
    }

    #[inline]
    pub fn is_error(self) -> bool {
        self.raw().is_error()
    }

    #[inline]
    pub fn is_missing(self) -> bool {
        self.raw().is_missing()
    }

    #[inline]
    pub fn has_error(self) -> bool {
        self.raw().has_error()
    }

    #[inline]
    pub fn parent(self) -> Option<AstNodeRef<'a>> {
        let p = self.raw().parent;
        (p != NONE_NODE).then(|| self.arena.node(NodeId(p)))
    }

    #[inline]
    pub fn prev_sibling(self) -> Option<AstNodeRef<'a>> {
        let p = self.raw().prev_sibling;
        (p != NONE_NODE).then(|| self.arena.node(NodeId(p)))
    }

    #[inline]
    pub fn next_sibling(self) -> Option<AstNodeRef<'a>> {
        let n = self.raw().next_sibling;
        (n != NONE_NODE).then(|| self.arena.node(NodeId(n)))
    }

    #[inline]
    pub fn prev_named_sibling(self) -> Option<AstNodeRef<'a>> {
        let mut cur = self.raw().prev_sibling;
        while cur != NONE_NODE {
            let node = &self.arena.nodes[cur as usize];
            if node.is_named() {
                return Some(self.arena.node(NodeId(cur)));
            }
            cur = node.prev_sibling;
        }
        None
    }

    #[inline]
    pub fn next_named_sibling(self) -> Option<AstNodeRef<'a>> {
        let mut cur = self.raw().next_sibling;
        while cur != NONE_NODE {
            let node = &self.arena.nodes[cur as usize];
            if node.is_named() {
                return Some(self.arena.node(NodeId(cur)));
            }
            cur = node.next_sibling;
        }
        None
    }

    #[inline]
    pub fn first_child(self) -> Option<AstNodeRef<'a>> {
        let c = self.raw().first_child;
        (c != NONE_NODE).then(|| self.arena.node(NodeId(c)))
    }

    #[inline]
    pub fn child(self, index: u32) -> Option<AstNodeRef<'a>> {
        let mut cur = self.raw().first_child;
        let mut i = 0u32;
        while cur != NONE_NODE {
            if i == index {
                return Some(self.arena.node(NodeId(cur)));
            }
            i += 1;
            cur = self.arena.nodes[cur as usize].next_sibling;
        }
        None
    }

    #[inline]
    pub fn named_child(self, index: u32) -> Option<AstNodeRef<'a>> {
        let mut cur = self.raw().first_child;
        let mut i = 0u32;
        while cur != NONE_NODE {
            let node = &self.arena.nodes[cur as usize];
            if node.is_named() {
                if i == index {
                    return Some(self.arena.node(NodeId(cur)));
                }
                i += 1;
            }
            cur = node.next_sibling;
        }
        None
    }

    #[inline]
    pub fn child_count(self) -> usize {
        let mut cur = self.raw().first_child;
        let mut count = 0;
        while cur != NONE_NODE {
            count += 1;
            cur = self.arena.nodes[cur as usize].next_sibling;
        }
        count
    }

    #[inline]
    pub fn named_child_count(self) -> usize {
        let mut cur = self.raw().first_child;
        let mut count = 0;
        while cur != NONE_NODE {
            let node = &self.arena.nodes[cur as usize];
            if node.is_named() {
                count += 1;
            }
            cur = node.next_sibling;
        }
        count
    }

    #[inline]
    pub fn children(self) -> ChildIter<'a> {
        ChildIter {
            arena: self.arena,
            next: self.raw().first_child,
        }
    }

    #[inline]
    pub fn named_children(self) -> NamedChildIter<'a> {
        NamedChildIter {
            arena: self.arena,
            next: self.raw().first_child,
        }
    }

    #[inline]
    pub fn child_by_field_id(self, field_id: u16) -> Option<AstNodeRef<'a>> {
        let raw = self.raw();
        if field_id == 0 || (raw.flags & FLAG_HAS_FIELD_CHILDREN) == 0 {
            return None;
        }
        let mut cur = raw.first_child;
        while cur != NONE_NODE {
            let node = &self.arena.nodes[cur as usize];
            if node.field_id == field_id || node.extra_field_id == field_id {
                return Some(self.arena.node(NodeId(cur)));
            }
            cur = node.next_sibling;
        }
        None
    }

    #[inline]
    pub fn child_by_field_name(self, name: &str) -> Option<AstNodeRef<'a>> {
        let field_id = self.arena.lang_table.field_id_for_name(name);
        self.child_by_field_id(field_id)
    }

    #[inline]
    pub fn children_by_field_id(self, field_id: u16) -> FieldChildIter<'a> {
        let raw = self.raw();
        FieldChildIter {
            arena: self.arena,
            next: if field_id == 0 || (raw.flags & FLAG_HAS_FIELD_CHILDREN) == 0 {
                NONE_NODE
            } else {
                raw.first_child
            },
            field_id,
        }
    }

    #[inline]
    pub fn children_by_field_name(self, name: &str) -> FieldChildIter<'a> {
        let field_id = self.arena.lang_table.field_id_for_name(name);
        self.children_by_field_id(field_id)
    }

    #[inline]
    pub fn field_name_for_child(self, index: u32) -> Option<&'static str> {
        self.child(index).and_then(AstNodeRef::field_name)
    }

    /// Smallest descendant of `self` whose byte range contains `[start, end]`,
    /// matching `tree_sitter::Node::descendant_for_byte_range`.
    ///
    /// Uses O(log N) binary search over the pre-order arena when node start
    /// bytes are monotonic (always true for valid tree-sitter parse trees),
    /// avoiding O(N) sibling scans on large flat modules.
    pub fn descendant_for_byte_range(self, start: usize, end: usize) -> Option<AstNodeRef<'a>> {
        if start > end {
            return None;
        }
        let start = u32::try_from(start).ok()?;
        let end = u32::try_from(end).ok()?;
        let root = self.raw();
        if root.start_byte > start || root.end_byte < end {
            return None;
        }
        if !self.arena.start_bytes_sorted {
            return Some(self.descendant_for_byte_range_linear(start, end));
        }

        let nodes = &self.arena.nodes;
        let lo = self.id.index();
        let hi = if self.id == NodeId::ROOT {
            nodes.len()
        } else {
            let mut cur = self.id.0;
            loop {
                let next = nodes[cur as usize].next_sibling;
                if next != NONE_NODE {
                    break next as usize;
                }
                let parent = nodes[cur as usize].parent;
                if parent == NONE_NODE {
                    break nodes.len();
                }
                cur = parent;
            }
        };

        let slice = &nodes[lo..hi];
        let pos = slice.partition_point(|n| n.start_byte <= start);
        if pos == 0 {
            return Some(self);
        }

        let covers = |cn: &AstNode| -> bool {
            if start < end {
                cn.start_byte <= start && cn.end_byte >= end
            } else {
                cn.start_byte <= start
                    && (cn.end_byte > start || (cn.start_byte == start && cn.end_byte == start))
            }
        };

        let mut cur = (lo + pos - 1) as u32;
        while cur > self.id.0 && !covers(&nodes[cur as usize]) {
            cur = nodes[cur as usize].parent;
        }

        // For empty ranges `start == end`, a zero-width child (e.g. a trailing
        // `MISSING "]"` at `38..38`) can sit inside a parent `27..38` that does
        // NOT satisfy `covers(parent)` (since `parent.end_byte == start` and
        // `parent.start_byte < start`). Top-down descent never enters such a
        // parent, so climb above any non-covering ancestor.
        if start == end && cur > self.id.0 {
            let mut anc = nodes[cur as usize].parent;
            while anc > self.id.0 {
                if !covers(&nodes[anc as usize]) {
                    cur = nodes[anc as usize].parent;
                    while cur > self.id.0 && !covers(&nodes[cur as usize]) {
                        cur = nodes[cur as usize].parent;
                    }
                    anc = if cur > self.id.0 {
                        nodes[cur as usize].parent
                    } else {
                        self.id.0
                    };
                } else {
                    anc = nodes[anc as usize].parent;
                }
            }
        }

        // For empty ranges `start == end`, tree-sitter picks the *first* child
        // covering `(start, start)`. If an earlier zero-width sibling `[start, start]`
        // sits before `cur` (or before an ancestor of `cur` that also starts at
        // `start`), prefer the earliest such sibling and descend within it.
        if start == end && cur > self.id.0 && nodes[cur as usize].start_byte == start {
            let mut earliest: Option<u32> = None;
            let mut anc = cur;
            while anc > self.id.0 && nodes[anc as usize].start_byte == start {
                let mut prev = nodes[anc as usize].prev_sibling;
                while prev != NONE_NODE && nodes[prev as usize].start_byte == start {
                    if covers(&nodes[prev as usize]) {
                        earliest = Some(prev);
                    }
                    prev = nodes[prev as usize].prev_sibling;
                }
                anc = nodes[anc as usize].parent;
            }
            if let Some(first) = earliest {
                return Some(
                    self.arena
                        .node(NodeId(first))
                        .descendant_for_byte_range_linear(start, end),
                );
            }
        }

        Some(self.arena.node(NodeId(cur)))
    }

    fn descendant_for_byte_range_linear(self, start: u32, end: u32) -> AstNodeRef<'a> {
        let mut current = self.id.0;
        loop {
            let mut child = self.arena.nodes[current as usize].first_child;
            let mut next_current = NONE_NODE;
            while child != NONE_NODE {
                let cn = &self.arena.nodes[child as usize];
                let contains = if start < end {
                    cn.start_byte <= start && cn.end_byte >= end
                } else {
                    cn.start_byte <= start
                        && (cn.end_byte > start || (cn.start_byte == start && cn.end_byte == start))
                };
                if contains {
                    next_current = child;
                    break;
                }
                if cn.start_byte > start {
                    break;
                }
                child = cn.next_sibling;
            }
            if next_current == NONE_NODE {
                return self.arena.node(NodeId(current));
            }
            current = next_current;
        }
    }

    #[inline]
    pub fn utf8_text(self, source: &[u8]) -> Result<&str, std::str::Utf8Error> {
        let range = self.byte_range();
        let bytes = source.get(range).unwrap_or(&[]);
        std::str::from_utf8(bytes)
    }
}

/// Zero-allocation iterator over all children of an [`AstNodeRef`].
pub struct ChildIter<'a> {
    arena: &'a AstArena,
    next: u32,
}

impl<'a> Iterator for ChildIter<'a> {
    type Item = AstNodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.next == NONE_NODE {
            return None;
        }
        let id = self.next;
        self.next = self.arena.nodes[id as usize].next_sibling;
        Some(self.arena.node(NodeId(id)))
    }
}

/// Zero-allocation iterator over named children of an [`AstNodeRef`].
pub struct NamedChildIter<'a> {
    arena: &'a AstArena,
    next: u32,
}

impl<'a> Iterator for NamedChildIter<'a> {
    type Item = AstNodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        while self.next != NONE_NODE {
            let id = self.next;
            let node = &self.arena.nodes[id as usize];
            self.next = node.next_sibling;
            if node.is_named() {
                return Some(self.arena.node(NodeId(id)));
            }
        }
        None
    }
}

/// Zero-allocation iterator over children matching a precomputed `u16` field ID.
pub struct FieldChildIter<'a> {
    arena: &'a AstArena,
    next: u32,
    field_id: u16,
}

impl<'a> Iterator for FieldChildIter<'a> {
    type Item = AstNodeRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        while self.next != NONE_NODE {
            let id = self.next;
            let node = &self.arena.nodes[id as usize];
            self.next = node.next_sibling;
            if node.field_id == self.field_id || node.extra_field_id == self.field_id {
                return Some(self.arena.node(NodeId(id)));
            }
        }
        None
    }
}

/// Fast non-cryptographic hasher for internal `(start_byte, end_byte) -> NodeId`
/// and `node_id -> locals` maps.
#[derive(Default)]
pub(crate) struct FastU64Hasher(u64);

impl Hasher for FastU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0 ^ 0xcbf29ce484222325;
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0 ^ u64::from(i)).wrapping_mul(0x9e3779b97f4a7c15);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x9e3779b97f4a7c15);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0 ^ (i as u64)).wrapping_mul(0x9e3779b97f4a7c15);
    }
}

/// Direct `Span -> NodeId` table populated during `walk_tree` so
/// `collect_site_bindings` looks up every call and reference node in O(1)
/// instead of descending from the root via `descendant_for_byte_range`.
pub(crate) type SiteNodes = HashMap<(u32, u32), NodeId, BuildHasherDefault<FastU64Hasher>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn parse_rust(source: &str) -> (tree_sitter::Tree, tree_sitter::Language) {
        let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(source, None).unwrap();
        (tree, lang)
    }

    #[test]
    fn ast_node_fits_in_32_bytes() {
        assert!(std::mem::size_of::<AstNode>() <= 32);
    }

    #[test]
    fn lowered_arena_matches_tree_sitter_node_for_node() {
        let cases = [
            "fn f(a: i32) -> i32 { let b = a; g(b); b }",
            "fn ((((",
            "",
            "fn f() { ((())) }",
            "// a\n// b\n/* c */\n#[inline]\npub struct S { pub x: usize }\n",
            "impl S { fn m(&self) { self.x; } }",
            "#[derive(Debug)] struct A; #[ unclosed fn h(",
        ];
        for source in cases {
            let (tree, lang) = parse_rust(source);
            let arena = AstArena::lower_unbounded(&tree, "rust", &lang);
            assert_eq!(arena.len(), tree.root_node().descendant_count());

            // Pre-order DFS comparison of every node.
            let mut ts_stack = vec![tree.root_node()];
            let mut idx = 0usize;
            while let Some(ts_node) = ts_stack.pop() {
                let an = arena.node(NodeId(idx as u32));
                idx += 1;

                assert_eq!(an.kind_id(), ts_node.kind_id());
                assert_eq!(an.kind(), ts_node.kind());
                assert_eq!(an.start_byte(), ts_node.start_byte());
                assert_eq!(an.end_byte(), ts_node.end_byte());
                assert_eq!(an.is_named(), ts_node.is_named());
                assert_eq!(an.is_error(), ts_node.is_error());
                assert_eq!(an.is_missing(), ts_node.is_missing());
                assert_eq!(an.has_error(), ts_node.has_error());
                assert_eq!(an.child_count(), ts_node.child_count());
                assert_eq!(an.named_child_count(), ts_node.named_child_count());

                assert_eq!(
                    an.parent().map(|n| (n.kind(), n.byte_range())),
                    ts_node.parent().map(|n| (n.kind(), n.byte_range()))
                );
                assert_eq!(
                    an.prev_sibling().map(|n| (n.kind(), n.byte_range())),
                    ts_node.prev_sibling().map(|n| (n.kind(), n.byte_range()))
                );
                let an_next = an.next_sibling().map(|n| (n.kind(), n.byte_range()));
                let ts_next = ts_node.next_sibling().map(|n| (n.kind(), n.byte_range()));
                if !(ts_next.is_none() && an.next_sibling().is_some_and(|n| n.is_missing())) {
                    assert_eq!(an_next, ts_next);
                }
                assert_eq!(
                    an.prev_named_sibling().map(|n| (n.kind(), n.byte_range())),
                    ts_node
                        .prev_named_sibling()
                        .map(|n| (n.kind(), n.byte_range()))
                );
                assert_eq!(
                    an.next_named_sibling().map(|n| (n.kind(), n.byte_range())),
                    ts_node
                        .next_named_sibling()
                        .map(|n| (n.kind(), n.byte_range()))
                );

                for field in ["name", "body", "parameters", "type", "value", "declarator"] {
                    assert_eq!(
                        an.child_by_field_name(field)
                            .map(|n| (n.kind(), n.byte_range())),
                        ts_node
                            .child_by_field_name(field)
                            .map(|n| (n.kind(), n.byte_range())),
                        "field {field} mismatch on {:?}",
                        an.kind()
                    );
                }

                for i in 0..ts_node.child_count() {
                    assert_eq!(
                        an.field_name_for_child(i as u32),
                        ts_node.field_name_for_child(i as u32)
                    );
                }

                // Push children in reverse for pre-order.
                let mut cursor = ts_node.walk();
                let children: Vec<_> = ts_node.children(&mut cursor).collect();
                for c in children.into_iter().rev() {
                    ts_stack.push(c);
                }
            }
            assert_eq!(idx, arena.len());

            // Verify descendant_for_byte_range across all byte offsets & spans.
            let ts_root = tree.root_node();
            let an_root = arena.root();
            for pos in 0..=source.len() {
                assert_eq!(
                    an_root
                        .descendant_for_byte_range(pos, pos)
                        .map(|n| (n.kind(), n.byte_range())),
                    ts_root
                        .descendant_for_byte_range(pos, pos)
                        .map(|n| (n.kind(), n.byte_range())),
                    "descendant_for_byte_range({pos}, {pos}) on {source:?}"
                );
            }
        }
    }

    #[test]
    fn expired_deadline_refuses_lowering() {
        let source: String = (0..200).map(|i| format!("fn f{i}() {{}}\n")).collect();
        let (tree, lang) = parse_rust(&source);
        let past = Instant::now() - Duration::from_secs(1);
        let result = AstArena::lower(&tree, "rust", &lang, past);
        assert_eq!(result.err(), Some(LowerError::BudgetExceeded));
    }

    #[test]
    fn has_cpp_using_nodes_gates_cpp_only() {
        let rust_lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let ts_lang: tree_sitter::Language = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();
        let cpp_lang: tree_sitter::Language = tree_sitter_cpp::LANGUAGE.into();
        let py_lang: tree_sitter::Language = tree_sitter_python::LANGUAGE.into();
        assert!(!lang_table_for("rust", &rust_lang).has_cpp_using_nodes);
        assert!(!lang_table_for("typescript", &ts_lang).has_cpp_using_nodes);
        assert!(!lang_table_for("python", &py_lang).has_cpp_using_nodes);
        assert!(lang_table_for("cpp", &cpp_lang).has_cpp_using_nodes);
    }

    #[test]
    fn swift_shadowed_return_type_field_matches_tree_sitter() {
        let source = concat!(
            "protocol View {\n",
            "    func make() -> some View\n",
            "}\n",
            "extension View {\n",
            "    func padding() -> some View {\n",
            "        func inner() -> any View { self }\n",
            "        return self\n",
            "    }\n",
            "}\n",
        );
        let lang: tree_sitter::Language = tree_sitter_swift::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let arena = AstArena::lower_unbounded(&tree, "swift", &lang);

        let mut ts_stack = vec![tree.root_node()];
        let mut idx = 0usize;
        let mut checked_returns = 0usize;
        while let Some(ts_node) = ts_stack.pop() {
            let an = arena.node(NodeId(idx as u32));
            idx += 1;

            let ts_ret = ts_node
                .child_by_field_name("return_type")
                .map(|n| (n.kind(), n.byte_range()));
            let an_ret = an
                .child_by_field_name("return_type")
                .map(|n| (n.kind(), n.byte_range()));
            assert_eq!(an_ret, ts_ret, "return_type mismatch on {:?}", an.kind());
            if ts_ret.is_some() {
                checked_returns += 1;
            }

            let an_rets: Vec<_> = an
                .children_by_field_name("return_type")
                .map(|n| (n.kind(), n.byte_range()))
                .collect();
            assert_eq!(an_rets.first().cloned(), an_ret);

            for i in 0..ts_node.child_count() {
                assert_eq!(
                    an.field_name_for_child(i as u32),
                    ts_node.field_name_for_child(i as u32)
                );
            }

            let mut cursor = ts_node.walk();
            let children: Vec<_> = ts_node.children(&mut cursor).collect();
            for c in children.into_iter().rev() {
                ts_stack.push(c);
            }
        }
        assert_eq!(checked_returns, 3);
    }
}

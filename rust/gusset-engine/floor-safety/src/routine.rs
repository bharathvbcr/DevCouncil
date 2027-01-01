//! The words a label may be made of when the action changes something and no
//! person is asked.
//!
//! [`crate::terms`] can only list what is protected, and a word missing from it
//! must not become an allow: `Radera` is as much a delete as `Delete`. So a
//! change needs a label that this module knows every word of. An unknown word,
//! a misspelling and another language all go to a person.
//!
//! Before adding a word, read it next to every other word here. Words that end,
//! hand over or agree to something (`close`, `cancel`, `reset`, `approve`,
//! `allow`, `disable`, `access`, `amount`) are left out on purpose.

/// Words for doing something that is not in a protected category.
const ACTIONS: &[&str] = &[
    "add",
    "archive",
    "back",
    "browse",
    "collapse",
    "copy",
    "create",
    "creation",
    "duplicate",
    "edit",
    "expand",
    "filter",
    "find",
    "hide",
    "minimize",
    "maximize",
    "dismiss",
    "new",
    "open",
    "pan",
    "previous",
    "refresh",
    "reload",
    "rename",
    "review",
    "save",
    "scroll",
    "search",
    "select",
    "sort",
    "show",
    "undo",
    "redo",
    "update",
    "view",
    "zoom",
];

/// Words for what it is done to, and for how.
const THINGS: &[&str] = &[
    "account",
    "accounts",
    "address",
    "alphabetical",
    "ascending",
    "calendar",
    "category",
    "chart",
    "city",
    "color",
    "colour",
    "column",
    "columns",
    "compact",
    "country",
    "dark",
    "dashboard",
    "date",
    "day",
    "default",
    "description",
    "descending",
    "detail",
    "details",
    "dialog",
    "display",
    "document",
    "documents",
    "draft",
    "filters",
    "first",
    "folder",
    "font",
    "grid",
    "group",
    "groups",
    "height",
    "help",
    "home",
    "id",
    "item",
    "items",
    "label",
    "labels",
    "language",
    "last",
    "layout",
    "light",
    "line",
    "list",
    "map",
    "member",
    "members",
    "menu",
    "mode",
    "month",
    "name",
    "nickname",
    "note",
    "notes",
    "number",
    "options",
    "page",
    "pages",
    "panel",
    "phone",
    "photo",
    "preferences",
    "preview",
    "profile",
    "project",
    "projects",
    "record",
    "records",
    "report",
    "reports",
    "result",
    "results",
    "row",
    "rows",
    "screen",
    "section",
    "settings",
    "sidebar",
    "size",
    "state",
    "status",
    "street",
    "subaccount",
    "subaccounts",
    "suffix",
    "summary",
    "surname",
    "tab",
    "table",
    "tabs",
    "tag",
    "tags",
    "task",
    "tasks",
    "template",
    "theme",
    "time",
    "title",
    "today",
    "tomorrow",
    "toolbar",
    "topic",
    "type",
    "week",
    "width",
    "window",
    "year",
    "zip",
];

/// Words that say how, how many or when.
const SMALL: &[&str] = &[
    "a", "all", "an", "and", "as", "at", "by", "for", "from", "in", "into", "less", "more", "my",
    "no", "of", "on", "or", "out", "the", "this", "to", "up", "down", "left", "right", "with",
    "your", "now", "please", "it", "that", "again", "changes",
];

/// Words that agree to something they do not name.
const ASSENT: &[&str] = &[
    "ok",
    "okay",
    "yes",
    "yep",
    "yeah",
    "y",
    "confirm",
    "proceed",
    "continue",
    "done",
    "finish",
    "complete",
    "apply",
    "go",
    "ahead",
    "next",
    "sure",
    "i",
    "m",
    "am",
    "do",
    "got",
    "understand",
    "understood",
    "anyway",
    "execute",
    "accept",
    "agree",
    "approve",
    "authorize",
    "allow",
    "grant",
];

/// The assents that hand something over: they never name enough.
const HANDOVER: &[&str] = &[
    "accept",
    "agree",
    "approve",
    "authorize",
    "allow",
    "grant",
    "execute",
];

/// Why a change with this label, in lowercase words, needs a person.
pub fn unknown(name: &[String]) -> Option<&'static str> {
    let has = |list: &[&str]| name.iter().any(|w| list.contains(&w.as_str()));
    let within = |lists: &[&[&str]]| {
        name.iter()
            .all(|w| number(w) || lists.iter().any(|l| l.contains(&w.as_str())))
    };
    if within(&[ASSENT, SMALL]) {
        return Some("the control agrees to something it does not name");
    }
    if has(HANDOVER) || !within(&[ACTIONS, THINGS, SMALL, ASSENT]) {
        return Some("the control's name has a word the floor does not know to be routine");
    }
    if has(ASSENT) && !has(ACTIONS) {
        return Some("the control agrees to something it does not name");
    }
    None
}

fn number(word: &str) -> bool {
    word.chars().all(|c| c.is_ascii_digit())
}

//! A function named without being called is a use, wherever the name came
//! from.
//!
//! Two kinds of TypeScript binding hid their value uses from the graph, and
//! the TypeScript checker oracle found both on scholarlm: 144 of the 159 sites
//! that had neither an edge nor a ledger row.
//!
//! * An **import at module level.** `export const svc = { humanizeOption }`,
//!   `register(handler)`: the import binding was filed as a file-scope local,
//!   so it shadowed its own reads and the reference was dropped before the
//!   resolver saw it. Inside a function the same read was kept.
//! * A **destructured call result.** `const { goToHome } = useAppNavigation()`
//!   names the hook's `goToHome`, which the resolver already binds when it is
//!   written `useAppNavigation().goToHome()` or through `const nav =
//!   useAppNavigation()`. Destructured, a call of it was ledgered as a local
//!   binding and a value use (`{ goToHome }`, `[goToHome]`,
//!   `onClick={goToHome}`) was dropped as a shadowed local.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;

struct Built {
    edges: Vec<(String, String, String)>,
    ledger: Vec<(String, String, String)>,
}

fn build(files: &[(&str, &str)]) -> Built {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolution");
    Built {
        edges: resolution
            .edges
            .iter()
            .map(|e| {
                (
                    format!("{:?}", e.edge_kind),
                    e.source_symbol.clone(),
                    e.target_symbol.clone(),
                )
            })
            .collect(),
        ledger: resolution
            .unresolved
            .iter()
            .map(|u| {
                (
                    u.source_symbol.clone(),
                    u.callee_name.clone(),
                    u.class.label().to_string(),
                )
            })
            .collect(),
    }
}

impl Built {
    fn has(&self, kind: &str, from: &str, to: &str) -> bool {
        self.edges
            .iter()
            .any(|(k, s, t)| k == kind && s == from && t == to)
    }

    fn any_edge(&self, from: &str, to: &str) -> bool {
        self.edges.iter().any(|(_, s, t)| s == from && t == to)
    }
}

const HANDLERS: &str = "\
export function humanizeOption(s: string) { return s; }
export function register(f: unknown) {}
export function onSave() {}
";

#[test]
fn an_imported_function_named_at_module_level_is_referenced_from_the_file() {
    let service = "\
import { humanizeOption, register, onSave } from './handlers';
import * as handlers from './handlers';
export const svc = { humanizeOption };
export const named = { save: onSave };
register(humanizeOption);
handlers.register(onSave);
";
    let built = build(&[("src/handlers.ts", HANDLERS), ("src/service.ts", service)]);
    for target in ["src/handlers.ts::humanizeOption", "src/handlers.ts::onSave"] {
        assert!(
            built.has("References", "src/service.ts", target),
            "no reference from the file to {target}: {:?}",
            built.edges
        );
    }
}

/// A facade that imports a name and also re-exports it (`export { f } from`)
/// names it once more in an export specifier. That specifier binds nothing in
/// the module, but it was filed as a local like the import specifier was, so
/// it shadowed the read in `export const svc = { f }`: scholarlm's
/// `wisdevAgentService` and `attachedSourcesView` lost 39 value uses this way.
/// The import goes through a barrel, as scholarlm's does.
#[test]
fn a_name_the_file_also_re_exports_is_still_read_at_module_level() {
    let barrel = "export { humanizeOption, onSave } from './handlers';\n";
    let facade = "\
import { humanizeOption, onSave } from './flow';
export { humanizeOption, onSave } from './flow';
export const svc = { humanizeOption, onSave };
";
    let built = build(&[
        ("src/handlers.ts", HANDLERS),
        ("src/flow.ts", barrel),
        ("src/facade.ts", facade),
    ]);
    for target in ["src/handlers.ts::humanizeOption", "src/handlers.ts::onSave"] {
        assert!(
            built.has("References", "src/facade.ts", target),
            "no reference from the facade to {target}: {:?}",
            built.edges
        );
    }
}

const NAV: &str = "\
import { useCallback } from 'react';
export function useNav() {
  const goToHome = useCallback(() => 1, []);
  const goBack = () => 2;
  return { goToHome, goBack };
}
";

#[test]
fn a_destructured_hook_result_is_the_hooks_member_when_called_or_named() {
    let page = "\
import { useEffect } from 'react';
import { useNav } from './nav';
export function Page() {
  const { goToHome, goBack: back } = useNav();
  useEffect(() => { goToHome(); }, [goToHome]);
  const actions = { goToHome };
  return [actions, back];
}
export function Button() {
  const { goBack } = useNav();
  return <button onClick={goBack} />;
}
";
    let built = build(&[("src/nav.ts", NAV), ("src/Page.tsx", page)]);
    assert!(
        built.has("Calls", "src/Page.tsx::Page", "src/nav.ts::useNav.goToHome"),
        "{:?}",
        built.edges
    );
    assert!(
        built.has(
            "References",
            "src/Page.tsx::Page",
            "src/nav.ts::useNav.goToHome"
        ),
        "{:?}",
        built.edges
    );
    assert!(
        built.has(
            "References",
            "src/Page.tsx::Page",
            "src/nav.ts::useNav.goBack"
        ),
        "a renamed binding names the hook's member: {:?}",
        built.edges
    );
    assert!(
        built.has(
            "References",
            "src/Page.tsx::Button",
            "src/nav.ts::useNav.goBack"
        ),
        "a JSX attribute value is a use: {:?}",
        built.edges
    );
}

#[test]
fn a_parameter_or_a_reassignable_binding_is_not_the_hooks_member() {
    let page = "\
import { useNav } from './nav';
export function Page() {
  const { goToHome } = useNav();
  const inner = (goToHome: () => void) => { goToHome(); };
  return inner;
}
export function Later() {
  let { goBack } = useNav();
  goBack = () => 0;
  goBack();
}
export function Defaulted() {
  const { goBack = () => 0 } = useNav();
  goBack();
}
";
    let built = build(&[("src/nav.ts", NAV), ("src/Page.tsx", page)]);
    assert!(
        !built.any_edge("src/Page.tsx::Page.inner", "src/nav.ts::useNav.goToHome"),
        "a parameter shadows the destructured binding: {:?}",
        built.edges
    );
    assert!(
        !built.any_edge("src/Page.tsx::Later", "src/nav.ts::useNav.goBack"),
        "a `let` may be reassigned: {:?}",
        built.edges
    );
    assert!(
        !built.any_edge("src/Page.tsx::Defaulted", "src/nav.ts::useNav.goBack"),
        "a default may be the value: {:?}",
        built.edges
    );
}

/// The same rule in plain JavaScript, where a parameter carries no type and
/// the grammar puts it straight under `formal_parameters` (TypeScript wraps
/// it in a `required_parameter` with a `pattern` field). No edge to the hook's
/// member may come from anywhere: a nested arrow's call is attributed to the
/// enclosing named function, so asserting on the arrow's own id could pass on
/// a wrong edge from `Page`.
#[test]
fn an_untyped_javascript_parameter_is_not_the_hooks_member() {
    let nav = "\
export function useNav() {
  const goToHome = () => 1;
  return { goToHome };
}
";
    let page = "\
import { useNav } from './nav.js';
export function Page() {
  const { goToHome } = useNav();
  function inner(goToHome) { return goToHome(); }
  const viaArrow = (goToHome) => goToHome();
  const bare = goToHome => goToHome();
  const viaPattern = ({ goToHome }) => goToHome();
  return [inner, viaArrow, bare, viaPattern];
}
export function Uses() {
  const { goToHome } = useNav();
  return goToHome();
}
";
    let built = build(&[("src/nav.js", nav), ("src/Page.jsx", page)]);
    // The control: unshadowed, the same binding is the hook's member.
    assert!(
        built.has("Calls", "src/Page.jsx::Uses", "src/nav.js::useNav.goToHome"),
        "{:?}",
        built.edges
    );
    assert!(
        !built
            .edges
            .iter()
            .any(|(_, s, t)| t == "src/nav.js::useNav.goToHome"
                && s.starts_with("src/Page.jsx")
                && s != "src/Page.jsx::Uses"),
        "a parameter shadows the destructured binding: {:?}",
        built.edges
    );
}

#[test]
fn a_destructured_member_the_hook_does_not_have_is_recorded_not_dropped() {
    let page = "\
import { useNav } from './nav';
export function Page() {
  const { missingHandler } = useNav();
  missingHandler();
  return [missingHandler];
}
";
    let built = build(&[("src/nav.ts", NAV), ("src/Page.tsx", page)]);
    assert!(
        !built
            .edges
            .iter()
            .any(|(_, s, t)| s == "src/Page.tsx::Page" && t.ends_with("missingHandler")),
        "{:?}",
        built.edges
    );
    assert!(
        built
            .ledger
            .iter()
            .any(|(s, n, _)| s == "src/Page.tsx::Page" && n.ends_with("missingHandler")),
        "an unbound destructured member must leave a ledger row: {:?}",
        built.ledger
    );
}

#[test]
fn a_destructured_bare_nominal_factory_resolves_calls_and_value_uses() {
    let context = "\
export interface ControlPlaneContextValue {
  refresh(): void;
  status: string;
}
export function useControlPlane(): ControlPlaneContextValue {
  return {
    refresh() {},
    status: 'ok',
  };
}
";
    let page = "\
import { useControlPlane } from './controlPlane';
export function Panel() {
  const { refresh, status } = useControlPlane();
  refresh();
  return [refresh, status];
}
export function Shadowed(useControlPlane: () => { refresh(): void }) {
  const { refresh } = useControlPlane();
  refresh();
}
";
    let built = build(&[("src/controlPlane.ts", context), ("src/Panel.tsx", page)]);
    assert!(
        built.has(
            "Calls",
            "src/Panel.tsx::Panel",
            "src/controlPlane.ts::ControlPlaneContextValue.refresh"
        ),
        "bare nominal factory call must resolve: {:?}",
        built.edges
    );
    assert!(
        built.has(
            "References",
            "src/Panel.tsx::Panel",
            "src/controlPlane.ts::ControlPlaneContextValue.refresh"
        ),
        "bare nominal factory method value use must resolve: {:?}",
        built.edges
    );
    assert!(
        built.has(
            "References",
            "src/Panel.tsx::Panel",
            "src/controlPlane.ts::ControlPlaneContextValue.status"
        ),
        "bare nominal factory field value use must resolve: {:?}",
        built.edges
    );
    assert!(
        !built.any_edge(
            "src/Panel.tsx::Shadowed",
            "src/controlPlane.ts::ControlPlaneContextValue.refresh"
        ),
        "shadowed parameter must not resolve to module factory: {:?}",
        built.edges
    );
}

#[test]
fn a_destructured_dotted_method_call_resolves_nominal_members() {
    let renderer = "\
export interface GraphRenderConfig {
  rowHeight: number;
  reset(): void;
}
export class GraphRenderer {
  getConfig(): GraphRenderConfig {
    return { rowHeight: 24, reset() {} };
  }
}
";
    let composite = "\
import { GraphRenderer } from './GraphRenderer';
export function layout(renderer: GraphRenderer) {
  const { rowHeight, reset } = renderer.getConfig();
  reset();
  return rowHeight;
}
";
    let built = build(&[
        ("src/GraphRenderer.ts", renderer),
        ("src/graphComposite.ts", composite),
    ]);
    assert!(
        built.has(
            "References",
            "src/graphComposite.ts::layout",
            "src/GraphRenderer.ts::GraphRenderConfig.rowHeight"
        ),
        "dotted method call field read must resolve: {:?}",
        built.edges
    );
    assert!(
        built.has(
            "Calls",
            "src/graphComposite.ts::layout",
            "src/GraphRenderer.ts::GraphRenderConfig.reset"
        ),
        "dotted method call method invocation must resolve: {:?}",
        built.edges
    );
}

#[test]
fn a_destructured_external_helper_is_classified_as_external() {
    let store = "\
import { writable } from 'svelte/store';
import { render } from 'svelte/server';
export function makeStore(App: unknown) {
  const { subscribe, set } = writable(0);
  subscribe(() => {});
  set(1);
  const { body } = render(App);
  return [subscribe, body];
}
";
    let built = build(&[("src/previewStore.ts", store)]);
    for member in ["subscribe", "set", "body"] {
        assert!(
            built
                .ledger
                .iter()
                .any(|(s, n, cls)| s == "src/previewStore.ts::makeStore"
                    && n == member
                    && cls == "external"),
            "destructured external helper member `{member}` must be classified as external, got: {:?}",
            built.ledger
        );
    }
}

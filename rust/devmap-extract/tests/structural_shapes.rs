//! Extractor unit tests for structural object-shape facts:
//! factory return shapes with forwarded locals, TypeScript structural type
//! aliases, `createContext<T>` / `<Context.Provider value={...}>` bindings,
//! destructured call local initializers, and sound abstention on mutations.

use devmap_extract::extract_file;
use devmap_extract::model::{
    FactoryLocalInit, StructuralProperty, StructuralShapeFact, StructuralValueExpr,
};

#[test]
fn factory_with_forwarded_locals_extracts_shape_and_local_inits() {
    let ext = extract_file(
        "repoStore.test.ts",
        r#"
function makeStore(invoke = makeInvoke()) {
  const graph = makeGraph();
  const store = createRepoStore({ invoke, graph: graph.api });
  return { store, graph };
}
"#,
    );
    let factory = ext
        .structural_shapes
        .iter()
        .find_map(|f| match f {
            StructuralShapeFact::Factory {
                name,
                return_type,
                properties,
                local_inits,
                ..
            } if name == "makeStore" => Some((return_type, properties, local_inits)),
            _ => None,
        })
        .expect("expected Factory fact for makeStore");

    assert_eq!(factory.0.as_deref(), None);
    assert_eq!(
        factory.1,
        &vec![
            StructuralProperty::Forward {
                key: "store".into(),
                value: "store".into(),
            },
            StructuralProperty::Forward {
                key: "graph".into(),
                value: "graph".into(),
            },
        ]
    );
    assert_eq!(
        factory.2,
        &vec![
            FactoryLocalInit {
                name: "graph".into(),
                init: StructuralValueExpr::Call("makeGraph".into()),
            },
            FactoryLocalInit {
                name: "store".into(),
                init: StructuralValueExpr::Call("createRepoStore".into()),
            },
        ]
    );
}

#[test]
fn structural_type_alias_and_jsx_context_provider_extracted() {
    let ext = extract_file(
        "AuthContext.tsx",
        r#"
import { createContext, useContext, type ReactNode } from 'react';
type Auth = { user: string; signOut: () => void };
export const AuthContext = createContext<Auth | null>(null);
function makeAuth(): Auth { return { user: 'u', signOut: () => doSignOut() }; }
function doSignOut(): void {}
export function AuthProvider({ children }: { children: ReactNode }) {
  return <AuthContext.Provider value={makeAuth()}>{children}</AuthContext.Provider>;
}
"#,
    );
    assert!(ext.structural_shapes.iter().any(|f| matches!(
        f,
        StructuralShapeFact::TypeAlias { name, members, .. }
            if name == "Auth" && members == &vec!["signOut".to_string(), "user".to_string()]
    )));
    assert!(ext.structural_shapes.iter().any(|f| matches!(
        f,
        StructuralShapeFact::ContextType { context_name, type_name, .. }
            if context_name == "AuthContext" && type_name == "Auth"
    )));
    assert!(ext.structural_shapes.iter().any(|f| matches!(
        f,
        StructuralShapeFact::ContextProvider { context_name, value: StructuralValueExpr::Call(callee), .. }
            if context_name == "AuthContext" && callee == "makeAuth"
    )));
    assert!(ext.structural_shapes.iter().any(|f| matches!(
        f,
        StructuralShapeFact::Factory { name, return_type: Some(rt), properties, .. }
            if name == "makeAuth"
                && rt == "Auth"
                && properties.contains(&StructuralProperty::Inline { key: "signOut".into() })
    )));
}

#[test]
fn mutated_or_non_const_factory_local_marked_opaque() {
    let ext = extract_file(
        "mutated.ts",
        r#"
function makeMutated() {
  let store = createRepoStore();
  store = otherStore();
  const patched = createRepoStore();
  patched.openRepo = () => {};
  return { store, patched };
}
"#,
    );
    let local_inits = ext
        .structural_shapes
        .iter()
        .find_map(|f| match f {
            StructuralShapeFact::Factory {
                name, local_inits, ..
            } if name == "makeMutated" => Some(local_inits),
            _ => None,
        })
        .expect("expected Factory fact for makeMutated");
    assert_eq!(
        local_inits,
        &vec![
            FactoryLocalInit {
                name: "patched".into(),
                init: StructuralValueExpr::Opaque,
            },
            FactoryLocalInit {
                name: "store".into(),
                init: StructuralValueExpr::Opaque,
            },
        ]
    );
}

#[test]
fn conditional_multi_return_factory_abstains() {
    let ext = extract_file(
        "branch.ts",
        r#"
function makeBranch(flag: boolean) {
  if (flag) {
    return { a: () => {} };
  }
  return { b: () => {} };
}
"#,
    );
    assert!(
        !ext.structural_shapes.iter().any(|f| matches!(
            f,
            StructuralShapeFact::Factory { name, .. } if name == "makeBranch"
        )),
        "multi-return factory must not produce a Factory shape"
    );
}

#[test]
fn destructured_call_local_binding_records_factory_member_initializer() {
    let ext = extract_file(
        "test.ts",
        r#"
function run() {
  const { store } = makeStore();
  store.openRepo("/a");
}
"#,
    );
    let binding = ext
        .local_bindings
        .iter()
        .find(|b| b.name == "store")
        .expect("expected LocalBinding for store");
    assert_eq!(binding.initializer.as_deref(), Some("makeStore().store"));
}

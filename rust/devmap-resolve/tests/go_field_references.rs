//! Go field references routed through `GoFacts` selector sites and `GoModel`,
//! plus `Ty::Basic("error")` handling for `.Error()` calls.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{
    Resolution, ResolutionKind, ResolutionResult, ResolvedEdge, UnresolvedClass,
};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    let module = devmap_extract::parse_go_mod("go.mod", GOMOD).expect("go.mod parses");
    resolver.index_go_modules(std::slice::from_ref(&module));
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn field_edges<'a>(
    result: &'a ResolutionResult,
    source_symbol: &str,
    field_name: &str,
) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_symbol == source_symbol
                && edge
                    .target_symbol
                    .rsplit(['.', ':'])
                    .next()
                    .is_some_and(|tail| tail == field_name)
        })
        .collect()
}

fn assert_receiver_ref(
    result: &ResolutionResult,
    source_symbol: &str,
    field_name: &str,
    expected_file: &str,
    expected_symbol: &str,
) {
    let edges = field_edges(result, source_symbol, field_name);
    let summary: Vec<(String, String, EdgeKind, ResolutionKind)> = edges
        .iter()
        .map(|e| {
            (
                e.target_file.clone(),
                e.target_symbol.clone(),
                e.edge_kind,
                e.resolution
                    .as_deref()
                    .map(Resolution::kind)
                    .expect("edge has resolution"),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![(
            expected_file.to_string(),
            expected_symbol.to_string(),
            EdgeKind::References,
            ResolutionKind::ReceiverType,
        )],
        "expected ReceiverType References edge from {source_symbol} to {expected_symbol}"
    );
}

const MODELS_GO: &str = "\
package models

type Base struct {
	BaseID string
}

type Inner struct {
	Code int
}

type Item struct {
	Base
	Title string
	Inner *Inner
}

type Repo struct{}

func (r *Repo) Fetch() *Item {
	return &Item{}
}

func LoadAll() []*Item {
	return nil
}
";

#[test]
fn range_variable_field_access_resolves_to_declaring_field() {
    const CALLER: &str = "\
package use

import \"example.com/app/models\"

func ReadTitles(items []*models.Item) int {
	total := 0
	for _, item := range items {
		total += len(item.Title)
	}
	return total
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/use.go", CALLER)]);
    assert_receiver_ref(
        &result,
        "use/use.go::ReadTitles",
        "Title",
        "models/models.go",
        "models/models.go::Item.Title",
    );
}

#[test]
fn type_switch_local_field_access_resolves_to_declaring_field() {
    const CALLER: &str = "\
package use

import \"example.com/app/models\"

func Inspect(v any) int {
	switch x := v.(type) {
	case *models.Item:
		return len(x.Title)
	}
	return 0
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/use.go", CALLER)]);
    assert_receiver_ref(
        &result,
        "use/use.go::Inspect",
        "Title",
        "models/models.go",
        "models/models.go::Item.Title",
    );
}

#[test]
fn method_return_value_field_access_resolves_to_declaring_field() {
    const CALLER: &str = "\
package use

import \"example.com/app/models\"

func FirstTitle(r *models.Repo) string {
	got := r.Fetch()
	return got.Title
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/use.go", CALLER)]);
    assert_receiver_ref(
        &result,
        "use/use.go::FirstTitle",
        "Title",
        "models/models.go",
        "models/models.go::Item.Title",
    );
}

#[test]
fn chained_selector_field_access_resolves_both_links() {
    const CALLER: &str = "\
package use

import \"example.com/app/models\"

func ReadCode(r *models.Repo) int {
	return r.Fetch().Inner.Code
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/use.go", CALLER)]);
    assert_receiver_ref(
        &result,
        "use/use.go::ReadCode",
        "Inner",
        "models/models.go",
        "models/models.go::Item.Inner",
    );
    assert_receiver_ref(
        &result,
        "use/use.go::ReadCode",
        "Code",
        "models/models.go",
        "models/models.go::Inner.Code",
    );
}

#[test]
fn embedded_struct_field_resolves_to_declaring_embedded_struct() {
    const CALLER: &str = "\
package use

import \"example.com/app/models\"

func ReadBaseID(it *models.Item) string {
	return it.BaseID
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/use.go", CALLER)]);
    assert_receiver_ref(
        &result,
        "use/use.go::ReadBaseID",
        "BaseID",
        "models/models.go",
        "models/models.go::Base.BaseID",
    );
}

#[test]
fn exec_command_dir_and_env_do_not_bind_to_in_repo_command_namesake() {
    const GATHER_GO: &str = "\
package dctestselect

type Command struct {
	Dir string
	Env []string
}
";
    const DCINSTALL_TEST: &str = "\
package main

import (
	\"os\"
	\"os/exec\"
	\"testing\"
)

func TestItBuildsWithoutGusset(t *testing.T) {
	cmd := exec.Command(\"go\", \"build\", \"-o\", os.DevNull, \".\")
	cmd.Dir = \".\"
	cmd.Env = append(os.Environ(), \"GOWORK=off\")
	_, _ = cmd.CombinedOutput()
}
";
    let result = resolve(&[
        ("cmd/dctestselect/gather.go", GATHER_GO),
        ("cmd/dcinstall/main_test.go", DCINSTALL_TEST),
    ]);
    let src = "cmd/dcinstall/main_test.go::TestItBuildsWithoutGusset";
    assert!(
        field_edges(&result, src, "Dir").is_empty(),
        "os/exec.Command.Dir must not bind to in-repo Command.Dir"
    );
    assert!(
        field_edges(&result, src, "Env").is_empty(),
        "os/exec.Command.Env must not bind to in-repo Command.Env"
    );
    for field in ["Dir", "Env"] {
        let rows: Vec<_> = result
            .unresolved
            .iter()
            .filter(|u| u.source_symbol == src && u.callee_name == field)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "expected one unresolved ledger row for cmd.{field}, got {rows:?}"
        );
        assert_eq!(
            rows[0].class,
            UnresolvedClass::External {
                module: "os/exec".to_string()
            },
            "cmd.{field} must classify as External os/exec"
        );
    }
}

#[test]
fn error_method_on_error_param_and_return_classifies_as_external_error() {
    const ERR_GO: &str = "\
package errs

func fail() error {
	return nil
}

func UseParam(err error) string {
	return err.Error()
}

func UseReturn() string {
	e := fail()
	return e.Error()
}
";
    let result = resolve(&[("errs/errs.go", ERR_GO)]);
    for src in ["errs/errs.go::UseParam", "errs/errs.go::UseReturn"] {
        let rows: Vec<_> = result
            .unresolved
            .iter()
            .filter(|u| u.source_symbol == src && u.callee_name == "Error")
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "expected one unresolved ledger row for {src} Error(), got {rows:?}"
        );
        assert_eq!(
            rows[0].class,
            UnresolvedClass::External {
                module: "error".to_string()
            },
            "{src} err.Error() must classify as External error, not uninferred_receiver"
        );
    }
}

#[test]
fn production_file_does_not_bind_to_test_file_struct_field() {
    const TEST_ONLY: &str = "\
package pkg

type TestOnly struct {
	Secret string
}
";
    const PROD: &str = "\
package pkg

func Read(x *TestOnly) string {
	return x.Secret
}
";
    let result = resolve(&[("pkg/a_test.go", TEST_ONLY), ("pkg/a.go", PROD)]);
    assert!(
        field_edges(&result, "pkg/a.go::Read", "Secret").is_empty(),
        "production file must not bind to _test.go struct field"
    );
}

#[test]
fn embedded_field_via_method_return_resolves_to_declaring_embedded_struct() {
    const CALLER: &str = "\
package use

import \"example.com/app/models\"

func ReadPromotedFromReturn(r *models.Repo) string {
	return r.Fetch().BaseID
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/use.go", CALLER)]);
    assert_receiver_ref(
        &result,
        "use/use.go::ReadPromotedFromReturn",
        "BaseID",
        "models/models.go",
        "models/models.go::Base.BaseID",
    );
}

#[test]
fn equal_depth_embedded_field_collision_abstains() {
    const COLLIDE: &str = "\
package collide

type Left struct {
	Shared int
}

type Right struct {
	Shared int
}

type Both struct {
	Left
	Right
}

func Read(b *Both) int {
	return b.Shared
}
";
    let result = resolve(&[("collide/collide.go", COLLIDE)]);
    assert!(
        field_edges(&result, "collide/collide.go::Read", "Shared").is_empty(),
        "equal-depth embedded field collision must abstain"
    );
}

#[test]
fn dot_importing_file_abstains_from_go_model_member_reference() {
    const CALLER: &str = "\
package use

import . \"example.com/app/models\"

func ReadDot(items []*Item) int {
	total := 0
	for _, it := range items {
		total += len(it.Title)
	}
	return total
}
";
    let result = resolve(&[("models/models.go", MODELS_GO), ("use/dot.go", CALLER)]);
    assert!(
        field_edges(&result, "use/dot.go::ReadDot", "Title").is_empty(),
        "dot-importing file must abstain in GoModel"
    );
}

//! `from m import *` takes the names a literal `__all__` lists and no others,
//! whether the index is built from whole extractions or from the projections a
//! cold build keeps ([`Extraction::into_index_projection`]).

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::Resolver;

/// The targets of the calls `app.py::run` makes in a tree of `m.py` and
/// `app.py`, in which `run` calls `one`, `two` and `_three`, all of which `m.py`
/// declares.
fn calls_of_run(all: &str) -> Vec<String> {
    let module = format!(
        "{all}def one():\n    return 1\n\ndef two():\n    return 2\n\ndef _three():\n    return 3\n"
    );
    let app = "from m import *\n\ndef run():\n    return one() + two() + _three()\n";
    let whole: Vec<Extraction> = vec![extract_file("app.py", app), extract_file("m.py", &module)];
    let projected: Vec<Extraction> = whole
        .iter()
        .cloned()
        .map(Extraction::into_index_projection)
        .collect();
    let targets = |index: &[Extraction]| {
        let mut resolver = Resolver::new();
        resolver.index_extractions(index);
        let mut found: Vec<String> = resolver
            .resolve_all(&whole)
            .unwrap()
            .edges
            .iter()
            .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == "app.py::run")
            .map(|e| e.target_symbol.clone())
            .collect();
        found.sort();
        found
    };
    let from_whole = targets(&whole);
    assert_eq!(from_whole, targets(&projected), "projection of: {all}");
    from_whole
}

#[test]
fn a_literal_all_decides_what_a_star_import_binds() {
    for (all, bound) in [
        ("__all__ = ['one']\n", &["m.py::one"][..]),
        ("__all__ = ('two',)\n", &["m.py::two"]),
        ("__all__: list[str] = [\"one\"]\n", &["m.py::one"]),
        (
            "__all__ = ['one']\n__all__ += ['two']\n",
            &["m.py::one", "m.py::two"],
        ),
        (
            "__all__ = ['one', '_three']\n",
            &["m.py::_three", "m.py::one"],
        ),
        ("__all__ = ['imported_elsewhere']\n", &[]),
        ("__all__ = []\n", &[]),
        ("__all__: tuple[str, ...] = ()\n", &[]),
        (
            "\"\"\"`__all__ = ['two']` is what the docs say.\"\"\"\n__all__ = [\n    'one',  # the only one\n]\n",
            &["m.py::one"],
        ),
    ] {
        assert_eq!(calls_of_run(all), bound, "{all}");
    }
}

/// A list the module computes, or no list at all, leaves every public name
/// importable.
#[test]
fn a_computed_all_or_none_binds_every_public_name() {
    for all in [
        "",
        "__all__ = [n for n in dir()]\n",
        "import reg\n__all__ = []\nreg.fill(__all__)\n",
        "__all__ = []\n__all__.append('two')\n",
        "import os\n__all__ = ['one'] + os.__all__\n",
        "__all__ = ['one']\n__all__.append('t' + 'wo')\n",
        "__all__ = ['one']\nglobals()['__all__'].append('two')\n",
        "NAMES = ['two']\n__all__ = ['one', *NAMES]\n",
        "NAMES = ['two']\n__all__ = ['one']\n__all__ += NAMES\n",
        "NAMES = ['two']\n__all__ = ['one']\n__all__[1:] = NAMES\n",
        "__all__ = ['one']\ndel __all__\n",
        "def add():\n    global __all__\n    __all__ = ['two']\n\n__all__ = ['one']\nadd()\n",
        "def f():\n    __all__ = ['one']\n    return __all__\n",
        "\"\"\"Usage::\n\n    __all__ = ['one']\n\"\"\"\n",
    ] {
        assert_eq!(calls_of_run(all), ["m.py::one", "m.py::two"], "{all}");
    }
}

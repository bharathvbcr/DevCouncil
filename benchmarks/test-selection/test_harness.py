"""Unit tests: python3 -m unittest test_harness.py"""
import pathlib
import tempfile
import unittest

import analyze
import arms
import mutate
import oracle


class Mutate(unittest.TestCase):
    def test_strings_and_comments_are_never_mutated(self):
        text = 'x = "a == b"  # c == d\nif x == 1:\n    pass\n'
        got = [s for s in mutate.sites("a.py", text, "python") if s["operator"] == "eq_to_ne"]
        self.assertEqual([s["line"] for s in got], [2])
        self.assertIn("if x != 1:", mutate.apply(text, got[0]))

    def test_rust_inline_tests_are_not_source(self):
        text = "fn a() -> bool { 1 == 2 }\n#[cfg(test)]\nmod tests {\n    fn t() { let x = 1 == 1; }\n}\n"
        self.assertEqual([s["line"] for s in mutate.sites("a.rs", text, "rust")], [1])

    def test_rust_test_items_anywhere_are_not_source(self):
        text = "#[cfg(test)]\nmacro_rules! m { () => { 1 == 1 } }\n#[test]\nfn t() { 1 == 1 }\n#[cfg(test)]\nmod h;\nfn a() { 1 == 2 }\n"
        self.assertEqual([s["line"] for s in mutate.sites("a.rs", text, "rust")], [7])
        self.assertEqual(mutate.rust_test_files({"src/lib.rs": text}), {"src/h.rs", "src/h/mod.rs"})

    def test_sampling_is_deterministic_and_capped(self):
        files = {f"f{i}.go": "a == b\n" * 1 + "\n".join(f"c{j} == d" for j in range(9)) for i in range(5)}
        one, _ = mutate.sample(files, "go", "s", 12, 3)
        self.assertEqual(one, mutate.sample(files, "go", "s", 12, 3)[0])
        self.assertLessEqual(max(sum(x["path"] == f for x in one) for f in files), 3)


class Reverts(unittest.TestCase):
    def test_locations_are_clean_tree_lines(self):
        text, spots = oracle.source_edits("a\nb\nc\nd\n", "a\nB\nc\nnew\nd\n", "go")
        self.assertEqual((text, spots), ("a\nB\nc\nnew\nd\n", [(2, 2), (3, 3)]))

    def test_inline_rust_tests_survive_a_revert(self):
        clean = "fn a() { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n"
        text, spots = oracle.source_edits(clean, "fn a() { 2 }\n#[cfg(test)]\nmod tests {\n}\n", "rust")
        self.assertEqual((text, spots), (clean.replace("1", "2"), [(1, 1)]))


class Definitions(unittest.TestCase):
    def test_innermost_definition_wins(self):
        text = "class A:\n    def f(self):\n        return 1\n\n    def g(self):\n        return 2\n"
        self.assertEqual(arms.definitions(text, text, "python"), [("A", 1, 6), ("f", 2, 3), ("g", 5, 6)])

    def test_multi_line_generic_header(self):
        text = "export class A<\n  T,\n> extends B {\n  m(x: T): T {\n    return x\n  }\n}\n"
        self.assertEqual([d for d in arms.definitions(text, text, "typescript") if d[0] == "A"], [("A", 1, 7)])


    def test_a_vitest_call_is_not_a_definition(self):
        text = "describe('x', () => {\n  it('y', async () => {\n    const z = 1\n  })\n})\nclass A {\n  m(a: () => void): void {\n  }\n}\n"
        self.assertEqual([d[0] for d in arms.definitions(text, text, "typescript")], ["A", "m"])


class Rust(unittest.TestCase):
    def test_module_path_finds_the_file(self):
        with tempfile.TemporaryDirectory() as t:
            root = pathlib.Path(t)
            (root / "src/a").mkdir(parents=True)
            for f in ("src/lib.rs", "src/a/mod.rs", "src/a/b.rs"):
                (root / f).write_text("")
            self.assertEqual(oracle.rust_file(root, "src/lib.rs", "a::b::tests::t"), "src/a/b.rs")
            self.assertEqual(oracle.rust_file(root, "src/lib.rs", "a::tests::t"), "src/a/mod.rs")
            self.assertEqual(oracle.rust_file(root, "src/lib.rs", "tests::t"), "src/lib.rs")


class Chance(unittest.TestCase):
    def test_widening_and_covering_by_chance(self):
        unit = {"a": {"a", "b"}, "b": {"a", "b"}, "c": {"c"}}
        c = analyze.chance(3, 1, {"a", "b", "c"}, {"a"}, unit)
        for k, v in {"miss": 2 / 3, "all": 1 / 3, "wide_miss": 1 / 3, "wide_share": 5 / 9}.items():
            self.assertAlmostEqual(c[k], v)

    def test_reverts_sharing_a_file_are_one_cluster(self):
        f = [{"id": i, "kind": "revert", "paths": p} for i, p in enumerate([["a", "b"], ["b", "c"], ["d"]])]
        c = analyze.clusters("r", f)
        self.assertTrue(c[0] == c[1] != c[2])


class Bootstrap(unittest.TestCase):
    def test_interval_brackets_the_mean_and_collapses_when_constant(self):
        rows = [{"repo": "r", "cluster": i, "v": i % 4 == 0} for i in range(80)]
        lo, hi = analyze.boot(rows, lambda r: r["v"], n=500)
        self.assertTrue(lo < 0.25 < hi)
        self.assertEqual(analyze.boot(rows, lambda r: 0, n=50), (0.0, 0.0))


if __name__ == "__main__":
    unittest.main()

//! The fixtures the smoke gate scores.
//!
//! Each fixture is a small program and its complete truth, written from the
//! language's semantics before DevMap was run on it: every use of an in-fixture
//! function or method (`uses`), the symbols nothing reaches (`dead`), and the
//! symbols something reaches (`live`). The world is closed: a confident edge to
//! a fixture function or method that `uses` does not list is a wrong edge.
//!
//! Each one carries the trap a resolver regression falls into: two functions of
//! one name in different modules (only the imported or qualified one is the
//! call) and two methods of one name on different types (only the receiver's
//! type is the call).

/// One fixture: files written to a scratch directory and built through the
/// product's own scan, manifest, extract, resolve and analyze path.
#[derive(Debug, Clone, Copy)]
pub struct SmokeFixture {
    /// The language under test, as `devmap_extract` names it.
    pub language: &'static str,
    /// `(relative path, contents)`.
    pub files: &'static [(&'static str, &'static str)],
    /// Every `(caller, callee)` use between fixture functions and methods.
    pub uses: &'static [(&'static str, &'static str)],
    /// Symbols nothing reaches. Each must be reported dead, in the confident
    /// branch.
    pub dead: &'static [&'static str],
    /// Symbols something reaches. None may be reported dead above the
    /// unconfirmed 0.4 tier.
    pub live: &'static [&'static str],
}

pub const SMOKE_FIXTURES: &[SmokeFixture] = &[
    SmokeFixture {
        language: "rust",
        files: &[
            (
                "Cargo.toml",
                "[package]\nname = \"smoke\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                r#"mod alpha;
mod beta;

pub struct Meter {
    total: u32,
}

impl Meter {
    pub fn add(&mut self, n: u32) {
        self.total += n;
    }
}

pub struct Logger;

impl Logger {
    pub fn add(&self, _n: u32) {}
}

pub fn run() -> u32 {
    let mut meter = Meter { total: 0 };
    meter.add(alpha::compute(2));
    beta::compute(meter.total)
}

fn unused_helper() -> u32 {
    7
}
"#,
            ),
            (
                "src/alpha.rs",
                r#"pub fn compute(x: u32) -> u32 {
    double(x)
}

fn double(x: u32) -> u32 {
    x * 2
}
"#,
            ),
            (
                "src/beta.rs",
                r#"pub fn compute(x: u32) -> u32 {
    x + 1
}
"#,
            ),
        ],
        uses: &[
            ("src/lib.rs::run", "src/lib.rs::Meter.add"),
            ("src/lib.rs::run", "src/alpha.rs::compute"),
            ("src/lib.rs::run", "src/beta.rs::compute"),
            ("src/alpha.rs::compute", "src/alpha.rs::double"),
        ],
        dead: &["src/lib.rs::unused_helper"],
        live: &[
            "src/alpha.rs::compute",
            "src/alpha.rs::double",
            "src/beta.rs::compute",
        ],
    },
    SmokeFixture {
        language: "go",
        files: &[
            ("go.mod", "module example.com/smoke\n\ngo 1.22\n"),
            (
                "main.go",
                r#"package main

import (
	"example.com/smoke/alpha"
	"example.com/smoke/beta"
)

type Counter struct{ n int }

func (c *Counter) Add(v int) { c.n += v }

type Other struct{}

func (o *Other) Add(v int) {}

func deadHelper() int { return 0 }

func main() {
	c := &Counter{}
	c.Add(alpha.Compute(1))
	c.Add(beta.Compute(2))
}
"#,
            ),
            (
                "alpha/alpha.go",
                r#"package alpha

func Compute(v int) int { return double(v) }

func double(v int) int { return v * 2 }
"#,
            ),
            (
                "beta/beta.go",
                r#"package beta

func Compute(v int) int { return v + 1 }
"#,
            ),
        ],
        uses: &[
            ("main.go::main", "main.go::Counter.Add"),
            ("main.go::main", "alpha/alpha.go::Compute"),
            ("main.go::main", "beta/beta.go::Compute"),
            ("alpha/alpha.go::Compute", "alpha/alpha.go::double"),
        ],
        dead: &["main.go::deadHelper"],
        live: &[
            "main.go::Counter.Add",
            "alpha/alpha.go::Compute",
            "alpha/alpha.go::double",
            "beta/beta.go::Compute",
        ],
    },
    SmokeFixture {
        language: "python",
        files: &[
            ("pkg/__init__.py", ""),
            (
                "pkg/alpha.py",
                r#"def compute(x):
    return _double(x)


def _double(x):
    return x * 2
"#,
            ),
            (
                "pkg/beta.py",
                r#"def compute(x):
    return x + 1
"#,
            ),
            (
                "pkg/app.py",
                r#"from pkg import beta
from pkg.alpha import compute


class Meter:
    def add(self, n):
        return n

    def bump(self, n):
        return self.add(n)


class Logger:
    def add(self, n):
        return n


def main():
    meter = Meter()
    return meter.bump(compute(1)) + beta.compute(2)


def unused_helper():
    return 0
"#,
            ),
            (
                "pkg/__main__.py",
                r#"from pkg.app import main

main()
"#,
            ),
        ],
        uses: &[
            ("pkg/__main__.py", "pkg/app.py::main"),
            ("pkg/app.py::main", "pkg/app.py::Meter.bump"),
            ("pkg/app.py::main", "pkg/alpha.py::compute"),
            ("pkg/app.py::main", "pkg/beta.py::compute"),
            ("pkg/app.py::Meter.bump", "pkg/app.py::Meter.add"),
            ("pkg/alpha.py::compute", "pkg/alpha.py::_double"),
        ],
        dead: &["pkg/app.py::unused_helper"],
        live: &[
            "pkg/app.py::main",
            "pkg/alpha.py::_double",
            "pkg/app.py::Meter.add",
        ],
    },
    SmokeFixture {
        language: "typescript",
        files: &[
            (
                "tsconfig.json",
                "{ \"compilerOptions\": { \"strict\": true } }\n",
            ),
            (
                "src/alpha.ts",
                r#"export function compute(x: number): number {
  return double(x);
}

function double(x: number): number {
  return x * 2;
}
"#,
            ),
            (
                "src/beta.ts",
                r#"export function compute(x: number): number {
  return x + 1;
}
"#,
            ),
            (
                "src/app.ts",
                r#"import { compute } from "./alpha";
import * as beta from "./beta";

class Meter {
  add(n: number): number {
    return n;
  }

  bump(n: number): number {
    return this.add(n);
  }
}

class Logger {
  add(n: number): number {
    return n;
  }
}

export function run(): number {
  const meter = new Meter();
  return meter.bump(compute(1)) + beta.compute(2);
}

function unusedLocal(): number {
  return 0;
}
"#,
            ),
        ],
        uses: &[
            ("src/app.ts::run", "src/app.ts::Meter.bump"),
            ("src/app.ts::run", "src/alpha.ts::compute"),
            ("src/app.ts::run", "src/beta.ts::compute"),
            ("src/app.ts::Meter.bump", "src/app.ts::Meter.add"),
            ("src/alpha.ts::compute", "src/alpha.ts::double"),
        ],
        dead: &["src/app.ts::unusedLocal"],
        live: &["src/alpha.ts::double", "src/beta.ts::compute"],
    },
    SmokeFixture {
        language: "java",
        files: &[
            (
                "src/main/java/smoke/Meter.java",
                r#"package smoke;

public class Meter {
    public int add(int n) {
        return n;
    }
}
"#,
            ),
            (
                "src/main/java/smoke/Logger.java",
                r#"package smoke;

public class Logger {
    public int add(int n) {
        return n;
    }
}
"#,
            ),
            (
                "src/main/java/smoke/App.java",
                r#"package smoke;

public class App {
    private static int helper(int x) {
        return x + 1;
    }

    private static int deadHelper() {
        return 0;
    }

    public static void main(String[] args) {
        Meter meter = new Meter();
        meter.add(helper(41));
    }
}
"#,
            ),
        ],
        uses: &[
            (
                "src/main/java/smoke/App.java::App.main",
                "src/main/java/smoke/Meter.java::Meter.add",
            ),
            (
                "src/main/java/smoke/App.java::App.main",
                "src/main/java/smoke/App.java::App.helper",
            ),
        ],
        dead: &["src/main/java/smoke/App.java::App.deadHelper"],
        live: &["src/main/java/smoke/App.java::App.helper"],
    },
    SmokeFixture {
        language: "c",
        files: &[(
            "src/main.c",
            r#"static int helper(int x) {
    return x + 1;
}

static int dead_helper(void) {
    return 0;
}

int main(void) {
    return helper(41);
}
"#,
        )],
        uses: &[("src/main.c::main", "src/main.c::helper")],
        dead: &["src/main.c::dead_helper"],
        live: &["src/main.c::helper"],
    },
];

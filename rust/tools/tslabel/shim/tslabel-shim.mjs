// The TypeScript checker half of devmap-tslabel. It binds; it does not name.
//
// The Rust host (`rust/tools/tslabel`) passes the path of one JSON request
// (stdin when no path is given):
//   {"root": "<abs checkout>", "files": ["<rel path>", ...],
//    "deadline_ms": <epoch ms>, "max_sites": N}
// and reads JSON lines on stdout:
//   {"kind":"start", "typescript":"6.0.3", "projects":[...]}
//   {"kind":"file", "file":"<rel>", ...}           one per requested file
//   {"kind":"done", ...}
// Positions are UTF-8 byte offsets into the file as it is on disk, because
// DevMap's spans are. The host names every position with DevMap's own
// extractor (`devmap_extract`), so a symbol id is spelled exactly once, there.
//
// What one site record means (`outcome`):
//   bound     the checker resolved the name to declarations inside the checkout;
//             `targets` holds each (file, at, name, like), `impls` the
//             implementations of a dispatched method
//   external  resolved outside the checkout (lib, node_modules, an ambient
//             .d.ts, or a module specifier no checkout package provides)
//   unknown   the checker could not answer (`reason`); never a label, and the
//             host leaves the caller uncovered
//   skip      deliberately not a label (`reason`): the name is no function the
//             checkout declares, or it resolved to something that is not a
//             function (a parameter, a plain variable, a callback property)
//
// The shim never writes: programs are created with noEmit and without
// incremental build info, and nothing calls emit.

import { createRequire } from "node:module";
import { readFileSync, readdirSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const pinned = JSON.parse(readFileSync(path.join(here, "package.json"), "utf8")).dependencies.typescript;
const modules = process.env.TSLABEL_NODE_MODULES;
const requireTs = createRequire(modules ? path.join(path.resolve(modules), "tslabel-anchor.cjs") : import.meta.url);

function fail(message) {
  process.stderr.write(`tslabel-shim: ${message}\n`);
  process.exit(1);
}

let ts;
try {
  ts = requireTs("typescript");
} catch (e) {
  fail(`cannot load the typescript package (${e.message}); run \`npm ci\` in ${here} or set TSLABEL_NODE_MODULES`);
}
if (ts.version !== pinned) {
  fail(`typescript ${ts.version} is loaded but package.json pins ${pinned}; the labels would not be reproducible`);
}

// ------------------------------------------------------------------ request

let request;
try {
  request = JSON.parse(readFileSync(process.argv[2] ?? 0, "utf8"));
} catch (e) {
  fail(`the request (${process.argv[2] ?? "stdin"}) is not JSON: ${e.message}`);
}
const root = request.root;
if (typeof root !== "string" || !path.isAbsolute(root) || !Array.isArray(request.files)) {
  fail("the request needs an absolute `root` and a `files` array");
}
const deadline = Number.isFinite(request.deadline_ms) ? request.deadline_ms : Infinity;
const maxSites = Number.isFinite(request.max_sites) ? request.max_sites : Infinity;
const requested = new Set(request.files);

function emit(record) {
  process.stdout.write(`${JSON.stringify(record)}\n`);
}

const toRel = (abs) => path.relative(root, abs).split(path.sep).join("/");
const inRoot = (abs) => {
  const rel = path.relative(root, abs);
  return rel !== "" && !rel.startsWith("..") && !path.isAbsolute(rel);
};
const underNodeModules = (abs) => abs.split(/[\\/]/).includes("node_modules");

// ----------------------------------------------------------------- projects

const CODE_EXTENSIONS = new Set([".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json"]);
const SKIP_DIRS = new Set(["node_modules", ".git", "dist", "build", "coverage", "target"]);

/** Every tsconfig.json under root, outside node_modules and dot directories. */
function findConfigs(dir, out) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch {
    return out;
  }
  for (const e of entries) {
    const abs = path.join(dir, e.name);
    if (e.isDirectory()) {
      if (!SKIP_DIRS.has(e.name) && !e.name.startsWith(".")) findConfigs(abs, out);
    } else if (e.name === "tsconfig.json") {
      out.push(abs);
    }
  }
  return out;
}

// What every program is forced to: never write, never build incrementally.
const FORCED = {
  noEmit: true,
  incremental: false,
  composite: false,
  declaration: false,
  emitDeclarationOnly: false,
  tsBuildInfoFile: undefined,
  skipLibCheck: true,
};

const FALLBACK_OPTIONS = {
  target: ts.ScriptTarget.ES2022,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  jsx: ts.JsxEmit.ReactJSX,
  allowJs: true,
  checkJs: false,
  esModuleInterop: true,
  allowImportingTsExtensions: true,
  resolveJsonModule: true,
  ...FORCED,
};

const configHost = {
  ...ts.sys,
  onUnRecoverableConfigFileDiagnostic: () => {},
};

const flatten = (d) => ts.flattenDiagnosticMessageText(d.messageText, "\n");

/** Parse one tsconfig; option errors that survive `ignoreDeprecations` refuse the run. */
function parseConfig(configPath) {
  let parsed = ts.getParsedCommandLineOfConfigFile(configPath, { ...FORCED }, configHost);
  const deprecated = (parsed?.errors ?? []).some((d) => d.code === 5101 || d.code === 5107);
  if (deprecated) {
    parsed = ts.getParsedCommandLineOfConfigFile(configPath, { ...FORCED, ignoreDeprecations: "6.0" }, configHost);
  }
  if (!parsed) fail(`${toRel(configPath)}: unreadable tsconfig`);
  // 18003: "No inputs were found" is a project with nothing to label, not a misreading.
  const errors = parsed.errors.filter((d) => d.category === ts.DiagnosticCategory.Error && d.code !== 18003);
  if (errors.length > 0) {
    fail(`${toRel(configPath)}: the checker cannot read this tsconfig, so its files would be bound under the wrong options:\n  ${errors.slice(0, 10).map(flatten).join("\n  ")}`);
  }
  return parsed;
}

const configPaths = findConfigs(root, []).sort();
const parsedByPath = new Map();
const queue = [...configPaths];
while (queue.length > 0) {
  const p = queue.shift();
  if (parsedByPath.has(p)) continue;
  const parsed = parseConfig(p);
  parsedByPath.set(p, parsed);
  for (const ref of parsed.projectReferences ?? []) {
    const refPath = ts.resolveProjectReferencePath(ref);
    if (inRoot(refPath) && existsSync(refPath) && !parsedByPath.has(refPath)) queue.push(refPath);
  }
}

// A file belongs to the deepest project that lists it; a file no project
// lists is bound by one fallback program.
const owner = new Map();
const projectsOrdered = [...parsedByPath.entries()].sort(
  (a, b) => path.dirname(b[0]).length - path.dirname(a[0]).length || (a[0] < b[0] ? -1 : 1),
);
for (const [configPath, parsed] of projectsOrdered) {
  for (const f of parsed.fileNames) {
    const rel = toRel(path.resolve(f));
    if (requested.has(rel) && !owner.has(rel)) owner.set(rel, configPath);
  }
}
const FALLBACK = "<fallback>";
for (const rel of requested) if (!owner.has(rel)) owner.set(rel, FALLBACK);

// Bare specifiers a checkout package provides: an unresolved import of one of
// these is not "external".
const localPackageNames = new Set();
const localPackageDirs = new Map();
(function findPackages(dir) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const e of entries) {
    const abs = path.join(dir, e.name);
    if (e.isDirectory()) {
      if (!SKIP_DIRS.has(e.name) && !e.name.startsWith(".")) findPackages(abs);
    } else if (e.name === "package.json") {
      try {
        const manifest = JSON.parse(readFileSync(abs, "utf8"));
        const name = manifest.name;
        if (typeof name === "string" && name.length > 0) {
          localPackageNames.add(name);
          // Two checkout packages of one name: neither is the import's.
          localPackageDirs.set(name, localPackageDirs.has(name) ? null : { dir, manifest });
        }
      } catch {
        // An unreadable package.json names nothing.
      }
    }
  }
})(root);

/**
 * The entry file a checkout package's specifier names, as a workspace install
 * (a `node_modules` link to the package directory) would make it: `types`,
 * `typings`, `exports["."]`, `main`, else `index`; a subpath is a path inside
 * the package.
 */
function workspaceTarget(spec) {
  const pkg = spec.startsWith("@") ? spec.split("/").slice(0, 2).join("/") : spec.split("/")[0];
  const found = localPackageDirs.get(pkg);
  if (!found) return undefined;
  const sub = spec.slice(pkg.length).replace(/^\//, "");
  if (sub) return path.join(found.dir, sub);
  const m = found.manifest;
  let dot = m.exports && (typeof m.exports === "string" ? m.exports : m.exports["."]);
  while (dot && typeof dot === "object") dot = dot.types ?? dot.import ?? dot.default ?? dot.require;
  const entry = [m.types, m.typings, typeof dot === "string" ? dot : undefined, m.main].find((e) => typeof e === "string");
  return path.join(found.dir, entry ?? "index");
}

// Labels must not depend on the disk they were made on. A case-insensitive
// file system (macOS, Windows) would resolve `./CaseFile` to `casefile.ts`;
// Linux would not. Inside the checkout a path exists only when every segment
// is spelled as the directory lists it.
const listings = new Map();
function listed(dir, name) {
  let names = listings.get(dir);
  if (names === undefined) {
    try {
      names = new Set(readdirSync(dir));
    } catch {
      names = null;
    }
    listings.set(dir, names);
  }
  return names !== null && names.has(name);
}
function exactlySpelled(p) {
  const abs = path.resolve(p);
  if (!inRoot(abs)) return true;
  const segments = path.relative(root, abs).split(path.sep);
  let dir = root;
  for (const s of segments) {
    if (!listed(dir, s)) return false;
    dir = path.join(dir, s);
  }
  return true;
}
const exactFileExists = (p) => ts.sys.fileExists(p) && exactlySpelled(p);
const exactDirectoryExists = (p) => ts.sys.directoryExists(p) && exactlySpelled(p);
const exactHost = {
  fileExists: exactFileExists,
  directoryExists: exactDirectoryExists,
  readFile: ts.sys.readFile,
  realpath: ts.sys.realpath,
  getCurrentDirectory: () => root,
  getDirectories: ts.sys.getDirectories,
  useCaseSensitiveFileNames: true,
};

/** Module resolution, with checkout packages resolved as a workspace install would. */
function resolveSpec(spec, containingFile, opts, redirected, mode, cache) {
  const r = ts.resolveModuleName(spec, containingFile, opts, exactHost, cache, redirected, mode);
  if (r.resolvedModule) return r;
  const target = workspaceTarget(spec);
  if (!target) return r;
  const w = ts.resolveModuleName(target, containingFile, opts, exactHost, undefined, redirected, mode);
  if (!w.resolvedModule) return r;
  // The specifier as written (`@acme/shared`) carries no `.ts`, whatever the
  // manifest's entry spells; the checker asserts the two agree.
  return { ...w, resolvedModule: { ...w.resolvedModule, resolvedUsingTsExtension: false } };
}

function makeService(fileNames, options) {
  const versions = new Map();
  const cache = ts.createModuleResolutionCache(root, (f) => f, options);
  const host = {
    resolveModuleNameLiterals: (literals, containingFile, redirected, opts, containingSourceFile) =>
      literals.map((lit) =>
        resolveSpec(lit.text, containingFile, opts, redirected, ts.getModeForUsageLocation(containingSourceFile, lit, opts), cache)),
    getCompilationSettings: () => options,
    getScriptFileNames: () => fileNames,
    getScriptVersion: (f) => versions.get(f) ?? "1",
    getScriptSnapshot: (f) => {
      if (!exactFileExists(f)) return undefined;
      return ts.ScriptSnapshot.fromString(ts.sys.readFile(f) ?? "");
    },
    getCurrentDirectory: () => root,
    getDefaultLibFileName: (o) => ts.getDefaultLibFilePath(o),
    fileExists: exactFileExists,
    readFile: ts.sys.readFile,
    readDirectory: ts.sys.readDirectory,
    directoryExists: exactDirectoryExists,
    getDirectories: ts.sys.getDirectories,
    realpath: ts.sys.realpath,
    useCaseSensitiveFileNames: () => true,
  };
  const service = ts.createLanguageService(host, ts.createDocumentRegistry());
  const program = service.getProgram();
  if (!program) fail("the language service built no program");
  return { service, program, checker: program.getTypeChecker() };
}

// --------------------------------------------------------- declared names

/** Every name the checkout declares as something callable or constructible. */
const declaredNames = new Set();
function collectNames(sf) {
  const visit = (node) => {
    const name = node.name;
    if (name && (ts.isIdentifier(name) || ts.isPrivateIdentifier(name) || ts.isStringLiteral(name))) {
      if (
        ts.isFunctionDeclaration(node) ||
        ts.isMethodDeclaration(node) ||
        ts.isMethodSignature(node) ||
        ts.isClassDeclaration(node) ||
        ts.isClassExpression(node) ||
        ts.isFunctionExpression(node) ||
        ts.isVariableDeclaration(node) ||
        ts.isPropertyAssignment(node) ||
        ts.isPropertyDeclaration(node) ||
        ts.isShorthandPropertyAssignment(node) ||
        // A name an import or export gives a function (`export { formatTitle
        // as fmt }`, `import fmtDefault from`) is spelled at the call, not at
        // the declaration.
        ts.isImportSpecifier(node) ||
        ts.isImportClause(node) ||
        ts.isNamespaceImport(node) ||
        ts.isNamespaceExport(node) ||
        ts.isExportSpecifier(node) ||
        ts.isImportEqualsDeclaration(node)
      ) {
        declaredNames.add(name.text);
      }
      // `const { goBack: back } = useNav()` is called as `back()`. The
      // checker follows `back` to the property; without the local name here
      // the call was skipped as `not_in_repo_name`, and the caller stayed
      // covered, so DevMap's correct edge to `useNav.goBack` was judged wrong.
      if (ts.isBindingElement(node) && node.propertyName && ts.isIdentifier(name)) {
        declaredNames.add(name.text);
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
}

// ------------------------------------------------------------------ offsets

/** UTF-16 position -> UTF-8 byte offset into the file on disk. */
function byteMapper(abs, text) {
  const raw = readFileSync(abs);
  const bom = raw.length >= 3 && raw[0] === 0xef && raw[1] === 0xbb && raw[2] === 0xbf ? 3 : 0;
  // TypeScript drops a BOM from `text`; every other byte is the file's.
  if (raw.length - bom === text.length) return (pos) => pos + bom;
  const table = new Int32Array(text.length + 1);
  let bytes = 0;
  for (let i = 0; i < text.length; i++) {
    table[i] = bytes;
    const c = text.charCodeAt(i);
    if (c < 0x80) bytes += 1;
    else if (c < 0x800) bytes += 2;
    else if (c >= 0xd800 && c <= 0xdbff && i + 1 < text.length) {
      const d = text.charCodeAt(i + 1);
      if (d >= 0xdc00 && d <= 0xdfff) {
        table[i + 1] = bytes + 2; // inside a pair; never a token start
        bytes += 4;
        i++;
        continue;
      }
      bytes += 3;
    } else bytes += 3;
  }
  table[text.length] = bytes;
  if (bytes !== raw.length - bom) {
    fail(`${toRel(abs)}: the checker's text is not the file's bytes (${bytes} vs ${raw.length - bom}); positions would not line up`);
  }
  return (pos) => table[pos] + bom;
}

// ------------------------------------------------------------------ binding

const skipOuter = (e) => {
  for (;;) {
    if (ts.isParenthesizedExpression(e) || ts.isNonNullExpression(e) || ts.isAsExpression(e) ||
        ts.isSatisfiesExpression(e) || ts.isTypeAssertionExpression(e)) {
      e = e.expression;
    } else return e;
  }
};

const isFunctionLike = (e) => ts.isArrowFunction(e) || ts.isFunctionExpression(e);
/** The name a `const x = name` / `{ key: name }` binding renames, if that is all it does. */
function aliasedName(decl) {
  let init;
  if (ts.isVariableDeclaration(decl) && decl.initializer && ts.isVariableDeclarationList(decl.parent) &&
      decl.parent.flags & ts.NodeFlags.Const) {
    init = decl.initializer;
  } else if (ts.isPropertyAssignment(decl) && ts.isObjectLiteralExpression(decl.parent)) {
    init = decl.initializer;
  } else {
    return undefined;
  }
  init = skipOuter(init);
  if (ts.isIdentifier(init)) return init;
  if (ts.isPropertyAccessExpression(init)) return init.name;
  return undefined;
}
const isWrapper = (e) => ts.isCallExpression(e) || ts.isNewExpression(e) || ts.isTaggedTemplateExpression(e);
const hasDeclareModifier = (node) =>
  !!ts.getModifiers?.(node)?.some((m) => m.kind === ts.SyntaxKind.DeclareKeyword);
const isAbstract = (node) =>
  !!ts.getModifiers?.(node)?.some((m) => m.kind === ts.SyntaxKind.AbstractKeyword);

class Binder {
  constructor(project) {
    this.project = project;
    this.checker = project.checker;
    this.implCache = new Map();
    this.extended = null;
  }

  /** Classes some checkout class extends, by symbol: their methods can be overridden. */
  extendedClasses() {
    if (this.extended) return this.extended;
    this.extended = new Set();
    for (const sf of this.project.program.getSourceFiles()) {
      if (!inRoot(sf.fileName) || underNodeModules(sf.fileName) || sf.isDeclarationFile) continue;
      const visit = (node) => {
        if ((ts.isClassDeclaration(node) || ts.isClassExpression(node)) && node.heritageClauses) {
          for (const clause of node.heritageClauses) {
            if (clause.token !== ts.SyntaxKind.ExtendsKeyword) continue;
            for (const t of clause.types) {
              let s = this.checker.getSymbolAtLocation(t.expression);
              if (s && s.flags & ts.SymbolFlags.Alias) s = this.checker.getAliasedSymbol(s);
              if (s) this.extended.add(s);
            }
          }
        }
        ts.forEachChild(node, visit);
      };
      visit(sf);
    }
    return this.extended;
  }

  /**
   * A call that wraps a function: one of its arguments is a function written
   * there (`useCallback(() => ...)`, `lazy(() => import(...))`) or a function
   * or class named by the checkout (`memo(Card)`). What a call of its result
   * reaches is the wrapper's business. Any other call's result (`s.trim()`,
   * `vi.fn()`) is a plain value.
   */
  wrapsFunction(e) {
    if (!isWrapper(e)) return false;
    const args = ts.isTaggedTemplateExpression(e) ? [] : e.arguments ?? [];
    return args.some((a) => {
      a = skipOuter(a);
      if (isFunctionLike(a) || ts.isClassExpression(a)) return true;
      if (!ts.isIdentifier(a) && !ts.isPropertyAccessExpression(a)) return false;
      let s = this.checker.getSymbolAtLocation(ts.isIdentifier(a) ? a : a.name);
      if (s && s.flags & ts.SymbolFlags.Alias) s = this.checker.getAliasedSymbol(s);
      return !!s && !!(s.flags & (ts.SymbolFlags.Function | ts.SymbolFlags.Method | ts.SymbolFlags.Class)) &&
        (s.declarations ?? []).some((d) => !this.place(d).external);
    });
  }

  /** Where a declaration lives: in the checkout's source, or outside it. */
  place(decl) {
    const sf = decl.getSourceFile();
    const abs = path.resolve(sf.fileName);
    if (!inRoot(abs) || underNodeModules(abs) || sf.isDeclarationFile || hasDeclareModifier(decl)) {
      return { external: true };
    }
    return { external: false, sf, rel: toRel(abs), abs };
  }

  /**
   * One declaration as a target: `{decl, nameNode, like}` or a non-target
   * reason. `like` is `function`, `class`, `dispatch` or `variable` (a binding
   * whose value the checker cannot show is a function; the host labels it only
   * when DevMap holds a callable symbol for it).
   */
  targetOf(decl) {
    if (ts.isFunctionDeclaration(decl) && decl.name) return { decl, nameNode: decl.name, like: "function" };
    if (ts.isMethodDeclaration(decl) && decl.name) {
      if (isAbstract(decl)) return { decl, nameNode: decl.name, like: "dispatch" };
      return { decl, nameNode: decl.name, like: "function" };
    }
    if (ts.isMethodSignature(decl) && decl.name) return { decl, nameNode: decl.name, like: "dispatch" };
    if ((ts.isClassDeclaration(decl) || ts.isClassExpression(decl)) && decl.name) {
      return { decl, nameNode: decl.name, like: "class" };
    }
    if (ts.isConstructorDeclaration(decl) && decl.parent?.name) {
      return { decl: decl.parent, nameNode: decl.parent.name, like: "class" };
    }
    if (ts.isVariableDeclaration(decl) && ts.isIdentifier(decl.name) && decl.initializer) {
      const init = skipOuter(decl.initializer);
      if (isFunctionLike(init)) return { decl, nameNode: decl.name, like: "function" };
      if (ts.isClassExpression(init)) return { decl, nameNode: decl.name, like: "class" };
      // `const reload = useCallback(...)`, `const Badge = memo(...)`: what a
      // call of the result reaches is the wrapper's business. The binding is
      // labelled only when DevMap holds a callable symbol for it.
      if (this.wrapsFunction(init)) return { decl, nameNode: decl.name, like: "wrapped" };
      return { decl, nameNode: decl.name, like: "variable" };
    }
    if ((ts.isPropertyAssignment(decl) || ts.isPropertyDeclaration(decl)) && decl.name &&
        (ts.isIdentifier(decl.name) || ts.isStringLiteral(decl.name) || ts.isPrivateIdentifier(decl.name))) {
      const init = decl.initializer && skipOuter(decl.initializer);
      if (init && isFunctionLike(init)) return { decl, nameNode: decl.name, like: "function" };
      if (init && ts.isClassExpression(init)) return { decl, nameNode: decl.name, like: "class" };
      if (init && this.wrapsFunction(init)) return { decl, nameNode: decl.name, like: "wrapped" };
      return { reason: "non_function_target" };
    }
    // `export default memo(Card)`: an unnamed wrapper result.
    if (ts.isExportAssignment(decl)) {
      return this.wrapsFunction(skipOuter(decl.expression)) ? { reason: "wrapped_value" } : { reason: "non_function_target" };
    }
    if (ts.isFunctionExpression(decl) && decl.name) return { decl, nameNode: decl.name, like: "function" };
    return { reason: "non_function_target" };
  }

  /**
   * Resolve the symbol a name refers to, to targets. Returns
   * `{outcome, targets?, reason?, dispatch?}`.
   */
  resolveSymbol(sym, depth = 0) {
    if (!sym) return { outcome: "unknown", reason: "no_symbol" };
    if (sym.flags & ts.SymbolFlags.Alias) {
      const aliased = this.checker.getAliasedSymbol(sym);
      if (!aliased || aliased === sym || aliased.escapedName === "unknown" && !aliased.declarations?.length) {
        return this.unresolvedImport(sym);
      }
      sym = aliased;
    }
    const decls = sym.declarations ?? [];
    if (decls.length === 0) return { outcome: "unknown", reason: "no_declaration" };
    // An overloaded function or method: the implementation is the target.
    const bodied = decls.filter((d) => (ts.isFunctionDeclaration(d) || ts.isMethodDeclaration(d) || ts.isConstructorDeclaration(d)) && d.body);
    const overloads = decls.filter((d) => (ts.isFunctionDeclaration(d) || ts.isMethodDeclaration(d)) && !d.body && !isAbstract(d));
    let chosen = decls;
    if (bodied.length > 0 && overloads.length > 0) chosen = decls.filter((d) => !overloads.includes(d));
    // A class merged with an interface, or a function merged with a namespace:
    // the value declaration is the one a call reaches.
    if (chosen.length > 1 && sym.valueDeclaration && !(sym.flags & ts.SymbolFlags.Transient)) {
      chosen = [sym.valueDeclaration];
    }
    if (chosen.length === 1 && ts.isShorthandPropertyAssignment(chosen[0]) && depth < 4) {
      return this.resolveSymbol(this.checker.getShorthandAssignmentValueSymbol(chosen[0]), depth + 1);
    }
    const targets = [];
    let external = 0;
    let nonFunction = 0;
    let wrapped = 0;
    let unanswered = 0;
    for (const d of chosen) {
      const where = this.place(d);
      if (where.external) {
        external++;
        continue;
      }
      // `const f = g`, `{ clear: spreadClear }`: a binding that only renames a
      // function is that function. Followed through a `const` or an object
      // literal's property, never a `let` or `var` that may be reassigned.
      // `const { f } = await import('./m')`, `const { f } = obj`: a `const`
      // destructuring binding is the property it copies.
      const alias = aliasedName(d);
      const copied = alias ? undefined : this.destructuredProperty(d);
      // No such property on the value's type: the value is outside the
      // checkout when its root is (`const { rerender } = render(...)` with
      // the testing library not installed), and unknown otherwise.
      if (copied && !copied.prop && this.rootIsExternal(copied.init)) {
        external++;
        continue;
      }
      if ((alias || copied) && depth < 4) {
        const followed = this.resolveSymbol(alias ? this.checker.getSymbolAtLocation(alias) : copied.prop, depth + 1);
        if (followed.outcome === "bound") {
          targets.push(...followed.targets);
          continue;
        }
        if (followed.outcome === "external") {
          external++;
          continue;
        }
        if (followed.outcome === "unknown") {
          unanswered++;
          continue;
        }
      }
      const t = this.targetOf(d);
      if (t.reason === "wrapped_value") {
        wrapped++;
        continue;
      }
      if (t.reason) {
        nonFunction++;
        continue;
      }
      targets.push({ ...t, ...this.place(t.decl) });
    }
    if (unanswered > 0) return { outcome: "unknown", reason: "alias_unanswered" };
    if (wrapped > 0 && targets.length === 0) return { outcome: "unknown", reason: "wrapped_value" };
    if (targets.length === 0) {
      if (external > 0 && nonFunction === 0) return { outcome: "external" };
      if (nonFunction > 0 && external === 0) return { outcome: "skip", reason: "non_function_target" };
      return { outcome: "unknown", reason: "mixed_targets" };
    }
    if (external > 0 || wrapped > 0) return { outcome: "unknown", reason: "mixed_targets" };
    const seen = new Set();
    const unique = targets.filter((t) => !seen.has(t.decl) && seen.add(t.decl));
    return { outcome: "bound", targets: unique };
  }

  /**
   * The property a `const` object-destructuring binding copies, or
   * `undefined` when `decl` is not one. A binding with a default value, a
   * rest element, a computed key, or a pattern in a parameter, `let` or `var`
   * is not followed: its value is not only the property's. Nor is one whose
   * value comes from a parameter (`const { h } = deps`): that value is the
   * caller's, whatever the parameter's type declares. Returns `{prop, init}`:
   * the property symbol (`null` when the checker shows none) and the
   * destructured declaration's initializer.
   */
  destructuredProperty(decl) {
    if (!ts.isBindingElement(decl) || decl.initializer || decl.dotDotDotToken) return undefined;
    if (!ts.isObjectBindingPattern(decl.parent)) return undefined;
    let root = decl.parent.parent;
    while (root && ts.isBindingElement(root)) root = root.parent?.parent;
    if (!root || !ts.isVariableDeclaration(root) || !root.initializer || !ts.isVariableDeclarationList(root.parent) ||
        !(root.parent.flags & ts.NodeFlags.Const) || this.fromParameter(root.initializer)) {
      return undefined;
    }
    const key = decl.propertyName ?? decl.name;
    if (!ts.isIdentifier(key) && !ts.isStringLiteral(key)) return undefined;
    const prop = this.checker.getPropertyOfType(this.checker.getTypeAtLocation(decl.parent), key.text);
    return { prop: prop ?? null, init: root.initializer };
  }

  /**
   * Whether an expression reads a parameter: its leftmost name is one, or a
   * binding initialised or destructured from one. A call's result is not.
   */
  fromParameter(expr, depth = 0) {
    if (depth > 6 || !expr) return false;
    expr = skipOuter(expr);
    if (ts.isAwaitExpression(expr) || ts.isPropertyAccessExpression(expr) || ts.isElementAccessExpression(expr)) {
      return this.fromParameter(expr.expression, depth + 1);
    }
    if (!ts.isIdentifier(expr)) return false;
    const d = this.checker.getSymbolAtLocation(expr)?.valueDeclaration;
    if (!d) return false;
    if (ts.isParameter(d)) return true;
    let v = d;
    while (v && ts.isBindingElement(v)) v = v.parent?.parent;
    if (v && ts.isParameter(v)) return true;
    if (v && ts.isVariableDeclaration(v) && v.initializer) return this.fromParameter(v.initializer, depth + 1);
    return false;
  }

  /** An import that did not resolve: external when no checkout package is its module. */
  unresolvedImport(sym) {
    const decl = sym.declarations?.[0];
    let node = decl;
    while (node && !ts.isImportDeclaration(node) && !ts.isImportEqualsDeclaration(node) && !ts.isExportDeclaration(node)) {
      node = node.parent;
    }
    let spec;
    if (node && ts.isImportDeclaration(node) && ts.isStringLiteral(node.moduleSpecifier)) spec = node.moduleSpecifier.text;
    if (node && ts.isExportDeclaration(node) && node.moduleSpecifier && ts.isStringLiteral(node.moduleSpecifier)) spec = node.moduleSpecifier.text;
    if (node && ts.isImportEqualsDeclaration(node) && ts.isExternalModuleReference(node.moduleReference) &&
        ts.isStringLiteral(node.moduleReference.expression)) spec = node.moduleReference.expression.text;
    if (spec === undefined) return { outcome: "unknown", reason: "unresolved_import" };
    if (!this.isExternalSpecifier(spec)) return { outcome: "unknown", reason: "unresolved_import" };
    return { outcome: "external" };
  }

  isExternalSpecifier(spec) {
    if (spec.startsWith(".") || spec.startsWith("/")) return false;
    // A specifier a `paths` alias maps is the checkout's, resolved or not.
    const paths = this.project.program.getCompilerOptions().paths ?? {};
    for (const pattern of Object.keys(paths)) {
      const star = pattern.indexOf("*");
      if (star < 0 ? spec === pattern : spec.startsWith(pattern.slice(0, star)) && spec.endsWith(pattern.slice(star + 1))) {
        return false;
      }
    }
    const pkg = spec.startsWith("@") ? spec.split("/").slice(0, 2).join("/") : spec.split("/")[0];
    if (localPackageNames.has(pkg)) return false;
    return true;
  }

  /**
   * Whether an expression's value comes from outside the checkout: its
   * leftmost name is an external import, a global the checkout does not
   * declare, or a binding initialised from one of those.
   */
  rootIsExternal(expr, depth = 0) {
    if (depth > 6 || !expr) return false;
    expr = skipOuter(expr);
    if (ts.isPropertyAccessExpression(expr) || ts.isElementAccessExpression(expr)) return this.rootIsExternal(expr.expression, depth + 1);
    // `await import('pkg')`: external when the specifier names no checkout module.
    if (ts.isCallExpression(expr) && expr.expression.kind === ts.SyntaxKind.ImportKeyword) {
      const spec = expr.arguments[0];
      return !!spec && ts.isStringLiteralLike(spec) && this.isExternalSpecifier(spec.text);
    }
    if (ts.isCallExpression(expr) || ts.isNewExpression(expr)) return this.rootIsExternal(expr.expression, depth + 1);
    if (ts.isAwaitExpression(expr)) return this.rootIsExternal(expr.expression, depth + 1);
    if (ts.isTaggedTemplateExpression(expr)) return this.rootIsExternal(expr.tag, depth + 1);
    if (expr.kind === ts.SyntaxKind.ThisKeyword || expr.kind === ts.SyntaxKind.SuperKeyword) {
      let c = expr.parent;
      while (c && !ts.isClassLike(c)) c = c.parent;
      if (!c?.heritageClauses) return false;
      for (const clause of c.heritageClauses) {
        if (clause.token === ts.SyntaxKind.ExtendsKeyword && clause.types.some((t) => this.rootIsExternal(t.expression, depth + 1))) {
          return true;
        }
      }
      return false;
    }
    if (!ts.isIdentifier(expr)) return false;
    const sym = this.checker.getSymbolAtLocation(expr);
    // A name no scope of the program declares is a global of an environment
    // the checkout does not ship (`process`, `vi`, `chrome` without their
    // type packages): nothing in the checkout.
    if (!sym) return true;
    const r = this.resolveSymbol(sym);
    if (r.outcome === "external") return true;
    if (sym.flags & ts.SymbolFlags.Alias) return false;
    const d = sym.valueDeclaration;
    // `res: Response` with `Response` imported from a package the checkout
    // does not hold: the value is that package's.
    if (d && (ts.isParameter(d) || ts.isVariableDeclaration(d) || ts.isPropertyDeclaration(d)) && d.type &&
        this.typeIsExternal(d.type)) return true;
    if (d && ts.isVariableDeclaration(d) && d.initializer) return this.rootIsExternal(d.initializer, depth + 1);
    if (d && ts.isBindingElement(d)) {
      let v = d.parent;
      while (v && !ts.isVariableDeclaration(v)) v = v.parent;
      if (v?.initializer) return this.rootIsExternal(v.initializer, depth + 1);
    }
    return false;
  }

  /** A written type whose name comes from an import of an external package. */
  typeIsExternal(type) {
    if (!ts.isTypeReferenceNode(type)) return false;
    let name = type.typeName;
    while (ts.isQualifiedName(name)) name = name.left;
    const s = this.checker.getSymbolAtLocation(name);
    if (!s || !(s.flags & ts.SymbolFlags.Alias)) return false;
    const aliased = this.checker.getAliasedSymbol(s);
    if (aliased && aliased !== s && aliased.declarations?.length) {
      return aliased.declarations.every((d) => this.place(d).external);
    }
    return this.unresolvedImport(s).outcome === "external";
  }

  /** In-checkout implementations of a dispatched or overridable method. */
  implementations(target) {
    const key = target.decl;
    if (this.implCache.has(key)) return this.implCache.get(key);
    let overridable = target.like === "dispatch";
    if (!overridable && ts.isMethodDeclaration(target.decl) && ts.isClassLike(target.decl.parent)) {
      const cls = target.decl.parent;
      const static_ = ts.getModifiers?.(target.decl)?.some((m) => m.kind === ts.SyntaxKind.StaticKeyword);
      let clsSym = cls.name ? this.checker.getSymbolAtLocation(cls.name) : undefined;
      if (!clsSym && ts.isClassExpression(cls) && ts.isVariableDeclaration(cls.parent)) clsSym = this.checker.getSymbolAtLocation(cls.parent.name);
      overridable = !static_ && !!clsSym && this.extendedClasses().has(clsSym);
    }
    const out = [];
    if (overridable) {
      const sf = target.decl.getSourceFile();
      const found = this.project.service.getImplementationAtPosition(sf.fileName, target.nameNode.getStart(sf)) ?? [];
      for (const loc of found) {
        const abs = path.resolve(loc.fileName);
        if (!inRoot(abs) || underNodeModules(abs)) continue;
        const implSf = this.project.program.getSourceFile(loc.fileName);
        if (!implSf || implSf.isDeclarationFile) continue;
        const node = findNode(implSf, loc.textSpan.start);
        let decl = node;
        while (decl && !ts.isMethodDeclaration(decl) && !ts.isPropertyAssignment(decl) && !ts.isPropertyDeclaration(decl) &&
               !ts.isFunctionDeclaration(decl) && !ts.isMethodSignature(decl) && !ts.isClassLike(decl) && !ts.isSourceFile(decl)) {
          decl = decl.parent;
        }
        if (!decl || ts.isSourceFile(decl) || ts.isClassLike(decl) || decl === target.decl) continue;
        const t = this.targetOf(decl);
        if (t.reason || t.like === "variable") continue;
        out.push({ ...t, ...this.place(t.decl) });
      }
    }
    this.implCache.set(key, out);
    return out;
  }
}

function findNode(sf, pos) {
  let found = sf;
  const visit = (node) => {
    if (node.getStart(sf) <= pos && pos < node.getEnd()) {
      found = node;
      ts.forEachChild(node, visit);
    }
  };
  ts.forEachChild(sf, visit);
  return found;
}

// --------------------------------------------------------------------- sites

/** Is `node` the name a declaration declares (never a use of it)? */
function isDeclarationName(node) {
  const p = node.parent;
  if (!p) return false;
  // `const { handleX: local } = useY()`: the key names the property the
  // pattern copies, as `{ handleX }` does. The use is wherever `local` is
  // read, and the destructuring rule follows it there.
  if (ts.isBindingElement(p) && p.propertyName === node) return true;
  return "name" in p && p.name === node && (ts.isDeclaration(p) || ts.isBindingElement(p) || ts.isPropertyAssignment(p));
}

function isTypePosition(node) {
  for (let n = node; n; n = n.parent) {
    if (ts.isTypeNode(n) && !ts.isExpressionWithTypeArguments(n)) return true;
    if (ts.isHeritageClause(n)) return n.token === ts.SyntaxKind.ImplementsKeyword || ts.isInterfaceDeclaration(n.parent);
    if (ts.isExpression(n) && !ts.isIdentifier(n) && !ts.isPropertyAccessExpression(n) && !ts.isQualifiedName(n)) return false;
    if (ts.isStatement(n) || ts.isSourceFile(n)) return false;
  }
  return false;
}

/** The callee name node of a call-like expression, or undefined. */
function calleeName(expr) {
  const e = skipOuter(expr);
  if (ts.isIdentifier(e)) return e;
  if (ts.isPropertyAccessExpression(e)) return e.name;
  if (ts.isElementAccessExpression(e) && ts.isStringLiteralLike(e.argumentExpression)) return e.argumentExpression;
  return undefined;
}

function labelFile(sf, binder, budget) {
  const checker = binder.checker;
  const abs = path.resolve(sf.fileName);
  const at = byteMapper(abs, sf.text);
  const sites = [];
  const unsupported = [];

  // The caller of a site is the function whose body holds it, as DevMap's
  // extractor attributes a call: `const Badge = memo(function inner() {...})`
  // calls `memo` from the enclosing scope and everything in `inner` from
  // `Badge`. The host names the position (`null`: module level, the file).
  const scopeOf = (node) => {
    for (let n = node.parent; n; n = n.parent) {
      if (ts.isFunctionLike(n) && n.body) return at(n.body.getStart(sf));
    }
    return null;
  };
  const callees = new Set();

  const construct = (calleeExpr, kind) => {
    if (kind === "new" || kind === "super") return "constructor";
    if (kind === "jsx") return "jsx";
    if (kind === "decorator") return "decorator";
    const e = skipOuter(calleeExpr);
    if (ts.isIdentifier(e)) return "bare";
    if (ts.isPropertyAccessExpression(e) || ts.isElementAccessExpression(e)) {
      const recv = skipOuter(e.expression);
      if (recv.kind === ts.SyntaxKind.ThisKeyword || recv.kind === ts.SyntaxKind.SuperKeyword) return "self_method";
      if (ts.isIdentifier(recv)) {
        let s = checker.getSymbolAtLocation(recv);
        const viaAlias = s && s.flags & ts.SymbolFlags.Alias;
        if (viaAlias) s = checker.getAliasedSymbol(s);
        if (s && s.flags & (ts.SymbolFlags.ValueModule | ts.SymbolFlags.NamespaceModule)) return "module_qualified";
        if (viaAlias && s && s.declarations?.some((d) => ts.isSourceFile(d))) return "module_qualified";
        if (s && s.flags & ts.SymbolFlags.Class) return "static";
      }
      return "typed_receiver";
    }
    return "bare";
  };

  // `spanNode` is the whole call (`a.b.m(x)`, `new X()`, the JSX element, the
  // decorator): its byte range is the site, as DevMap stores a call's span. A
  // value or use site has none; its site is the name.
  const record = (nameNode, kind, calleeExpr, symbolOverride, spanNode) => {
    const name = nameNode.text;
    const site = { at: at(nameNode.getStart(sf)), scope: scopeOf(nameNode), name, kind: kind === "use" ? "use" : kind === "value" ? "value" : "call" };
    if (spanNode) site.span = [at(spanNode.getStart(sf)), at(spanNode.getEnd())];
    site.construct = kind === "use" ? "use" : kind === "value" ? "value" : construct(calleeExpr, kind);
    if (budget.sites >= maxSites) {
      site.outcome = "unknown";
      site.reason = "over_cap";
      sites.push(site);
      return;
    }
    budget.sites++;
    if (!declaredNames.has(name)) {
      site.outcome = "skip";
      site.reason = "not_in_repo_name";
      sites.push(site);
      return;
    }
    const sym = symbolOverride ?? checker.getSymbolAtLocation(nameNode);
    let r = binder.resolveSymbol(sym);
    if (r.outcome === "unknown" && (r.reason === "no_symbol" || r.reason === "no_declaration")) {
      const holder = nameNode.parent;
      const receiver = (ts.isPropertyAccessExpression(holder) || ts.isElementAccessExpression(holder)) && holder.expression !== nameNode
        ? holder.expression
        : ts.isIdentifier(nameNode) ? nameNode : undefined;
      if (receiver && binder.rootIsExternal(receiver)) r = { outcome: "external" };
    }
    site.outcome = r.outcome;
    if (r.reason) site.reason = r.reason;
    if (r.outcome === "bound") {
      const targets = r.targets;
      site.targets = targets.map((t) => ({ file: t.rel, at: byteAt(t), name: t.nameNode.text, like: t.like }));
      const impls = [];
      for (const t of targets) {
        if (t.like === "class" && kind === "new" || t.like === "class" && kind === "super" || t.like === "class" && kind === "jsx") {
          const ctor = t.decl.members?.find((m) => ts.isConstructorDeclaration(m) && m.body);
          if (ctor) impls.push({ file: t.rel, at: byteAtNode(ctor.getChildren(t.sf).find((c) => c.kind === ts.SyntaxKind.ConstructorKeyword) ?? ctor, t.abs, t.sf), name: "constructor", like: "function" });
        }
        for (const i of binder.implementations(t)) impls.push({ file: i.rel, at: byteAt(i), name: i.nameNode.text, like: i.like });
      }
      site.impls = impls;
    }
    sites.push(site);
  };

  const mappers = new Map();
  function byteAtNode(node, absPath, file) {
    let m = mappers.get(absPath);
    if (!m) {
      m = byteMapper(absPath, file.text);
      mappers.set(absPath, m);
    }
    return m(node.getStart(file));
  }
  const byteAt = (t) => byteAtNode(t.nameNode, t.abs, t.sf);

  const visit = (node) => {
    if (ts.isCallExpression(node)) {
      const callee = skipOuter(node.expression);
      if (callee.kind === ts.SyntaxKind.SuperKeyword) {
        // `super(...)` runs the base class named in `extends`.
        let cls = node.parent;
        while (cls && !ts.isClassLike(cls)) cls = cls.parent;
        const base = cls?.heritageClauses?.find((h) => h.token === ts.SyntaxKind.ExtendsKeyword)?.types[0]?.expression;
        recordSuper(callee, base ? checker.getSymbolAtLocation(base) : undefined, node);
      } else if (callee.kind === ts.SyntaxKind.ImportKeyword) {
        // dynamic import(): a module load, not a call of checkout code
      } else {
        const n = calleeName(node.expression);
        if (n) {
          callees.add(n);
          record(n, "call", node.expression, undefined, node);
        } else if (!isFunctionLike(callee)) {
          // `f()()`, `handlers[k]()`: no name to bind, so the caller is not fully read.
          unsupported.push({ at: at(node.getStart(sf)), scope: scopeOf(node) });
        }
      }
    } else if (ts.isNewExpression(node)) {
      const n = calleeName(node.expression);
      if (n) {
        callees.add(n);
        record(n, "new", node.expression, undefined, node);
      } else unsupported.push({ at: at(node.getStart(sf)), scope: scopeOf(node) });
    } else if (ts.isTaggedTemplateExpression(node)) {
      const n = calleeName(node.tag);
      if (n) {
        callees.add(n);
        record(n, "call", node.tag, undefined, node);
      } else unsupported.push({ at: at(node.getStart(sf)), scope: scopeOf(node) });
    } else if (ts.isDecorator(node) && !ts.isCallExpression(skipOuter(node.expression))) {
      const n = calleeName(node.expression);
      if (n) {
        callees.add(n);
        record(n, "decorator", node.expression, undefined, node);
      }
    } else if (ts.isJsxOpeningElement(node) || ts.isJsxSelfClosingElement(node)) {
      const tag = node.tagName;
      const n = ts.isIdentifier(tag) ? tag : ts.isPropertyAccessExpression(tag) ? tag.name : undefined;
      if (n && !(ts.isIdentifier(tag) && /^[a-z]/.test(tag.text) && !tag.text.includes("."))) {
        callees.add(n);
        record(n, "jsx", tag, undefined, node);
      }
      if (ts.isPropertyAccessExpression(tag)) callees.add(tag.name);
    } else if (ts.isJsxClosingElement(node)) {
      // the opening tag is the use
      return;
    } else if (ts.isShorthandPropertyAssignment(node)) {
      if (declaredNames.has(node.name.text)) {
        const s = checker.getShorthandAssignmentValueSymbol(node);
        if (isValueTarget(binder.resolveSymbol(s))) record(node.name, "value", node.name, s);
      }
      if (node.objectAssignmentInitializer) visit(node.objectAssignmentInitializer);
      return;
    } else if (ts.isExportSpecifier(node)) {
      const local = node.propertyName ?? node.name;
      if (!node.parent.parent.moduleSpecifier && ts.isIdentifier(local) && declaredNames.has(local.text)) {
        const s = checker.getExportSpecifierLocalTargetSymbol(node);
        const r = binder.resolveSymbol(s);
        if (r.outcome === "bound") record(local, "use", local, s);
      }
      return;
    } else if (ts.isExportAssignment(node)) {
      const e = skipOuter(node.expression);
      if (ts.isIdentifier(e) && declaredNames.has(e.text)) {
        const s = checker.getSymbolAtLocation(e);
        const r = binder.resolveSymbol(s);
        if (r.outcome === "bound") record(e, "use", e);
        return;
      }
    } else if (ts.isTypeQueryNode(node)) {
      // `ReturnType<typeof f>`: a compile-time reference to `f`, which the
      // caller cannot keep without. Recorded as a use; it is no recall row.
      let n = node.exprName;
      while (ts.isQualifiedName(n)) n = n.right;
      if (ts.isIdentifier(n) && declaredNames.has(n.text)) {
        const s = checker.getSymbolAtLocation(n);
        if (isValueTarget(binder.resolveSymbol(s))) record(n, "use", n, s);
      }
      return;
    } else if (ts.isImportDeclaration(node) || ts.isImportEqualsDeclaration(node) || ts.isExportDeclaration(node) && node.moduleSpecifier) {
      return;
    } else if (ts.isIdentifier(node) || ts.isPrivateIdentifier(node)) {
      valueUse(node);
    }
    ts.forEachChild(node, visit);
  };

  function recordSuper(callee, s, call) {
    const span = [at(call.getStart(sf)), at(call.getEnd())];
    if (budget.sites >= maxSites) {
      sites.push({ at: at(callee.getStart(sf)), span, scope: scopeOf(callee), name: "super", kind: "call", construct: "constructor", outcome: "unknown", reason: "over_cap" });
      return;
    }
    budget.sites++;
    const r = binder.resolveSymbol(s);
    const site = { at: at(callee.getStart(sf)), span, scope: scopeOf(callee), name: "super", kind: "call", construct: "constructor", outcome: r.outcome };
    if (r.reason) site.reason = r.reason;
    if (r.outcome === "unknown" && binder.rootIsExternal(callee)) {
      site.outcome = "external";
      delete site.reason;
    }
    if (site.outcome === "bound") {
      site.targets = r.targets.map((t) => ({ file: t.rel, at: byteAt(t), name: t.nameNode.text, like: t.like }));
      site.impls = [];
      for (const t of r.targets) {
        const ctor = t.like === "class" ? t.decl.members?.find((m) => ts.isConstructorDeclaration(m) && m.body) : undefined;
        if (ctor) {
          const kw = ctor.getChildren(t.sf).find((c) => c.kind === ts.SyntaxKind.ConstructorKeyword) ?? ctor;
          site.impls.push({ file: t.rel, at: byteAtNode(kw, t.abs, t.sf), name: "constructor", like: "function" });
        }
      }
    }
    sites.push(site);
  }

  /** A function or method named as a value: passed, stored, returned. */
  function valueUse(node) {
    if (callees.has(node) || !declaredNames.has(node.text) || isDeclarationName(node)) return;
    const p = node.parent;
    if (!p) return;
    // A receiver (`handler.bind(this)`) is a value use when it names a
    // function; a namespace, class or object receiver resolves to no function
    // below and is not a site.
    if (ts.isQualifiedName(p) || ts.isJsxAttribute(p) || ts.isJsxClosingElement(p)) return;
    if ((ts.isPropertyAssignment(p) || ts.isPropertyDeclaration(p) || ts.isMethodDeclaration(p) || ts.isPropertySignature(p) ||
         ts.isEnumMember(p) || ts.isGetAccessor(p) || ts.isSetAccessor(p)) && p.name === node) return;
    if (ts.isLabeledStatement(p) || ts.isBreakOrContinueStatement(p)) return;
    if (ts.isTypeQueryNode(p) || isTypePosition(node)) return;
    if (ts.isMetaProperty(p)) return;
    // An assignment target is a write, not a use. The receiver of one
    // (`Card.displayName = ...`) is read.
    const access = ts.isPropertyAccessExpression(p) && p.name === node ? p : node;
    const ap = access.parent;
    if (ap && ts.isBinaryExpression(ap) && ap.left === access && ap.operatorToken.kind === ts.SyntaxKind.EqualsToken) return;
    if (ap && ts.isDeleteExpression(ap)) return;
    const sym = checker.getSymbolAtLocation(node);
    if (!sym) {
      // An unresolved property read is not a site: only something that
      // resolves to a function makes a value use.
      return;
    }
    const r = binder.resolveSymbol(sym);
    if (!isValueTarget(r)) return;
    // A receiver (`Card.displayName = ...`, `handler.bind(this)`) is read. A
    // wrapped binding (`Card = memo(...)`) is labelled only when DevMap holds
    // a callable for it, so `mutation.mutate()` on a hook's result is not.
    record(node, "value", node, sym);
  }

  // A value site is one the checker binds to a function in the checkout. A
  // class or a plain object named as a value is not one; a binding to a
  // call's result (`useMemo(...)`) may be, and the host labels it only when
  // DevMap holds a callable for it.
  function isValueTarget(r) {
    return r.outcome === "bound" && r.targets.every((t) => t.like === "function" || t.like === "dispatch" || t.like === "wrapped");
  }

  visit(sf);
  return { sites, unsupported_callees: unsupported };
}

// ----------------------------------------------------------------------- run

const groups = new Map();
for (const [rel, configPath] of owner) {
  if (!groups.has(configPath)) groups.set(configPath, []);
  groups.get(configPath).push(rel);
}

const projects = [];
const services = new Map();
for (const [configPath, rels] of [...groups.entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1))) {
  let fileNames;
  let options;
  if (configPath === FALLBACK) {
    fileNames = rels.map((r) => path.join(root, r));
    options = { ...FALLBACK_OPTIONS };
  } else {
    const parsed = parsedByPath.get(configPath);
    fileNames = parsed.fileNames;
    options = { ...parsed.options, ...FORCED };
  }
  const project = makeService(fileNames, options);
  services.set(configPath, project);
  projects.push({
    config: configPath === FALLBACK ? FALLBACK : toRel(configPath),
    files: rels.length,
  });
}

// Names come from every requested file, whichever program owns it.
for (const [configPath, rels] of groups) {
  const project = services.get(configPath);
  for (const rel of rels) {
    const sf = project.program.getSourceFile(path.join(root, rel));
    if (sf) collectNames(sf);
  }
}

emit({ kind: "start", typescript: ts.version, projects, local_packages: localPackageNames.size, declared_names: declaredNames.size });

const budget = { sites: 0 };
let cut = null;
let unresolvedRelative = 0;
const unresolvedSample = [];
for (const [configPath, rels] of [...groups.entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1))) {
  const project = services.get(configPath);
  const binder = new Binder(project);
  for (const rel of rels.sort()) {
    if (!cut && Date.now() > deadline) cut = "deadline";
    if (cut) {
      emit({ kind: "file", file: rel, cut });
      continue;
    }
    const sf = project.program.getSourceFile(path.join(root, rel));
    if (!sf) {
      emit({ kind: "file", file: rel, unread: "the program did not load this file" });
      continue;
    }
    const syntax = project.program.getSyntacticDiagnostics(sf).length;
    // An in-checkout import (relative, a `paths` alias, a checkout package)
    // that does not resolve leaves every name it brings unanswered. They are
    // unknown, never labels; the count says how much of the checkout that is.
    const options = project.program.getCompilerOptions();
    for (const imp of sf.imports ?? []) {
      const spec = imp.text;
      const ext = path.extname(spec.split("?")[0]);
      // `./styles.css`, `./logo.svg`: an asset the bundler loads, no code.
      if (ext && !CODE_EXTENSIONS.has(ext) && spec.startsWith(".") &&
          existsSync(path.resolve(path.dirname(sf.fileName), spec.split("?")[0]))) continue;
      if (binder.isExternalSpecifier(spec)) continue;
      const resolved = resolveSpec(spec, sf.fileName, options, undefined, ts.getModeForUsageLocation(sf, imp, options));
      if (!resolved.resolvedModule) {
        unresolvedRelative++;
        if (unresolvedSample.length < 20) unresolvedSample.push(`${rel}: ${spec}`);
      }
    }
    if (syntax > 0) {
      emit({ kind: "file", file: rel, syntax_errors: syntax, project: configPath === FALLBACK ? FALLBACK : toRel(configPath) });
      continue;
    }
    const { sites, unsupported_callees } = labelFile(sf, binder, budget);
    emit({ kind: "file", file: rel, syntax_errors: 0, unsupported_callees, sites });
  }
}

emit({ kind: "done", sites: budget.sites, cut, unresolved_relative_imports: unresolvedRelative, unresolved_relative_sample: unresolvedSample });

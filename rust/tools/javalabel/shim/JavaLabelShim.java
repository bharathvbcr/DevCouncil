import com.sun.source.tree.*;
import com.sun.source.util.*;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.*;
import javax.lang.model.element.*;
import javax.lang.model.type.*;
import javax.lang.model.util.*;
import javax.tools.*;

/**
 * Self-contained JDK javac semantic oracle shim for DevMap javalabel.
 * Uses only standard jdk.compiler APIs (zero external JARs).
 *
 * Emits NDJSON records:
 *   {"kind":"start","javac":"...","files":N}
 *   {"kind":"file","file":"...","sites":[...]}
 *   {"kind":"done"}
 */
public class JavaLabelShim {
    static final class DeclLoc {
        final String file;
        final int at;
        final String name;
        final String like;

        DeclLoc(String file, int at, String name, String like) {
            this.file = file;
            this.at = at;
            this.name = name;
            this.like = like;
        }
    }

    static final class SourceMap {
        final String rel;
        final String text;
        final int[] charToByte;

        SourceMap(String rel, String text) {
            this.rel = rel;
            this.text = text;
            this.charToByte = buildCharToByte(text);
        }

        int toByte(long charPos) {
            if (charPos <= 0) return 0;
            int idx = (int) Math.min(charPos, text.length());
            return charToByte[idx];
        }
    }

    static int[] buildCharToByte(String s) {
        int n = s.length();
        int[] map = new int[n + 1];
        int bytes = 0;
        for (int i = 0; i < n; i++) {
            map[i] = bytes;
            char c = s.charAt(i);
            if (c < 0x80) {
                bytes += 1;
            } else if (c < 0x800) {
                bytes += 2;
            } else if (Character.isHighSurrogate(c) && i + 1 < n && Character.isLowSurrogate(s.charAt(i + 1))) {
                map[i + 1] = bytes;
                bytes += 4;
                i++;
            } else {
                bytes += 3;
            }
        }
        map[n] = bytes;
        return map;
    }

    static String jsonEscape(String s) {
        if (s == null) return "null";
        StringBuilder sb = new StringBuilder(s.length() + 2);
        sb.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"': sb.append("\\\""); break;
                case '\\': sb.append("\\\\"); break;
                case '\b': sb.append("\\b"); break;
                case '\f': sb.append("\\f"); break;
                case '\n': sb.append("\\n"); break;
                case '\r': sb.append("\\r"); break;
                case '\t': sb.append("\\t"); break;
                default:
                    if (c < 0x20) {
                        sb.append(String.format("\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
            }
        }
        sb.append('"');
        return sb.toString();
    }

    static String targetJson(DeclLoc d) {
        return "{\"file\":" + jsonEscape(d.file)
                + ",\"at\":" + d.at
                + ",\"name\":" + jsonEscape(d.name)
                + ",\"like\":" + jsonEscape(d.like) + "}";
    }

    static int findNameByteOffset(SourceMap sm, long startChar, long endChar, String name) {
        int s = (int) Math.max(0, Math.min(startChar, sm.text.length()));
        int e = (int) Math.max(s, Math.min(endChar, sm.text.length()));
        int idx = sm.text.indexOf(name, s);
        if (idx >= s && idx < e) {
            return sm.toByte(idx);
        }
        return sm.toByte(s);
    }

    public static void main(String[] args) throws Exception {
        if (args.length < 2) {
            System.err.println("usage: JavaLabelShim <root> <files_list> [classpath]");
            System.exit(2);
        }
        Path root = Paths.get(args[0]).toRealPath();
        Path filesList = Paths.get(args[1]);
        String classpath = args.length >= 3 ? args[2] : null;

        List<String> relFiles = new ArrayList<>();
        for (String line : Files.readAllLines(filesList, StandardCharsets.UTF_8)) {
            String trimmed = line.trim();
            if (!trimmed.isEmpty()) {
                relFiles.add(trimmed);
            }
        }

        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        if (compiler == null) {
            System.err.println("no system JavaCompiler available (need a JDK, not a JRE)");
            System.exit(1);
        }

        Map<Path, SourceMap> sourceByPath = new HashMap<>();
        List<File> compileFiles = new ArrayList<>();
        Set<String> skippedSpecial = new HashSet<>();

        for (String rel : relFiles) {
            Path p = root.resolve(rel).toRealPath();
            String text = Files.readString(p, StandardCharsets.UTF_8);
            sourceByPath.put(p, new SourceMap(rel, text));
            String fileName = p.getFileName().toString();
            if (fileName.equals("module-info.java") || fileName.equals("package-info.java")) {
                skippedSpecial.add(rel);
            } else {
                compileFiles.add(p.toFile());
            }
        }

        PrintStream out = System.out;
        out.println("{\"kind\":\"start\",\"javac\":" + jsonEscape(Runtime.version().toString())
                + ",\"files\":" + relFiles.size() + "}");

        for (String rel : skippedSpecial) {
            out.println("{\"kind\":\"file\",\"file\":" + jsonEscape(rel) + ",\"sites\":[]}");
        }

        if (compileFiles.isEmpty()) {
            out.println("{\"kind\":\"done\"}");
            return;
        }

        DiagnosticListener<JavaFileObject> silentDiag = d -> {};
        StandardJavaFileManager fm = compiler.getStandardFileManager(silentDiag, null, StandardCharsets.UTF_8);
        Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromFiles(compileFiles);

        List<String> opts = new ArrayList<>();
        opts.add("-proc:none");
        opts.add("-Xlint:none");
        if (classpath != null && !classpath.isEmpty()) {
            opts.add("-cp");
            opts.add(classpath);
        }

        JavacTask task = (JavacTask) compiler.getTask(
                new PrintWriter(Writer.nullWriter()), fm, silentDiag, opts, null, units);
        Trees trees = Trees.instance(task);
        Elements elements = task.getElements();
        Types types = task.getTypes();
        SourcePositions pos = trees.getSourcePositions();

        Iterable<? extends CompilationUnitTree> parsedUnits = task.parse();
        try {
            task.analyze();
        } catch (Throwable ignored) {
            // Partial semantic analysis still resolves all well-typed symbols.
        }

        // Pass 1: Index all in-repo method, constructor, and class declarations.
        Map<ExecutableElement, DeclLoc> methodDecls = new HashMap<>();
        Map<TypeElement, DeclLoc> classDecls = new HashMap<>();
        Set<String> inRepoPackages = new HashSet<>();
        Set<String> inRepoSimpleNames = new HashSet<>();
        List<ExecutableElement> allRepoMethods = new ArrayList<>();

        for (CompilationUnitTree cu : parsedUnits) {
            Path cuPath = Paths.get(cu.getSourceFile().toUri()).toRealPath();
            SourceMap sm = sourceByPath.get(cuPath);
            if (sm == null) continue;
            if (cu.getPackageName() != null) {
                inRepoPackages.add(cu.getPackageName().toString());
            }

            new TreePathScanner<Void, Void>() {
                @Override
                public Void visitClass(ClassTree node, Void p) {
                    Element el = trees.getElement(getCurrentPath());
                    if (el instanceof TypeElement te) {
                        String simple = node.getSimpleName().toString();
                        if (!simple.isEmpty()) {
                            long s = pos.getStartPosition(cu, node);
                            long e = pos.getEndPosition(cu, node);
                            int at = findNameByteOffset(sm, s, e, simple);
                            classDecls.put(te, new DeclLoc(sm.rel, at, simple, "class"));
                            inRepoSimpleNames.add(simple);
                        }
                    }
                    return super.visitClass(node, p);
                }

                @Override
                public Void visitMethod(MethodTree node, Void p) {
                    Element el = trees.getElement(getCurrentPath());
                    if (el instanceof ExecutableElement ee) {
                        String name = node.getName().toString();
                        if (name.equals("<init>")) {
                            Element enc = ee.getEnclosingElement();
                            if (enc != null) {
                                name = enc.getSimpleName().toString();
                            }
                        }
                        if (!name.isEmpty()) {
                            long s = pos.getStartPosition(cu, node);
                            long e = pos.getEndPosition(cu, node);
                            int at = findNameByteOffset(sm, s, e, name);
                            methodDecls.put(ee, new DeclLoc(sm.rel, at, name, "method"));
                            allRepoMethods.add(ee);
                            inRepoSimpleNames.add(name);
                        }
                    }
                    return super.visitMethod(node, p);
                }
            }.scan(cu, null);
        }

        // Build override map: base ExecutableElement -> list of overriding in-repo DeclLocs.
        Map<ExecutableElement, List<DeclLoc>> overrides = new HashMap<>();
        Map<String, List<ExecutableElement>> methodsByName = new HashMap<>();
        for (ExecutableElement ee : allRepoMethods) {
            if (ee.getKind() == ElementKind.METHOD) {
                methodsByName.computeIfAbsent(ee.getSimpleName().toString(), k -> new ArrayList<>()).add(ee);
            }
        }
        for (ExecutableElement sub : allRepoMethods) {
            if (sub.getKind() != ElementKind.METHOD) continue;
            Element enc = sub.getEnclosingElement();
            if (!(enc instanceof TypeElement subType)) continue;
            DeclLoc subLoc = methodDecls.get(sub);
            if (subLoc == null) continue;
            List<ExecutableElement> sameName = methodsByName.get(sub.getSimpleName().toString());
            if (sameName == null || sameName.size() < 2) continue;
            for (ExecutableElement sup : sameName) {
                if (sup == sub) continue;
                try {
                    if (elements.overrides(sub, sup, subType)) {
                        overrides.computeIfAbsent(sup, k -> new ArrayList<>()).add(subLoc);
                    }
                } catch (Throwable ignored) {
                }
            }
        }

        // Pass 2: Walk every CompilationUnitTree and emit call / constructor / method-ref sites.
        Set<String> emittedFiles = new HashSet<>(skippedSpecial);

        for (CompilationUnitTree cu : parsedUnits) {
            Path cuPath = Paths.get(cu.getSourceFile().toUri()).toRealPath();
            SourceMap sm = sourceByPath.get(cuPath);
            if (sm == null) continue;
            emittedFiles.add(sm.rel);

            // Collect external import prefixes in this file.
            Set<String> externalImports = new HashSet<>();
            for (ImportTree imp : cu.getImports()) {
                String q = imp.getQualifiedIdentifier().toString();
                boolean isInRepo = false;
                for (String pkg : inRepoPackages) {
                    if (q.equals(pkg) || q.startsWith(pkg + ".")) {
                        isInRepo = true;
                        break;
                    }
                }
                if (!isInRepo) {
                    int dot = q.lastIndexOf('.');
                    if (dot >= 0 && dot + 1 < q.length()) {
                        externalImports.add(q.substring(dot + 1));
                    }
                }
            }

            List<String> siteJsons = new ArrayList<>();

            new TreePathScanner<Void, Void>() {
                void recordCall(
                        long startChar,
                        long endChar,
                        int atByte,
                        String name,
                        String construct,
                        Element el,
                        String qualifierName
                ) {
                    int sByte = sm.toByte(startChar);
                    int eByte = Math.max(sByte + 1, sm.toByte(endChar));
                    String spanStr = "[" + sByte + "," + eByte + "]";

                    if (el instanceof ExecutableElement ee) {
                        DeclLoc target = methodDecls.get(ee);
                        if (target != null) {
                            List<DeclLoc> imps = new ArrayList<>(overrides.getOrDefault(ee, Collections.emptyList()));
                            if (ee.getKind() == ElementKind.CONSTRUCTOR) {
                                Element enc = ee.getEnclosingElement();
                                if (enc instanceof TypeElement te) {
                                    DeclLoc cls = classDecls.get(te);
                                    if (cls != null) {
                                        imps.add(cls);
                                    }
                                }
                            }
                            StringBuilder sb = new StringBuilder();
                            sb.append("{\"at\":").append(atByte)
                              .append(",\"span\":").append(spanStr)
                              .append(",\"name\":").append(jsonEscape(name))
                              .append(",\"construct\":").append(jsonEscape(construct))
                              .append(",\"outcome\":\"bound\",\"target\":").append(targetJson(target));
                            if (!imps.isEmpty()) {
                                sb.append(",\"impls\":[");
                                for (int i = 0; i < imps.size(); i++) {
                                    if (i > 0) sb.append(',');
                                    sb.append(targetJson(imps.get(i)));
                                }
                                sb.append(']');
                            }
                            sb.append('}');
                            siteJsons.add(sb.toString());
                            return;
                        }
                        // Implicit default constructor of an in-repo class?
                        if (ee.getKind() == ElementKind.CONSTRUCTOR) {
                            Element enc = ee.getEnclosingElement();
                            if (enc instanceof TypeElement te) {
                                DeclLoc cls = classDecls.get(te);
                                if (cls != null) {
                                    siteJsons.add("{\"at\":" + atByte
                                            + ",\"span\":" + spanStr
                                            + ",\"name\":" + jsonEscape(cls.name)
                                            + ",\"construct\":" + jsonEscape(construct)
                                            + ",\"outcome\":\"bound\",\"target\":" + targetJson(cls) + "}");
                                    return;
                                }
                            }
                        }
                        // Resolved to an external ExecutableElement (JDK or external jar).
                        siteJsons.add("{\"at\":" + atByte
                                + ",\"span\":" + spanStr
                                + ",\"name\":" + jsonEscape(name)
                                + ",\"construct\":" + jsonEscape(construct)
                                + ",\"outcome\":\"external\"}");
                        return;
                    }

                    // Element could not be resolved (e.g., missing external test dependency like JUnit).
                    if (!inRepoSimpleNames.contains(name)
                            || (qualifierName != null && externalImports.contains(qualifierName))) {
                        siteJsons.add("{\"at\":" + atByte
                                + ",\"span\":" + spanStr
                                + ",\"name\":" + jsonEscape(name)
                                + ",\"construct\":" + jsonEscape(construct)
                                + ",\"outcome\":\"external\"}");
                    } else {
                        siteJsons.add("{\"at\":" + atByte
                                + ",\"span\":" + spanStr
                                + ",\"name\":" + jsonEscape(name)
                                + ",\"construct\":" + jsonEscape(construct)
                                + ",\"outcome\":\"unknown\",\"reason\":\"no_symbol\"}");
                    }
                }

                @Override
                public Void visitMethodInvocation(MethodInvocationTree node, Void p) {
                    TreePath path = getCurrentPath();
                    Element el = trees.getElement(path);
                    ExpressionTree sel = node.getMethodSelect();
                    String name;
                    String qualifier = null;
                    String construct;
                    long s = pos.getStartPosition(cu, node);
                    long e = pos.getEndPosition(cu, node);
                    int atByte;

                    if (sel instanceof MemberSelectTree ms) {
                        name = ms.getIdentifier().toString();
                        String exprStr = ms.getExpression().toString();
                        qualifier = exprStr;
                        long msEnd = pos.getEndPosition(cu, ms);
                        atByte = sm.toByte(Math.max(s, msEnd - name.length()));
                        if (exprStr.equals("super") || exprStr.endsWith(".super")) {
                            construct = "super_method";
                        } else if (exprStr.equals("this")) {
                            construct = "self_method";
                        } else if (el != null && el.getModifiers().contains(Modifier.STATIC)) {
                            construct = "static";
                        } else {
                            construct = "typed_receiver";
                        }
                    } else if (sel instanceof IdentifierTree id) {
                        name = id.getName().toString();
                        atByte = sm.toByte(pos.getStartPosition(cu, id));
                        if (name.equals("this") || name.equals("super")) {
                            construct = "constructor";
                        } else if (el != null && el.getModifiers().contains(Modifier.STATIC)) {
                            construct = "static";
                        } else {
                            construct = "self_method";
                        }
                    } else {
                        name = sel.toString();
                        atByte = sm.toByte(s);
                        construct = "typed_receiver";
                    }

                    // Skip explicit this()/super() constructor chaining when target is Object.<init>.
                    if (!(name.equals("super") || name.equals("this"))) {
                        recordCall(s, e, atByte, name, construct, el, qualifier);
                    }
                    return super.visitMethodInvocation(node, p);
                }

                @Override
                public Void visitMemberReference(MemberReferenceTree node, Void p) {
                    TreePath path = getCurrentPath();
                    Element el = trees.getElement(path);
                    String name = node.getName().toString();
                    String qualifier = node.getQualifierExpression().toString();
                    long s = pos.getStartPosition(cu, node);
                    long e = pos.getEndPosition(cu, node);
                    int atByte = sm.toByte(s);
                    recordCall(s, e, atByte, name, "method_ref", el, qualifier);
                    return super.visitMemberReference(node, p);
                }

                @Override
                public Void visitNewClass(NewClassTree node, Void p) {
                    TreePath path = getCurrentPath();
                    Element el = trees.getElement(path);
                    String idStr = node.getIdentifier().toString();
                    // Strip generics from identifier for simple name.
                    int lt = idStr.indexOf('<');
                    if (lt >= 0) idStr = idStr.substring(0, lt);
                    int dot = idStr.lastIndexOf('.');
                    String simple = dot >= 0 ? idStr.substring(dot + 1) : idStr;
                    long s = pos.getStartPosition(cu, node);
                    long e = pos.getEndPosition(cu, node);
                    int atByte = sm.toByte(s);
                    // Only label non-anonymous constructor calls or named class constructions.
                    if (node.getClassBody() == null) {
                        recordCall(s, e, atByte, simple, "constructor", el, simple);
                    }
                    return super.visitNewClass(node, p);
                }
            }.scan(cu, null);

            StringBuilder line = new StringBuilder();
            line.append("{\"kind\":\"file\",\"file\":").append(jsonEscape(sm.rel)).append(",\"sites\":[");
            for (int i = 0; i < siteJsons.size(); i++) {
                if (i > 0) line.append(',');
                line.append(siteJsons.get(i));
            }
            line.append("]}");
            out.println(line);
        }

        for (String rel : relFiles) {
            if (!emittedFiles.contains(rel)) {
                out.println("{\"kind\":\"file\",\"file\":" + jsonEscape(rel)
                        + ",\"unread\":\"not_parsed\",\"sites\":[]}");
            }
        }

        out.println("{\"kind\":\"done\"}");
        fm.close();
    }
}

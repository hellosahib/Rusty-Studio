use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::classfile::tests::{class_bytes, zip};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!("kiln-index-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
    fn write(&self, rel: &str, text: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        p
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const MAIN: &str = "package dev.kiln.app

import dev.kiln.core.Greeter
import dev.kiln.util.*
import dev.kiln.other.Thing as Renamed

class MainActivity : Base() {
    fun onCreate() {
        Greeter.greet(\"x\")
        helper()
        Counter().next(1)
        listOf(1)
        val local = 3
        start(local)
        super.start(local)
    }
    override fun start(x: Int) = Unit
}

class Counter { fun next(n: Int) = n + 1 }
";

fn project(t: &Tmp) -> Options {
    t.write("src/main/kotlin/dev/kiln/app/MainActivity.kt", MAIN.as_bytes());
    t.write("src/main/kotlin/dev/kiln/app/Base.kt", b"package dev.kiln.app\nopen class Base {\n    open fun start(x: Int) {}\n}\nfun sameDir() = 1\n");
    t.write("src/main/kotlin/dev/kiln/app/Child.kt", b"package dev.kiln.app\nimport android.app.SubLib\nclass Child : SubLib() {\n    fun f() = greet(\"\")\n}\n");
    t.write("src/main/java/dev/kiln/core/Greeter.java", b"package dev.kiln.core;\npublic final class Greeter { public static String greet(String w) { return w; } }\n");
    t.write("src/main/kotlin/dev/kiln/util/Helpers.kt", b"package dev.kiln.util\nfun helper() = 2\nclass MainAdapter\n");
    t.write("src/main/kotlin/dev/kiln/other/Thing.kt", b"package dev.kiln.other\nclass Thing\nclass Counter\n");
    // A library: kotlin.collections.listOf as a file facade, and a class with nested members.
    let jar = zip(
        &[
            ("kotlin/collections/CollectionsKt.class", class_bytes("kotlin/collections/CollectionsKt", "java/lang/Object", 0)),
            ("android/app/MainLib.class", class_bytes("android/app/MainLib", "java/lang/Object", 0)),
            ("jdk/internal/MainHidden.class", class_bytes("jdk/internal/MainHidden", "java/lang/Object", 0)),
            // SubLib's own method is `gReet`, so `greet` on it is MainLib's, inherited.
            ("android/app/Prop.class", swap(class_bytes("android/app/Prop", "java/lang/Object", 0), b"greet", b"getAa")),
            ("android/app/SubLib.class", swap(class_bytes("android/app/SubLib", "android/app/MainLib", 0), b"greet", b"gReet")),
        ],
        true,
    );
    let jar = t.write("libs/lib.jar", &jar);
    let bad = t.write("libs/broken.jar", b"PK\x03\x04 this is not a jar");
    Options { roots: vec![t.0.join("src")], jars: vec![jar, bad, t.0.join("libs/missing.jar")], cache_dir: Some(t.0.join("cache")), threads: 2, no_cache: false }
}

fn swap(mut b: Vec<u8>, from: &[u8], to: &[u8]) -> Vec<u8> {
    for i in 0..b.len().saturating_sub(from.len()) {
        if &b[i..i + from.len()] == from {
            b[i..i + to.len()].copy_from_slice(to);
        }
    }
    b
}

fn names(h: &[Hit]) -> Vec<String> {
    h.iter().map(|h| h.fqn.clone()).collect()
}

#[test]
fn malformed_and_missing_jars_are_skipped_and_reported() {
    let t = Tmp::new("bad");
    let ix = Index::open(&project(&t));
    assert_eq!(ix.report.jars, 1);
    assert_eq!(ix.report.errors.len(), 2, "{:?}", ix.report.errors);
    assert!(ix.report.errors.iter().any(|e| e.contains("broken.jar") && e.contains("skipped")));
    assert!(ix.report.errors.iter().any(|e| e.contains("missing.jar")));
    assert!(!ix.complete("MainLib", 5, false).is_empty());
}

#[test]
fn completion_ranks_exact_prefix_hump_and_project_first() {
    let t = Tmp::new("rank");
    let ix = Index::open(&project(&t));
    let got = names(&ix.complete("MAc", 10, false));
    assert_eq!(got, ["dev.kiln.app.MainActivity"]);
    let got = names(&ix.complete("Main", 10, false));
    // Prefix matches: project before library, then shorter first; humps never outrank them.
    assert_eq!(got, ["dev.kiln.util.MainAdapter", "dev.kiln.app.MainActivity", "android.app.MainLib"]);
    let got = names(&ix.complete("MA", 10, false));
    assert_eq!(&got[..2], ["dev.kiln.util.MainAdapter", "dev.kiln.app.MainActivity"]);
    let got = names(&ix.complete("counter", 10, false));
    assert_eq!(got, ["dev.kiln.app.Counter", "dev.kiln.other.Counter"], "case-insensitive exact");
    // `MAc`: the hump match beats a prefix that ignores case (`Mac…`), even from the project.
    let mut ix = ix;
    let f = t.write("src/main/kotlin/dev/kiln/app/Mac.kt", b"package dev.kiln.app\nclass Machine\n");
    ix.file_changed(&f);
    assert_eq!(names(&ix.complete("MAc", 10, false)), ["dev.kiln.app.MainActivity", "dev.kiln.app.Machine"]);
    assert_eq!(names(&ix.complete("Counter", 1, false)).len(), 1, "limit");
    // Overloads collapse; jar answers carry no line.
    let lib = ix.complete("greet", 10, false);
    assert!(lib.iter().any(|h| h.fqn == "dev.kiln.core.Greeter.greet" && h.line == Some(1) && h.source == "index"));
    let l = ix.complete("MainLib", 1, false);
    assert!(l[0].library && l[0].line.is_none());
    assert!(ix.complete("MainLib", 5, true).is_empty(), "project only");
    assert!(ix.complete("", 5, false).is_empty());
    assert!(ix.complete("MainHidden", 5, false).is_empty(), "a JDK-internal library class");
    for p in ["jdk.javadoc.internal.doclets", "sun.misc", "com.sun.tools", "androidx.compose.material3.internal", "kotlin.internal", "okhttp3.internal.http"] {
        assert!(crate::hidden_package(p), "{p}");
    }
    for p in ["org.w3c.dom", "android.widget", "androidx.compose.material3", "a.internalized", "jdkx.a", "sunny"] {
        assert!(!crate::hidden_package(p), "{p}");
    }
    // What the file imports leads its tier: a library class past project ones, one of two
    // same-named classes, a star import's package.
    let imp = |q: &str, i: &[&str]| names(&ix.complete_in(q, 10, false, &i.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
    assert_eq!(imp("Main", &["android.app.MainLib"])[0], "android.app.MainLib");
    assert_eq!(imp("Main", &["android.app.*"])[0], "android.app.MainLib");
    assert_eq!(imp("counter", &["dev.kiln.other.Counter"]), ["dev.kiln.other.Counter", "dev.kiln.app.Counter"]);
    assert_eq!(imp("Main", &["android.app.MainLibrary"])[0], "dev.kiln.util.MainAdapter", "a longer name is not an import");
}

#[test]
fn definition_resolves_imports_package_and_defaults() {
    let t = Tmp::new("def");
    let opts = project(&t);
    let ix = Index::open(&opts);
    let main = t.0.join("src/main/kotlin/dev/kiln/app/MainActivity.kt");
    let def = |n: &str| ix.definition(n, &main, None).into_iter().map(|h| format!("{} {}", h.via.unwrap(), h.fqn)).collect::<Vec<_>>();
    assert_eq!(def("Greeter"), ["import dev.kiln.core.Greeter"]);
    assert_eq!(def("Greeter.greet"), ["member dev.kiln.core.Greeter.greet"]);
    assert_eq!(def("helper"), ["star-import dev.kiln.util.helper"]);
    assert_eq!(def("Renamed"), ["import dev.kiln.other.Thing"]);
    // Same file beats a same-named class elsewhere; same package for Base.
    assert_eq!(def("Counter"), ["file dev.kiln.app.Counter"]);
    assert_eq!(def("Base"), ["package dev.kiln.app.Base"]);
    assert_eq!(def("sameDir"), ["package dev.kiln.app.sameDir"]);
    // kotlin.collections is a default import; the facade's members are top-level.
    assert_eq!(def("items"), ["default-import kotlin.collections.items"]);
    assert_eq!(def("dev.kiln.other.Thing"), ["fqn dev.kiln.other.Thing"]);
    assert_eq!(def("MainLib"), ["name android.app.MainLib"]);
    assert_eq!(def("SubLib.greet"), ["member android.app.MainLib.greet"], "a member through the supertype");
    assert!(def("Nope").is_empty());
    // By position: line 8 is `        Greeter.greet("x")`, the cursor on `greet`.
    let at = ix.definition_at(&main, None, 8, 17);
    assert_eq!(names(&at), ["dev.kiln.core.Greeter.greet"]);
    let at = ix.definition_at(&main, None, 10, 19);
    assert_eq!(names(&at), ["dev.kiln.app.Counter.next"], "an untyped qualifier falls back to the name");
    // Parameters and locals, inherited members (from source and through a jar's supertypes), super.
    let at = |l: u32, c: u32| ix.definition_at(&main, None, l, c).into_iter().map(|h| format!("{} {}:{}", h.fqn, h.line.unwrap_or(0), h.via.unwrap())).collect::<Vec<_>>();
    assert_eq!(at(13, 14), ["local 12:local"]);
    assert_eq!(at(13, 8), ["dev.kiln.app.MainActivity.start 16:file"]);
    assert_eq!(at(14, 14), ["dev.kiln.app.Base.start 2:inherited"]);
    let child = t.0.join("src/main/kotlin/dev/kiln/app/Child.kt");
    assert_eq!(names(&ix.definition_at(&child, None, 3, 14)), ["android.app.MainLib.greet"]);
    let c = &ix.definition("Child", &child, None)[0];
    assert_eq!((c.supers.as_str(), c.receiver.as_str()), ("SubLib", ""), "a class's supertypes are `supers`, not `receiver`");
    assert_eq!(def("Prop.aa"), ["member android.app.Prop.getAa"], "a Java getter read as a property");
    assert_eq!(name_at("    this.count = 1", 10), Some(("count".into(), false)));
    assert_eq!(name_at("super.onCreate(b)", 8), Some(("onCreate".into(), true)));
    assert_eq!(name_at("a.b.c(", 4), Some(("a.b.c".into(), false)));
    assert_eq!(name_at("x = 1", 1), None);
}

#[test]
fn file_ctx_reads_imports() {
    let c = FileCtx::parse("package a.b;\nimport static java.util.Collections.emptyList;\nimport java.util.*;\npublic class X {}\nimport late.Ignored;\n", Lang::Java);
    assert_eq!(c.pkg, "a.b");
    assert_eq!(
        c.imports,
        [Import { path: "java.util.Collections.emptyList".into(), alias: None, star: false }, Import { path: "java.util".into(), alias: None, star: true }]
    );
}

#[test]
fn warm_start_reuses_unchanged_files_and_jars() {
    let t = Tmp::new("warm");
    let opts = project(&t);
    let cold = Index::open(&opts);
    assert_eq!((cold.report.parsed, cold.report.reused, cold.report.jars_cached), (6, 0, 0));
    drop(cold);
    let warm = Index::open(&opts);
    assert_eq!((warm.report.parsed, warm.report.reused, warm.report.jars_cached), (0, 6, 1));
    assert_eq!(names(&warm.complete("MAc", 5, false)), ["dev.kiln.app.MainActivity"]);
    drop(warm);
    // Change one file (size differs), delete another: only that one is parsed again.
    std::thread::sleep(std::time::Duration::from_millis(10));
    t.write("src/main/kotlin/dev/kiln/util/Helpers.kt", b"package dev.kiln.util\nfun helper2() = 2\n");
    fs::remove_file(t.0.join("src/main/kotlin/dev/kiln/other/Thing.kt")).unwrap();
    let again = Index::open(&opts);
    assert_eq!((again.report.parsed, again.report.reused), (1, 4));
    assert!(again.complete("MainAdapter", 5, false).is_empty());
    assert_eq!(names(&again.complete("helper2", 5, false)), ["dev.kiln.util.helper2"]);
    assert!(again.complete("Thing", 5, false).is_empty());
    // A corrupt cache is ignored, not trusted.
    for e in fs::read_dir(t.0.join("cache")).unwrap().flatten() {
        let s = e.path().join("sources.bin");
        if s.exists() {
            fs::write(&s, b"KILNIDX\0garbage").unwrap();
        }
    }
    let rebuilt = Index::open(&opts);
    assert_eq!(rebuilt.report.parsed, 5);
}

#[test]
fn file_changes_update_queries() {
    let t = Tmp::new("change");
    let mut ix = Index::open(&Options { no_cache: true, ..project(&t) });
    let f = t.write("src/main/kotlin/dev/kiln/app/New.kt", b"package dev.kiln.app\nclass Fresh { fun go() {} }\n");
    assert!(ix.file_changed(&f));
    assert_eq!(names(&ix.complete("Fresh", 5, false)), ["dev.kiln.app.Fresh"]);
    assert_eq!(names(&ix.outline(&f)), ["dev.kiln.app.Fresh", "dev.kiln.app.Fresh.go"]);
    t.write("src/main/kotlin/dev/kiln/app/New.kt", b"package dev.kiln.app\nclass Fresher\n");
    ix.file_changed(&f);
    assert!(ix.complete("Fresh", 5, false).iter().all(|h| h.name == "Fresher"));
    assert!(ix.file_deleted(&f));
    assert!(ix.complete("Fresh", 5, false).is_empty());
    // Past the tail limit the table re-sorts; answers stay the same.
    for k in 0..30 {
        let g = t.write(&format!("src/main/kotlin/gen/G{k}.kt"), format!("package gen\n{}", (0..200).map(|i| format!("fun g{k}x{i}() = 0\n")).collect::<String>()).as_bytes());
        ix.file_changed(&g);
    }
    assert!(ix.units[0].table.tail.len() < 4096);
    assert_eq!(names(&ix.complete("g29x199", 5, false)), ["gen.g29x199"]);
    assert_eq!(ix.symbols("Activity", 5).len(), 1, "substring search over project symbols");
}

#[test]
fn serves_line_delimited_json() {
    let t = Tmp::new("serve");
    let o = project(&t);
    let main = t.0.join("src/main/kotlin/dev/kiln/app/MainActivity.kt");
    let p = |v: &Path| v.to_string_lossy().into_owned();
    let input = [
        serde_json::json!({"id": 1, "method": "complete", "params": {"prefix": "x"}}).to_string(),
        "not json".to_string(),
        serde_json::json!({"id": 2, "method": "open", "params": {"roots": [p(&o.roots[0])], "jars": o.jars.iter().map(|j| p(j)).collect::<Vec<_>>(), "cache_dir": p(&t.0.join("c2"))}}).to_string(),
        serde_json::json!({"id": 3, "method": "complete", "params": {"prefix": "MAc", "limit": 5}}).to_string(),
        serde_json::json!({"method": "changed", "params": {"paths": [p(&main)]}}).to_string(),
        serde_json::json!({"id": 4, "method": "definition", "params": {"file": p(&main), "line": 8, "col": 17}}).to_string(),
        serde_json::json!({"id": 5, "method": "outline", "params": {"file": p(&main)}}).to_string(),
        serde_json::json!({"id": 6, "method": "nope"}).to_string(),
        serde_json::json!({"id": 7, "method": "shutdown"}).to_string(),
        serde_json::json!({"id": 8, "method": "stats"}).to_string(),
    ]
    .join("\n");
    let mut out = Vec::new();
    serve::serve(input.as_bytes(), &mut out).unwrap();
    let replies: Vec<serde_json::Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 8, "{replies:#?}");
    assert!(replies[0]["error"].as_str().unwrap().contains("open"));
    assert!(replies[1]["error"].as_str().unwrap().contains("not JSON"));
    assert_eq!(replies[2]["result"]["report"]["errors"].as_array().unwrap().len(), 2);
    assert_eq!(replies[3]["result"]["items"][0]["fqn"], "dev.kiln.app.MainActivity");
    assert_eq!(replies[3]["result"]["items"][0]["source"], "index");
    assert_eq!(replies[4]["result"]["items"][0]["fqn"], "dev.kiln.core.Greeter.greet");
    assert_eq!(replies[5]["result"]["items"].as_array().unwrap().len(), 5);
    assert!(replies[6]["error"].as_str().unwrap().contains("unknown method"));
    assert_eq!(replies[7], serde_json::json!({"id": 7, "result": null}));
}

#[test]
fn synthetic_million_is_searchable() {
    let ix = Index::synthetic(20_000, 7);
    assert_eq!(ix.stats().symbols, 20_000);
    let h = ix.complete("MAc", 20, false);
    assert!(!h.is_empty() && h.iter().all(|h| hump_match(h.name.as_bytes(), &[b"M", b"Ac"])));
    assert_eq!(ix.complete("m", 50, false).len(), 50);
}

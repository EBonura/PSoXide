//! Compare complete Rust function bodies across independent source roots.
//! Count a body once per pair even when one game has several local copies.

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use syn::{Attribute, Block, ImplItem, Item, Signature, TraitItem};

const USAGE: &str = "xtask duplication [--json] [--min-tokens N] [NAME=]PATH [NAME=]PATH ...";
const DEFAULT_MIN: usize = 64;

#[derive(Default)]
struct Body {
    tokens: usize,
    // Keep every occurrence for navigation, without taking a Cartesian product.
    sites: BTreeMap<String, Vec<String>>,
}

#[derive(Default)]
struct Scan {
    files: usize,
    functions: usize,
    bodies: BTreeMap<String, Body>,
}

fn excluded(name: &str) -> bool {
    matches!(
        name,
        "target"
            | "build"
            | "dist"
            | "vendor"
            | "third_party"
            | "third-party"
            | "cleanup-preserved"
            | "node_modules"
            | "fixture"
            | "fixtures"
            | "test"
            | "tests"
            | "benches"
            | "generated"
            | "test.rs"
            | "tests.rs"
            | "fixtures.rs"
            | "generated.rs"
    ) || name.starts_with('.')
        || name.starts_with("generated_")
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name.ends_with("_generated.rs")
        || name.ends_with(".generated.rs")
}

fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().segments.last().is_some_and(|s| s.ident == "test")
            || (a.path().is_ident("cfg")
                && a.parse_args::<syn::Ident>().is_ok_and(|id| id == "test"))
    })
}

fn count(stream: TokenStream) -> usize {
    stream
        .into_iter()
        .map(|token| match token {
            TokenTree::Group(group) => count(group.stream()),
            _ => 1,
        })
        .sum()
}

struct Source<'a> {
    repo: &'a str,
    path: &'a Path,
    min: usize,
    scan: &'a mut Scan,
}

impl Source<'_> {
    fn function(&mut self, attrs: &[Attribute], sig: &Signature, block: &Block) {
        if test_only(attrs) {
            return;
        }
        let stream = block.to_token_stream();
        let tokens = count(stream.clone());
        if tokens < self.min {
            return;
        }
        self.scan.functions += 1;
        let body = self.scan.bodies.entry(stream.to_string()).or_default();
        body.tokens = tokens;
        body.sites
            .entry(self.repo.to_owned())
            .or_default()
            .push(format!(
                "{}:{} {}",
                self.path.display(),
                sig.fn_token.span.start().line,
                sig.ident
            ));
    }

    fn items(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Fn(f) => self.function(&f.attrs, &f.sig, &f.block),
                Item::Impl(i) if !test_only(&i.attrs) => {
                    for member in &i.items {
                        if let ImplItem::Fn(f) = member {
                            self.function(&f.attrs, &f.sig, &f.block);
                        }
                    }
                }
                Item::Trait(t) if !test_only(&t.attrs) => {
                    for member in &t.items {
                        if let TraitItem::Fn(f) = member {
                            if let Some(block) = &f.default {
                                self.function(&f.attrs, &f.sig, block);
                            }
                        }
                    }
                }
                Item::Mod(m) if !test_only(&m.attrs) => {
                    if let Some((_, children)) = &m.content {
                        self.items(children);
                    }
                }
                _ => {}
            }
        }
    }

    fn parse(&mut self, text: &str) -> Result<(), String> {
        if text
            .lines()
            .take(5)
            .any(|line| line.trim_start().starts_with("//") && line.contains("@generated"))
        {
            return Ok(());
        }
        let file = syn::parse_file(text)
            .map_err(|e| format!("{}:{}: {e}", self.path.display(), e.span().start().line))?;
        if !test_only(&file.attrs) {
            self.scan.files += 1;
            self.items(&file.items);
        }
        Ok(())
    }
}

impl Scan {
    fn walk(&mut self, repo: &str, path: &Path, min: usize) -> Result<(), String> {
        let error = |e: std::io::Error| format!("{}: {e}", path.display());
        if path
            .file_name()
            .is_some_and(|name| excluded(&name.to_string_lossy()))
        {
            return Ok(());
        }
        if path.is_dir() {
            let mut entries = fs::read_dir(path)
                .map_err(error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(error)?;
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let ty = entry.file_type().map_err(error)?;
                if ty.is_dir() || ty.is_file() {
                    self.walk(repo, &entry.path(), min)?;
                }
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(path).map_err(error)?;
            Source {
                repo,
                path,
                min,
                scan: self,
            }
            .parse(&text)?;
        }
        Ok(())
    }

    fn summary(&self, min: usize) -> Value {
        let mut pairs = BTreeMap::<(&str, &str), Vec<&Body>>::new();
        for body in self.bodies.values() {
            for (i, left) in body.sites.keys().enumerate() {
                for right in body.sites.keys().skip(i + 1) {
                    pairs.entry((left, right)).or_default().push(body);
                }
            }
        }
        let mut rows = Vec::new();
        for ((left, right), mut bodies) in pairs {
            bodies.sort_by_key(|body| std::cmp::Reverse(body.tokens));
            let total = bodies.iter().map(|body| body.tokens).sum::<usize>();
            let matches: Vec<_> = bodies
                .iter()
                .map(|b| {
                    json!({
                        "tokens": b.tokens, "left": b.sites[left], "right": b.sites[right],
                    })
                })
                .collect();
            rows.push(json!({
                "left": left, "right": right, "tokens": total,
                "bodies": matches.len(), "matches": matches,
            }));
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row["tokens"].as_u64()));
        json!({
            "schema": 1, "units": "Rust source tokens", "min_tokens": min, "files": self.files,
            "functions": self.functions, "pairs": rows,
        })
    }
}

fn print_summary(data: &Value) {
    println!("{} Rust files, {} functions meeting the {} token minimum. Measure guest bytes separately with psoxide-size.",
             data["files"], data["functions"], data["min_tokens"]);
    for row in data["pairs"].as_array().expect("pairs") {
        println!(
            "\n{} / {}    {} distinct bodies    {} tokens",
            row["left"], row["right"], row["bodies"], row["tokens"]
        );
        for body in row["matches"].as_array().expect("matches").iter().take(10) {
            println!("  {} tokens", body["tokens"]);
            for side in ["left", "right"] {
                for site in body[side].as_array().expect("sites") {
                    println!("    {}", site.as_str().expect("site"));
                }
            }
        }
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut min = DEFAULT_MIN;
    let mut json = false;
    let mut roots = BTreeMap::<String, PathBuf>::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--json" => json = true,
            "--min-tokens" => {
                min = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or(USAGE)?;
            }
            _ if arg.starts_with('-') => return Err(USAGE.into()),
            input => {
                let (label, raw) = input.split_once('=').unwrap_or(("", input));
                let path = fs::canonicalize(raw).map_err(|e| format!("{raw}: {e}"))?;
                let name = if label.is_empty() {
                    path.file_name().and_then(|s| s.to_str()).ok_or(USAGE)?
                } else {
                    label
                };
                let name = name.to_owned();
                if roots
                    .values()
                    .any(|p| path.starts_with(p) || p.starts_with(&path))
                {
                    return Err(format!("overlapping source roots include {raw}"));
                }
                if roots.insert(name.to_owned(), path).is_some() {
                    return Err(format!(
                        "duplicate root name {name}, use distinct NAME=PATH labels"
                    ));
                }
            }
        }
    }
    if roots.len() < 2 {
        return Err(USAGE.into());
    }
    let mut scan = Scan::default();
    for (name, path) in roots {
        let before = scan.files;
        scan.walk(&name, &path, min)?;
        if scan.files == before {
            return Err(format!("no eligible Rust files in {}", path.display()));
        }
    }
    let summary = scan.summary(min);
    if json {
        println!("{summary}");
    } else {
        print_summary(&summary);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(scan: &mut Scan, repo: &str, text: &str) {
        Source {
            scan,
            repo,
            path: Path::new("source.rs"),
            min: 3,
        }
        .parse(text)
        .unwrap();
    }

    #[test]
    fn renamed_functions_and_methods_share_one_group_per_pair() {
        let mut scan = Scan::default();
        add(
            &mut scan,
            "a",
            "\nfn foo() { output(42); } fn bar() {output(42);}",
        );
        add(
            &mut scan,
            "b",
            "mod inner { impl X { fn renamed() { /* } */ output(42); } } }",
        );
        add(&mut scan, "c", "trait T { fn run() { output(42); } }");
        let data = scan.summary(3);
        assert_eq!(data["functions"], 4);
        assert_eq!(data["pairs"].as_array().unwrap().len(), 3);
        let pair = &data["pairs"][0];
        assert_eq!(pair["left"], "a");
        assert_eq!(pair["right"], "b");
        assert_eq!(pair["bodies"], 1);
        assert_eq!(
            pair["matches"][0]["left"],
            json!(["source.rs:2 foo", "source.rs:2 bar"])
        );
        assert_eq!(pair["matches"][0]["right"], json!(["source.rs:1 renamed"]));
        assert_eq!(pair["tokens"], pair["matches"][0]["tokens"]);
    }

    #[test]
    fn skips_test_items_small_bodies_and_generated_sources() {
        let mut scan = Scan::default();
        add(
            &mut scan,
            "a",
            "fn small() { true } #[test] fn skipped() { output(42); }
            #[cfg(test)] mod checks { fn helper() { output(42); } }
            #[cfg(test)] impl S { fn x() { output(42); } }",
        );
        add(
            &mut scan,
            "b",
            "// @generated\nfn generated() { output(42); }",
        );
        add(&mut scan, "c", "#![cfg(test)]\nfn helper() { output(42); }");
        assert_eq!(scan.files, 1);
        assert_eq!(scan.functions, 0);
        for path in [
            "tests",
            "fixtures",
            ".git",
            ".psoxide",
            "target",
            "generated",
            "io_tests.rs",
        ] {
            assert!(excluded(path), "{path}");
        }
        assert!(!excluded("contest.rs"));
    }

    #[test]
    fn preserves_literal_contents_and_ignores_local_only_copies() {
        let mut scan = Scan::default();
        add(
            &mut scan,
            "a",
            r#"fn a() { output("x // y"); } fn b() { output("x // y"); }"#,
        );
        add(&mut scan, "b", r#"fn c() { output("x // z"); }"#);
        assert_eq!(scan.functions, 3);
        assert_eq!(scan.summary(3)["pairs"], json!([]));
    }
}

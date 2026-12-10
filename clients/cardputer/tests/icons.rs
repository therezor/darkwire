//! Every icon the client names is one the SDK draws. A missing one draws
//! nothing, and no lint sees it.

use std::fs;
use std::path::Path;

use gh0st_ui::icon::{IconSize, icon};

/// The string literals in icon positions: a page's `icon`, a notice, a row's
/// icon and a chip.
fn named(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut take = |after: &str, from: usize| {
        let rest = &source[from + after.len()..];
        let rest = rest.trim_start();
        if let Some(rest) = rest.strip_prefix('"')
            && let Some(end) = rest.find('"')
        {
            out.push(rest[..end].to_owned());
        }
    };
    for marker in ["notice(", ".icon(", "-> &'static str {"] {
        for (at, _) in source.match_indices(marker) {
            take(marker, at);
        }
    }
    for (at, _) in source.match_indices(".chip(") {
        if let Some(comma) = source[at..].find(',') {
            take(",", at + comma);
        }
    }
    out
}

fn sources(dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push((
                path.display().to_string(),
                fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

#[test]
fn every_icon_named_is_drawn() {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut seen = 0;
    let mut missing = Vec::new();
    for (path, source) in &files {
        for name in named(source) {
            seen += 1;
            if icon(&name, IconSize::Bar).is_none() {
                missing.push(format!("{path}: {name}"));
            }
        }
    }
    assert!(
        seen > 10,
        "the scan found {seen} names: has the code moved?"
    );
    assert_eq!(missing, Vec::<String>::new());
}

#[test]
fn the_scan_finds_each_position() {
    let source = r#"
        fn icon(&self) -> &'static str {
            "cpu"
        }
        ui.notice("triangle-alert", None, "", "", &[]);
        Row::link("x").icon("list");
        Command::action(1, "x").chip(5, "square", "Stop");
    "#;
    assert_eq!(named(source), ["triangle-alert", "list", "cpu", "square"]);
}

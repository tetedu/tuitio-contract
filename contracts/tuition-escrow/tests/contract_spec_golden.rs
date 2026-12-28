//! Golden test of the escrow's exported contract specification.
//!
//! The `contractspecv0` section embedded in the built wasm is the public
//! interface: exported functions, argument and return types, structs, enums,
//! events and error codes. Generated clients and the backend indexer depend on
//! it, so any change must show up as a reviewed diff in
//! `spec/tuition_escrow.contractspec.xdr.txt`.
//!
//! The snapshot is never rewritten silently. Regenerate it with:
//!
//! ```text
//! UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden
//! ```

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use soroban_spec::read::from_wasm;
use stellar_xdr::{Limits, ReadXdr, ScSpecEntry, WriteXdr};

const LIMITS: Limits = Limits {
    depth: 500,
    len: 0x1000000,
};

const SNAPSHOT_REL: &str = "spec/tuition_escrow.contractspec.xdr.txt";

const HEADER: &str = "\
# Golden snapshot of the tuition-escrow contract specification (contractspecv0).
# Each line is `<entry-kind> <xdr-base64>` of one ScSpecEntry, sorted.
# Regenerate with:
#   UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden
";

fn wasm_path() -> PathBuf {
    if let Ok(path) = std::env::var("TUITION_ESCROW_WASM") {
        return PathBuf::from(path);
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .expect("contract crate lives under contracts/")
        .parent()
        .expect("workspace root is two levels above the crate");
    workspace_root.join("target/wasm32v1-none/release/tuition_escrow.wasm")
}

fn snapshot_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(SNAPSHOT_REL)
}

fn encode_entry(entry: &ScSpecEntry) -> String {
    let xdr = entry
        .to_xdr_base64(LIMITS)
        .expect("contract spec entry must encode as XDR");
    format!("{} {}", entry.name(), xdr)
}

fn entry_lines(contents: &str) -> Vec<String> {
    let mut lines: Vec<String> = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

fn render(entries: &[ScSpecEntry]) -> String {
    let mut lines: Vec<String> = entries.iter().map(encode_entry).collect();
    lines.sort();
    let mut out = String::from(HEADER);
    for line in lines {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Decode snapshot lines back into spec entries for readable failure output.
fn pretty_entries(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        let (kind, xdr) = line
            .split_once(' ')
            .expect("snapshot line has kind and base64 payload");
        out.push_str(&format!("--- {kind}\n"));
        match ScSpecEntry::from_xdr_base64(xdr, LIMITS) {
            Ok(entry) => out.push_str(&format!("{entry:#?}\n")),
            Err(err) => out.push_str(&format!("<could not decode entry: {err}>\n")),
        }
    }
    out
}

#[test]
fn contract_spec_matches_golden_snapshot() {
    let path = wasm_path();
    let wasm = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "could not read wasm artifact at {}: {err}\n\
             Build it first with `stellar contract build` \
             (or `cargo build --release --target wasm32v1-none -p tuition-escrow`).",
            path.display()
        )
    });

    let entries = from_wasm(&wasm)
        .unwrap_or_else(|err| panic!("could not read contractspecv0 from wasm: {err}"));
    assert!(
        !entries.is_empty(),
        "the built wasm exported an empty contract spec"
    );
    let actual_text = render(&entries);
    let actual = entry_lines(&actual_text);
    let snapshot_path = snapshot_path();

    if std::env::var("UPDATE_CONTRACT_SPEC_GOLDEN").as_deref() == Ok("1") {
        if let Some(parent) = snapshot_path.parent() {
            fs::create_dir_all(parent).expect("could not create spec directory");
        }
        fs::write(&snapshot_path, actual_text).expect("could not write contract spec snapshot");
        println!("updated {}", snapshot_path.display());
        return;
    }

    let expected_text = fs::read_to_string(&snapshot_path).unwrap_or_else(|err| {
        panic!(
            "could not read spec snapshot at {}: {err}\n\
             Regenerate it with `UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden`.",
            snapshot_path.display()
        )
    });
    let expected = entry_lines(&expected_text);

    if actual == expected {
        return;
    }

    let actual_set: BTreeSet<&String> = actual.iter().collect();
    let expected_set: BTreeSet<&String> = expected.iter().collect();
    let removed: Vec<String> = expected
        .iter()
        .filter(|line| !actual_set.contains(*line))
        .cloned()
        .collect();
    let added: Vec<String> = actual
        .iter()
        .filter(|line| !expected_set.contains(*line))
        .cloned()
        .collect();

    panic!(
        "contract spec changed (contractspecv0).\n\
         If this change is intentional, regenerate the snapshot with:\n\
         \n\
         UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden\n\
         \n\
         Removed or changed entries ({}):\n{}\n\
         Added or changed entries ({}):\n{}",
        removed.len(),
        pretty_entries(&removed),
        added.len(),
        pretty_entries(&added),
    );
}

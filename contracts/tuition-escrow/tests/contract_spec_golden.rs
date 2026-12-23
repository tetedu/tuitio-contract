//! Golden regression test for the generated `tuition-escrow` contract spec.
//!
//! The authoritative public interface of a Soroban contract is the spec embedded
//! in its wasm `contractspecv0` section: exported functions, argument and return
//! types, structs, unions, enums and error codes. The backend indexer and the
//! generated clients both depend on it, so a silent change is a breaking change.
//!
//! This test extracts that section from the built wasm, serialises every entry
//! to XDR and compares it with the committed golden file. Any difference in an
//! exported function, type or error produces a diff and a readable failure.
//!
//! Build the wasm first (CI does this before `cargo test`):
//!
//! ```text
//! cargo build --release --target wasm32v1-none -p tuition-escrow
//! ```
//!
//! Regenerate the golden file only after reviewing the interface change:
//!
//! ```text
//! UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden
//! ```
//!
//! `TUITION_ESCROW_WASM` overrides the wasm path when it is not at the default
//! target location.

use soroban_sdk::xdr::{Limits, ReadXdr, ScSpecEntry, WriteXdr};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
};

const GOLDEN_FILE: &str = "spec/tuition-escrow.contractspec.xdr.txt";
const WASM_PATH_ENV: &str = "TUITION_ESCROW_WASM";
const UPDATE_ENV: &str = "UPDATE_CONTRACT_SPEC_GOLDEN";

fn xdr_limits() -> Limits {
    Limits {
        depth: 500,
        len: 0x0100_0000,
    }
}

fn wasm_path() -> PathBuf {
    match env::var_os(WASM_PATH_ENV) {
        Some(path) => PathBuf::from(path),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/wasm32v1-none/release/tuition_escrow.wasm"),
    }
}

fn golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN_FILE)
}

fn entry_kind(entry: &ScSpecEntry) -> &'static str {
    match entry {
        ScSpecEntry::FunctionV0(_) => "function",
        ScSpecEntry::UdtStructV0(_) => "struct",
        ScSpecEntry::UdtUnionV0(_) => "union",
        ScSpecEntry::UdtEnumV0(_) => "enum",
        ScSpecEntry::UdtErrorEnumV0(_) => "error_enum",
        ScSpecEntry::EventV0(_) => "event",
    }
}

/// One sorted `<kind>\t<xdr-base64>` line per spec entry.
fn canonical_snapshot(entries: &[ScSpecEntry]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|entry| {
            format!(
                "{}\t{}",
                entry_kind(entry),
                entry
                    .to_xdr_base64(xdr_limits())
                    .expect("spec entry serialises")
            )
        })
        .collect();
    lines.sort();

    let mut snapshot = String::from(
        "# Golden contract spec XDR for tuition-escrow.\n\
         # Format: <entry-kind>\\t<entry-xdr-base64>, one per line, sorted.\n\
         # Regenerate only after reviewing an intended interface change:\n\
         #   UPDATE_CONTRACT_SPEC_GOLDEN=1 cargo test -p tuition-escrow --test contract_spec_golden\n",
    );
    snapshot.push_str(&lines.join("\n"));
    snapshot.push('\n');
    snapshot
}

fn read_spec(wasm: &Path) -> Vec<ScSpecEntry> {
    let bytes = fs::read(wasm).unwrap_or_else(|error| {
        panic!(
            "cannot read the escrow wasm at {}: {error}\n\
             Build it first with `cargo build --release --target wasm32v1-none -p tuition-escrow`, \
             or point {WASM_PATH_ENV} at an existing wasm.",
            wasm.display()
        )
    });
    soroban_spec::read::from_wasm(&bytes).unwrap_or_else(|error| {
        panic!(
            "cannot read the contractspecv0 section from {}: {error}",
            wasm.display()
        )
    })
}

fn parse_snapshot(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn describe(line: &str) -> String {
    let decoded = line
        .split_once('\t')
        .and_then(|(_, base64)| ScSpecEntry::from_xdr_base64(base64, xdr_limits()).ok());
    match decoded {
        Some(entry) => format!("{line}\n    {entry:#?}"),
        None => line.to_owned(),
    }
}

fn report_diff(expected: &BTreeSet<String>, actual: &BTreeSet<String>) -> String {
    let mut report = String::new();
    let removed: Vec<_> = expected.difference(actual).collect();
    let added: Vec<_> = actual.difference(expected).collect();

    if !removed.is_empty() {
        report.push_str("\nSpec entries removed from the contract:\n");
        for line in removed {
            report.push_str(&describe(line));
            report.push('\n');
        }
    }
    if !added.is_empty() {
        report.push_str("\nSpec entries added to the contract:\n");
        for line in added {
            report.push_str(&describe(line));
            report.push('\n');
        }
    }
    report
}

#[test]
fn generated_contract_spec_matches_golden_snapshot() {
    let wasm = wasm_path();
    let generated = canonical_snapshot(&read_spec(&wasm));
    let golden = golden_path();

    if env::var_os(UPDATE_ENV).is_some() {
        fs::write(&golden, &generated)
            .unwrap_or_else(|error| panic!("cannot write {}: {error}", golden.display()));
        eprintln!("updated golden contract spec at {}", golden.display());
        return;
    }

    let committed = fs::read_to_string(&golden).unwrap_or_else(|error| {
        panic!(
            "cannot read the golden snapshot at {}: {error}\n\
             Regenerate it deliberately with `{UPDATE_ENV}=1 cargo test -p tuition-escrow --test contract_spec_golden`.",
            golden.display()
        )
    });

    let expected = parse_snapshot(&committed);
    let actual = parse_snapshot(&generated);
    if expected != actual {
        let diff = report_diff(&expected, &actual);
        panic!(
            "the generated contract spec no longer matches {}.\n\
             This is a public interface change: confirm it is intended, then regenerate the snapshot with\n\
             `{UPDATE_ENV}=1 cargo test -p tuition-escrow --test contract_spec_golden` and review the diff.\n{diff}",
            golden.display()
        );
    }

    // Guard against a golden file that silently degraded to empty.
    assert!(
        actual.iter().any(|line| line.starts_with("function\t")),
        "the golden snapshot contains no exported functions"
    );
}

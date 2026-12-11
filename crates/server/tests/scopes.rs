//! The scope checker's table (Invariant 7 of the server security model):
//! `spec/scopes.md` lists every method and client frame against every
//! scope, is generated from the access each method declares, and covers
//! every method that has a JSON Schema in `spec/schemas/methods/`.
//!
//! To regenerate the table after adding a method or changing what one
//! needs:
//!
//! ```sh
//! BAUD_UPDATE_SCOPES=1 cargo test -p baud-server --test scopes
//! ```

#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use baud_proto::methods;
use baud_server::network::scopes;

fn spec() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec")
}

#[test]
fn checked_in_table_is_up_to_date() {
    let path = spec().join("scopes.md");
    let want = scopes::table();
    if std::env::var_os("BAUD_UPDATE_SCOPES").is_some() {
        fs::write(&path, &want).unwrap();
        return;
    }
    let have = fs::read_to_string(&path).unwrap_or_default();
    assert!(
        have == want,
        "spec/scopes.md is stale; regenerate it with\n  \
         BAUD_UPDATE_SCOPES=1 cargo test -p baud-server --test scopes"
    );
}

/// Every method with a schema file has a row in the table, and every row
/// is a method with schemas: a method can't reach the API without a
/// declared access.
#[test]
fn every_schema_has_a_row() {
    let mut with_schemas = BTreeSet::new();
    for entry in fs::read_dir(spec().join("schemas/methods")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let method = name
            .strip_suffix(".params.json")
            .or_else(|| name.strip_suffix(".result.json"))
            .unwrap_or_else(|| panic!("unexpected file {name}"));
        with_schemas.insert(method.to_owned());
    }
    let table = scopes::table();
    let in_table: BTreeSet<String> = table
        .lines()
        .filter_map(|l| l.strip_prefix("| `")?.split('`').next())
        .map(str::to_owned)
        .collect();
    assert_eq!(in_table, with_schemas);
    let declared: BTreeSet<String> = methods::all()
        .into_iter()
        .map(|m| m.name.to_owned())
        .collect();
    assert_eq!(declared, with_schemas);
    for (frame, _) in methods::DATA_PLANE {
        assert!(table.contains(&format!("| {frame} |")), "{frame}");
    }
}

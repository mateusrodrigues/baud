//! JSON Schema generation for the control plane.
//!
//! [`generate`] returns every schema file that belongs in `spec/schemas/`.
//! The `schemas` test compares them with the checked-in files and fails when
//! they differ; run it with `BAUD_UPDATE_SCHEMAS=1` to rewrite them:
//!
//! ```sh
//! BAUD_UPDATE_SCHEMAS=1 cargo test -p baud-proto --test schemas
//! ```

use std::collections::BTreeMap;

use schemars::{Schema, schema_for};

use crate::jsonrpc::{ErrorObject, Notification, Request, Response};
use crate::methods::session::{NoSpaceData, TooLargeData};
use crate::methods::{self, UnsupportedVersionData};

/// Schema files keyed by their path under `spec/schemas/`, each pretty-printed
/// with a trailing newline.
pub fn generate() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: String, schema: Schema| {
        let mut text = serde_json::to_string_pretty(&schema).expect("schema serializes");
        text.push('\n');
        files.insert(path, text);
    };

    put("jsonrpc/request.json".into(), schema_for!(Request));
    put(
        "jsonrpc/notification.json".into(),
        schema_for!(Notification),
    );
    put("jsonrpc/response.json".into(), schema_for!(Response));
    put("jsonrpc/error.json".into(), schema_for!(ErrorObject));

    put(
        "errors/unsupported_version.data.json".into(),
        schema_for!(UnsupportedVersionData),
    );
    put("errors/no_space.data.json".into(), schema_for!(NoSpaceData));
    put(
        "errors/too_large.data.json".into(),
        schema_for!(TooLargeData),
    );
    put(
        "errors/ambiguous_device.data.json".into(),
        schema_for!(methods::devices::AmbiguousDeviceData),
    );

    for m in methods::all() {
        put(
            format!("methods/{}.params.json", m.name),
            (m.params_schema)(),
        );
        put(
            format!("methods/{}.result.json", m.name),
            (m.result_schema)(),
        );
    }
    put(
        "pairing/pairing.enroll.params.json".into(),
        schema_for!(crate::pairing::EnrollParams),
    );
    put(
        "pairing/pairing.enroll.result.json".into(),
        schema_for!(crate::pairing::EnrollResult),
    );
    for n in methods::notifications() {
        put(
            format!("notifications/{}.params.json", n.name),
            (n.params_schema)(),
        );
    }
    files
}

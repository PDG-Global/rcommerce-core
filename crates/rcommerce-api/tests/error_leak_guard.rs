//! Guard: no route may build its error JSON from raw error text again.
//!
//! Checkout and saved-card consents used to answer `{"error": e.to_string()}`
//! for every failure, leaking SQL, constraint names and upstream hosts to
//! clients (redo of the external #23). Every such site now goes through
//! `routes::error_json` or `Error::into_response`, which keep client messages
//! and statuses but answer server failures with a generic message. This scan
//! fails if any route reintroduces the raw-text pattern — including in files
//! added later. The admin bundle/license routes joined in the #28 redo.

use std::path::Path;

const FORBIDDEN: &[&str] = &[
    "\"error\": e.to_string()",
    "\"error\": error.to_string()",
    "\"error\": err.to_string()",
];

fn scan(dir: &Path, offenders: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("routes dir must exist") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            scan(&path, offenders);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let src = std::fs::read_to_string(&path).expect("readable source");
            for pattern in FORBIDDEN {
                if src.contains(pattern) {
                    offenders.push(format!("{}: {}", path.display(), pattern));
                }
            }
        }
    }
}

#[test]
fn no_route_echoes_raw_error_text() {
    let routes = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes");
    let mut offenders = Vec::new();
    scan(&routes, &mut offenders);
    assert!(
        offenders.is_empty(),
        "routes must use routes::error_json (client-safe) instead of raw error text:\n{}",
        offenders.join("\n")
    );
}

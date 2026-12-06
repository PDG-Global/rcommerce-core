//! Guard: no route may build its error JSON from raw error text again.
//!
//! Checkout and saved-card consents used to answer `{"error": e.to_string()}`
//! for every failure, leaking SQL, constraint names and upstream hosts to
//! clients (redo of the external #23). Every such site now goes through
//! `routes::error_json`, which keeps client messages and statuses but answers
//! server failures with a generic message. This scan fails if any route
//! reintroduces the raw-text pattern — including in files added later.

use std::path::Path;

const FORBIDDEN: &[&str] = &[
    "\"error\": e.to_string()",
    "\"error\": error.to_string()",
    "\"error\": err.to_string()",
];

/// admin/products.rs still echoes raw error text (with status 200) — that is
/// the NEXT redo in the queue (external #28), kept out of this PR's scope.
/// When it lands, remove the entry: the test also fails if an exempted file
/// no longer contains the pattern, so the exemption cannot go stale.
const PENDING_28: &[&str] = &["admin/products.rs"];

fn scan(dir: &Path, offenders: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("routes dir must exist") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            scan(&path, offenders);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let src = std::fs::read_to_string(&path).expect("readable source");
            let exempt = PENDING_28.iter().any(|suffix| path.ends_with(suffix));
            for pattern in FORBIDDEN {
                if src.contains(pattern) && !exempt {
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

    // Exemptions must stay honest: an exempted file that no longer leaks
    // must lose its exemption (external #28 will fix admin/products.rs).
    for suffix in PENDING_28 {
        let path = routes.join(suffix);
        let src = std::fs::read_to_string(&path).expect("exempted file must exist");
        assert!(
            FORBIDDEN.iter().any(|p| src.contains(p)),
            "{} no longer needs its #28 exemption — remove it from PENDING_28",
            suffix
        );
    }
}

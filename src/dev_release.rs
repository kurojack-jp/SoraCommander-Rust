//! Local preflight for a Rust DEV checkout and its already-built Host.
use super::config_builder_package::{INVALID_PE, windows_x64_hash};
use super::{BoundaryResult, COMPONENT_NOT_FOUND, EntryKind, MAX_HASH_BYTES, ReadRoots, read_all};
use crate::release_checks::{check_launcher_path, with_rust_gates};
use serde_json::{Map, Value, json};

const MANIFEST: &str = "Cargo.toml";
const LOCK: &str = "Cargo.lock";
const LAUNCHER: &str = "tools/start-owner-readonly.cmd";
const HOST: &str = "target/debug/sora-commander-rust.exe";
const SOURCES: [&str; 6] = [MANIFEST, LOCK, LAUNCHER, "README.md", "src/main.rs", "src/lib.rs"];
const TEMPLATES: [(&str, &str); 3] = [
    (MANIFEST, include_str!("../Cargo.toml")),
    (LOCK, include_str!("../Cargo.lock")),
    (LAUNCHER, include_str!("../tools/start-owner-readonly.cmd")),
];
const TEMPLATE_LIMIT: &str = "DEV_TEMPLATE_BYTE_LIMIT";
const HOST_LIMIT: &str = "DEV_HOST_BYTE_LIMIT";

fn template_matches(data: &[u8], template: &str) -> bool {
    let Ok(data) = std::str::from_utf8(data) else { return false };
    let normalized = data.replace("\r\n", "\n");
    !normalized.contains('\r') && normalized == template.replace("\r\n", "\n")
}

pub fn inspect(checkout: &str) -> BoundaryResult<Value> {
    let roots = ReadRoots::from_args(["--read-root".to_owned(), checkout.to_owned()])?;
    let (_walk, _root) = roots.open_target(checkout, EntryKind::Directory)?;
    let mut files = std::collections::BTreeMap::new();
    let mut checks = Map::new();
    let mut record = |name: &str, passed: bool, detail: &str| {
        checks.insert(name.to_owned(), json!({
            "status": if passed { "PASS" } else { "HOLD" },
            "detail": detail,
        }));
    };
    record("windows_x64", cfg!(all(windows, target_arch = "x86_64")), "Verifier target is Windows x64.");
    record("checkout_directory", true, "Opened a guarded local directory.");
    for path in SOURCES.into_iter().chain([HOST]) {
        let absolute = format!("{checkout}\\{}", path.replace('/', "\\"));
        let present = match roots.open_target(&absolute, EntryKind::File) {
            Ok(opened) => {
                files.insert(path, opened);
                true
            }
            Err(COMPONENT_NOT_FOUND) => false,
            Err(reason) => return Err(reason),
        };
        record(&format!("file:{path}"), present, "Required ordinary checkout component.");
    }

    for ((path, expected), check) in TEMPLATES.into_iter().zip(["cargo_manifest", "cargo_lock", "owner_launcher"]) {
        let matched = match files.get(path) {
            Some((walk, file)) => match ReadRoots::read_pinned_file(
                &walk.name, file, expected.len() * 2, TEMPLATE_LIMIT, read_all,
            ) {
                Ok((data, _, _)) => template_matches(&data, expected),
                Err(TEMPLATE_LIMIT) => false,
                Err(reason) => return Err(reason),
            },
            None => false,
        };
        record(check, matched, "Matches the verifier build input after CRLF normalization.");
    }
    let launcher_path = check_launcher_path(checkout);
    record(
        "launcher_path_supported",
        launcher_path.is_ok(),
        launcher_path.err().unwrap_or("The checkout path meets the launcher character rules."),
    );
    let host_x64 = match files.get(HOST) {
        Some((walk, file)) => match ReadRoots::read_pinned_file(
            &walk.name, file, MAX_HASH_BYTES, HOST_LIMIT, windows_x64_hash,
        ) {
            Ok(_) => true,
            Err(INVALID_PE | HOST_LIMIT) => false,
            Err(reason) => return Err(reason),
        },
        None => false,
    };
    record("host_x64", host_x64, "Host has a bounded Windows x64 executable image.");

    // The files and their ancestor handles stay live while the checked index
    // provides source membership and the checkout cleanliness observation.
    let (clean, required_sources_tracked, detail) = match roots.git_dev_checkout_with_sources(checkout, &SOURCES) {
        Ok(report) if report["clean"].as_bool() == Some(true) => (
            true,
            report["required_sources_tracked"].as_bool() == Some(true),
            "Supported local Git checkout is clean.",
        ),
        Ok(report) => (
            false,
            report["required_sources_tracked"].as_bool() == Some(true),
            "Local checkout changes were observed.",
        ),
        Err(_) => (false, false, "Guarded Git observation unavailable."),
    };
    record(
        "checkout_clean",
        clean,
        detail,
    );
    record(
        "required_sources_tracked",
        required_sources_tracked,
        "All fixed source files are in the checked index.",
    );
    let passed = checks.values().all(|check| check["status"] == "PASS");
    Ok(with_rust_gates(json!({
        "scope": "READ_ONLY_DEV_CHECKOUT_PRECHECK",
        "result": if passed { "DEV_CHECKOUT_PRECHECK_PASS" } else { "DEV_CHECKOUT_PRECHECK_INCOMPLETE" },
        "checks": checks,
        "release_authorized": false,
        "product_ready": false,
        "remote_ready": false,
    })))
}

#[cfg(test)]
mod tests {
    use super::template_matches;

    #[test]
    fn template_comparison_only_normalizes_crlf() {
        assert!(template_matches(b"a\r\nb\n", "a\nb\r\n"));
        assert!(!template_matches(b"a\rb\n", "a\nb\n"));
        assert!(!template_matches(b"a\nb\nchanged\n", "a\nb\n"));
        assert!(!template_matches(b"a \nb\n", "a\nb\n"));
    }
}

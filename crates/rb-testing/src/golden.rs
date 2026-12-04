//! Golden files: a value compared with a JSON file kept beside the tests.

use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Compare `actual`, serialized to JSON, with `tests/golden/<name>.json` of
/// the package under test. The comparison is on `serde_json::Value`, so key
/// order and whitespace in the file do not matter. With `UPDATE_SNAPSHOTS=1`
/// in the environment the file is written instead.
///
/// The package is found through `CARGO_MANIFEST_DIR`, which `cargo test`
/// sets for the test process.
pub fn golden(name: &str, actual: &impl Serialize) {
    let update = std::env::var_os("UPDATE_SNAPSHOTS").is_some_and(|v| v == "1");
    check(&golden_path(name), actual, update);
}

fn golden_path(name: &str) -> PathBuf {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .expect("CARGO_MANIFEST_DIR is unset: run golden tests through cargo");
    Path::new(&manifest)
        .join("tests")
        .join("golden")
        .join(format!("{name}.json"))
}

fn check(path: &Path, actual: &impl Serialize, update: bool) {
    let actual = serde_json::to_value(actual).expect("the value serializes to JSON");
    if update {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the golden dir");
        }
        let mut text = serde_json::to_string_pretty(&actual).expect("pretty JSON");
        text.push('\n');
        std::fs::write(path, text).expect("write the golden file");
        return;
    }
    let text = std::fs::read_to_string(path).unwrap_or_else(|err| {
        panic!(
            "no golden file at {}: {err}. Run with UPDATE_SNAPSHOTS=1.",
            path.display()
        )
    });
    let expected: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("{} is not JSON: {err}", path.display()));
    assert!(
        expected == actual,
        "{} differs (UPDATE_SNAPSHOTS=1 rewrites it)\nexpected: {}\n     got: {}",
        path.display(),
        serde_json::to_string_pretty(&expected).unwrap_or_default(),
        serde_json::to_string_pretty(&actual).unwrap_or_default(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_matching_value_passes_whatever_the_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.json");
        std::fs::write(&path, r#"{ "b": 2, "a": [1, "x"] }"#).unwrap();
        check(&path, &json!({"a": [1, "x"], "b": 2}), false);
    }

    #[test]
    #[should_panic(expected = "differs")]
    fn a_different_value_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.json");
        std::fs::write(&path, r#"{"a": 1}"#).unwrap();
        check(&path, &json!({"a": 2}), false);
    }

    #[test]
    #[should_panic(expected = "no golden file")]
    fn a_missing_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        check(&dir.path().join("absent.json"), &json!(1), false);
    }

    #[test]
    fn update_writes_the_file_the_next_check_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("v.json");
        check(&path, &json!({"k": "v"}), true);
        check(&path, &json!({"k": "v"}), false);
    }

    #[test]
    fn the_file_lives_under_tests_golden_of_the_package() {
        let path = golden_path("event");
        assert!(
            path.ends_with("rb-testing/tests/golden/event.json"),
            "{path:?}"
        );
    }
}

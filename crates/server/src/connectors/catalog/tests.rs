//! Exercise independent package approval with files outside the checkout.

use std::os::unix::fs::{symlink, PermissionsExt as _};

use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

use super::*;

const DEMO: &str = include_str!("../../../../../examples/connectors/beacon/connector.json");

struct Files {
    _dir: TempDir,
    catalog: PathBuf,
    manifest: PathBuf,
    binary: PathBuf,
}

fn files() -> Files {
    let root = tempdir().unwrap();
    let directory = root.path().join("package");
    fs::create_dir(&directory).unwrap();
    let manifest = directory.join("connector.json");
    let binary = directory.join("yunta-bridge-beacon");
    fs::write(&manifest, DEMO).unwrap();
    fs::write(&binary, b"approved bytes").unwrap();
    let approval = catalog_from_directories(&[directory], "Example Labs").unwrap();
    let catalog = root.path().join("catalog.json");
    fs::write(&catalog, serde_json::to_vec(&approval).unwrap()).unwrap();
    fs::set_permissions(&catalog, fs::Permissions::from_mode(0o600)).unwrap();
    Files {
        _dir: root,
        catalog,
        manifest,
        binary,
    }
}

/// Browsing reads only approved metadata. Installation checks the exact approved bytes.
///
/// Reached by: `examples/connectors/beacon/connector.json`, `crates/cli/src/bridges.rs`
#[tokio::test]
async fn only_the_reviewed_form_and_program_enter_settings() {
    let files = files();
    let read = || load(Some(&files.catalog));
    let (manifest, package) = read().unwrap().pop().unwrap();
    assert_eq!(manifest.description.name.as_str(), "beacon");
    assert!(manifest.description.icon_png.is_some());
    let package = package.unwrap();
    assert_eq!(package.publisher, "Example Labs");
    assert_eq!(package.program().await.unwrap(), b"approved bytes");
    fs::write(&files.binary, b"changed bytes").unwrap();
    assert!(read().is_ok());
    assert!(package.program().await.is_err());
    fs::write(
        &files.manifest,
        DEMO.replace("Client secret", "Personal password"),
    )
    .unwrap();
    assert!(read().is_err());
}

#[test]
fn the_operator_owns_the_only_copy_of_the_catalog_outside_the_package() {
    let files = files();
    let path = &files.catalog;
    let alias = path.with_extension("alias");
    symlink(path, &alias).unwrap();
    assert!(load(Some(&alias)).is_err());
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load(Some(path)).is_err());
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    let copy = files.binary.with_extension("approval");
    fs::rename(path, &copy).unwrap();
    assert!(load(Some(&copy)).is_err());
    fs::hard_link(&copy, path).unwrap();
    assert!(load(Some(path)).is_err());
}

#[test]
fn the_package_cannot_replace_a_builtin_or_supply_host_configuration() {
    let original: Value = serde_json::from_str(DEMO).unwrap();
    let first = bundled().unwrap().remove(0).0.description;
    let files = files();
    let dir = files.manifest.parent().unwrap();
    let prepare = || catalog_from_directories(&[dir.into()], "Example Labs");
    fs::copy(
        &files.binary,
        dir.join(format!("yunta-bridge-{}", first.name)),
    )
    .unwrap();
    for (field, value) in [
        ("name", json!(first.name)),
        ("title", json!(first.title.to_uppercase())),
        ("format", json!("unknown")),
        ("program_version", json!("one\ntwo")),
        ("publisher", json!("Author")),
        ("command", json!("tool")),
        ("api_env", json!("HOME")),
        ("icon_png", json!("https://example.invalid/icon.png")),
        ("help", json!("javascript:void(0)")),
        ("binding", json!({"variable":"PATH", "fact":"project"})),
        ("headers", json!(["authorization"])),
        ("headers", json!(["cookie"])),
        ("headers", json!(["x-forwarded-proto"])),
        ("endpoints", json!([{"label":"Hook","path":"/../rpc"}])),
        ("authentication", json!("authorization_code")),
        ("signature_key", json!("BEACON_CLIENT_ID")),
        (
            "options",
            json!([original["options"][0], original["options"][0]]),
        ),
        (
            "options",
            json!([{
                "key":"events","label":"Events","hint":"Choose deliveries.",
                "control":{"kind":"select","default":"missing","choices":[
                    {"value":"a","label":"One"},{"value":"b","label":"Two"}]}
            }]),
        ),
        ("per_source", json!(true)),
    ] {
        let mut data = original.clone();
        data[field] = value;
        fs::write(&files.manifest, data.to_string()).unwrap();
        assert!(prepare().is_err(), "{field}");
    }
    fs::write(&files.manifest, DEMO).unwrap();
    assert!(catalog_from_directories(&[dir.into(), dir.into()], "Example Labs").is_err());
    assert!(catalog_from_directories(&[dir.into()], "Yunta").is_err());
    assert!(prepare().is_ok());
}

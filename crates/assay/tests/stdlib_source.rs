//! `stdlib_source` answers with the module `require` would load from the
//! binary, and with nothing for any other name.

mod common;

use assay::lua::stdlib_source;
use std::path::Path;

fn module_files(dir: &Path, prefix: &str, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
        if path.is_dir() {
            module_files(&path, &format!("{prefix}.{stem}"), found);
        } else if path.extension().is_some_and(|e| e == "lua") {
            let name = if stem == "init" {
                prefix.to_string()
            } else {
                format!("{prefix}.{stem}")
            };
            found.push((name, std::fs::read_to_string(&path).unwrap()));
        }
    }
}

#[tokio::test]
async fn every_built_in_module_has_the_source_require_loads() {
    let mut modules = Vec::new();
    let stdlib = Path::new(env!("CARGO_MANIFEST_DIR")).join("stdlib");
    module_files(&stdlib, "assay", &mut modules);
    for name in ["assay.url", "assay.ory.kratos", "assay.eval"] {
        assert!(modules.iter().any(|(found, _)| found == name), "{name}");
    }
    for (name, text) in modules {
        assert_eq!(stdlib_source(&name), Some(text.as_str()), "{name}");
        common::run_lua(&format!("require(\"{name}\")"))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

#[test]
fn unknown_names_and_path_tricks_have_no_source() {
    let absolute = format!("{}/stdlib/url.lua", env!("CARGO_MANIFEST_DIR"));
    for name in [
        "assay.no_such_module",
        "assay.",
        "assay",
        "url",
        "url.lua",
        "assay.url.lua",
        "assay..url",
        "assay.ory..kratos",
        "assay...url",
        "assay.../url",
        "assay.ory/kratos",
        "assay.ory\\kratos",
        "assay./url",
        "assay.ory.kratos/",
        "../stdlib/url.lua",
        "/etc/passwd",
        absolute.as_str(),
    ] {
        assert_eq!(stdlib_source(name), None, "{name}");
    }
}

#[tokio::test]
async fn a_module_that_exists_only_on_disk_has_no_source() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("only_on_disk.lua"), "return {}").unwrap();
    let vm = common::create_vm_with_lib_path(dir.path().to_str().unwrap());
    vm.load("require(\"assay.only_on_disk\")")
        .exec_async()
        .await
        .unwrap();
    assert_eq!(stdlib_source("assay.only_on_disk"), None);
}

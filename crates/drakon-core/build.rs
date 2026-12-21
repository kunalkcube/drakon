//! Turns `assets/model-metadata.json` into two sorted tables that are searched in place. Parsed as JSON, the catalog
//! would take 13 MB of memory and 18 ms at every start, for the few entries a session asks about.

use std::path::Path;

use serde_json::Value;

const CATALOG: &str = "../../assets/model-metadata.json";

/// One "key<TAB>value" line for each entry, sorted by key. Only a key may hold a tab; neither may hold a newline.
fn write_table(path: &Path, mut lines: Vec<(String, String)>) {
    lines.sort();
    let mut table = String::new();
    for (key, value) in lines {
        assert!(!key.contains('\n') && !value.contains(['\n', '\t']), "{key:?}");
        table.push_str(&format!("{key}\t{value}\n"));
    }
    std::fs::write(path, table).expect("the table is written");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={CATALOG}");
    let raw = std::fs::read_to_string(CATALOG).expect("the model catalog is readable");
    let catalog: Value = serde_json::from_str(&raw).expect("the model catalog is JSON");
    let object = |value: &Value| value.as_object().expect("the model catalog has objects here").clone();
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");

    let models = object(&catalog["models"]);
    let models = models.iter().map(|(name, info)| (name.clone(), info.to_string()));
    write_table(&Path::new(&out).join("models.txt"), models.collect());

    let mut efforts = Vec::new();
    for (service, models) in object(&catalog["efforts"]) {
        for (model, levels) in object(&models) {
            let levels = levels.as_str().expect("levels are a string").to_string();
            efforts.push((format!("{service}\t{model}"), levels));
        }
    }
    write_table(&Path::new(&out).join("efforts.txt"), efforts);
}

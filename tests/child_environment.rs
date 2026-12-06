use std::{fs, path::Path};

fn has_raw_constructor(text: &str) -> bool {
    std::iter::once("Command")
        .chain(text.split("Command as ").skip(1).map(|s| {
            s.split(|c: char| !c.is_alphanumeric() && c != '_')
                .next()
                .unwrap_or("")
        }))
        .any(|name| !name.is_empty() && text.contains(&format!("{name}::new(")))
}

fn inspect(path: &Path, failures: &mut Vec<String>) {
    for entry in fs::read_dir(path).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            inspect(&path, failures);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && !path.ends_with("mdv/src/process.rs")
            && has_raw_constructor(&fs::read_to_string(&path).unwrap())
        {
            failures.push(path.display().to_string());
        }
    }
}

#[test]
fn every_runtime_child_uses_the_transport_clean_constructor() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut failures = vec![];
    for directory in ["src", "crates/mdv/src", "crates/mdweb/src"] {
        inspect(&root.join(directory), &mut failures);
    }
    assert!(
        failures.is_empty(),
        "use the shared child_command constructor: {failures:?}"
    );
}

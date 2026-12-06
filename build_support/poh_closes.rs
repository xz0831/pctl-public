use std::{fs, path::Path};

fn forbidden(file: &str, source: &str) -> Vec<String> {
    let mut function = String::new();
    let mut violations = Vec::new();
    for (index, line) in source.lines().enumerate() {
        if line.starts_with("#[cfg(test)]") {
            break;
        }
        let code = line.trim_start();
        if code.starts_with("//") {
            continue;
        }
        if let Some(at) = code.find("fn ") {
            function = code[at + 3..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
        }
        for method in ["\"pane.close\"", "\"tab.close\"", "\"workspace.close\""] {
            if code.contains(method) && !(file == "mod.rs" && function == "close") {
                violations.push(format!("{file}:{} fn {function}: {method}", index + 1));
            }
        }
    }
    violations
}

pub fn check(root: &Path) {
    let directory = root.join("src/poh");
    let mut paths = vec![directory.clone()];
    let mut violations = Vec::new();
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(
                fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let file = path.strip_prefix(&directory).unwrap().to_string_lossy();
            violations.extend(forbidden(&file, &fs::read_to_string(&path).unwrap()));
        }
    }
    assert!(
        violations.is_empty(),
        "POH may close panes, tabs or workspaces only in the explicit session close verb; retain failed starts and print their close command:\n{}",
        violations.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_scan_rejects_automatic_close_in_every_module() {
        for method in ["pane.close", "tab.close", "workspace.close"] {
            let source = format!("fn recover() {{\n client.rpc(\"{method}\", params)?;\n}}");
            assert_eq!(forbidden("mod.rs", &source).len(), 1);
            let source = source.replace("recover", "close");
            assert!(forbidden("mod.rs", &source).is_empty());
            assert_eq!(forbidden("reconcile.rs", &source).len(), 1);
        }
    }
}

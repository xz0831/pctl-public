use std::{fs, path::Path};

fn allowed(source: &str) -> bool {
    source.match_indices("crate::").all(|(offset, _)| {
        let path = &source[offset + "crate::".len()..];
        path.starts_with("validate_name(")
            || path.starts_with("tell::ensure_empty_composer(")
            || path.starts_with("foreground::kernel_birth(")
            || path.starts_with("conversation::mask(")
    }) && !source.contains("pctl::")
}
fn check(dir: &Path) {
    for file in fs::read_dir(dir).unwrap() {
        let file = file.unwrap().path();
        if file.is_dir() {
            check(&file);
        } else if file.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&file).unwrap();
            assert!(
                allowed(&source),
                "POH may reuse only the name validator, send guard, kernel start stamp and secret masker: {}",
                file.display()
            );
            assert!(
                !source.contains("extern crate"),
                "no alias around the import boundary"
            );
        }
    }
}
#[test]
fn poh_has_no_tmux_world_imports() {
    check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/poh"));
}
#[test]
fn import_guard_rejects_direct_and_grouped_world_imports() {
    for bad in [
        "use crate::Core;",
        "crate::session::screen_status();",
        "use crate::{Core, tmux};",
        "pctl::app::run();",
        "crate::conversation::read();",
        "crate::tell::flush_herdr_messages();",
    ] {
        assert!(!allowed(bad), "{bad}");
    }
}

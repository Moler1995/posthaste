//! Test-only guard: view code never encodes or writes a persisted document.
//!
//! The `app.rs` scan covers the handler path; this one covers the views. Views
//! may write the bytes the user asked to save to a destination they chose (the
//! body save dialog), but a workspace, session, or preferences document must
//! travel through the background writer instead.

#[cfg(test)]
mod guard {
    use std::path::{Path, PathBuf};

    /// The functions allowed to write a user-chosen file directly.
    const USER_CHOSEN_WRITES: &[&str] = &["save_body", "save_body_to_downloads"];

    fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("a view directory") {
            let path = entry.expect("a view entry").path();
            if path.is_dir() {
                collect(&path, files);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }

    /// The function a production line declares, for the calls inside it.
    fn declared_function(line: &str) -> Option<&str> {
        let trimmed = line.trim_start();
        let declaration = trimmed
            .strip_prefix("pub(crate) ")
            .or_else(|| trimmed.strip_prefix("pub(super) "))
            .or_else(|| trimmed.strip_prefix("pub "))
            .unwrap_or(trimmed);
        let declaration = declaration
            .strip_prefix("async ")
            .or_else(|| declaration.strip_prefix("const "))
            .or_else(|| declaration.strip_prefix("unsafe "))
            .unwrap_or(declaration);
        let rest = declaration.strip_prefix("fn ")?;
        Some(
            rest.split(|character: char| !(character.is_alphanumeric() || character == '_'))
                .next()
                .unwrap_or(""),
        )
    }

    #[test]
    fn views_never_encode_or_write_a_persisted_document() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
        let mut files = Vec::new();
        collect(&root, &mut files);
        assert!(!files.is_empty(), "the scan found the view sources");

        for file in files {
            let source = std::fs::read_to_string(&file).expect("a view source");
            // Test modules may write whatever they need; only production runs
            // are scanned. Every view file keeps its test module at the end.
            // Normalize line endings first: on Windows the checkout is CRLF and
            // the marker would never match, scanning tests as production code.
            let source = source.replace("\r\n", "\n");
            let production = source.split("#[cfg(test)]\nmod ").next().unwrap_or("");
            let name = file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("?");

            for forbidden in [
                "serde_json::to_vec",
                "write_document_atomic",
                "persist_bytes_atomic",
            ] {
                assert!(
                    !production.contains(forbidden),
                    "{name} must not call {forbidden}; hand the payload to the writer"
                );
            }

            let mut current = "";
            for line in production.lines() {
                if let Some(function) = declared_function(line) {
                    current = function;
                }
                if line.contains("std::fs::write") && !USER_CHOSEN_WRITES.contains(&current) {
                    panic!(
                        "{name}: std::fs::write in `{current}` — only a user-chosen save may write directly"
                    );
                }
                assert!(
                    !line.contains("std::fs::remove_file"),
                    "{name} must not remove files through a view"
                );
            }
        }
    }
}

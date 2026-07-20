//! Output-path derivation and overwrite policy, shared by every command.

use std::path::{Path, PathBuf};

use crate::error::{NormalizeError, Result};

/// How derived output files are named.
pub struct OutputNaming<'a> {
    /// Appended to the input stem (default "_normalized"; may be empty).
    pub suffix: &'a str,
    /// Output extension WITHOUT the dot. Always the requested output
    /// format's extension — never copied from the input: the pipeline
    /// produces RGBA and e.g. RGBA JPEG cannot be encoded, which used to
    /// fail after the whole pipeline had run.
    pub extension: &'a str,
}

impl Default for OutputNaming<'_> {
    fn default() -> Self {
        Self {
            suffix: "_normalized",
            extension: "png",
        }
    }
}

/// Derive an output path: `<stem><suffix>.<extension>`, placed in
/// `output_dir` when given, else next to the input.
pub fn derive_output_path(
    input: &Path,
    output_dir: Option<&Path>,
    naming: &OutputNaming,
) -> PathBuf {
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let filename = format!("{}{}.{}", stem, naming.suffix, naming.extension);
    match output_dir {
        Some(dir) => dir.join(filename),
        None => input.with_file_name(filename),
    }
}

/// The one overwrite check: error unless the path is free or overwrite is on.
pub fn check_writable(path: &Path, overwrite: bool) -> Result<()> {
    if path.exists() && !overwrite {
        return Err(NormalizeError::OutputExists(path.to_path_buf()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extension_never_copied_from_input() {
        let out = derive_output_path(Path::new("photos/cat.jpg"), None, &OutputNaming::default());
        assert_eq!(out, PathBuf::from("photos/cat_normalized.png"));
    }

    #[test]
    fn test_output_dir_and_custom_suffix() {
        let naming = OutputNaming {
            suffix: "",
            extension: "webp",
        };
        let out = derive_output_path(Path::new("a/b/x.png"), Some(Path::new("out")), &naming);
        assert_eq!(out, PathBuf::from("out/x.webp"));
    }

    #[test]
    fn test_check_writable() {
        assert!(check_writable(Path::new("/definitely/not/there.png"), false).is_ok());
        let f = std::env::temp_dir().join("np_check_writable_test.png");
        std::fs::write(&f, b"x").unwrap();
        assert!(matches!(
            check_writable(&f, false),
            Err(NormalizeError::OutputExists(_))
        ));
        assert!(check_writable(&f, true).is_ok());
        let _ = std::fs::remove_file(&f);
    }
}

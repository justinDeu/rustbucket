use std::path::Path;

pub fn path_inside(canonical: &Path, root: &Path) -> bool {
    canonical.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_path_is_inside_a_root_only_below_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("root");
        assert!(path_inside(&dir.path().join("subdir/file.txt"), dir.path()));
        assert!(!path_inside(&dir.path().join("sibling/file.txt"), &root));
        assert!(!path_inside(dir.path(), &dir.path().join("deep/root")));
    }
}

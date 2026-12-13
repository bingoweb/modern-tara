//! Write a starter GitHub Actions workflow for this release.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

const WORKFLOW: &str = ".github/workflows/modern-tara.yml";
const CONTENT: &str = concat!(
    "name: modern-tara\n",
    "on:\n",
    "  pull_request:\n",
    "permissions:\n",
    "  contents: read\n",
    "jobs:\n",
    "  modern-tara:\n",
    "    runs-on: ubuntu-24.04\n",
    "    steps:\n",
    "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n",
    "        with:\n",
    "          fetch-depth: 0\n",
    "          persist-credentials: false\n",
    "      - uses: bingoweb/modern-tara@v",
    env!("CARGO_PKG_VERSION"),
    "\n",
);

pub fn run(repo: &Path, force: bool) -> Result<i32, String> {
    if !repo.is_dir() {
        crate::note(&format!("modern-tara: --repo {} is not a directory\n", repo.display()));
        return Ok(2);
    }
    let path = repo.join(WORKFLOW);
    let parent = repo.join(".github/workflows");
    fs::create_dir_all(&parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    let mut file = match OpenOptions::new().write(true).create_new(!force).create(force).truncate(force).open(&path) {
        Ok(file) => file,
        Err(e) if !force && e.kind() == ErrorKind::AlreadyExists => {
            crate::note("modern-tara: .github/workflows/modern-tara.yml already exists; --force overwrites it\n");
            return Ok(2);
        }
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    file.write_all(CONTENT.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    crate::write_stdout("modern-tara: wrote .github/workflows/modern-tara.yml\n")?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copy::TempRoot;

    #[test]
    fn writes_exact_workflow_for_current_version() {
        let repo = TempRoot::create().unwrap();
        let expected = format!(
            "name: modern-tara\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  modern-tara:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n        with:\n          fetch-depth: 0\n          persist-credentials: false\n      - uses: bingoweb/modern-tara@v{}\n",
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(run(repo.path(), false).unwrap(), 0);
        assert_eq!(fs::read(repo.path().join(WORKFLOW)).unwrap(), expected.as_bytes());
    }

    #[test]
    fn second_run_without_force_preserves_bytes() {
        let repo = TempRoot::create().unwrap();
        assert_eq!(run(repo.path(), false).unwrap(), 0);
        let path = repo.path().join(WORKFLOW);
        let original = b"# existing workflow\r\n";
        fs::write(&path, original).unwrap();
        assert_eq!(run(repo.path(), false).unwrap(), 2);
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn force_rewrites_existing_workflow() {
        let repo = TempRoot::create().unwrap();
        assert_eq!(run(repo.path(), false).unwrap(), 0);
        let path = repo.path().join(WORKFLOW);
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"# old workflow\n").unwrap();
        assert_eq!(run(repo.path(), true).unwrap(), 0);
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn missing_repo_is_refused() {
        let root = TempRoot::create().unwrap();
        let missing = root.path().join("missing");
        assert_eq!(run(&missing, false).unwrap(), 2);
        assert!(!missing.exists());
    }
}

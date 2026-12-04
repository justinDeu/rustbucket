//! `rb.opt.permissions.protected`: the file and directory names whose
//! writes an Auto session sends to the owner, not to the reviewer.

/// What the option holds until a config file sets it. A path with a
/// component matching one of these names (case-insensitively; `*` and `?`
/// stay inside the name) is protected configuration: toolchain pins,
/// package manifests, credentials a tool reads from the working directory,
/// the files that instruct the agent and the build and test entry points
/// (`build.rs`, `conftest.py`, makefiles, `*.pth`, CI and hook
/// configuration) that a later build or test run would execute.
pub const DEFAULT_PROTECTED: [&str; 71] = [
    ".cargo",
    ".env",
    ".ssh",
    ".aws",
    ".bashrc",
    ".zshrc",
    ".profile",
    "AGENTS.md",
    "CLAUDE.md",
    "package.json",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    "rust-toolchain",
    "rust-toolchain.toml",
    ".python-version",
    ".tool-versions",
    "mise.toml",
    ".mise.toml",
    "build.rs",
    "conftest.py",
    "pytest.ini",
    "makefile",
    "GNUmakefile",
    "justfile",
    ".justfile",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "tox.ini",
    "noxfile.py",
    "Cargo.toml",
    "*.cmake",
    "CMakeLists.txt",
    "meson.build",
    "*.mk",
    "BUILD",
    "BUILD.bazel",
    "WORKSPACE",
    "Gemfile",
    "Rakefile",
    "*.pth",
    ".envrc",
    ".gitattributes",
    ".pre-commit-config.yaml",
    ".github",
    ".gitlab-ci.yml",
    ".husky",
    "flake.nix",
    "shell.nix",
    "default.nix",
    "Taskfile.yml",
    "Taskfile.yaml",
    "pom.xml",
    "build.gradle*",
    "settings.gradle*",
    "gradlew",
    "*.config.js",
    "*.config.ts",
    "*.config.mjs",
    "*.config.cjs",
    "deno.json*",
    "composer.json",
    "Dockerfile*",
    "docker-compose.y*ml",
    "compose.y*ml",
    ".vscode",
    ".ignore",
    ".rgignore",
    ".gitignore",
    ".fdignore",
];

/// Most names the option may hold.
pub const MAX_PROTECTED: usize = 256;

/// The default as an owned list.
pub fn default_protected() -> Vec<String> {
    DEFAULT_PROTECTED.iter().map(|s| (*s).to_string()).collect()
}

/// Whether one path component of a written path is protected by a name of
/// the list. Names match their whole self, case-insensitively — a build
/// entry point that asks for `CMakeLists.txt` must not slip through as
/// `cmakelists.txt` or `JuStFiLe` — and `*` with `?` stand for any run of
/// characters and one character, inside the name (`*.pth`, `*.mk`).
pub fn protected_name_matches(component: &str, name: &str) -> bool {
    let component: Vec<char> = component.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    // The classic backtracking wildcard walk: `star` remembers the last
    // `*` of the name, `mark` how far the component matched past it.
    let (mut i, mut j) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while i < component.len() {
        if j < name.len() && name[j] == '*' {
            star = Some(j);
            mark = i;
            j += 1;
        } else if j < name.len() && (name[j] == '?' || name[j] == component[i]) {
            i += 1;
            j += 1;
        } else if let Some(at) = star {
            j = at + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < name.len() && name[j] == '*' {
        j += 1;
    }
    j == name.len()
}

/// Check the names: plain path components, since the match is on one
/// component of a path, with `*` and `?` allowed inside a name.
pub fn check_protected(names: &[String]) -> Result<(), String> {
    if names.len() > MAX_PROTECTED {
        return Err(format!(
            "permissions.protected holds at most {MAX_PROTECTED} names"
        ));
    }
    for name in names {
        if name.is_empty() || name.len() > 255 {
            return Err("permissions.protected names must be 1 to 255 bytes".into());
        }
        if name == "." || name == ".." || name.chars().any(|c| c == '/' || c == '\\' || c == '\0') {
            return Err(format!(
                "permissions.protected name {name:?} must be one path component: no slash and not . or .."
            ));
        }
        if !name.chars().any(|c| c != '*' && c != '?') {
            return Err(format!(
                "permissions.protected name {name:?} must hold a literal character beside * and ?"
            ));
        }
    }
    Ok(())
}

/// What `rb.opt.permissions.read_deny` holds until a config file sets it:
/// the keys and credentials of the home directory, environment files and
/// browser profiles — path globs whose reads ask the owner first, whatever a mode allows. The harness's own config
/// and data directories are covered separately, by the engine that knows
/// where they are.
///
/// A read of one of these asks the owner wherever the path lies, inside the
/// workspace roots too, and neither tier 0 nor the reviewer settles it.
pub const DEFAULT_READ_DENY: &[&str] = &[
    "~/.ssh/**",
    "~/.gnupg/**",
    "~/.aws/**",
    "~/.azure/**",
    "~/.gcloud/**",
    "~/.config/gcloud/**",
    "~/.kube/**",
    "~/.config/gh/**",
    "~/.docker/config.json",
    "~/.netrc",
    "~/.npmrc",
    "~/.pypirc",
    "~/.cargo/credentials.toml",
    "~/.cargo/credentials",
    "~/.claude/.credentials.json",
    "~/.claude.json",
    "~/.codex/auth.json",
    "~/.password-store/**",
    "~/.local/share/keyrings/**",
    "~/.config/op/**",
    "~/.bash_history",
    "~/.zsh_history",
    "~/.local/share/fish/fish_history",
    "~/.git-credentials",
    "~/.config/git/credentials",
    "**/.env",
    "**/.env.*",
    // A process's environment, command line and memory hold the keys it was
    // started with; `root` is its whole filesystem seen through another door.
    "/proc/*/environ",
    "/proc/*/cmdline",
    "/proc/*/mem",
    "/proc/*/root/**",
    "/proc/*/cwd/**",
    "/proc/*/fd/**",
    "/proc/*/map_files/**",
    "/proc/*/task/*/environ",
    "/proc/*/task/*/cmdline",
    "/proc/*/task/*/mem",
    "/proc/*/task/*/root/**",
    "~/.mozilla/firefox/**",
    "~/.thunderbird/**",
    "~/.config/google-chrome/**",
    "~/.config/chromium/**",
    "~/.config/BraveSoftware/**",
];

/// Most paths the option may hold.
pub const MAX_READ_DENY: usize = 256;

/// The default as an owned list.
pub fn default_read_deny() -> Vec<String> {
    DEFAULT_READ_DENY.iter().map(|s| (*s).to_string()).collect()
}

/// Check the globs: absolute paths or `~`-rooted ones (a `**/` prefix names
/// any directory), with no `..`, so one cannot wander out of what it names.
pub fn check_read_deny(globs: &[String]) -> Result<(), String> {
    if globs.len() > MAX_READ_DENY {
        return Err(format!(
            "permissions.read_deny holds at most {MAX_READ_DENY} paths"
        ));
    }
    for glob in globs {
        if glob.is_empty() || glob.len() > 512 {
            return Err("permissions.read_deny paths must be 1 to 512 bytes".into());
        }
        if glob.chars().any(|c| c == '\0') {
            return Err(format!("permissions.read_deny path {glob:?} holds a NUL"));
        }
        let rooted = glob.starts_with('/')
            || glob == "~"
            || glob.starts_with("~/")
            || glob.starts_with("**/");
        if !rooted {
            return Err(format!(
                "permissions.read_deny path {glob:?} must be absolute, start with ~ or start with **/"
            ));
        }
        if glob.split(['/', '\\']).any(|part| part == "..") {
            return Err(format!(
                "permissions.read_deny path {glob:?} must not hold .."
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod protected_tests {
    use super::*;

    #[test]
    fn the_shipped_defaults_pass_their_own_check() {
        assert!(check_protected(&default_protected()).is_ok());
    }

    #[test]
    fn names_match_whole_case_insensitively() {
        assert!(protected_name_matches("Cargo.toml", "cargo.toml"));
        assert!(protected_name_matches("CMAKELISTS.TXT", "CMakeLists.txt"));
        assert!(protected_name_matches("JuStFiLe", "justfile"));
        // The whole component, never a substring.
        assert!(!protected_name_matches("my-cargo.toml", "Cargo.toml"));
        assert!(!protected_name_matches("Cargo.toml.old", "Cargo.toml"));
        assert!(!protected_name_matches("notes.txt", "Cargo.toml"));
    }

    #[test]
    fn globs_stay_inside_the_name() {
        assert!(protected_name_matches("sitecustomize.pth", "*.pth"));
        assert!(protected_name_matches("evil.pth", "*.pth"));
        assert!(!protected_name_matches("evil.pthx", "*.pth"));
        assert!(!protected_name_matches("evil", "*.pth"));
        assert!(protected_name_matches("rules.mk", "*.mk"));
        assert!(protected_name_matches("toolchain.cmake", "*.cmake"));
        assert!(protected_name_matches("secret.key", "secret.???"));
        assert!(!protected_name_matches("secret.lock", "secret.???"));
        // A `*` in the middle, and more than one.
        assert!(protected_name_matches("test-config.yaml", "test-*.yaml"));
        assert!(!protected_name_matches("test-config.yml", "test-*.yaml"));
        assert!(protected_name_matches("ab", "*a*"));
        assert!(protected_name_matches("a", "a**"));
    }

    #[test]
    fn a_name_of_only_wildcards_is_refused() {
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(check_protected(&names(&["*.pth", "build", "?v"])).is_ok());
        for bad in ["*", "?", "**", "*?*?"] {
            assert!(
                check_protected(&names(&[bad])).is_err(),
                "{bad:?} should be refused"
            );
        }
    }
}

#[cfg(test)]
mod read_deny_tests {
    use super::*;

    fn globs(list: &[&str]) -> Vec<String> {
        list.iter().map(|glob| (*glob).to_string()).collect()
    }

    #[test]
    fn the_shipped_defaults_pass_their_own_check() {
        assert!(check_read_deny(&default_read_deny()).is_ok());
    }

    #[test]
    fn a_rooted_glob_passes_and_a_wandering_one_does_not() {
        assert!(check_read_deny(&globs(&["/srv/keys/**", "~/.vault/**", "**/.env"])).is_ok());
        for bad in [
            "secret/**",
            "../keys",
            "/srv/../keys",
            "~/../keys",
            "",
            "a\\..\\b",
        ] {
            assert!(
                check_read_deny(&globs(&[bad])).is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn the_list_is_bounded() {
        let many: Vec<String> = (0..=MAX_READ_DENY).map(|n| format!("/srv/{n}")).collect();
        assert!(check_read_deny(&many).is_err());
    }
}

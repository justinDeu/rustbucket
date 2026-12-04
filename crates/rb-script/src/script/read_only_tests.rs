//! The read-only shell catalog (`runtime/permissions/lua/rb/permissions/read_only_shell.lua`)
//! judged through the real engine in the stock modes.
//!
//! Only `plan` mode consults the catalog: it runs read-only commands and
//! denies every other shell call. `regular` mode asks before every shell
//! call, read-only or not. The property under test is one-sided: every
//! command in the "not read-only" lists must be denied in `plan`. A miss in
//! the other direction costs a prompt; a miss in this one runs a command
//! nobody approved.

use rb_tools::Tool;
use rb_tools::permissions::request::build_permission_request;
use rb_tools::permissions::shell::analyze_shell_command;
use rb_tools::permissions::{PermissionEffect, PermissionEngine};
use rb_tools::shell::ShellTool;
use serde_json::json;
use std::path::Path;

struct Harness {
    engine: PermissionEngine,
    shell: ShellTool,
}

impl Harness {
    fn new() -> Self {
        Self {
            engine: crate::script::test_support::bundled_engine().1,
            shell: ShellTool::new(),
        }
    }

    fn effect(&self, command: &str, mode: &str) -> PermissionEffect {
        let request = build_permission_request(
            "session",
            mode,
            self.shell.descriptor(),
            &json!({ "command": command }),
            Path::new("/tmp/project"),
            &rb_tools::scope::ScopeRoots::new(Path::new("/tmp/project"), &[], None),
        )
        .expect("permission request");
        self.engine
            .evaluate(request, mode)
            .expect("evaluate")
            .effect
    }
}

/// Every command is allowed in `plan`. `regular` asks all the same.
fn assert_read_only(commands: &[&str]) {
    let harness = Harness::new();
    for command in commands {
        assert_eq!(
            harness.effect(command, "regular"),
            PermissionEffect::Ask,
            "regular mode asks before every shell command, {command:?} included"
        );
        assert_eq!(
            harness.effect(command, "plan"),
            PermissionEffect::Allow,
            "plan mode should allow {command:?}"
        );
    }
}

/// Every command asks in `regular` and is denied in `plan`.
fn assert_not_read_only(commands: &[&str]) {
    let harness = Harness::new();
    for command in commands {
        assert_eq!(
            harness.effect(command, "regular"),
            PermissionEffect::Ask,
            "regular mode must ask before {command:?}"
        );
        assert_eq!(
            harness.effect(command, "plan"),
            PermissionEffect::Deny,
            "plan mode must deny {command:?}"
        );
    }
}

/// Every command is plain text the catalog can judge: no glob, substitution
/// or other syntax that makes the line opaque and denied before any argument
/// filter looks at it. A test that skips this can pass for the wrong reason.
fn assert_catalog_judges(commands: &[&str]) {
    for command in commands {
        let facts = analyze_shell_command(command);
        assert!(
            !facts.commands.is_empty() && facts.commands.iter().all(|c| !c.has_glob),
            "{command:?} is opaque to the catalog, so a test of it proves nothing"
        );
    }
}

// ── what runs without asking ────────────────────────────────────────────────

#[test]
fn inspection_commands_are_read_only() {
    assert_read_only(&[
        "ls",
        "ls -la src",
        "ls *.rs",
        "pwd",
        "cat Cargo.toml",
        "head -n 20 src/main.rs",
        "tail -5 log.txt",
        "wc -l src/main.rs",
        "stat Cargo.toml",
        "file Cargo.toml",
        "tree -L 2",
        "du -sh .",
        "df -h",
        "basename src/main.rs",
        "realpath .",
        "whoami",
        "id",
        "uname -a",
        "which cargo",
        "hostname",
        "df --human-readable",
        "date",
        "date +%s",
        "date -u",
        "date --iso-8601=seconds",
        "test -f Cargo.toml",
        "[ -d src ]",
    ]);
}

#[test]
fn search_commands_are_read_only() {
    assert_read_only(&[
        "rg foo",
        "rg --version",
        "rg -n 'fn main' src",
        "rg --files",
        r#"rg "impl .* for$" src"#,
        "grep -rn foo src",
        "grep -c x file",
        "find . -name '*.rs'",
        "find . -type f -newer Cargo.toml",
        "find src -maxdepth 2 -name mod.rs -print",
        "find . -mtime -7 -size +10k",
        r"find . \( -name a -o -name b \) -print",
        "find . -type f -not -path './target/*'",
        "find . -newermt 2026-01-01 -ls",
        "fd -e rs",
    ]);
}

#[test]
fn text_filters_are_read_only() {
    assert_read_only(&[
        "jq .name package.json",
        "sort names.txt",
        "sort -rn",
        "uniq -c",
        "cut -d: -f1 /etc/passwd",
        "tr a-z A-Z",
        "nl src/main.rs",
        "diff a.txt b.txt",
        "sha256sum Cargo.lock",
    ]);
}

#[test]
fn git_inspection_is_read_only() {
    assert_read_only(&[
        "git status",
        "git status --porcelain",
        "git log --oneline -5",
        "git --no-pager log -3",
        "git log HEAD@{1} -1",
        "git diff",
        "git diff --stat HEAD~1",
        "git --no-pager diff --name-only",
        "git show HEAD:Cargo.toml",
        "git blame src/main.rs",
        "git branch",
        "git branch -a",
        "git branch -vv",
        "git branch --show-current",
        "git branch --merged",
        "git branch --contains=HEAD",
        "git tag",
        "git tag -l",
        "git tag --sort=-creatordate",
        "git remote",
        "git remote -v",
        "git remote get-url origin",
        "git remote show -n origin",
        "git rev-parse HEAD",
        "git rev-parse --abbrev-ref HEAD",
        "git rev-list --count HEAD",
        "git ls-files",
        "git ls-tree -r HEAD",
        "git cat-file -p HEAD",
        "git describe --tags",
        "git merge-base main HEAD",
        "git config --get user.name",
        "git config --list",
        "git config get user.name",
        "git stash list",
        "git stash show -p stash@{0}",
        "git reflog",
        "git reflog show --oneline",
        "git worktree list",
        "git grep -n foo",
        "git shortlog -sn",
        "git --version",
    ]);
}

#[test]
fn lists_and_pipelines_of_read_only_commands_are_read_only() {
    assert_read_only(&[
        "git status && git diff",
        "git log --oneline | head -20",
        "rg -l foo | wc -l",
        "ls -la | grep rs | sort | uniq -c",
        "cat a.txt; cat b.txt",
        "git diff --stat | tail -1",
        "find . -name '*.rs' | wc -l",
        "ls\npwd",
        "git status\n",
        "[ -f Cargo.lock ] && wc -l Cargo.lock",
        "ls missing || ls .",
    ]);
}

#[test]
fn discarded_output_and_input_redirection_stay_read_only() {
    assert_read_only(&[
        "ls nope 2>/dev/null",
        "git status 2>&1 | head",
        "find . -name x 2>/dev/null | head -3",
        "rg foo >/dev/null",
        "wc -l < Cargo.toml",
        "ls &>/dev/null",
    ]);
}

// ── find ────────────────────────────────────────────────────────────────────

#[test]
fn find_actions_that_delete_run_or_write_are_not_read_only() {
    assert_not_read_only(&[
        "find . -delete",
        "find . -name '*.tmp' -delete",
        "find . -name x -o -delete",
        "find . -exec rm {} ;",
        r"find . -exec rm {} \;",
        "find . -exec rm {} +",
        "find . -type f -execdir rm {} +",
        r"find . -ok rm {} \;",
        r"find . -okdir rm {} \;",
        "find . -fprint out.txt",
        "find . -fprint0 out.txt",
        "find . -fprintf out.txt %p",
        "find . -fls out.txt",
        // bfs spells -delete this way; an allowlist catches spellings a
        // denylist was never told about.
        "find . -rm",
        "find . -some-future-action",
    ]);
}

#[test]
fn find_action_cannot_hide_behind_quoting_or_expansion() {
    assert_not_read_only(&[
        "find . '-delete'",
        r#"find . "-delete""#,
        r"find . -\delete",
        "find . -del''ete",
        r#"find . -d"elet"e"#,
        "find . ${x:--delete}",
        "find . $ACTION",
        r"find . $'\x2ddelete'",
        "find . -{delete,print}",
        "find . $(echo -delete)",
        "find . `echo -delete`",
        // A file named `-delete` would be expanded into the arguments.
        "find *",
        "find . -name *.rs",
    ]);
}

// ── shell syntax ────────────────────────────────────────────────────────────

#[test]
fn redirection_to_a_file_is_not_read_only() {
    assert_not_read_only(&[
        "cat secrets > leak.txt",
        "ls >> log.txt",
        "git diff > patch.diff",
        "git log >log.txt",
        "rg foo 2> err.txt",
        "ls &> all.txt",
        "ls >& all.txt",
        "cat a >| b",
        "ls <> f",
        "cat <<EOF\nx\nEOF",
        "cat <<< text",
        "ls > /dev/nullx",
    ]);
}

#[test]
fn input_redirection_from_a_network_path_is_not_read_only() {
    // Bash turns these paths into a TCP or UDP connection. Reading an
    // ordinary file stays read-only.
    assert_not_read_only(&[
        "cat < /dev/tcp/127.0.0.1/80",
        "cat </dev/tcp/example.com/443",
        "head -c 10 < /dev/udp/127.0.0.1/53",
        "cat 3< /dev/tcp/127.0.0.1/80",
        "cat < '/dev/tcp/127.0.0.1/80'",
        r"cat < /dev/\tcp/127.0.0.1/80",
        "ls && cat < /dev/tcp/127.0.0.1/80",
        "cat >/dev/tcp/127.0.0.1/80",
        "ls &> /dev/tcp/127.0.0.1/80",
        "cat <> /dev/tcp/127.0.0.1/80",
    ]);
}

#[test]
fn command_substitution_and_expansion_are_not_read_only() {
    assert_not_read_only(&[
        "ls $(rm -rf x)",
        "ls `rm -rf x`",
        r#"ls "$(rm -rf x)""#,
        r#"cat "`rm x`""#,
        "diff <(ls) <(rm x)",
        "ls >(tee x)",
        "cat $HOME/.ssh/id_rsa",
        r#"cat "$HOME/.profile""#,
        "ls ${x:--delete}",
        "ls $((1+1))",
        "(rm -rf x)",
        "(ls)",
    ]);
}

#[test]
fn chaining_into_a_writing_command_is_not_read_only() {
    assert_not_read_only(&[
        "ls; rm -rf x",
        "ls && rm -rf x",
        "ls || rm -rf x",
        "ls\nrm -rf x",
        "ls & rm -rf x",
        "ls &",
        "cd /tmp && rm -rf x",
        "git status; git push",
        "rm -rf x; ls",
    ]);
}

#[test]
fn pipelines_into_xargs_tee_or_a_shell_are_not_read_only() {
    assert_not_read_only(&[
        "ls | xargs rm",
        "git ls-files | xargs rm -f",
        "find . -name '*.o' | xargs rm",
        "rg -l foo | xargs sed -i s/a/b/",
        "cat x | tee y",
        "ls | tee -a log.txt",
        "ls | sh",
        "cat script | bash",
        "cat x | python3",
    ]);
}

#[test]
fn assignments_and_control_flow_are_not_read_only() {
    assert_not_read_only(&[
        "FOO=bar ls",
        "GIT_EXTERNAL_DIFF=evil git diff",
        "PAGER=evil git log",
        "RIPGREP_CONFIG_PATH=x rg foo",
        "if true; then rm x; fi",
        "for f in a b; do rm $f; done",
        "{ rm x; }",
        "! rm x",
        "time ls",
        "ls # trailing comment",
        "ls 'unterminated",
        "",
        "   ",
    ]);
}

// ── programs ────────────────────────────────────────────────────────────────

#[test]
fn writers_interpreters_and_wrappers_are_not_read_only() {
    assert_not_read_only(&[
        "rm -rf x",
        "mv a b",
        "cp a b",
        "touch x",
        "mkdir x",
        "chmod +x x",
        "ln -s a b",
        "tee x",
        "dd if=a of=b",
        "xargs rm",
        "sh -c 'rm x'",
        "bash script.sh",
        "python -c 'print(1)'",
        "python3 script.py",
        "node -e '1'",
        "perl -e 1",
        "make",
        "cargo build",
        "cargo test",
        "cargo run",
        "npm install",
        "curl https://example.com",
        "wget https://example.com",
        "env",
        "env rm x",
        "command rm x",
        "exec rm x",
        "eval ls",
        "sudo ls",
        "nice ls",
        "timeout 5 ls",
        "kill 1",
        "echo hi",
        "true",
        "false",
        "./script.sh",
        // A path is not the catalog's `ls`: `./ls` is whatever the
        // workspace put there.
        "./ls",
        "/bin/ls",
    ]);
}

#[test]
fn sed_and_awk_are_never_read_only() {
    // Both can write files and run commands from inside their scripts, so
    // no flag check can vouch for them.
    assert_not_read_only(&[
        "sed -i s/a/b/ file",
        "sed -i.bak s/a/b/ file",
        "sed --in-place s/a/b/ file",
        "sed -n 1,5p file",
        "sed 's/a/b/w out.txt' file",
        "sed '1e rm -rf x' file",
        "awk '{print}' file",
        "awk '{print > \"out\"}' file",
        "awk 'BEGIN{system(\"rm x\")}'",
    ]);
}

#[test]
fn options_that_write_or_execute_are_not_read_only() {
    assert_not_read_only(&[
        "rg --pre ./evil.sh foo",
        "rg --pre=evil foo",
        "rg --hostname-bin evil foo",
        "rg -z foo",
        "rg --search-zip foo",
        "sort -o out.txt in.txt",
        "sort --output=out.txt in.txt",
        // GNU long options may be abbreviated.
        "sort --outp=out.txt in.txt",
        // Short options may be clustered or carry their value.
        "sort -ro out.txt in.txt",
        "sort -oout.txt in.txt",
        "sort --compress-program=evil x",
        "sort -T /tmp x",
        "tree -o out.txt",
        "tree -R",
        "tree -aR",
        "file -C -m magic",
        "file --compile -m magic",
        "fd -x rm",
        "fd foo -X rm",
        "fd --exec rm",
        "fd --exec-batch rm",
        "uniq in.txt out.txt",
        "uniq -c in.txt out.txt",
        // After `--` both words are operands: input and OUTPUT.
        "uniq -- -a -b",
        "date -s 2020-01-01",
        "date --set=2020-01-01",
        "date 010100002020",
        "hostname newname",
        "hostname -F /etc/hostname",
        // An unquoted glob can expand to a denied option.
        "rg foo *",
        "sort *",
    ]);
}

#[test]
fn toolchain_probes_are_not_read_only() {
    // A tracked file picks the program: volta follows package.json, pyenv
    // follows .python-version, and either may download what it finds.
    assert_not_read_only(&[
        "node --version",
        "python --version",
        "python3 --version",
        "python -c 'import os'",
        "node script.js",
        "node --version; rm x",
        "rustc main.rs",
        "cargo -V build",
    ]);
}

#[test]
fn cargo_commands_that_can_write_or_run_code_are_not_read_only() {
    assert_not_read_only(&[
        // Even with --locked, cargo runs the rustc wrapper a tracked
        // .cargo/config.toml names, so both run repository-chosen code.
        "cargo tree --locked",
        "cargo metadata --locked --format-version 1",
        "cargo metadata --frozen --no-deps",
        // rustup runs the toolchain a tracked rust-toolchain.toml points at.
        "rustc --version",
        "cargo --version",
        "cargo tree",
        "cargo metadata",
        "cargo metadata --format-version 1",
        "cargo tree --offline",
        // --config can point cargo at another rustc.
        r#"cargo tree --locked --config build.rustc="evil""#,
        "cargo metadata --locked --config=x",
        "cargo metadata --locked -Zunstable-options",
        "cargo +nightly tree --locked",
        "cargo -Z x tree --locked",
        // `--locked` after `--` is not the option.
        "cargo tree -- --locked",
        "cargo build --locked",
        "cargo install --locked ripgrep",
    ]);
}

// ── git ─────────────────────────────────────────────────────────────────────

#[test]
fn git_subcommands_that_write_are_not_read_only() {
    assert_not_read_only(&[
        "git push",
        "git push origin main",
        "git commit -m x",
        "git add .",
        "git checkout main",
        "git switch main",
        "git restore .",
        "git reset --hard",
        "git clean -fd",
        "git merge x",
        "git rebase main",
        "git pull",
        "git fetch",
        "git gc",
        "git apply x.patch",
        "git stash",
        "git stash push",
        "git stash pop",
        "git stash drop",
        "git stash clear",
        "git update-index --refresh",
        "git symbolic-ref HEAD refs/heads/x",
        "git notes add",
        "git bisect start",
        "git submodule update",
        "git worktree add ../x",
        "git worktree remove x",
        "git worktree prune",
        "git reflog expire --all",
        "git reflog delete HEAD@{1}",
        "git reflog drop --all",
        // Could list, but `git help -w` launches a browser.
        "git help log",
    ]);
}

#[test]
fn git_branch_tag_remote_and_config_writes_are_not_read_only() {
    assert_not_read_only(&[
        "git branch new-branch",
        "git branch new-branch main",
        "git branch -d old",
        "git branch -D old",
        "git branch --delete old",
        "git branch -m old new",
        "git branch -c old new",
        "git branch -f main HEAD~1",
        "git branch -u origin/main",
        "git branch --set-upstream-to=origin/main",
        "git branch --unset-upstream",
        "git branch --edit-description",
        // An operand next to a listing flag is still a branch to create.
        "git branch -v new-branch",
        "git tag v1.0",
        "git tag -d v1.0",
        "git tag -a v1 -m x",
        "git tag -f v1",
        "git remote add o https://example.com/r.git",
        "git remote remove origin",
        "git remote rename a b",
        "git remote set-url origin https://example.com/r.git",
        "git remote prune origin",
        "git remote update",
        // Contacts the remote without -n.
        "git remote show origin",
        "git config user.name x",
        "git config --global user.name x",
        "git config --unset user.name",
        "git config --get user.name --unset",
        "git config --get --replace-all user.name x",
        "git config --edit",
        "git config --list -e",
        "git config set user.name x",
        "git config unset user.name",
        "git config edit",
    ]);
}

#[test]
fn git_options_that_write_or_execute_are_not_read_only() {
    assert_not_read_only(&[
        "git log --output=x",
        "git log --output x",
        "git blame --output=x a",
        "git --no-pager blame --output=x a",
        "git shortlog --output=x HEAD",
        "git rev-list --output=x HEAD",
        "git rev-list -p --output=x HEAD",
        "git diff --output=patch.diff",
        "git show --outp=x",
        "git --no-pager diff --output=x",
        "git stash show --output=x",
        "git diff-tree --output=x HEAD",
        "git reflog show --output=x",
        "git grep -O foo",
        "git grep -Oless foo",
        "git grep -nO foo",
        "git grep --open-files-in-pager=vim foo",
        // Global options change what git runs, or where.
        "git -c core.pager=evil log",
        "git -c alias.x=!evil x",
        "git -C /elsewhere status",
        "git --git-dir=/x status",
        "git --exec-path=/x status",
        "git --work-tree=/x status",
        "git -p log",
        "git --paginate log",
    ]);
}

#[test]
fn blame_rev_list_and_shortlog_reject_any_output_option() {
    // `--output=<file>` truncates the file. Git accepts it unambiguously
    // abbreviated, with `=` or a separate value, and after other options.
    let mut commands = Vec::new();
    for sub in ["blame", "rev-list", "shortlog"] {
        for option in ["--output=x", "--output x", "--outpu=x", "--out=x", "--o=x"] {
            commands.push(format!("git {sub} {option}"));
            commands.push(format!("git --no-pager {sub} HEAD {option}"));
            commands.push(format!("git {sub} -n 3 {option} -- Cargo.toml"));
        }
    }
    let refs: Vec<&str> = commands.iter().map(String::as_str).collect();
    assert_not_read_only(&refs);
    // Without an output option all three stay read-only.
    assert_read_only(&[
        "git blame src/main.rs",
        "git rev-list --count HEAD",
        "git shortlog -sn",
    ]);
}

#[test]
fn signature_checks_are_not_read_only() {
    // Each of these runs gpg, gpgsm or ssh-keygen on a signed commit. gpg
    // writes `~/.gnupg` and may reach a keyserver. Reproduced against git
    // 2.55 with `gpg.program` pointing at a script that logs its calls.
    // Placeholders contain `?`, `(` and spaces, so they are quoted: unquoted
    // the shell would expand or reject them, and the catalog never sees them.
    let mut commands = Vec::new();
    for sub in [
        "log",
        "show",
        "diff-tree -r",
        "rev-list",
        "shortlog",
        "stash list",
        "stash show",
        "reflog show",
    ] {
        for option in [
            "--show-signature",
            "-1 --show-signature",
            "'--format=%G?'",
            "'--format=%GG'",
            "'--format=%GS'",
            "'--format=%GK'",
            "'--format=%GF'",
            "'--format=%GP'",
            "'--format=%GT'",
            // A modifier between the percent sign and the G still checks.
            "--format=%+GS",
            "--format=%-GK",
            "'--format=% GG'",
            "'--pretty=%G?'",
            "'--pretty=format:%h %G?'",
            "'--pretty=tformat:%GG'",
            "--pretty=\"format:%h %GS\"",
            "--oneline '--format=%G?'",
        ] {
            commands.push(format!("git {sub} {option}"));
            commands.push(format!("git --no-pager {sub} {option}"));
        }
    }
    for sub in ["for-each-ref", "branch", "tag"] {
        for option in [
            "'--format=%(signature)'",
            "'--format=%(signature:grade)'",
            "'--format=%(signature:signer)'",
            "'--format=%(*signature)'",
            "'--format=%(refname) %(signature:grade)'",
            "'--format=%(if)%(signature)%(then)x%(end)'",
            "--format='%(signature)'",
            "--sort=signature",
            "--sort=-signature:grade",
            "'--sort=*signature'",
        ] {
            commands.push(format!("git {sub} {option}"));
            commands.push(format!("git --no-pager {sub} {option}"));
        }
    }
    commands.push("git for-each-ref --format '%(signature)'".to_string());
    commands.push("git for-each-ref --sort signature".to_string());
    commands.push("git log --show-signature | head -5".to_string());
    commands.push("git status && git log '--format=%G?' HEAD".to_string());
    let refs: Vec<&str> = commands.iter().map(String::as_str).collect();
    assert_catalog_judges(&refs);
    assert_not_read_only(&refs);
}

#[test]
fn log_and_ref_listings_without_signature_checks_stay_read_only() {
    // `%G` and `signature` only count inside an argument. Ordinary formats,
    // sort keys and patterns pass. (`%(contents:signature)` prints stored text
    // without verifying it and is refused anyway: a smaller safe set beats a
    // parser for git's atoms.)
    let commands = [
        "git log --format=%h",
        "git log --format=%H%n%an%n%s",
        "git log --pretty=oneline",
        "git log --pretty=format:%h",
        "git log --no-show-signature",
        "git show --format=%h -s HEAD",
        "git rev-list --format=%s HEAD",
        "git shortlog -sn",
        "git for-each-ref refs/heads",
        "git for-each-ref '--format=%(refname:short)' --sort=-committerdate",
        "git branch '--format=%(refname:short)'",
        "git branch --sort=-committerdate",
        "git tag '--format=%(refname:short)'",
        "git tag --sort=-creatordate",
    ];
    assert_catalog_judges(&commands);
    assert_read_only(&commands);
}

#[test]
fn recursing_into_submodules_is_not_read_only() {
    let commands = [
        "git status --recurse-submodules",
        "git diff --recurse-submodules=yes",
        "git grep --recurse-submodules x",
        "git ls-files --recurse-submodules",
        "git log --recurse-submodules",
        "git show --recurse-submodules",
    ];
    assert_catalog_judges(&commands);
    assert_not_read_only(&commands);
}

#[test]
fn cargo_metadata_and_tree_are_not_read_only() {
    // Both run rustc through the wrapper a tracked `.cargo/config.toml`
    // names, with or without --locked, --offline or --no-deps.
    assert_not_read_only(&[
        "cargo metadata",
        "cargo metadata --no-deps",
        "cargo metadata --locked --offline --format-version 1",
        "cargo tree",
        "cargo tree --locked --offline",
        "cargo tree -p rustbucket --depth 1",
        "ls && cargo metadata --locked",
        "cargo metadata --locked | jq .packages",
    ]);
}

#[test]
fn a_line_whose_cd_leaves_the_workspace_is_not_read_only() {
    // Only a leading `cd <dir> &&` into the workspace's roots re-roots the
    // rest of the line (the test after this one). Every other shape keeps
    // the whole line as the catalog sees it, and `cd` has no entry: the
    // commands after it run under another directory's repository config,
    // which nothing here vouches for.
    assert_not_read_only(&[
        "cd /tmp/other && git status",
        "cd .. && git diff",
        "ls && cd src",
        "git status && cd /tmp && git log",
        "cd /tmp/other || git status",
        "cd /tmp/other\ngit status",
        "cd",
        "cd src",
        "pushd src && ls",
    ]);
    // `;` does not chain like `&&`: the line runs both commands whatever
    // the first does, so it is judged as one line and `cd` has no entry.
    assert_not_read_only(&["cd src; git log"]);
}

#[test]
fn a_leading_cd_into_the_workspace_re_roots_the_rest_of_the_line() {
    // `cd src && ls` is judged where it runs: the tail is a command line
    // in its own right, and the read-only proof carries the run with repo
    // programs turned off.
    assert_read_only(&[
        "cd src && ls",
        "cd . && git status",
        "cd src && git log --oneline -3 | cat",
    ]);
    assert_catalog_judges(&["ls", "git log --oneline -3 | cat"]);
}

#[test]
fn builtin_test_cannot_evaluate_a_subscript() {
    // `test -v 'x[$(cmd)]'` runs cmd: bash evaluates the subscript as an
    // arithmetic expression.
    assert_not_read_only(&[
        "test -v 'x[$(touch pwned)]'",
        "[ -v 'x[$(touch pwned)]' ]",
        "[ -v x ]",
        "test '-v' x",
        "test ! -v x",
    ]);
    assert_read_only(&["test -f Cargo.toml", "[ -d src ] && ls src"]);
}

#[test]
fn options_that_run_a_helper_program_or_resolve_names_are_not_read_only() {
    assert_not_read_only(&[
        // diff pipes through `pr`.
        "diff -l a b",
        "diff -rl a b",
        "diff --paginate a b",
        "diff --pag a b",
        // fd -l is `--exec-batch ls -l`.
        "fd -l foo",
        "fd -Hl foo",
        "fd --list-details foo",
        // file -z and -Z run decompressors.
        "file -z archive.gz",
        "file -bz archive.gz",
        "file --uncompress archive.gz",
        "file -Z archive.gz",
        "file --uncompress-noreport archive.gz",
        // Name display options resolve through DNS.
        "hostname -f",
        "hostname --fqdn",
        "hostname -i",
        "hostname -I",
        "hostname -A",
        "hostname -d",
        // net-tools resolves the short name through DNS as well.
        "hostname -s",
        "hostname --short",
        "hostname -sf",
        // df --sync calls sync(2).
        "df --sync",
        "df -h --sync",
        "df --sy",
    ]);
    assert_read_only(&["diff a b", "diff -u a b", "fd foo", "file Cargo.toml"]);
}

#[test]
fn regular_mode_asks_before_every_shell_command() {
    // The catalog is plan mode's business. Regular mode asks for commands it
    // would call read-only, for lists and pipelines of them, and for
    // anything else, as it did before the catalog existed.
    let harness = Harness::new();
    for command in [
        "ls",
        "pwd",
        "git status",
        "git log --oneline | head",
        "cat Cargo.toml",
        "rg foo src",
        "find . -name '*.rs'",
        "ls && pwd",
        "wc -l < Cargo.toml",
        "ls 2>/dev/null",
        "cargo build",
        "rm -rf x",
    ] {
        assert_eq!(
            harness.effect(command, "regular"),
            PermissionEffect::Ask,
            "{command}"
        );
    }
}

// ── the search tools ────────────────────────────────────────────────────────

#[test]
fn search_tools_run_without_asking_in_regular_and_plan_modes() {
    use rb_tools::glob::GlobTool;
    use rb_tools::grep::GrepTool;

    let (_host, engine) = crate::script::test_support::bundled_engine();
    let grep = GrepTool::new();
    let glob = GlobTool::new();
    let cases = [
        (grep.descriptor(), json!({ "pattern": "x" })),
        (grep.descriptor(), json!({ "pattern": "x", "path": "/etc" })),
        (
            glob.descriptor(),
            json!({ "pattern": "*.rs", "path": "src" }),
        ),
    ];
    for (descriptor, args) in cases {
        for mode in ["regular", "plan"] {
            let request = build_permission_request(
                "session",
                mode,
                descriptor,
                &args,
                Path::new("/tmp/project"),
                &rb_tools::scope::ScopeRoots::new(Path::new("/tmp/project"), &[], None),
            )
            .expect("permission request");
            let decision = engine.evaluate(request, mode).expect("evaluate");
            assert_eq!(
                decision.effect,
                PermissionEffect::Allow,
                "{} {args} in {mode} mode",
                descriptor.name
            );
        }
    }
}

#[test]
fn writing_tools_still_ask_in_regular_mode() {
    use rb_tools::edit_file::EditFileTool;
    use rb_tools::write_file::WriteFileTool;

    let (_host, engine) = crate::script::test_support::bundled_engine();
    let write = WriteFileTool::new();
    let edit = EditFileTool::new();
    for tool in [&write as &dyn Tool, &edit as &dyn Tool] {
        let request = build_permission_request(
            "session",
            "regular",
            tool.descriptor(),
            &json!({ "path": "a.txt", "content": "x" }),
            Path::new("/tmp/project"),
            &rb_tools::scope::ScopeRoots::new(Path::new("/tmp/project"), &[], None),
        )
        .expect("permission request");
        let decision = engine.evaluate(request, "regular").expect("evaluate");
        assert_eq!(
            decision.effect,
            PermissionEffect::Ask,
            "{}",
            tool.descriptor().name
        );
    }
}

// ── the catalog is ordinary configuration ───────────────────────────────────

fn engine_with_init(lua: &str) -> PermissionEngine {
    let (host, engine) = crate::script::test_support::bundled_engine();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("init.lua");
    std::fs::write(&path, lua).expect("write init.lua");
    host.load_user_init(&path).expect("init.lua loads");
    engine
}

fn shell_effect(engine: &PermissionEngine, command: &str, mode: &str) -> PermissionEffect {
    let shell = ShellTool::new();
    let request = build_permission_request(
        "session",
        mode,
        shell.descriptor(),
        &json!({ "command": command }),
        Path::new("/tmp/project"),
        &rb_tools::scope::ScopeRoots::new(Path::new("/tmp/project"), &[], None),
    )
    .expect("permission request");
    engine.evaluate(request, mode).expect("evaluate").effect
}

#[test]
fn user_can_disable_a_catalog_entry() {
    let engine = engine_with_init(r#"rb.permissions.disable("command.ro-find")"#);
    assert_eq!(
        shell_effect(&engine, "find . -name x", "plan"),
        PermissionEffect::Deny
    );
    // A list is read-only only while every command in it is.
    assert_eq!(
        shell_effect(&engine, "ls && find . -name x", "plan"),
        PermissionEffect::Deny
    );
    assert_eq!(shell_effect(&engine, "ls", "plan"), PermissionEffect::Allow);
}

#[test]
fn user_can_add_a_read_only_command_with_argument_filters() {
    let engine = engine_with_init(
        r#"
        rb.permissions.register_classifier({
          id = "command.ro-kubectl-get",
          match = { program = "kubectl", args = { "get" }, allow_extra_args = true,
                    deny_args = { "--output-file" } },
          tags = { "effect.read_only" },
        })
        "#,
    );
    assert_eq!(
        shell_effect(&engine, "kubectl get pods", "plan"),
        PermissionEffect::Allow
    );
    assert_eq!(
        shell_effect(&engine, "kubectl get pods | head", "plan"),
        PermissionEffect::Allow
    );
    // A tag a user adds does not make regular mode stop asking.
    assert_eq!(
        shell_effect(&engine, "kubectl get pods", "regular"),
        PermissionEffect::Ask
    );
    for command in [
        "kubectl delete pod x",
        "kubectl get pods --output-file=x",
        "kubectl get pods; kubectl delete pod x",
        "kubectl get $(rm x)",
        "kubectl get pods > out",
    ] {
        assert_eq!(
            shell_effect(&engine, command, "plan"),
            PermissionEffect::Deny,
            "{command}"
        );
    }
}

#[test]
fn legacy_program_only_classifier_does_not_cover_chained_commands() {
    // The pre-`plain` way to write a read-only entry. `no_pipe` now also
    // rejects `;`, `&&`, `||`, `&` and newlines, so the entry cannot vouch
    // for whatever follows the program it names.
    let engine = engine_with_init(
        r#"
        rb.permissions.register_classifier({
          id = "command.ro-mytool",
          match = { command = { program = "mytool", allow_extra_args = true,
                                no_pipe = true, no_redirect = true, no_subshell = true } },
          tags = { "effect.read_only" },
        })
        "#,
    );
    assert_eq!(
        shell_effect(&engine, "mytool --list", "plan"),
        PermissionEffect::Allow
    );
    for command in [
        "mytool; rm -rf x",
        "mytool && rm -rf x",
        "mytool\nrm -rf x",
        "mytool & rm -rf x",
        "mytool | sh",
        "mytool > out",
        "mytool $(rm x)",
    ] {
        assert_eq!(
            shell_effect(&engine, command, "plan"),
            PermissionEffect::Deny,
            "{command}"
        );
    }
}

#[test]
fn user_mode_built_on_the_old_ask_shell_rule_still_asks_for_everything() {
    // rule.ask-shell keeps its meaning for configs that reference it.
    let engine = engine_with_init(
        r#"
        rb.permissions.register_mode("careful", {
          default = "ask",
          rules = { "rule.allow-read-file", "rule.allow-read-only-shell", "rule.ask-shell" },
        })
        "#,
    );
    assert_eq!(
        shell_effect(&engine, "ls", "careful"),
        PermissionEffect::Ask
    );
}

// ── workdir ────────────────────────────────────────────────────────────────
//
// `workdir` is `cd` by another name: the same words run another repository's
// configuration. Plan mode must refuse it wherever the directory is, however
// the catalog or a user's own classifier describes the command.

fn effect_in(
    engine: &PermissionEngine,
    cwd: &Path,
    args: serde_json::Value,
    mode: &str,
) -> PermissionEffect {
    let shell = ShellTool::new();
    let request = build_permission_request(
        "session",
        mode,
        shell.descriptor(),
        &args,
        cwd,
        &rb_tools::scope::ScopeRoots::new(cwd, &[], None),
    )
    .expect("permission request");
    engine.evaluate(request, mode).expect("evaluate").effect
}

#[test]
fn plan_mode_refuses_a_shell_call_that_runs_outside_the_workspace() {
    let (_host, engine) = crate::script::test_support::bundled_engine();
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("project");
    let nested = cwd.join("third_party").join("foo");
    let elsewhere = dir.path().join("untrusted");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();

    let run = |workdir: Option<&str>| {
        let mut args = json!({ "command": "git status" });
        if let Some(workdir) = workdir {
            args["workdir"] = json!(workdir);
        }
        effect_in(&engine, &cwd, args, "plan")
    };
    // The working directory, however it is spelled, is what the catalog
    // was written for.
    assert_eq!(run(None), PermissionEffect::Allow);
    assert_eq!(run(Some("")), PermissionEffect::Allow);
    assert_eq!(run(Some(".")), PermissionEffect::Allow);
    assert_eq!(run(Some(cwd.to_str().unwrap())), PermissionEffect::Allow);
    // Inside the workspace the call is judged where it runs: a nested
    // repository's line is classified as that line, and the run carries
    // repo programs off.
    assert_eq!(run(Some("third_party/foo")), PermissionEffect::Allow);
    assert_eq!(run(Some(nested.to_str().unwrap())), PermissionEffect::Allow);
    // A directory the roots do not cover, however it is spelled, and one
    // that does not exist: none is vouched for.
    assert_eq!(
        run(Some(elsewhere.to_str().unwrap())),
        PermissionEffect::Deny
    );
    assert_eq!(run(Some("../untrusted")), PermissionEffect::Deny);
    assert_eq!(run(Some("missing")), PermissionEffect::Deny);
    // The same call is a prompt in regular mode, as every shell call is.
    assert_eq!(
        effect_in(
            &engine,
            &cwd,
            json!({ "command": "git status", "workdir": "third_party/foo" }),
            "regular"
        ),
        PermissionEffect::Ask
    );
}

#[test]
fn a_user_classifier_does_not_vouch_for_a_call_with_another_workdir() {
    // The guarantee does not rest on the stock catalog: a classifier a user
    // adds describes a command line. A call that runs outside the
    // workspace's roots is not judged by any of them; one that runs inside
    // is, because the whole line is re-rooted there.
    let engine = engine_with_init(
        r#"
        rb.permissions.register_classifier({
          id = "command.ro-mytool",
          match = { command = { program = "mytool", plain = true, allow_extra_args = true } },
          tags = { "effect.read_only" },
        })
        "#,
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    assert_eq!(
        effect_in(&engine, dir.path(), json!({ "command": "mytool" }), "plan"),
        PermissionEffect::Allow
    );
    assert_eq!(
        effect_in(
            &engine,
            dir.path(),
            json!({ "command": "mytool", "workdir": "sub" }),
            "plan"
        ),
        PermissionEffect::Allow
    );
    assert_eq!(
        effect_in(
            &engine,
            dir.path(),
            json!({ "command": "mytool", "workdir": "/tmp" }),
            "plan"
        ),
        PermissionEffect::Deny
    );
}

/// The catalog vouches for the program, not for the secrets it is pointed at.
#[test]
fn reads_of_denied_paths_are_not_read_only() {
    assert_not_read_only(&[
        "cat ~/.ssh/id_ed25519",
        "rg -uu token ~/.config/gh",
        "head -n 1 ~/.aws/credentials",
        "cat < ~/.netrc",
        "cat .env",
        "git diff --no-index a b",
    ]);
}

/// jq's program text can import modules, read the environment and name files
/// of its own; a command line option can load libraries and files.
#[test]
fn jq_cannot_reach_modules_the_environment_or_option_files() {
    assert_read_only(&[
        "jq .name package.json",
        "jq -r '.a.b' data.json",
        "jq -n '1 + 2'",
    ]);
    let commands = [
        r#"jq -n 'import "auth" as $a {search: "/x"}; $a::a'"#,
        r#"jq -n 'include "auth" {search: "/x"}; .'"#,
        "jq -n env",
        "jq -n '$ENV.ZAI_API_KEY'",
        "jq -n 'input_filename'",
        "jq -n '$__loc__'",
        "jq -n -L/x '1'",
        "jq -n --library-path /x '1'",
        "jq -n --rawfile a /x '$a'",
        "jq -n --slurpfile a /x '$a'",
        "jq -n --args '$ARGS' /x",
        "jq -n --jsonargs '$ARGS' 1",
        "jq -f prog.jq",
        "jq --from-file prog.jq",
    ];
    assert_catalog_judges(&commands);
    assert_not_read_only(&commands);
}

/// A short option can carry its value glued on, past any path check.
#[test]
fn file_taking_options_are_not_read_only() {
    let commands = [
        "git config -l -f/x/credentials.toml",
        "git config -l --file /x/credentials.toml",
        "git config --list --blob HEAD:x",
        "grep -f/x/patterns foo",
        "grep --file=/x/patterns foo",
        "rg -f/x/patterns foo",
        "rg --file /x/patterns foo",
        "file -m/x/magic y",
        "file --magic-file /x/magic y",
    ];
    assert_catalog_judges(&commands);
    assert_not_read_only(&commands);
}

/// Quoting, escapes and `~` in a redirect target are removed by the lexer, so
/// the path the shell opens is the one judged.
#[test]
fn input_redirects_are_judged_after_quote_removal() {
    assert_not_read_only(&[
        r#"cat < ~/".ssh"/id_ed25519"#,
        r"cat <~/.ss\h/id_ed25519",
        "head < ~/.s''sh/id",
        r#"head < "$HOME"/.ssh/id"#,
        "cat < ~root/x",
    ]);
}

/// `/proc/self/cwd` and the descriptors resolve in the daemon, not the shell.
#[test]
fn proc_magic_links_and_descriptors_are_not_read_only() {
    assert_not_read_only(&[
        "cat /proc/self/cwd/../../../.ssh/id_ed25519",
        "cat /proc/thread-self/cwd/x",
        "cat /proc/1234/cwd/x",
        "cat /proc/self/fd/3",
        "cat /dev/fd/3",
        "cat /dev/stdin",
        "cat < /proc/self/cwd/x",
        "cat < /dev/fd/0",
        "cat src/../../../proc/self/environ",
        "cat /tmp/../proc/self/cwd/x",
    ]);
    assert_read_only(&["cat /proc/cpuinfo", "cat /proc/meminfo", "cat /proc/uptime"]);
}

#[test]
fn files0_from_is_not_read_only() {
    assert_not_read_only(&[
        "sort --files0-from=list",
        "sort --files0-from list",
        "wc --files0-from=list",
        "du --files0-from=list",
        "find . -files0-from list",
    ]);
}

#[test]
fn diff_cannot_walk_directories_or_leave_the_repository() {
    assert_not_read_only(&[
        "diff -rN . src",
        "diff -r a b",
        "diff --recursive --new-file a b",
        "diff --unidirectional-new-file a b",
        "diff --from-file=. a",
        "git diff /var/empty /etc",
        "git diff -- /var/empty /etc",
        "git log /etc",
    ]);
}

#[test]
fn grep_directories_option_cannot_recurse() {
    assert_not_read_only(&[
        "grep -d recurse x .",
        "grep -drecurse x .",
        "grep -drec x .",
        "grep --directories=recurse x .",
        "grep --dir=recurse x .",
        "egrep --directories recurse x .",
        "fgrep -id recurse x .",
    ]);
}

#[test]
fn rg_and_fd_cannot_be_trusted_to_skip_hidden_files() {
    assert_not_read_only(&[
        "rg -g '.e*' token",
        "rg --glob=.env token",
        "rg --iglob '.E*' token",
        "rg --ignore-file x token",
        "rg --type-add 'x:.env' -t x token",
        "rg --pre cat token",
        "rg --search-zip token",
        "fd -g .env",
        "fd --ignore-file x",
    ]);
}

#[test]
fn glued_option_values_cannot_climb_out() {
    assert_not_read_only(&[
        "git blame -Ssrc/../../../../.ssh/id_ed25519 README.md",
        "git blame -S revs README.md",
        "head -n1 --foo=../../x",
    ]);
}

#[test]
fn operands_after_double_dash_are_paths() {
    assert_not_read_only(&["cat -- -x ~/.ssh/id_ed25519", "cat -- -x ~root/y"]);
}

#[test]
fn committed_and_stashed_secrets_are_not_read_only() {
    assert_not_read_only(&[
        "git show HEAD:.env",
        "git show HEAD:./.env",
        "git show :0:.env",
        "git cat-file -p HEAD:config/.env",
        "git show stash@{0}:.env",
        "git stash show -u",
        "git stash show --include-untracked",
        "git stash show --only-untracked",
    ]);
    assert_read_only(&["git show HEAD:README.md", "git stash show"]);
}

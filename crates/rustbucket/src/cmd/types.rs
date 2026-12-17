//! LuaCATS stubs for lua-language-server: `rb.*`, the plugin spec, the
//! spec-file globals and the options of each plugin.
//!
//! The stubs come from the API descriptors of the three Lua VMs (session,
//! daemon, UI) and from the `config` schema of every plugin that can be
//! found: the bundled ones, `<config>/plugins/` and `--plugin-dir`. The
//! daemon writes them to `<cache_dir>/types` when it starts, off the startup
//! path, and only when they are stale ([`ensure`]). `rustbucket types` (hidden) writes
//! them on demand to `--out`, for `just types` and CI.

use crate::cli::TypesArgs;
use anyhow::{Context, Result};
use rb_engine::config::AppConfig;
use rb_engine::plugins::{Candidate, Manifest};
use rb_lua::doc::FnDoc;
use rb_lua::types::{PluginOptions, StubFile};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Where the daemon puts the library: the cache dir, because the stubs are
/// rebuilt from the binary at any time, like the other files there.
pub fn default_dir(config: &AppConfig) -> PathBuf {
    rb_engine::health::types_dir(&config.paths.cache_dir)
}

/// The plugins whose manifests shape the stubs: bundled, the user's, and
/// the directories named by the caller.
fn candidates(config: &AppConfig, plugin_dirs: &[PathBuf]) -> Vec<Candidate> {
    let mut candidates = crate::run::bundled_plugins();
    candidates.extend(rb_engine::plugins::scan(
        &rb_schema::plugin::PluginOrigin::User,
        0,
        &config.paths.config_dir.join("plugins"),
    ));
    for dir in plugin_dirs {
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.clone());
        candidates.push(Candidate::dir(
            rb_schema::plugin::PluginOrigin::Session,
            0,
            &dir,
        ));
    }
    candidates
}

/// What the stubs were made from: the build, and the manifests read. The
/// build is its version and the binary's modification time, because a dev
/// rebuild keeps `-dirty` while the descriptors change. Equal stamps mean
/// the library on disk is current.
fn stamp(candidates: &[Candidate]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for candidate in candidates {
        candidate.path.hash(&mut hasher);
        candidate.root.read("plugin.json").hash(&mut hasher);
    }
    let exe = std::env::current_exe()
        .and_then(std::fs::metadata)
        .ok()
        .map(|meta| {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            format!("{}:{modified}", meta.len())
        })
        .unwrap_or_default();
    format!(
        "{} exe={exe} manifests={:016x}\n",
        crate::version::BUILD_VERSION,
        hasher.finish()
    )
}

/// The whole library for `candidates`, and the manifests that would not
/// parse.
fn generate(candidates: &[Candidate]) -> Result<(Vec<StubFile>, Vec<String>)> {
    let docs = collect_docs()?;
    let (plugins, problems) = plugin_options(candidates);
    let mut files = rb_lua::types::generate(
        crate::version::BUILD_VERSION,
        &docs,
        &plugins,
        &option_defaults()?,
    );
    let modules = annotated_modules();
    let modules: Vec<_> = modules
        .iter()
        .map(|(name, source)| rb_lua::types::LuaModule { name, source })
        .collect();
    files.extend(rb_lua::types::module_stubs(
        crate::version::BUILD_VERSION,
        &modules,
    ));
    files.extend(component_types(crate::version::BUILD_VERSION));
    Ok((files, problems))
}

/// The hand-written LuaCATS files of the runtime (`runtime/<name>/types/*.lua`,
/// such as the kit's classes), one stub file each, under the marker so a
/// later run replaces them.
fn component_types(version: &str) -> Vec<StubFile> {
    let mut files = Vec::new();
    for (path, source) in crate::bundle::FILES {
        let Some(rest) = path.strip_prefix("runtime/") else {
            continue;
        };
        let Some((component, file)) = rest.split_once("/types/") else {
            continue;
        };
        if file.contains('/') || !file.ends_with(".lua") {
            continue;
        }
        let body = source.strip_prefix("---@meta\n").unwrap_or(source);
        files.push(StubFile {
            name: format!("runtime_{}_{file}", component.replace('-', "_")),
            text: format!(
                "---@meta\n{} (rustbucket {version}). Do not edit: the daemon rewrites it.\n\
                 -- The types of runtime/{component}\n\n{body}",
                rb_lua::types::GENERATED_MARKER
            ),
        });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    files
}

fn protected_dirs(config: &AppConfig) -> [PathBuf; 2] {
    [
        config.paths.config_dir.clone(),
        config.paths.data_dir.clone(),
    ]
}

/// `rustbucket types`: write the library to `--out` (default: the cache dir's).
pub fn run(config: &AppConfig, args: &TypesArgs, plugin_dirs: &[PathBuf]) -> Result<()> {
    let out = args.out.clone().unwrap_or_else(|| default_dir(config));
    let mut dirs = plugin_dirs.to_vec();
    dirs.extend(args.plugin_dir.iter().cloned());
    let candidates = candidates(config, &dirs);
    let (files, problems) = generate(&candidates)?;
    for problem in problems {
        eprintln!("rustbucket types: {problem}");
    }
    write(&out, &files, &protected_dirs(config), &stamp(&candidates))?;
    println!("wrote {} files to {}", files.len(), out.display());
    Ok(())
}

/// What [`ensure`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Ensured {
    Current,
    Written(usize),
}

/// Bring the library in the cache dir up to date: nothing when its stamp
/// matches the build and the manifests, a rewrite otherwise. Cheap when
/// current (it reads the manifests and one small file).
pub fn ensure(config: &AppConfig) -> Result<Ensured> {
    let out = default_dir(config);
    let candidates = candidates(config, &[]);
    let stamp = stamp(&candidates);
    let current = out.join(SENTINEL).exists()
        && std::fs::read_to_string(out.join(STAMP)).is_ok_and(|have| have == stamp);
    if current {
        return Ok(Ensured::Current);
    }
    let (files, problems) = generate(&candidates)?;
    for problem in problems {
        tracing::warn!(target: "rustbucket::types", "{problem}");
    }
    write(&out, &files, &protected_dirs(config), &stamp)?;
    Ok(Ensured::Written(files.len()))
}

/// Keep the stubs current in the background, off the startup path. A failure
/// is logged and left in the file `rustbucket health` reads; success clears it.
pub fn spawn_writer(config: &AppConfig) {
    let config = config.clone();
    let spawned = std::thread::Builder::new()
        .name("rb-type-stubs".into())
        .spawn(move || {
            let error_path = rb_engine::health::types_error_path(&config.paths.cache_dir);
            match ensure(&config) {
                Ok(outcome) => {
                    let _ = std::fs::remove_file(&error_path);
                    if let Ensured::Written(files) = outcome {
                        tracing::info!(
                            target: "rustbucket::types",
                            files,
                            dir = %default_dir(&config).display(),
                            "wrote the type stubs"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(target: "rustbucket::types", error = %format!("{error:#}"), "could not write the type stubs");
                    if let Some(parent) = error_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&error_path, format!("{error:#}\n"));
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(target: "rustbucket::types", %error, "could not start the type stub writer");
    }
}

/// The runtime's Lua modules whose annotations become stubs: the public
/// helpers (`rb.util.*`), the format of the export and the format component's
/// API. The rest of the runtime is not an API.
const ANNOTATED: &[&str] = &[
    "runtime/util/lua/",
    "runtime/export/lua/",
    "runtime/format/lua/rb/format/init.lua",
];

fn annotated_modules() -> Vec<(String, &'static str)> {
    let mut modules = Vec::new();
    for (path, source) in crate::bundle::FILES {
        let Some(rel) = ANNOTATED
            .iter()
            .find(|prefix| path.starts_with(**prefix))
            .and_then(|_| path.split_once("/lua/").map(|(_, rel)| rel))
        else {
            continue;
        };
        if let Some(name) = rb_lua::types::module_name(rel)
            && name != "rb.util"
        {
            modules.push((name, *source));
        }
    }
    modules.sort_by(|a, b| a.0.cmp(&b.0));
    modules
}

/// The registered options of a daemon VM, which holds every domain: the
/// source of the `rb.opt` stubs.
pub fn option_defaults() -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
    let collector = rb_engine::script::modular::collector(
        rb_engine::config::Settings::default().max_tool_result_chars,
        rb_agent::turn::DEFAULT_MAX_CONTINUATIONS,
    )
    .context("cannot register the options")?;
    Ok(collector.defaults())
}

/// The descriptors of the session, daemon and UI VMs as one list.
pub fn collect_docs() -> Result<Vec<FnDoc>> {
    let mut sets = Vec::new();
    for host in [
        rb_engine::script::LuaHost::new(),
        rb_engine::script::LuaHost::daemon(),
    ] {
        let host = host.context("cannot build a Lua VM")?;
        sets.push(rb_lua::doc::collect(host.lua()).context("cannot read the descriptors")?);
    }
    #[cfg(feature = "tui")]
    {
        let ui = rb_tui::lua::UiLuaHost::new().context("cannot build the UI Lua VM")?;
        sets.push(ui.api_docs().context("cannot read the UI descriptors")?);
    }
    #[cfg(not(feature = "tui"))]
    eprintln!("rustbucket types: this build has no terminal UI, so the stubs lack rb.ui");
    Ok(rb_lua::types::merge_docs(sets))
}

/// The typed options of each plugin by name; a name that appears twice keeps
/// the later candidate, as the loader does. The problems are manifests that
/// would not parse.
pub fn plugin_options(candidates: &[Candidate]) -> (Vec<PluginOptions>, Vec<String>) {
    let mut by_name = std::collections::BTreeMap::new();
    let mut problems = Vec::new();
    for candidate in candidates {
        let Some(text) = candidate.root.read("plugin.json") else {
            continue;
        };
        match Manifest::parse(&text, &candidate.dir_name) {
            Ok(manifest) => {
                by_name.insert(
                    manifest.name.clone(),
                    PluginOptions {
                        plugin: manifest.name,
                        options: manifest.config,
                    },
                );
            }
            Err(errors) => problems.push(format!(
                "{}: plugin.json skipped: {}",
                candidate.path,
                errors.join("; ")
            )),
        }
    }
    (by_name.into_values().collect(), problems)
}

/// The file that marks a directory as owned by the stub writer.
pub const SENTINEL: &str = ".rb-types";

/// The file that says what the library was made from; see [`stamp`].
pub const STAMP: &str = ".rb-stamp";

/// Whether the text is a file `rustbucket types` wrote: `---@meta` on the first line
/// and the marker at the start of the second.
fn is_generated(text: &str) -> bool {
    let mut lines = text.lines();
    lines.next() == Some("---@meta")
        && lines
            .next()
            .is_some_and(|l| l.starts_with(rb_lua::types::GENERATED_MARKER))
}

fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Refuse a directory `rustbucket types` must never own, sentinel or not.
fn check_protected(out: &Path, protected: &[PathBuf]) -> Result<()> {
    let out = resolve(out);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let hit = out.parent().is_none() || home.iter().chain(protected).any(|p| resolve(p) == out);
    if hit {
        anyhow::bail!(
            "refusing to write the type stubs to {}: it is your home, config or data directory (or `/`). \
             Use a fresh directory, or leave --out off for the default",
            out.display()
        );
    }
    Ok(())
}

/// Write the files as the whole library at `out`: a stub the new build no
/// longer has goes, so a removed function stops completing.
///
/// The library is built in a directory next to `out` and swapped in, so a
/// reader or a second writer never sees a half-written directory.
///
/// The directory belongs to the writer only when it holds [`SENTINEL`]. A
/// missing or empty directory is claimed; a non-empty one without the
/// sentinel is refused. With the sentinel, only files the writer wrote
/// (see [`is_generated`]) are replaced or removed; other entries are kept.
/// `protected` lists directories that are refused even with a sentinel (the
/// config and data dirs; `$HOME` and `/` always are).
pub fn write(out: &Path, files: &[StubFile], protected: &[PathBuf], stamp: &str) -> Result<()> {
    check_protected(out, protected)?;
    let sentinel = out.join(SENTINEL);
    if out.exists() {
        if !out.is_dir() {
            anyhow::bail!("{} is not a directory", out.display());
        }
        if !sentinel.exists() {
            let empty = std::fs::read_dir(out)
                .with_context(|| format!("cannot read {}", out.display()))?
                .next()
                .is_none();
            if !empty {
                anyhow::bail!(
                    "{} is not empty and has no {SENTINEL} file, so the type stubs will not go there. \
                     Use a fresh directory, or leave --out off for the default",
                    out.display()
                );
            }
        }
    }
    // Check every file we would replace before changing anything.
    for file in files {
        let path = out.join(&file.name);
        if path.exists() && !std::fs::read_to_string(&path).is_ok_and(|t| is_generated(&t)) {
            anyhow::bail!(
                "{} exists and was not written by `rustbucket types`; move it away or use another --out",
                path.display()
            );
        }
    }
    let parent = out
        .parent()
        .with_context(|| format!("{} has no parent directory", out.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    let work = Scratch::beside(out);
    std::fs::create_dir(&work.new)
        .with_context(|| format!("cannot create {}", work.new.display()))?;
    let put = |name: &str, text: &str| {
        let path = work.new.join(name);
        std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))
    };
    put(
        SENTINEL,
        "This directory is owned by the type stub writer: it replaces the generated .lua files here.\n",
    )?;
    put(STAMP, stamp)?;
    for file in files {
        put(&file.name, &file.text)?;
    }
    let old = swap_in(&work, out)?;
    // What the writer did not write stays, as it did before.
    if let Some(old) = old
        && let Ok(entries) = std::fs::read_dir(&old)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let path = entry.path();
            let ours = name == SENTINEL
                || name == STAMP
                || (path.extension().is_some_and(|e| e == "lua")
                    && std::fs::read_to_string(&path).is_ok_and(|text| is_generated(&text)));
            if !ours && !out.join(&name).exists() {
                let _ = std::fs::rename(&path, out.join(&name));
            }
        }
    }
    Ok(())
}

/// Two names beside the library, removed when it goes out of scope: the new
/// directory being built, and where the old one is set aside.
struct Scratch {
    new: PathBuf,
    old: PathBuf,
}

impl Scratch {
    fn beside(out: &Path) -> Self {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = out
            .file_name()
            .map_or_else(|| "types".into(), |n| n.to_string_lossy().into_owned());
        let tag = format!(".{name}.{}.{n}", std::process::id());
        let dir = out.parent().unwrap_or_else(|| Path::new("."));
        Self {
            new: dir.join(format!("{tag}.new")),
            old: dir.join(format!("{tag}.old")),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.new);
        let _ = std::fs::remove_dir_all(&self.old);
    }
}

/// Put `work.new` at `out`. Returns where the previous library ended up, if
/// there was one. Where the kernel can exchange two directories in one step
/// a reader sees the old library or the new one and nothing in between.
fn swap_in(work: &Scratch, out: &Path) -> Result<Option<PathBuf>> {
    let failed = |e: std::io::Error| anyhow::anyhow!("cannot replace {}: {e}", out.display());
    if !out.exists() {
        match std::fs::rename(&work.new, out) {
            Ok(()) => return Ok(None),
            // Another writer got there first: replace theirs.
            Err(_) if out.exists() => {}
            Err(e) => return Err(failed(e)),
        }
    }
    if exchange(&work.new, out).is_ok() {
        return Ok(Some(work.new.clone()));
    }
    std::fs::rename(out, &work.old).map_err(failed)?;
    std::fs::rename(&work.new, out).map_err(failed)?;
    Ok(Some(work.old.clone()))
}

/// Swap two directories atomically (`renameat2` with `RENAME_EXCHANGE`).
#[cfg(target_os = "linux")]
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let cstr = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
    };
    let (a, b) = (cstr(a)?, cstr(b)?);
    // SAFETY: both pointers are NUL-terminated strings that live for the call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn exchange(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    fn stubs() -> (Vec<FnDoc>, Vec<StubFile>) {
        let docs = collect_docs().expect("docs");
        let (plugins, problems) = plugin_options(&crate::run::bundled_plugins());
        assert!(problems.is_empty(), "{problems:?}");
        let files = rb_lua::types::generate(
            "test",
            &docs,
            &plugins,
            &option_defaults().expect("options"),
        );
        (docs, files)
    }

    fn all_text(files: &[StubFile]) -> String {
        files
            .iter()
            .map(|f| f.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn every_documented_function_has_a_stub() {
        let (docs, files) = stubs();
        assert!(docs.len() > 100, "the registry is read: {}", docs.len());
        let text = all_text(&files);
        for doc in &docs {
            let function = format!("function {}(", doc.path);
            let callable = format!("{} = {{}}", doc.path);
            assert!(
                text.contains(&function) || text.contains(&callable),
                "no stub for {}",
                doc.path
            );
        }
    }

    /// The fields of every `---@class` in `text`, by class name.
    fn classes(
        text: &str,
    ) -> std::collections::HashMap<String, std::collections::HashMap<String, String>> {
        let mut out = std::collections::HashMap::new();
        let mut current = None;
        for line in text.lines() {
            if let Some(name) = line.strip_prefix("---@class ") {
                let name = name.trim().to_string();
                out.entry(name.clone())
                    .or_insert_with(std::collections::HashMap::new);
                current = Some(name);
            } else if let Some(field) = line.strip_prefix("---@field ")
                && let Some(class) = &current
            {
                let (key, rest) = field.split_once(' ').unwrap_or((field, ""));
                let key = key
                    .strip_prefix("[\"")
                    .and_then(|k| k.strip_suffix("\"]"))
                    .unwrap_or(key);
                let ty = rest.split_whitespace().next().unwrap_or("");
                let ty = ty.strip_suffix('?').unwrap_or(ty);
                out.get_mut(class)
                    .expect("class")
                    .insert(key.to_string(), ty.to_string());
            } else if !line.starts_with("---") {
                current = None;
            }
        }
        out
    }

    #[test]
    fn every_option_path_has_a_field_in_the_stubs() {
        let (_, files) = stubs();
        let opt = files.iter().find(|f| f.name == "opt.lua").expect("opt.lua");
        let classes = classes(&opt.text);
        let defaults = option_defaults().expect("options");
        let paths = rb_lua::types::opt::option_paths(&defaults);
        assert!(paths.len() > 100, "only {} option paths", paths.len());
        for path in &paths {
            let mut class = rb_lua::types::opt::ROOT_CLASS.to_string();
            for part in path.split('.') {
                let fields = classes
                    .get(&class)
                    .unwrap_or_else(|| panic!("{path}: {class} is not a class"));
                let ty = fields
                    .get(part)
                    .unwrap_or_else(|| panic!("{path}: {class} has no field {part}"));
                class = ty.clone();
            }
        }
        for key in [
            "todo.enabled",
            "transport.max_retries",
            "transport.max_retry_delay_secs",
            "ui.key_hints.delay_ms",
            "format.formatters_by_ft",
        ] {
            assert!(
                paths.iter().any(|p| p == key),
                "{key} is not an option path"
            );
        }
    }

    #[test]
    fn the_refinements_name_real_options() {
        let defaults = option_defaults().expect("options");
        let paths = rb_lua::types::opt::option_paths(&defaults);
        for (path, _) in rb_lua::types::opt::REFINED {
            assert!(paths.iter().any(|p| p == path), "{path} is not an option");
        }
    }

    #[test]
    fn the_output_parses_as_lua() {
        let (_, files) = stubs();
        let lua = mlua::Lua::new();
        for file in &files {
            lua.load(&file.text)
                .set_name(&file.name)
                .into_function()
                .unwrap_or_else(|e| panic!("{} does not parse: {e}", file.name));
        }
    }

    #[test]
    fn a_known_function_has_the_right_params() {
        let (_, files) = stubs();
        let ui = files.iter().find(|f| f.name == "ui.lua").expect("ui.lua");
        let at = ui
            .text
            .find("function rb.ui.keymap.set(")
            .expect("rb.ui.keymap.set");
        let before = &ui.text[..at];
        let block = &before[before.rfind("\n\n").map_or(0, |i| i + 2)..];
        assert!(block.contains("---@param mode"), "{block}");
        assert!(block.contains("---@param key string"), "{block}");
        assert!(block.contains("UI VM only."), "{block}");
        let setup = all_text(&files);
        assert!(setup.contains("---@param spec rb.PluginSetup"));
        assert!(setup.contains("---@overload fun(import: string)"));
    }

    #[test]
    fn the_spec_globals_are_present() {
        let (_, files) = stubs();
        let text = &files
            .iter()
            .find(|f| f.name == "spec_globals.lua")
            .expect("spec_globals.lua")
            .text;
        for name in ["describe", "it", "pending", "before_each", "after_each"] {
            assert!(text.contains(&format!("function {name}(")), "{name}");
        }
        for name in ["rb.test.session", "rb.test.ui"] {
            assert!(text.contains(&format!("function {name}(")), "{name}");
        }
        assert!(text.contains("assert = Assert"));
        let spec = all_text(&files);
        for field in [
            "[1]",
            "dir",
            "enabled",
            "cond",
            "dependencies",
            "opts",
            "config",
            "init",
            "keys",
            "grants",
        ] {
            assert!(spec.contains(&format!("---@field {field} ")), "{field}");
        }
    }

    #[test]
    fn plugin_options_become_classes_and_an_enum_a_literal_union() {
        let dir = TestDir::new();
        let plugin = dir.path().join("demo");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.json"),
            r#"{"name":"demo","version":"1.0.0","api":">=1, <2","config":{
                "mode":{"type":"enum","values":["fast","slow"],"default":"fast","description":"How"},
                "names":{"type":"list","items":"string"},
                "count":{"type":"integer","min":1,"max":9},
                "on":{"type":"boolean"},
                "ratio":{"type":"number"},
                "label":{"type":"string"}}}"#,
        )
        .unwrap();
        let candidates =
            rb_engine::plugins::scan(&rb_schema::plugin::PluginOrigin::User, 0, dir.path());
        let (plugins, problems) = plugin_options(&candidates);
        assert!(problems.is_empty(), "{problems:?}");
        let files = rb_lua::types::generate("test", &[], &plugins, &Default::default());
        let text = all_text(&files);
        assert!(text.contains("---@class rb.plugins.demo.Opts"), "{text}");
        assert!(
            text.contains("---@field mode (\"fast\"|\"slow\")? How"),
            "{text}"
        );
        assert!(text.contains("---@field names string[]?"), "{text}");
        assert!(text.contains("---@field count integer?"), "{text}");
        assert!(text.contains("---@field on boolean?"), "{text}");
        assert!(text.contains("---@field ratio number?"), "{text}");
        assert!(text.contains("---@field label string?"), "{text}");
    }

    fn stub(name: &str) -> StubFile {
        StubFile {
            name: name.into(),
            text: "---@meta\n-- Generated by `rustbucket types`\n".into(),
        }
    }

    #[test]
    fn write_claims_a_missing_or_empty_dir_and_replaces_only_generated_files() {
        let dir = TestDir::new();
        let out = dir.path().join("fresh");
        write(&out, &[stub("rb.lua")], &[], "").unwrap();
        assert!(out.join(SENTINEL).exists());
        let old = out.join("gone.lua");
        std::fs::write(
            &old,
            "---@meta\n-- Generated by `rustbucket types` (rustbucket 0)\n",
        )
        .unwrap();
        let mine = out.join("mine.lua");
        std::fs::write(&mine, "-- my own file\n").unwrap();
        let quoting = out.join("quoting.lua");
        std::fs::write(
            &quoting,
            "-- notes\nlocal s = 'Generated by `rustbucket types`'\n",
        )
        .unwrap();
        write(&out, &[stub("rb.lua")], &[], "").unwrap();
        assert!(!old.exists());
        assert!(mine.exists());
        assert!(quoting.exists());
        assert!(out.join("rb.lua").exists());
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        write(&empty, &[stub("rb.lua")], &[], "").unwrap();
        assert!(empty.join(SENTINEL).exists());
    }

    #[test]
    fn write_refuses_a_non_empty_dir_without_the_sentinel() {
        let dir = TestDir::new();
        let foreign = dir.path().join("ui.lua");
        std::fs::write(&foreign, "-- mine\n").unwrap();
        let err = write(dir.path(), &[stub("ui.lua")], &[], "").unwrap_err();
        assert!(err.to_string().contains("no .rb-types"), "{err}");
        assert!(err.to_string().contains(&dir.path().display().to_string()));
        assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "-- mine\n");
        assert!(!dir.path().join(SENTINEL).exists());
    }

    #[test]
    fn write_keeps_a_foreign_file_with_a_generated_name_even_with_the_sentinel() {
        let dir = TestDir::new();
        let out = dir.path().join("out");
        write(&out, &[stub("rb.lua")], &[], "").unwrap();
        std::fs::write(out.join("ui.lua"), "-- mine\n").unwrap();
        assert!(write(&out, &[stub("ui.lua")], &[], "").is_err());
        assert_eq!(
            std::fs::read_to_string(out.join("ui.lua")).unwrap(),
            "-- mine\n"
        );
    }

    #[test]
    fn a_rewrite_leaves_no_scratch_directory_and_records_the_stamp() {
        let dir = TestDir::new();
        let out = dir.path().join("types");
        write(&out, &[stub("rb.lua")], &[], "one\n").unwrap();
        write(&out, &[stub("ui.lua")], &[], "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(out.join(STAMP)).unwrap(), "two\n");
        assert!(!out.join("rb.lua").exists());
        assert!(out.join("ui.lua").exists());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["types"], "scratch directories are gone");
    }

    #[test]
    fn the_stamp_changes_with_a_manifest() {
        let dir = TestDir::new();
        let plugin = dir.path().join("p");
        std::fs::create_dir(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"p"}"#).unwrap();
        let make = || {
            vec![Candidate::dir(
                rb_schema::plugin::PluginOrigin::Session,
                0,
                &plugin,
            )]
        };
        let before = stamp(&make());
        assert_eq!(before, stamp(&make()));
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"p","x":1}"#).unwrap();
        assert_ne!(before, stamp(&make()));
        assert!(before.starts_with(crate::version::BUILD_VERSION));
    }

    #[test]
    fn write_refuses_home_the_config_dir_and_root() {
        let dir = TestDir::new();
        let config = dir.path().join("config");
        std::fs::create_dir(&config).unwrap();
        // Even with a sentinel.
        std::fs::write(config.join(SENTINEL), "").unwrap();
        let err = write(
            &config,
            &[stub("rb.lua")],
            std::slice::from_ref(&config),
            "",
        )
        .unwrap_err();
        assert!(err.to_string().contains("refusing"), "{err}");
        assert!(!config.join("rb.lua").exists());
        let err = write(Path::new("/"), &[stub("rb.lua")], &[], "").unwrap_err();
        assert!(err.to_string().contains("refusing"), "{err}");
        if let Some(home) = std::env::var_os("HOME") {
            let err = write(Path::new(&home), &[stub("rb.lua")], &[], "").unwrap_err();
            assert!(err.to_string().contains("refusing"), "{err}");
        }
    }

    #[test]
    fn the_real_registry_has_no_hidden_fallbacks() {
        let (docs, files) = stubs();
        // Path to the reason it is allowed to fall back; empty when none is.
        let known: &[(&str, &str)] = &[];
        let text = all_text(&files);
        let mut fell_back = Vec::new();
        for doc in &docs {
            let fun = format!(
                "---@param ... any\n---@return any\nfunction {}(...) end",
                doc.path
            );
            let callable = format!("---@overload fun(...): any\n{} = {{}}", doc.path);
            if (text.contains(&fun) || text.contains(&callable))
                && !known.iter().any(|(p, _)| *p == doc.path)
            {
                fell_back.push(doc.path.clone());
            }
        }
        assert!(
            fell_back.is_empty(),
            "fell back to `fun(...): any`: {fell_back:?}"
        );
    }

    #[test]
    fn the_kit_types_reach_the_stubs_under_the_marker() {
        let files = component_types("test");
        let kit = files
            .iter()
            .find(|f| f.name == "runtime_kit_kit.lua")
            .unwrap_or_else(|| panic!("{:?}", files.iter().map(|f| &f.name).collect::<Vec<_>>()));
        assert!(is_generated(&kit.text), "{}", &kit.text[..200]);
        assert!(kit.text.contains("---@class rb.ui.kit.Win"));
        assert_eq!(kit.text.matches("---@meta").count(), 1);
    }

    #[test]
    fn the_annotated_lua_modules_reach_the_stubs() {
        let modules = annotated_modules();
        let names: Vec<&str> = modules.iter().map(|(name, _)| name.as_str()).collect();
        for want in [
            "rb.util.str",
            "rb.util.tbl",
            "rb.export.markdown",
            "rb.format",
        ] {
            assert!(names.contains(&want), "{names:?}");
        }
        assert!(
            !names.contains(&"rb.util"),
            "the loader table has no functions"
        );
        let refs: Vec<_> = modules
            .iter()
            .map(|(name, source)| rb_lua::types::LuaModule { name, source })
            .collect();
        let files = rb_lua::types::module_stubs("test", &refs);
        let text = &files[0].text;
        assert!(text.contains("function rb.util.str.trim(s) end"), "{text}");
        assert!(
            text.contains("function rb.export.markdown.render(session) end"),
            "{text}"
        );
        assert!(
            !text.contains("rb.health"),
            "components that are not an API stay out"
        );
    }
}

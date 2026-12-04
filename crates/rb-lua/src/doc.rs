//! API descriptors (plugins A10).
//!
//! Every binding registers a descriptor beside its function: the module and
//! name, parameters with LuaCATS types, return types, the phases and VM kinds
//! it works in, the capability and grant it needs, whether it waits, a
//! description and an example. `rustbucket types` and `rustbucket doc` read them to write the
//! type stubs and the reference. [`check`] walks the live `rb` table and
//! reports a function that has none and a descriptor whose function is gone.
//!
//! [`bind`] sets a function and registers its descriptor in one call, which
//! keeps the two from drifting apart. A binding that exists already can
//! register a descriptor written as a LuaCATS signature with [`FnDoc::sig`].

use crate::shared::{Shared, lock};
use mlua::{FromLuaMulti, IntoLuaMulti, Lua, MaybeSend, Table, Value};
use std::collections::{BTreeMap, BTreeSet};

/// When a function may be called (`lua-api.md` 0.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// A registration. Works while loading and raises after the freeze.
    Reg,
    /// Needs a live session or callback. Raises while loading.
    Run,
    /// Callable at load.
    Load,
}

/// The VM kinds a function lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VmKind {
    Session,
    Daemon,
    Ui,
}

impl VmKind {
    pub const ALL: [VmKind; 3] = [VmKind::Session, VmKind::Daemon, VmKind::Ui];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamDoc {
    pub name: String,
    /// A LuaCATS type, without the `?`.
    pub ty: String,
    pub optional: bool,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FnDoc {
    /// The full path: `rb.json.encode`.
    pub path: String,
    pub params: Vec<ParamDoc>,
    pub returns: Vec<String>,
    pub phases: Vec<Phase>,
    pub vms: Vec<VmKind>,
    pub capability: Option<String>,
    pub grant: Option<String>,
    pub is_async: bool,
    pub description: String,
    pub example: Option<String>,
    /// Other signatures of the same path, from VMs that document it
    /// differently. Filled by `types::merge_docs`.
    pub overloads: Vec<String>,
}

impl FnDoc {
    /// A descriptor that is callable in every VM kind, with no parameters.
    pub fn new(path: &str, description: &str) -> Self {
        Self {
            path: path.to_string(),
            params: Vec::new(),
            returns: Vec::new(),
            phases: Vec::new(),
            vms: VmKind::ALL.to_vec(),
            capability: None,
            grant: None,
            is_async: false,
            description: description.to_string(),
            example: None,
            overloads: Vec::new(),
        }
    }

    /// A descriptor from a LuaCATS signature, `fun(name: type, opt?: type): ret, ret`.
    /// An unparsable signature is a programming error and panics, which the
    /// first test that installs the binding shows.
    pub fn sig(path: &str, signature: &str, description: &str) -> Self {
        let mut doc = Self::new(path, description);
        let (params, returns) = parse_signature(signature)
            .unwrap_or_else(|| panic!("descriptor {path}: bad signature {signature:?}"));
        doc.params = params;
        doc.returns = returns;
        doc
    }

    pub fn param(mut self, name: &str, ty: &str) -> Self {
        self.params.push(ParamDoc {
            name: name.to_string(),
            ty: ty.to_string(),
            optional: false,
            description: String::new(),
        });
        self
    }

    pub fn opt_param(mut self, name: &str, ty: &str) -> Self {
        self.params.push(ParamDoc {
            name: name.to_string(),
            ty: ty.to_string(),
            optional: true,
            description: String::new(),
        });
        self
    }

    pub fn returns(mut self, ty: &str) -> Self {
        self.returns.push(ty.to_string());
        self
    }

    pub fn phase(mut self, phase: Phase) -> Self {
        self.phases.push(phase);
        self
    }

    pub fn vms(mut self, vms: &[VmKind]) -> Self {
        self.vms = vms.to_vec();
        self
    }

    pub fn capability(mut self, capability: &str) -> Self {
        self.capability = Some(capability.to_string());
        self
    }

    pub fn grant(mut self, grant: &str) -> Self {
        self.grant = Some(grant.to_string());
        self
    }

    pub fn is_async(mut self) -> Self {
        self.is_async = true;
        self
    }

    pub fn example(mut self, example: &str) -> Self {
        self.example = Some(example.to_string());
        self
    }

    /// The module the function sits in: `rb.json` for `rb.json.encode`.
    pub fn module(&self) -> &str {
        self.path.rsplit_once('.').map_or("", |(module, _)| module)
    }

    /// The function's own name: `encode`.
    pub fn name(&self) -> &str {
        self.path
            .rsplit_once('.')
            .map_or(&self.path, |(_, name)| name)
    }
}

/// The descriptors of one module, in name order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiDoc {
    pub module: String,
    pub functions: Vec<FnDoc>,
}

/// Register a descriptor. A second descriptor for the same path replaces the
/// first.
pub fn register(lua: &Lua, doc: FnDoc) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    lock(&shared.docs).insert(doc.path.clone(), doc);
    Ok(())
}

pub fn register_all(lua: &Lua, docs: impl IntoIterator<Item = FnDoc>) -> mlua::Result<()> {
    for doc in docs {
        register(lua, doc)?;
    }
    Ok(())
}

/// Set `table[name]` to a Rust function and register its descriptor. `name`
/// is the last part of the descriptor's path.
pub fn bind<A, R, F>(lua: &Lua, table: &Table, doc: FnDoc, f: F) -> mlua::Result<()>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    table.set(doc.name(), lua.create_function(f)?)?;
    register(lua, doc)
}

/// Every registered descriptor, grouped by module.
pub fn collect(lua: &Lua) -> mlua::Result<Vec<ApiDoc>> {
    let shared = Shared::of(lua)?;
    let docs = lock(&shared.docs);
    let mut by_module: BTreeMap<String, Vec<FnDoc>> = BTreeMap::new();
    for doc in docs.values() {
        by_module
            .entry(doc.module().to_string())
            .or_default()
            .push(doc.clone());
    }
    Ok(by_module
        .into_iter()
        .map(|(module, functions)| ApiDoc { module, functions })
        .collect())
}

/// The result of [`check`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Functions reachable from `rb` with no descriptor.
    pub undocumented: Vec<String>,
    /// Descriptors whose path holds no function.
    pub stale: Vec<String>,
}

impl Coverage {
    pub fn is_complete(&self) -> bool {
        self.undocumented.is_empty() && self.stale.is_empty()
    }
}

/// Walk `rb` (the bindings table of `lua`) and compare it with the
/// descriptors.
pub fn check(lua: &Lua) -> mlua::Result<Coverage> {
    let rb = crate::vm::rb_table(lua)?;
    let mut found = BTreeSet::new();
    let mut seen = BTreeSet::new();
    walk(&rb, "rb", &mut found, &mut seen)?;
    // A namespace another VM owns takes any call here: its descriptors are
    // that VM's, not stale.
    let mut inert = Vec::new();
    for pair in rb.pairs::<Value, Value>() {
        if let (Value::String(key), Value::UserData(data)) = pair?
            && crate::inert::is_inert(&data)
        {
            inert.push(format!("rb.{}.", key.to_str()?));
        }
    }
    let shared = Shared::of(lua)?;
    let docs = lock(&shared.docs);
    Ok(Coverage {
        undocumented: found
            .iter()
            .filter(|path| !docs.contains_key(*path))
            .cloned()
            .collect(),
        stale: docs
            .keys()
            .filter(|path| !found.contains(*path))
            .filter(|path| !inert.iter().any(|prefix| path.starts_with(prefix)))
            .cloned()
            .collect(),
    })
}

fn walk(
    table: &Table,
    path: &str,
    found: &mut BTreeSet<String>,
    seen: &mut BTreeSet<usize>,
) -> mlua::Result<()> {
    if !seen.insert(table.to_pointer() as usize) {
        return Ok(());
    }
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else { continue };
        let key = key.to_str()?;
        let child = format!("{path}.{key}");
        match value {
            Value::Function(_) => {
                found.insert(child);
            }
            Value::Table(inner) => {
                // A table with `__call` is called like a function, and has its
                // descriptor as one.
                let callable = inner
                    .metatable()
                    .is_some_and(|meta| meta.contains_key("__call").unwrap_or(false));
                if callable {
                    found.insert(child.clone());
                }
                walk(&inner, &child, found, seen)?
            }
            _ => {}
        }
    }
    Ok(())
}

type Signature = (Vec<ParamDoc>, Vec<String>);

/// Parse `fun(a: T, b?: U, c: V?): R1, R2`.
fn parse_signature(signature: &str) -> Option<Signature> {
    let rest = signature.trim().strip_prefix("fun(")?;
    let mut depth = 0usize;
    let mut close = None;
    for (index, ch) in rest.char_indices() {
        match ch {
            '(' | '<' | '{' | '[' => depth += 1,
            '>' | '}' | ']' => depth = depth.checked_sub(1)?,
            ')' if depth == 0 => {
                close = Some(index);
                break;
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    let close = close?;
    let params = split_top(&rest[..close])
        .into_iter()
        .map(|part| {
            let (name, ty) = part.split_once(':')?;
            let mut name = name.trim().to_string();
            let mut ty = ty.trim().to_string();
            let mut optional = false;
            if let Some(stripped) = name.strip_suffix('?') {
                name = stripped.to_string();
                optional = true;
            }
            if let Some(stripped) = ty.strip_suffix('?') {
                ty = stripped.to_string();
                optional = true;
            }
            Some(ParamDoc {
                name,
                ty,
                optional,
                description: String::new(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let tail = rest[close + 1..].trim();
    let returns = match tail.strip_prefix(':') {
        Some(returns) => split_top(returns),
        None if tail.is_empty() => Vec::new(),
        None => return None,
    };
    Some((params, returns))
}

/// Split at commas outside brackets, trimmed, dropping empty parts.
fn split_top(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        match ch {
            '(' | '<' | '{' | '[' => depth += 1,
            ')' | '>' | '}' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(text[start..index].trim().to_string());
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(text[start..].trim().to_string());
    parts.retain(|part| !part.is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_parses_into_params_and_returns() {
        let doc = FnDoc::sig(
            "rb.x.f",
            "fun(a: string, b?: integer, c: table<string, json>?, d: fun(x: T): U): boolean, string?",
            "f",
        );
        let names: Vec<_> = doc
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.ty.as_str(), p.optional))
            .collect();
        assert_eq!(
            names,
            [
                ("a", "string", false),
                ("b", "integer", true),
                ("c", "table<string, json>", true),
                ("d", "fun(x: T): U", false),
            ]
        );
        assert_eq!(doc.returns, ["boolean", "string?"]);
        assert_eq!(doc.module(), "rb.x");
        assert_eq!(doc.name(), "f");
    }

    #[test]
    fn a_signature_with_no_params_or_returns() {
        let doc = FnDoc::sig("rb.f", "fun()", "f");
        assert!(doc.params.is_empty() && doc.returns.is_empty());
    }

    #[test]
    fn a_bad_signature_is_refused() {
        assert!(parse_signature("function(a)").is_none());
        assert!(parse_signature("fun(a string)").is_none());
        assert!(parse_signature("fun(a: T) junk").is_none());
    }

    #[test]
    fn bind_sets_the_function_and_the_descriptor() {
        let lua = Lua::new();
        let table = lua.create_table().unwrap();
        bind(
            &lua,
            &table,
            FnDoc::new("rb.t.add", "adds")
                .param("a", "integer")
                .param("b", "integer")
                .returns("integer"),
            |_, (a, b): (i64, i64)| Ok(a + b),
        )
        .unwrap();
        lua.globals().set("t", table).unwrap();
        assert_eq!(lua.load("return t.add(1, 2)").eval::<i64>().unwrap(), 3);
        let docs = collect(&lua).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].module, "rb.t");
        assert_eq!(docs[0].functions[0].name(), "add");
    }

    #[test]
    fn check_names_a_function_with_no_descriptor_and_a_stale_descriptor() {
        let lua = Lua::new();
        let rb = crate::vm::rb_table(&lua).unwrap();
        let ns = lua.create_table().unwrap();
        bind(&lua, &ns, FnDoc::new("rb.ns.known", "k"), |_, ()| Ok(())).unwrap();
        ns.set("unknown", lua.create_function(|_, ()| Ok(())).unwrap())
            .unwrap();
        rb.set("ns", ns).unwrap();
        register(&lua, FnDoc::new("rb.ns.gone", "g")).unwrap();
        let coverage = check(&lua).unwrap();
        assert_eq!(coverage.undocumented, ["rb.ns.unknown"]);
        assert_eq!(coverage.stale, ["rb.ns.gone"]);
        assert!(!coverage.is_complete());
    }
}

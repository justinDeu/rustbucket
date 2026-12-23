//! API descriptors of the bindings the daemon host installs.

use mlua::Lua;
use rb_lua::doc::{FnDoc, Phase, VmKind, register_all};

pub fn register(lua: &Lua) -> mlua::Result<()> {
    register_all(lua, descriptors())
}

/// The registries and the hooks are installed in every VM the host builds,
/// the session's and the daemon's.
fn descriptors() -> Vec<FnDoc> {
    use VmKind::{Daemon, Session};
    let both = [Session, Daemon];
    let mut docs = Vec::new();
    let mut add = |doc: FnDoc| docs.push(doc.vms(&both));

    // Agents, team templates, pipelines.
    add(FnDoc::sig(
        "rb.team_template.register",
        "fun(name: string, spec: table)",
        "Register a team template. The same name replaces it.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.team_template.get",
        "fun(name: string): table",
        "A snapshot of a team template. Raises when it is not registered.",
    ));
    add(FnDoc::sig(
        "rb.team_template.names",
        "fun(): string[]",
        "The names of the registered team templates.",
    ));
    add(FnDoc::sig(
        "rb.team_template.clear_all",
        "fun()",
        "Remove every team template.",
    ));
    add(FnDoc::sig(
        "rb.pipeline.register",
        "fun(name: string, spec: table)",
        "Register a pipeline. The same name replaces it.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.pipeline.get",
        "fun(name: string): table",
        "A snapshot of a pipeline. Raises when it is not registered.",
    ));
    add(FnDoc::sig(
        "rb.pipeline.names",
        "fun(): string[]",
        "The names of the registered pipelines.",
    ));
    add(FnDoc::sig(
        "rb.pipeline.clear_all",
        "fun()",
        "Remove every pipeline.",
    ));

    // Providers and auth.
    add(FnDoc::sig(
        "rb.providers.catalog",
        "fun(entries: table<string, table>)",
        "Declare catalog entries: known endpoints and auth hints that are not usable until registered. The `providers` plugin uses it.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.providers.register",
        "fun(name: string, opts: rb.providers.Options?)",
        "Register a catalog entry. Set `max_concurrent_requests` in the user config to limit simultaneous model requests across the daemon for this provider. Zero disables the limit. `opts` overrides `auth`, `default_model`, `base_url` and `models`, which is a list of names, a map of model id to metadata (`context_window`, `max_output_tokens`, `efforts`, `effort_names`, `default_effort`, `thinking`, `modalities`, `pricing`, `transport`) or a function over the merged list. For Chat Completions, `effort_names = { low = 'minimal' }` sends `reasoning_effort` at the mapped level. `transport = { max_retries, max_retry_delay_secs, stream_idle_timeout_secs }` sets the limits for every model of the provider.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.providers.add",
        "fun(spec: rb.providers.Options)",
        "Declare and register a provider in one call. `spec.name` is required.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.providers.setup",
        "fun(entries: table<string, rb.providers.Options>)",
        "Declare and register several providers.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.providers.list",
        "fun(): string[]",
        "The names of the providers, registered or not.",
    ));
    add(FnDoc::sig(
        "rb.providers.get",
        "fun(name: string): table?",
        "A provider's spec table, or `nil`.",
    ));
    add(FnDoc::sig(
        "rb.providers.builtin",
        "fun(): table<string, table>",
        "The bundled catalog, in the shape `catalog` takes.",
    ));
    add(FnDoc::sig(
        "rb.auth.env",
        "fun(var: string): table",
        "An auth marker: read the key from an environment variable.",
    ));
    add(FnDoc::sig(
        "rb.auth.oauth",
        "fun(): table",
        "An auth marker: use the provider's OAuth login.",
    ));
    add(FnDoc::sig(
        "rb.auth.stored",
        "fun(): table",
        "An auth marker: use the key the app stored.",
    ));
    add(FnDoc::sig(
        "rb.auth.fn",
        "fun(f: fun(): string): table",
        "An auth marker: a function returns the key. It runs when a key is needed and again after the endpoint rejects the key.",
    ));
    add(FnDoc::sig(
        "rb.auth.command",
        "fun(spec: { argv: string[], cache_secs: integer? }): table",
        "An auth marker: a helper command prints the key.",
    ));

    // Hooks.
    add(FnDoc::sig(
        "rb.on",
        "fun(event: string, handler: fun(ctx: table): any, opts: { priority: integer?, guard: boolean?, match: table?, timeout_ms: integer?, id: string? }?): table",
        "Register a handler for an event. The returned handle has `id` and `remove`. A session VM \
         takes session events. The daemon VM takes daemon events (`daemon.start`, `session.opened`, \
         `turn.finished`, ...) and, as scratch, session events, which it never fires. A daemon \
         event is passive: `guard` and `match` are refused.",
    )
    .phase(Phase::Reg));
    add(FnDoc::sig(
        "rb.off",
        "fun(handle: table)",
        "Remove a handler through its handle.",
    ));
    add(FnDoc::sig(
        "rb.hooks.list",
        "fun(event: string?): table[]",
        "The registered handlers, in the order they run.",
    ));
    add(FnDoc::sig(
        "rb.hooks.register_command",
        "fun(spec: table)",
        "Register a command hook: `{ event, command, id?, match?, timeout_ms?, guard?, priority? }`, a program that gets the event as JSON on stdin. It has the registering file's own power.",
    )
    .phase(Phase::Reg));
    docs
}

#[cfg(test)]
mod tests {
    use crate::script::LuaHost;

    /// The daemon VM has the same bindings and `rb.sessions` besides, and
    /// each has a descriptor.
    #[test]
    fn every_binding_of_the_daemon_vm_has_a_descriptor() {
        let host = LuaHost::daemon().expect("host");
        host.load_bundled().expect("stdlib");
        let coverage = rb_lua::doc::check(host.lua()).expect("check");
        assert!(coverage.is_complete(), "{coverage:#?}");
        let documented: Vec<String> = rb_lua::doc::collect(host.lua())
            .expect("collect")
            .into_iter()
            .flat_map(|module| module.functions)
            .map(|doc| doc.path)
            .collect();
        for path in ["rb.sessions.list", "rb.sessions.info"] {
            assert!(documented.iter().any(|p| p == path), "{path} is documented");
        }
        // A session VM has it as the daemon's: it takes calls and drops them.
        let session = LuaHost::new().expect("host");
        let kind: String = session
            .lua()
            .load("rb.sessions.list() return type(rb.sessions)")
            .eval()
            .expect("eval");
        assert_eq!(
            kind, "userdata",
            "rb.sessions is the daemon VM's, inert here"
        );
    }

    #[test]
    fn every_daemon_binding_has_a_descriptor() {
        let host = LuaHost::new().expect("host");
        host.load_bundled().expect("stdlib");
        let coverage = rb_lua::doc::check(host.lua()).expect("check");
        assert!(coverage.is_complete(), "{coverage:#?}");
    }
}

//! `rb.ui.session`: the session tree this client is attached to, and what a
//! script can do with it. The tree is the top-level session, its child
//! agents and the clients attached to it. The runtime keeps a copy current
//! from the daemon's events, so reading it asks nothing.
//!
//! Three calls act. `focus` opens or closes a child's view inside the
//! attachment and never leaves the session. `attach` switches this client to
//! another live tree, so it is guarded as `rb.ui.session.resume` is.
//! `detach_client` asks the daemon to detach another client.

use super::super::*;
use super::effects::UiEffect;
use super::spec;
use super::statusline::ui_doc;
use rb_ipc::{ClientInfo, LiveChild};
use rb_lua::doc::bind;

/// What the runtime keeps of the tree for Lua.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveTree {
    /// The top-level session on show.
    pub session_id: Option<String>,
    /// The child this client views, from its own view's state: it changes the
    /// moment the view does, before the daemon's `ClientFocused` returns.
    pub focus: Option<String>,
    /// This client's id among `clients`, once the daemon said it.
    pub you: Option<u64>,
    pub clients: Vec<ClientInfo>,
    pub children: Vec<LiveChild>,
}

impl LiveTree {
    /// The alias path of the focused child (`@a/b`).
    fn focus_path(&self) -> Option<String> {
        LiveChild::path_of(&self.children, self.focus.as_deref()?)
    }

    fn client_rows(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.clients
                .iter()
                .map(|client| {
                    let mut row = serde_json::to_value(client).unwrap_or_default();
                    if let Some(map) = row.as_object_mut() {
                        map.insert("self".into(), (Some(client.id) == self.you).into());
                        if let Some(path) = client
                            .focus
                            .as_deref()
                            .and_then(|focus| LiveChild::path_of(&self.children, focus))
                        {
                            map.insert("focus_path".into(), path.into());
                        }
                    }
                    row
                })
                .collect(),
        )
    }
}

fn child_rows(children: &[LiveChild]) -> serde_json::Value {
    serde_json::Value::Array(
        children
            .iter()
            .map(|child| {
                serde_json::json!({
                    "id": child.id,
                    "alias": child.alias,
                    "agent": child.agent,
                    "status": child.status,
                    "depth": child.depth,
                    "children": child_rows(&child.children),
                })
            })
            .collect(),
    )
}

pub(in crate::lua) fn register(
    lua: &Lua,
    session: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let live = registries.live.clone();
    bind(
        lua,
        session,
        ui_doc(
            "rb.ui.session.current",
            "fun(): { session_id: string?, focus: string?, focus_alias: string?, focus_path: string? }",
            "The session on show and this client's focus in its tree. `focus` is the id of the child whose view is open, `focus_alias` its alias and `focus_path` its address (`@a/b`); all three are nil while the view shows the top-level session itself.",
        ),
        move |lua, ()| {
            let tree = live.lock().map_err(lock_err)?;
            let row = serde_json::json!({
                "session_id": tree.session_id,
                "focus": tree.focus,
                "focus_alias": tree
                    .focus
                    .as_deref()
                    .and_then(|id| LiveChild::find(&tree.children, id))
                    .map(|child| child.alias.clone()),
                "focus_path": tree.focus_path(),
            });
            json_to_lua_value(lua, &row)
        },
    )?;

    let live = registries.live.clone();
    bind(
        lua,
        session,
        ui_doc(
            "rb.ui.session.tree",
            "fun(): { session_id: string?, focus: string?, you: integer?, clients: { id: integer, kind: string, name: string, pid: integer?, instance: string?, attached_at: integer, owns_input: boolean, focus: string?, focus_path: string?, return_hold: boolean?, owner_hold: boolean?, self: boolean }[], children: { id: string, alias: string, agent: string, status: string, depth: integer, children: table[] }[] }",
            "The tree this client is attached to: its clients (this one has `self = true`; a client that left and whose process lives is a `return_hold`, and a connection that closes the session when it ends is an `owner_hold`) and the child agents under the session, nested. Each client's `focus` is the child it views, or nil for the session itself. It comes from a copy the client keeps current from the daemon's events, with no round trip, so it is cheap to call on every frame.",
        ),
        move |lua, ()| {
            let tree = live.lock().map_err(lock_err)?;
            let row = serde_json::json!({
                "session_id": tree.session_id,
                "focus": tree.focus,
                "you": tree.you,
                "clients": tree.client_rows(),
                "children": child_rows(&tree.children),
            });
            json_to_lua_value(lua, &row)
        },
    )?;

    let live = registries.live.clone();
    bind(
        lua,
        session,
        ui_doc(
            "rb.ui.session.clients",
            "fun(): table[]",
            "The clients attached to the session on show: the `clients` of `rb.ui.session.tree()`. Count them for a status line, list them in a modal.",
        ),
        move |lua, ()| {
            let tree = live.lock().map_err(lock_err)?;
            json_to_lua_value(lua, &tree.client_rows())
        },
    )?;

    let effects = registries.effects.clone();
    let live = registries.live.clone();
    bind(
        lua,
        session,
        ui_doc(
            "rb.ui.session.focus",
            "fun(target: string?)",
            "Open the view of a child agent of the session on show, or close the view with `nil`. `target` is the child's session id, or its address in the tree: `@alias` for a child of the session, `@a/b` for the child `b` of the child `a`. A running child opens live, a finished one shows its saved transcript. It is a view inside this client's attachment, never a switch of session, and it is never guarded or confirmed. An address that names no child is an error.",
        ),
        move |_, target: Option<String>| {
            let target = target.filter(|target| !target.trim().is_empty());
            let child = match target {
                None => None,
                Some(target) => {
                    let tree = live.lock().map_err(lock_err)?;
                    let child = rb_ipc::resolve_child(&tree.children, target.trim())
                        .map_err(|e| spec::error("rb.ui.session.focus", e))?;
                    Some(child.id.clone())
                }
            };
            effects.push(UiEffect::FocusChild(child));
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        session,
        ui_doc(
            "rb.ui.session.attach",
            "fun(session_id: string)",
            "Attach this client to another live session tree, when the loop can wait, and switch the view to it. `session_id` is a top-level session, or a child agent: then the view attaches to the child's session and opens the child's view. The session on show is left, so the switch is guarded like `rb.ui.session.resume`: a turn running in a session this client is the last to hold refuses it, and work that would stop asks first through `rb.ui.session_leave`. A session that is not live is refused with a notice; resume it instead.",
        ),
        move |_, session_id: String| {
            if session_id.trim().is_empty() {
                return Err(spec::error("rb.ui.session.attach", "session_id is empty"));
            }
            effects.push(UiEffect::AttachSession(session_id.trim().to_string()));
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    let live = registries.live.clone();
    bind(
        lua,
        session,
        ui_doc(
            "rb.ui.session.detach_client",
            "fun(client_id: integer)",
            "Ask the daemon to detach another client of the session on show (a `client_id` of `rb.ui.session.clients()`), or to let go of a hold kept for a client that went away. The client is told who detached it and leaves; the session stays while something else holds it. Detaching this client's own id is refused by the daemon: leave with `/quit` or `rb.ui.session.attach`.",
        ),
        move |_, client_id: u64| {
            let session_id = live
                .lock()
                .map_err(lock_err)?
                .session_id
                .clone()
                .ok_or_else(|| spec::error("rb.ui.session.detach_client", "no session on show"))?;
            effects.push(UiEffect::SendIpc(
                rb_ipc::ClientRequest::DetachClient {
                    session_id,
                    client_id,
                },
                None,
            ));
            Ok(())
        },
    )?;
    Ok(())
}

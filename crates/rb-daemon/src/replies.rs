//! The events that answer a query: the engine returns typed values, and the
//! wire carries them as `ServerEvent`s.

use base64::Engine as _;
use rb_engine::{
    ModeListing, ModelListing, ProviderListing, RootsListing, ServedEnd, SessionActivity,
};
use rb_ipc::{ImagePayload, ServedToolStatus, ServerEvent};

pub(crate) fn provider_list(listing: ProviderListing) -> ServerEvent {
    let ProviderListing { providers, current } = listing;
    ServerEvent::ProviderList { providers, current }
}

pub(crate) fn model_list(listing: ModelListing) -> ServerEvent {
    let ModelListing {
        provider,
        models,
        current,
        source,
        context_window,
        details,
    } = listing;
    ServerEvent::ModelList {
        provider,
        models,
        current,
        source,
        context_window,
        details,
    }
}

pub(crate) fn mode_list(listing: ModeListing, picker_id: Option<u64>) -> ServerEvent {
    let ModeListing { modes, current } = listing;
    ServerEvent::PermissionModeList {
        modes,
        current,
        picker_id,
    }
}

pub(crate) fn session_status(session_id: String, activity: SessionActivity) -> ServerEvent {
    let SessionActivity {
        live,
        held,
        busy,
        clients,
        turn,
        work,
    } = activity;
    ServerEvent::SessionStatus {
        session_id,
        live,
        held,
        busy,
        clients,
        turn,
        work,
    }
}

pub(crate) fn workspace_roots(session_id: String, listing: RootsListing) -> ServerEvent {
    let RootsListing { roots, notice } = listing;
    ServerEvent::WorkspaceRoots {
        session_id,
        roots,
        notice: Some(notice),
    }
}

/// How a served call ended, as the event that answers it. A session the
/// daemon cannot serve a call in is an `Error`: the call never reached a
/// tool and no result stands for it.
pub(crate) fn served_result(
    call_id: String,
    name: &str,
    ended: anyhow::Result<ServedEnd>,
) -> ServerEvent {
    match ended {
        Ok(ServedEnd::Done {
            text,
            is_error,
            images,
        }) => ServerEvent::ServedToolResult {
            call_id,
            text,
            is_error,
            status: ServedToolStatus::Done,
            images: images
                .into_iter()
                .enumerate()
                .map(|(i, image)| ImagePayload {
                    name: image.name.unwrap_or_else(|| format!("image {}", i + 1)),
                    media_type: image.media_type,
                    data: base64::engine::general_purpose::STANDARD.encode(image.data),
                })
                .collect(),
        },
        Ok(ServedEnd::UnknownTool) => ServerEvent::ServedToolResult {
            call_id,
            text: format!("unknown tool: {name}"),
            is_error: true,
            status: ServedToolStatus::UnknownTool,
            images: Vec::new(),
        },
        Ok(ServedEnd::BadArguments(why)) => ServerEvent::ServedToolResult {
            call_id,
            text: why,
            is_error: true,
            status: ServedToolStatus::BadArguments,
            images: Vec::new(),
        },
        Err(e) => ServerEvent::Error {
            message: format!("{e:#}"),
            code: None,
        },
    }
}

/// How a plugin request ended, as the event that answers it. A failure is a
/// reply too, so the client that waits on `id` hears of it.
pub(crate) fn plugin_reply(
    id: u64,
    plugin: String,
    method: String,
    ended: Result<serde_json::Value, String>,
) -> ServerEvent {
    let (result, error) = match ended {
        Ok(result) => (result, None),
        Err(error) => (serde_json::Value::Null, Some(error)),
    };
    ServerEvent::PluginReply {
        id,
        plugin,
        method,
        result,
        error,
    }
}

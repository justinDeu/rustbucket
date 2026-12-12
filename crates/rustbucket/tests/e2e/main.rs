//! End-to-end tests: the real `rustbucket` binary against a scripted fake
//! chat-completions server. One test binary holds every scenario, so the
//! dependencies are linked once. `harness` is the reusable part, standing on
//! `rb-testing`. A feature adds `mod <feature>;` below and a file of
//! scenarios beside this one.

mod acp;
mod approval;
mod bundled;
mod cancel;
mod commands;
mod compaction;
mod daemon_vm;
mod development;
mod exec_supervisor;
mod file_tools;
mod grants;
mod harness;
mod headless;
mod hooks;
mod image_input;
mod inject_seam;
mod jobs;
mod leaks;
mod live;
mod lua_host_api;
mod lua_session;
mod lua_tools;
mod mcp_client;
mod mcp_server;
mod observer;
mod paging;
mod plan_mode;
mod plugin_channel;
mod plugin_git;
mod plugin_model;
mod plugin_reminders;
mod plugin_specs;
mod plugin_todo;
mod prompt_sections;
mod prompt_stability;
mod provider_kinds;
mod rb_lua;
mod restart;
mod rewind;
mod roots_trust;
mod run;
mod sessions;
mod spawn;
mod steering;
mod stubs;
mod swap;
mod tui_reconnect;
mod ui_inspection;
mod web_fetch;
mod workspace;

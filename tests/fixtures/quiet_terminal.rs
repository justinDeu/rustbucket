//! Runtime-only snapshot of the Claude Code-inspired example config; no legacy inspection adapter.
//! Shared by engine and UI loader tests without a cross-layer crate dependency.
pub fn copy_to(root: &std::path::Path) {
    for (path, source) in [
        ("init.lua", include_str!("quiet-terminal/init.lua")),
        (
            "lua/config/options.lua",
            include_str!("quiet-terminal/lua/config/options.lua"),
        ),
        (
            "lua/config/ui.lua",
            include_str!("quiet-terminal/lua/config/ui.lua"),
        ),
        (
            "lua/config/ui_settings.lua",
            include_str!("quiet-terminal/lua/config/ui_settings.lua"),
        ),
        (
            "lua/config/appearance.lua",
            include_str!("quiet-terminal/lua/config/appearance.lua"),
        ),
        (
            "lua/config/quiet_chrome.lua",
            include_str!("quiet-terminal/lua/config/quiet_chrome.lua"),
        ),
        (
            "lua/plugins/init.lua",
            include_str!("quiet-terminal/lua/plugins/init.lua"),
        ),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
}

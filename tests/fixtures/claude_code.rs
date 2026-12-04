//! Current Claude Code-inspired config; production sources, not an inspection adapter.
pub fn copy_to(root: &std::path::Path) {
    for (path, source) in [
        ("init.lua", include_str!("claude-code/init.lua")),
        (
            "lua/config/options.lua",
            include_str!("claude-code/lua/config/options.lua"),
        ),
        (
            "lua/config/ui.lua",
            include_str!("claude-code/lua/config/ui.lua"),
        ),
        (
            "lua/config/ui_settings.lua",
            include_str!("claude-code/lua/config/ui_settings.lua"),
        ),
        (
            "lua/config/appearance.lua",
            include_str!("claude-code/lua/config/appearance.lua"),
        ),
        (
            "lua/config/quiet_chrome.lua",
            include_str!("claude-code/lua/config/quiet_chrome.lua"),
        ),
        (
            "lua/plugins/init.lua",
            include_str!("claude-code/lua/plugins/init.lua"),
        ),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
}

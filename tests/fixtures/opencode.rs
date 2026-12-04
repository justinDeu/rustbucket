//! Exact distributable config, shared by engine and UI real-loader tests.
pub fn copy_to(root: &std::path::Path) {
    for (path, source) in [
        ("init.lua", include_str!("opencode/init.lua")),
        (
            "lua/opencode/options.lua",
            include_str!("opencode/lua/opencode/options.lua"),
        ),
        (
            "lua/opencode/theme.lua",
            include_str!("opencode/lua/opencode/theme.lua"),
        ),
        (
            "lua/opencode/chrome.lua",
            include_str!("opencode/lua/opencode/chrome.lua"),
        ),
        (
            "lua/opencode/tools.lua",
            include_str!("opencode/lua/opencode/tools.lua"),
        ),
        (
            "lua/opencode/keys.lua",
            include_str!("opencode/lua/opencode/keys.lua"),
        ),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
}

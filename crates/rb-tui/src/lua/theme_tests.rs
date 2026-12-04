//! The theme registry through Lua: `extends`, the palette and the color
//! names a style can use.

use super::*;
use crate::theme::UiColor;

fn bundled_host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("host");
    host.load_stdlib().expect("the bundled plugins load");
    host
}

fn run(host: &UiLuaHost, source: &str) -> mlua::Result<()> {
    host.lua.load(source).set_name("test").exec()
}

#[test]
fn extends_starts_from_the_parent_and_the_child_wins() {
    let host = UiLuaHost::new().unwrap();
    run(
        &host,
        r##"
        rb.ui.theme.register("base", {
          palette = { accent = "#112233", dim = "#445566", bg = "#010101", fg = "#fefefe" },
          styles = { body = { fg = "#111111" }, ["body.dim"] = { fg = "#222222" } },
        })
        rb.ui.theme.register("kid", {
          extends = "base",
          palette = { accent = "#aabbcc", bg = "#020202" },
          styles = { body = { fg = "#999999", bold = true } },
        })
        "##,
    )
    .unwrap();
    let themes = host.registries.themes.lock().unwrap();
    let (base, kid) = (themes.get("base").unwrap(), themes.get("kid").unwrap());
    assert_eq!(kid.styles.len(), 2, "the parent's styles come along");
    let body = &kid.styles["body"];
    assert_eq!(body.fg, Some(UiColor::Hex("#999999".into())));
    assert!(body.bold, "the child's own style replaces the parent's");
    assert_eq!(kid.styles["body.dim"], base.styles["body.dim"]);
    assert_eq!(kid.palette.len(), 4);
    assert_eq!(kid.palette["accent"], UiColor::Hex("#aabbcc".into()));
    assert_eq!(
        kid.palette["dim"],
        UiColor::Hex("#445566".into()),
        "a palette color the child did not name is the parent's"
    );
    assert_eq!(kid.palette["bg"], UiColor::Hex("#020202".into()));
    assert_eq!(kid.palette["fg"], base.palette["fg"]);
}

#[test]
fn a_spec_with_a_base_table_is_refused() {
    let host = UiLuaHost::new().unwrap();
    let error = run(
        &host,
        r##"rb.ui.theme.register("old", { base = { bg = "#000000", fg = "#ffffff" } })"##,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("theme 'old'")
            && error.contains("`base` was removed; move its keys into `palette`"),
        "{error}"
    );
}

#[test]
fn a_theme_without_bg_and_fg_is_refused_unless_it_inherits_them() {
    let host = UiLuaHost::new().unwrap();
    let error = run(&host, r#"rb.ui.theme.register("bare", { palette = {} })"#)
        .unwrap_err()
        .to_string();
    assert!(error.contains("bare") && error.contains("bg"), "{error}");
    run(
        &host,
        r##"
        rb.ui.theme.register("parent", { palette = { bg = "#000000", fg = "#ffffff" } })
        rb.ui.theme.register("kid", { extends = "parent", palette = { accent = "teal" } })
        "##,
    )
    .unwrap();
    let themes = host.registries.themes.lock().unwrap();
    assert_eq!(
        themes.get("kid").unwrap().palette["accent"],
        UiColor::Hex("#008080".into()),
        "a palette entry may name a fixed color"
    );
}

#[test]
fn an_unknown_color_word_is_an_error_at_register_and_replace_naming_all_three() {
    let host = UiLuaHost::new().unwrap();
    for call in ["register", "replace"] {
        let error = run(
            &host,
            &format!(
                r##"rb.ui.theme.{call}("odd", {{
                  palette = {{ bg = "#000000", fg = "#ffffff" }},
                  styles = {{ ["ui.title"] = {{ fg = "nosuchcolor" }} }},
                }})"##
            ),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("odd") && error.contains("ui.title") && error.contains("nosuchcolor"),
            "{call}: {error}"
        );
    }
}

#[test]
fn style_words_resolve_through_the_palette_then_the_color_names() {
    let host = UiLuaHost::new().unwrap();
    run(
        &host,
        r##"
        rb.ui.theme.register("t", {
          palette = { bg = "#000000", fg = "#ffffff", accent = "purple" },
          styles = {
            ["ui.a"] = { fg = "accent" },
            ["ui.b"] = { fg = "Orange" },
            ["ui.c"] = { fg = "ansi:3" },
          },
        })
        rb.ui.theme.set_theme("t")
        "##,
    )
    .unwrap();
    let themes = host.registries.themes.lock().unwrap();
    use ratatui::style::Color;
    assert_eq!(
        themes.to_ratatui_style("ui.a").fg,
        Some(Color::Rgb(0x80, 0x00, 0x80))
    );
    assert_eq!(
        themes.to_ratatui_style("ui.b").fg,
        Some(Color::Rgb(0xff, 0xa5, 0x00))
    );
    assert_eq!(themes.to_ratatui_style("ui.c").fg, Some(Color::Indexed(3)));
}

#[test]
fn rb_ui_hl_set_refuses_a_word_nothing_names_once_the_load_is_done() {
    let host = UiLuaHost::new().unwrap();
    host.registries
        .loaded
        .store(true, std::sync::atomic::Ordering::SeqCst);
    run(
        &host,
        r##"rb.ui.theme.register("t", { palette = { bg = "#000000", fg = "#ffffff", accent = "#abcdef" } })
            rb.ui.theme.set_theme("t")"##,
    )
    .unwrap();
    run(
        &host,
        r#"rb.ui.hl.set("ui.ok", { fg = "accent", bg = "tomato" })"#,
    )
    .unwrap();
    let error = run(&host, r#"rb.ui.hl.set("ui.bad", { fg = "nosuchcolor" })"#)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("fg") && error.contains("nosuchcolor"),
        "{error}"
    );
}

#[test]
fn extending_a_theme_that_is_not_registered_is_an_error_naming_both() {
    let host = UiLuaHost::new().unwrap();
    let error = run(
        &host,
        r#"rb.ui.theme.register("kid", { extends = "nowhere", styles = {} })"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("kid") && error.contains("nowhere"),
        "{error}"
    );
}

#[test]
fn a_theme_is_chosen_by_its_id_or_by_the_name_of_its_file() {
    let host = bundled_host();
    for name in ["operator-mono-dark", "operator_mono_dark"] {
        run(&host, &format!(r#"rb.ui.theme.set_theme("{name}")"#)).unwrap();
        assert_eq!(
            host.registries.themes.lock().unwrap().active_id(),
            Some("operator-mono-dark"),
            "{name}"
        );
    }
    let error = run(&host, r#"rb.ui.theme.set_theme("no-such")"#)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not found"), "{error}");
}

#[test]
fn the_themes_default_option_names_the_theme_in_use_at_start() {
    let host = UiLuaHost::new().unwrap();
    let sources = test_support::sources(std::path::Path::new(""));
    let mut plugins = sources.bundled();
    for plugin in &mut plugins {
        if plugin.name() == "themes" {
            plugin.info.opts = serde_json::json!({ "default": "nord" });
        }
    }
    host.load_plugin_halves(&plugins).unwrap();
    assert_eq!(
        host.registries.themes.lock().unwrap().active_id(),
        Some("nord")
    );
}

#[test]
fn theme_links_from_a_spec_and_rb_ui_hl_set_resolve_and_cycles_report() {
    let host = UiLuaHost::new().expect("host");
    host.lua
        .load(
            r##"
            rb.ui.theme.register("t", {
              palette = { bg = "#000000", fg = "#ffffff" },
              styles = { ["base"] = { fg = "#102030" }, ["other"] = { fg = "#405060" } },
              links = { ["ui.a"] = "base" },
            })
            rb.ui.theme.register("child", { extends = "t", links = { ["ui.b"] = "ui.a" } })
            rb.ui.theme.set_theme("child")
            rb.ui.hl.set("ui.c", { link = "other" })
            "##,
        )
        .exec()
        .unwrap();
    {
        let themes = host.registries.themes.lock().unwrap();
        assert_eq!(
            themes.resolve_style("ui.b").fg,
            Some(UiColor::Hex("#102030".into()))
        );
        assert_eq!(
            themes.resolve_style("ui.c").fg,
            Some(UiColor::Hex("#405060".into()))
        );
    }
    let chain: Vec<String> = host
        .lua
        .load(r#"return rb.ui.theme.resolve("ui.b")"#)
        .eval()
        .unwrap();
    assert_eq!(chain, ["ui.b", "ui.a", "base"]);
    // A link cycle no longer raises: the group draws plain and the runtime
    // reports the loop once.
    host.lua
        .load(r#"rb.ui.hl.set("ui.d", { link = "ui.e" }); rb.ui.hl.set("ui.e", { link = "ui.d" })"#)
        .exec()
        .unwrap();
    let reports = {
        let themes = host.registries.themes.lock().unwrap();
        assert_eq!(themes.resolve_style("ui.d"), Default::default());
        themes.take_reports()
    };
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].starts_with("ui.d -> ui.e -> ui.d"),
        "{}",
        reports[0]
    );
    // An empty spec clears the user entry, as `:hi clear Name` does.
    host.lua.load(r#"rb.ui.hl.set("ui.c", {})"#).exec().unwrap();
    {
        let themes = host.registries.themes.lock().unwrap();
        assert_eq!(themes.resolve_style("ui.c"), Default::default());
    }
    // A theme whose own links cycle registers and resolves to plain.
    host.lua
        .load(
            r##"rb.ui.theme.register("bad", { palette = { bg = "#000000", fg = "#ffffff" }, links = { ["x.a"] = "x.b", ["x.b"] = "x.a" } });
               rb.ui.theme.set_theme("bad")"##,
        )
        .exec()
        .unwrap();
    let themes = host.registries.themes.lock().unwrap();
    assert_eq!(themes.resolve_style("x.a"), Default::default());
}

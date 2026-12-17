//! Local diagram conversion. Only the disposable helper parses diagrams and
//! embedded images. The caller chooses a fixed format, never a shell command.
use anyhow::{Context, Result, bail, ensure};
use std::io::{Cursor, Read, Write};
use std::process::{Command, Stdio};

mod review;

pub const MAX_SOURCE: usize = 256 * 1024;
pub const MAX_OUTPUT: usize = 24 * 1024 * 1024;

/// A rebuild can unlink the running binary. In that case Linux appends
/// " (deleted)" to current_exe, but the running image can still be started.
pub fn worker_path() -> std::io::Result<std::path::PathBuf> {
    let path = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    if !path.exists() {
        return Ok(std::path::PathBuf::from("/proc/self/exe"));
    }
    Ok(path)
}

pub fn convert(lang: &str, source: &str, format: &str) -> Result<Vec<u8>> {
    ensure!(source.len() <= MAX_SOURCE, "diagram exceeds 256 KiB");
    ensure!(
        matches!(lang, "mermaid" | "excalidraw"),
        "unknown diagram language"
    );
    if matches!(
        (lang, format),
        ("mermaid", "mmd") | ("excalidraw", "excalidraw")
    ) {
        return Ok(source.as_bytes().to_vec());
    }
    let mut child = Command::new(worker_path()?)
        .args(["render-diagram", lang, format])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // The worker consumes all its input before writing any output.
    let write = child
        .stdin
        .take()
        .context("diagram input")?
        .write_all(source.as_bytes());
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "diagram renderer stopped or exceeded its limits"
    );
    write?;
    if let Some(error) = output.stdout.strip_prefix(b"error: ") {
        bail!("{}", String::from_utf8_lossy(error));
    }
    ensure!(!output.stdout.is_empty(), "empty diagram");
    Ok(output.stdout)
}

/// Called before starting Tokio, by both binaries.
pub fn worker() {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("render-diagram")) {
        return;
    }
    // SAFETY: this is a single-use worker. Limits apply to this process only.
    unsafe {
        libc::alarm(15);
        #[cfg(target_os = "linux")]
        {
            let limit = libc::rlimit {
                rlim_cur: 1024 * 1024 * 1024,
                rlim_max: 1024 * 1024 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                std::process::exit(1);
            }
        }
    }
    let result = (|| -> Result<Vec<u8>> {
        let mut source = String::new();
        std::io::stdin()
            .take(MAX_SOURCE as u64 + 1)
            .read_to_string(&mut source)?;
        ensure!(source.len() <= MAX_SOURCE, "diagram too large");
        let mut args = std::env::args().skip(2);
        let bytes = render(
            &args.next().context("language")?,
            &source,
            &args.next().context("format")?,
        )?;
        ensure!(bytes.len() <= MAX_OUTPUT, "diagram output too large");
        Ok(bytes)
    })();
    let bytes = result.unwrap_or_else(|e| {
        format!(
            "error: {}",
            e.to_string()
                .chars()
                .filter(|c| !c.is_control())
                .take(180)
                .collect::<String>()
        )
        .into_bytes()
    });
    let ok = std::io::stdout().lock().write_all(&bytes).is_ok();
    std::process::exit(i32::from(!ok));
}

fn render(lang: &str, source: &str, format: &str) -> Result<Vec<u8>> {
    if format == "licenses" {
        return Ok(excalidraw_render::license_bundle().as_bytes().to_vec());
    }
    if matches!(format, "jpg" | "jpeg") {
        let pixels = image::load_from_memory(&render(lang, source, "png")?)?.into_rgba8();
        let mut flat =
            image::RgbaImage::from_pixel(pixels.width(), pixels.height(), image::Rgba([255; 4]));
        image::imageops::overlay(&mut flat, &pixels, 0, 0);
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode_image(&image::DynamicImage::ImageRgba8(flat).to_rgb8())?;
        return Ok(jpeg);
    }
    if lang == "excalidraw" && format == "preview" {
        return review::render(source);
    }
    let dark = format == "dark";
    let svg = format == "svg";
    if lang == "mermaid" && matches!(format, "ascii" | "unicode") {
        use mmdflux::{OutputFormat, render_diagram};
        let mode = if format == "ascii" {
            OutputFormat::Ascii
        } else {
            OutputFormat::Text
        };
        let text = render_diagram(source, mode, &Default::default())
            .or_else(|_| selkie::render_text_ascii(source))?;
        return Ok(text
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .map(|c| {
                if format == "unicode" || c.is_ascii() {
                    return c;
                }
                match c {
                    '─' | '━' | '╌' | '═' => '-',
                    '│' | '┃' | '╎' | '║' => '|',
                    '→' | '▶' | '►' => '>',
                    '◀' | '←' | '◄' => '<',
                    '▼' | '↓' => 'v',
                    '▲' | '↑' => '^',
                    '\u{2500}'..='\u{257f}' => '+',
                    _ => '?',
                }
            })
            .collect::<String>()
            .into_bytes());
    }
    ensure!(
        matches!(format, "svg" | "png" | "dark"),
        "expected svg, png, jpg, or the source extension"
    );
    match lang {
        "excalidraw" => {
            use excalidraw_render::{
                ColorMode, OutputFormat, RenderRequest, Renderer, SceneDocument, Sizing,
            };
            let scene = SceneDocument::parse(source.as_bytes())?;
            let request = RenderRequest::builder(if svg {
                OutputFormat::Svg
            } else {
                OutputFormat::Png
            })
            .sizing(Sizing::MaxDimension(3000.0))
            .color_mode(if dark {
                ColorMode::Dark
            } else {
                ColorMode::Light
            })
            .build()?;
            let result = Renderer::new().render(&scene, &request)?;
            Ok(result.artifact().bytes().to_vec())
        }
        "mermaid" => {
            // Supply our own config in both modes. Raw theme CSS from a
            // Markdown directive must not be copied into exported SVG.
            let diagram = selkie::parse(source)?;
            let mut config = selkie::RenderConfig::default();
            if dark {
                config.theme = selkie::Theme::dark();
            }
            let pie = matches!(diagram, selkie::diagrams::Diagram::Pie(_));
            if pie {
                config.theme.pie_colors = [
                    "#80c4ff", "#61dfbf", "#ffbd70", "#ceb1ff", "#ffa5ac", "#ffeb80", "#9fe08a",
                    "#9adbea", "#ff97d5", "#afbfff", "#e6ce9b", "#a4bace",
                ]
                .map(String::from)
                .to_vec();
                config.theme.pie_opacity = "1".into();
            }
            let mut data = selkie::render_with_config(&diagram, &config)?;
            if dark && pie {
                // Selkie hardcodes black in the pie title and legend.
                data = data.replacen(
                    "</style>",
                    ".pieTitleText, .legend text { fill: #eef2ff; }</style>",
                    1,
                );
            }
            if svg {
                return Ok(data.into_bytes());
            }
            raster(&data, dark)
        }
        _ => bail!("unknown diagram language"),
    }
}

fn raster(svg: &str, dark: bool) -> Result<Vec<u8>> {
    use resvg::{tiny_skia, usvg};
    let mut options = usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options.fontdb_mut().load_system_fonts();
    if options.fontdb.faces().next().is_none() {
        let fallback = excalidraw_render_fonts::load_excalifont_basic_latin_sfnt()?;
        options.fontdb_mut().load_font_data(fallback.into_bytes());
    }
    let family = ["DejaVu Sans", "Liberation Sans", "Arial", "Helvetica"]
        .into_iter()
        .find(|name| {
            options
                .fontdb
                .faces()
                .any(|face| face.families.iter().any(|(n, _)| n == name))
        })
        .or_else(|| {
            options
                .fontdb
                .faces()
                .find_map(|f| f.families.first().map(|p| p.0.as_str()))
        })
        .context("no fonts for Mermaid labels")?
        .to_owned();
    options.fontdb_mut().set_sans_serif_family(&family);
    options.font_family = family;
    let tree = usvg::Tree::from_str(svg, &options)?;
    let size = tree.size();
    let scale = (3000.0 / size.width().max(size.height())).min(2.5);
    let size = size
        .scale_by(scale)
        .context("bad diagram dimensions")?
        .to_int_size();
    let mut pixels =
        tiny_skia::Pixmap::new(size.width(), size.height()).context("diagram canvas")?;
    pixels.fill(if dark {
        tiny_skia::Color::from_rgba8(28, 32, 43, 255)
    } else {
        tiny_skia::Color::WHITE
    });
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixels.as_mut(),
    );
    let mut png = Cursor::new(Vec::new());
    let image =
        image::RgbaImage::from_raw(size.width(), size.height(), pixels.take()).context("pixels")?;
    image.write_to(&mut png, image::ImageFormat::Png)?;
    Ok(png.into_inner())
}

/// The viewer and daemon count the same fences, including those in lists.
pub fn fences(markdown: &str) -> Vec<(String, String)> {
    use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
    let mut blocks = Vec::new();
    let mut events = Parser::new(markdown);
    while let Some(event) = events.next() {
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = event {
            let lang = info
                .split(|c: char| c.is_whitespace() || c == ',')
                .next()
                .unwrap_or_default()
                .trim_matches(['{', '}', '.'])
                .to_lowercase();
            if matches!(lang.as_str(), "mermaid" | "excalidraw") {
                let mut source = String::new();
                for event in events.by_ref() {
                    match event {
                        Event::Text(text) => source.push_str(&text),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                if source.ends_with('\n') {
                    source.pop();
                }
                blocks.push((lang, source));
            }
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHART: &str = "flowchart LR\n A[Browser] --> B[Gateway]";
    const SCENE: &str = r#"{"type":"excalidraw","version":2,"elements":[{"id":"rect","type":"rectangle","x":10,"y":20,"width":120,"height":95}],"files":{}}"#;

    #[test]
    fn extracts_nested_fences_and_preserves_the_source() {
        assert_eq!(
            fences(
                "~~~rust\nfn f() {}\n~~~\n\n> ```Mermaid\n> A --> B\n> ```\n\n~~~excalidraw\n{}\n~~~"
            ),
            [
                ("mermaid".into(), "A --> B".into()),
                ("excalidraw".into(), "{}".into())
            ]
        );
        assert_eq!(
            convert("excalidraw", SCENE, "excalidraw").unwrap(),
            SCENE.as_bytes()
        );
        assert!(convert("mermaid", &"x".repeat(MAX_SOURCE + 1), "mmd").is_err());
    }
    #[test]
    fn mermaid_text_is_terminal_safe() {
        for mode in ["unicode", "ascii"] {
            let bytes = render("mermaid", CHART, mode).unwrap();
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains("Browser") && text.contains("Gateway"));
            assert_eq!(text.is_ascii(), mode == "ascii");
            assert!(!text.contains('\x1b'));
        }
    }
    #[test]
    fn graphical_outputs_are_decodable() {
        for (lang, src) in [("mermaid", CHART), ("excalidraw", SCENE)] {
            let svg = String::from_utf8(render(lang, src, "svg").unwrap()).unwrap();
            assert!(svg.contains("<svg"));
            for format in ["png", "dark", "jpeg"] {
                let bytes = render(lang, src, format).unwrap();
                let img = image::load_from_memory(&bytes).unwrap();
                assert!(img.width() > 50 && img.height() > 30);
                let pixels = img.to_rgba8();
                assert!(pixels.pixels().any(|p| p != pixels.get_pixel(0, 0)));
            }
        }
    }
    #[test]
    fn dark_pie_has_a_visible_title_and_distinct_slices() {
        let source = "pie showData\n title Cache\n \"Edge\" : 68\n \"Service\" : 32";
        let png = render("mermaid", source, "dark").unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgb8();
        assert!(
            img.rows()
                .take(img.height() as usize / 10)
                .flatten()
                .any(|p| p[0] > 210 && p[1] > 210)
        );
        assert!(img.pixels().any(|p| p.0 == [128, 196, 255]));
        assert!(img.pixels().any(|p| p.0 == [97, 223, 191]));
    }

    #[test]
    fn bad_inputs_are_refused() {
        assert!(render("excalidraw", "not a scene", "png").is_err());
        assert!(render("mermaid", "not a chart", "svg").is_err());
        assert!(render("mermaid", CHART, "exe").is_err());
    }
}

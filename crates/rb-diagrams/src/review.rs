//! Private preview response to the tool. A single line of layout hints,
//! then a PNG scaled to a typical transcript. Exports keep full resolution.
use anyhow::Result;
use serde_json::Value;
use std::io::Cursor;

pub(super) fn render(source: &str) -> Result<Vec<u8>> {
    let png = super::render("excalidraw", source, "png")?;
    let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)?;
    let mut out = Cursor::new(Vec::new());
    use std::io::Write;
    writeln!(out, "{}", report(source))?;
    if image.width() <= 1000 && image.height() <= 500 {
        out.write_all(&png)?;
    } else {
        image
            .resize(1000, 500, image::imageops::FilterType::Triangle)
            .write_to(&mut out, image::ImageFormat::Png)?;
    }
    Ok(out.into_inner())
}

fn report(source: &str) -> String {
    use std::collections::HashMap;
    use std::fmt::Write;
    let Ok(scene) = serde_json::from_str::<Value>(source) else {
        return String::new();
    };
    let Some(elements) = scene["elements"].as_array() else {
        return String::new();
    };
    let live = elements.iter().filter(|e| e["isDeleted"] != true);
    let by_id: HashMap<_, _> = live
        .clone()
        .filter_map(|e| Some((e["id"].as_str()?, e)))
        .collect();
    let mut report = String::new();
    for (i, text) in elements.iter().enumerate() {
        if text["type"] != "text" || text["isDeleted"] == true {
            continue;
        }
        let Some(id) = text["containerId"].as_str() else {
            continue;
        };
        // The renderer omits bound text without a reciprocal binding.
        let shape = by_id.get(id);
        if !shape.is_some_and(|s| {
            s["boundElements"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|b| b["type"] == "text" && b["id"] == text["id"])
            })
        }) {
            let _ = write!(
                report,
                "elements[{i}] may be invisible. Clear containerId or link the text back from boundElements. "
            );
        } else if let Some(shape) = shape
            && outside(text, shape)
        {
            let _ = write!(
                report,
                "elements[{i}] extends outside its rectangle. Check its x, y, width and height. "
            );
        }
        if report.len() >= 500 {
            break;
        }
    }
    report
}

fn outside(text: &Value, shape: &Value) -> bool {
    if shape["type"] != "rectangle"
        || [text, shape]
            .iter()
            .any(|v| v["angle"].as_f64().unwrap_or_default() != 0.)
    {
        return false;
    }
    [("x", "width"), ("y", "height")]
        .iter()
        .any(|&(axis, size)| {
            match (
                text[axis].as_f64(),
                text[size].as_f64(),
                shape[axis].as_f64(),
                shape[size].as_f64(),
            ) {
                (Some(t), Some(len), Some(start), Some(extent)) => {
                    t < start || t + len > start + extent
                }
                _ => false,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_binding_and_misplaced_text_have_distinct_fixes() {
        let mut scene = serde_json::json!({"elements":[
            {"id":"b","type":"rectangle","x":0,"y":0,"width":100,"height":60},
            {"id":"t","type":"text","containerId":"b","x":40,"y":12,"width":80,"height":20}
        ]});
        assert!(report(&scene.to_string()).contains("boundElements"));
        scene["elements"][0]["boundElements"] = serde_json::json!([{"id":"t","type":"text"}]);
        assert!(report(&scene.to_string()).contains("elements[1] extends outside"));
        scene["elements"][1]["x"] = 10.into();
        assert_eq!(report(&scene.to_string()), "");
    }
}

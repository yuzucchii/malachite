//! `send_media`, `convert_media` (docs/specs/skills.md section 11) and `remove_background` (Apple Vision, run by the
//! daemon outside the agent's sandbox).
//!
//! The daemon validates the path (inside the working copy, not a secret, regular file, size cap), sniffs the mime and
//! stores the bytes; the converters (ImageMagick, sips, ffmpeg) are detected at run time over there. This module
//! checks the shape of the arguments and turns the stored [`mlc_protocol::Attachment`]s into the parts of the turn's
//! message: the caption first, then each file.

use super::perceive::{current_scope, Route};
use super::{def, obj, resolve_path, ToolRun, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_llm::MediaInput;
use mlc_protocol::media::{CAPTION_MAX, MAX_ITEMS_PER_REPLY};
use mlc_protocol::{Attachment, ConvertInput, Part, Region, RemoveBackgroundInput, RemoveBackgroundReport, SendMediaInput, ToolDef};
use serde_json::{json, Value};
use std::path::Path;

/// Cut images shown to the model in a `remove_background` result.
const MAX_CUTS_SHOWN: usize = 2;

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("send_media",
            "Show a file of your workspace in the chat: image, audio, video, pdf, csv, json or any file.",
            obj(json!({
                "path": {"type": "string", "description": "Relative to your workspace."},
                "caption": {"type": "string"},
                "name": {"type": "string", "description": "Shown file name."}
            }), &["path"])),
        def("convert_media",
            "Convert an image, audio or video file of your workspace (ImageMagick, sips or ffmpeg, whichever is installed). The result is shown in the chat.",
            obj(json!({
                "input": {"type": "string"},
                "output": {"type": "string", "description": "New file in your workspace, e.g. out/photo.jpg."},
                "resize": {"type": "string", "description": "800x600, 800x, x600 or 50%."},
                "quality": {"type": "integer", "minimum": 1, "maximum": 100},
                "at_seconds": {"type": "number", "description": "Video to image: the frame."},
                "max_seconds": {"type": "number", "description": "Audio or video: keep this much from the start."}
            }), &["input", "output"])),
        def("remove_background",
            "Cut the subject of an image out onto a transparent background (Apple Vision, so only where Malachite runs on a Mac) and show the PNG in the chat. Use it instead of regenerating an image to get transparency. Works best on a plain flat light background; for a sheet, use region or subjects=each.",
            obj(json!({
                "input": {"type": "string", "description": "The image in your workspace."},
                "output": {"type": "string", "description": "Where the PNG goes, e.g. art/fox.png. May be the input when it is a PNG."},
                "subjects": {"type": "string", "description": "all (default), largest, each (one file per subject: <output>-1.png ...) or numbers like 1,3 (reading order)."},
                "crop": {"type": "boolean", "description": "Cut the PNG down to what is kept. Default false: same size as the input."},
                "region": {"type": "object", "properties": {"x": {"type": "integer", "minimum": 0}, "y": {"type": "integer", "minimum": 0}, "w": {"type": "integer", "minimum": 16}, "h": {"type": "integer", "minimum": 16}}, "required": ["x", "y", "w", "h"], "additionalProperties": false, "description": "Only this part of the image, in pixels (one panel of a sheet)."}
            }), &["input", "output"])),
    ]
}

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "send_media" => {
            let req: SendMediaInput = serde_json::from_value(input.clone())
                .map_err(|e| format!("invalid arguments: {e}. Send {{\"path\":str,\"caption\":str?,\"name\":str?}}"))?;
            if req.path.trim().is_empty() {
                return Err("`path` must be a file of your workspace".into());
            }
            let caption = req.caption.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(str::to_string);
            if let Some(c) = &caption
                && c.chars().count() > CAPTION_MAX
            {
                return Err(format!("`caption` is {} characters; at most {CAPTION_MAX}", c.chars().count()));
            }
            if let Some(n) = req.name.as_deref()
                && (n.contains(['/', '\\', '\0']) || n.chars().any(char::is_control) || n.chars().count() > 120)
            {
                return Err("`name` must be a plain file name (no folders)".into());
            }
            let req = SendMediaInput { caption: caption.clone(), ..req };
            let r = env.send_media(ctx, req).await.map_err(|e| format!("{e:#}"))?;
            Ok(with_media_parts(ToolRun::from_reply(r), caption))
        }
        "convert_media" => {
            let req: ConvertInput = serde_json::from_value(input.clone()).map_err(|e| {
                format!("invalid arguments: {e}. Send {{\"input\":str,\"output\":str,\"resize\":str?,\"quality\":1-100?,\"at_seconds\":num?,\"max_seconds\":num?}}")
            })?;
            let req = req.validate()?;
            let r = env.convert_media(ctx, req).await.map_err(|e| format!("{e:#}"))?;
            Ok(with_media_parts(ToolRun::from_reply(r), None))
        }
        "remove_background" => {
            let req = parse_cutout(input, &ctx.workdir)?;
            let report = env.remove_background(ctx, req.clone()).await.map_err(|e| cutout_refusal(&e))?;
            let shown = show_inline(env, ctx, &report.attachments, MAX_CUTS_SHOWN).await;
            let mut run = super::ok(render_cutout(&req, &report, shown.as_ref().map_or(0, Vec::len)));
            run.attachments = report.attachments;
            run.media = shown.unwrap_or_default();
            Ok(with_media_parts(run, None))
        }
        other => Err(format!("unknown tool `{other}`")),
    }
}

/// Parts of the turn's message for the files of a reply: the caption, then one `Part::Attachment` each (at most
/// [`MAX_ITEMS_PER_REPLY`]), in front of whatever other parts the env returned.
fn with_media_parts(mut run: ToolRun, caption: Option<String>) -> ToolRun {
    run.attachments.truncate(MAX_ITEMS_PER_REPLY);
    if run.attachments.is_empty() {
        return run;
    }
    let mut parts: Vec<Part> = Vec::with_capacity(run.attachments.len() + 1 + run.parts.len());
    if let Some(c) = caption {
        parts.push(Part::Text { text: c });
    }
    parts.extend(run.attachments.iter().cloned().map(|attachment| Part::Attachment { attachment }));
    parts.append(&mut run.parts);
    run.parts = parts;
    run
}

/// The model's arguments as a [`RemoveBackgroundInput`], checked: small models send numbers as strings, `subjects` as
/// a number or a list, and `region` as "x,y,w,h" or [x, y, w, h]; all of that is accepted.
pub(crate) fn parse_cutout(input: &Value, workdir: &Path) -> Result<RemoveBackgroundInput, String> {
    let shape = "Send {\"input\":str,\"output\":str ending .png,\"subjects\":\"all|largest|each|1,3\"?,\"crop\":bool?,\"region\":{\"x\",\"y\",\"w\",\"h\"}?}";
    let path = |key: &str| -> Result<String, String> {
        let raw = input.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let raw = raw.ok_or_else(|| format!("missing required string argument `{key}`. {shape}"))?;
        match resolve_path(workdir, raw).ok().and_then(|r| r.rel).filter(|r| !r.is_empty()) {
            Some(rel) => Ok(rel),
            None => Err(format!("`{key}`: `{raw}` is outside your workspace; give a path inside it")),
        }
    };
    let subjects = match input.get("subjects") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Array(a)) => Some(a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect::<Vec<_>>().join(",")),
        Some(_) => return Err("`subjects` must be all, largest, each or numbers like \"1,3\"".into()),
    };
    let crop = match input.get("crop") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => Some(true),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => Some(false),
        Some(_) => return Err("`crop` must be true or false".into()),
    };
    let region = match input.get("region") {
        None | Some(Value::Null) => None,
        Some(v) => Some(region(v).ok_or("`region` must be {\"x\":0,\"y\":0,\"w\":400,\"h\":600} in pixels (whole numbers)")?),
    };
    let req = RemoveBackgroundInput { input: path("input")?, output: path("output")?, subjects, crop, region };
    req.validate()?;
    Ok(req)
}

fn region(v: &Value) -> Option<Region> {
    let n = |v: &Value| -> Option<u32> {
        match v {
            Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64)),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
        .and_then(|u| u32::try_from(u).ok())
    };
    let four: Vec<u32> = match v {
        Value::Object(o) => ["x", "y", "w", "h"].iter().map(|k| o.get(*k).and_then(n)).collect::<Option<_>>()?,
        Value::Array(a) => a.iter().map(n).collect::<Option<_>>()?,
        Value::String(s) => s.split([',', ' ']).filter(|p| !p.is_empty()).map(|p| p.trim().parse().ok()).collect::<Option<_>>()?,
        _ => return None,
    };
    match four[..] {
        [x, y, w, h] => Some(Region { x, y, w, h }),
        _ => None,
    }
}

fn cutout_refusal(e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    if msg.to_lowercase().contains("not available") {
        format!("{msg}\nDo not try other ways to cut it out (no scripts, no regenerating the image). Keep the opaque image and tell the owner.")
    } else {
        msg
    }
}

/// The written files with where each sits in the input (Live2D part placement needs the offsets), the subjects
/// found, what was kept, and the warnings.
pub(crate) fn render_cutout(req: &RemoveBackgroundInput, r: &RemoveBackgroundReport, shown: usize) -> String {
    let mut out = Vec::new();
    let n = r.files.len();
    out.push(match n {
        0 => format!("Nothing was cut out of {}.", req.input),
        1 => format!("Cut out of {} (transparent PNG):", req.input),
        _ => format!("Cut out of {}: {n} transparent PNGs:", req.input),
    });
    for f in r.files.iter().take(64) {
        let what = if f.subject == 0 { "kept subjects".to_string() } else { format!("subject {}", f.subject) };
        out.push(format!("- {} ({what}, {}x{} at {},{}; place its top-left at {},{} of the input)", f.path, f.w, f.h, f.x, f.y, f.offset_x, f.offset_y));
    }
    if !r.subjects.is_empty() {
        let list: Vec<String> =
            r.subjects.iter().take(64).map(|s| format!("{}: {}x{} at {},{} ({:.0}%)", s.n, s.w, s.h, s.x, s.y, s.share * 100.0)).collect();
        out.push(format!("Subjects found, in reading order: {}.", list.join("; ")));
    }
    out.push(format!("Kept {:.0}% of the pixels.", r.kept * 100.0));
    for w in r.warnings.iter().take(8) {
        out.push(format!("Warning: {w}"));
    }
    if n > 0 {
        out.push(if shown > 0 {
            "Look at the result below before you use it. If parts are missing, try a region or other subjects.".to_string()
        } else {
            "It is shown in the chat. If parts are missing, try a region or other subjects.".to_string()
        });
    }
    out.join("\n")
}

/// Images the model can look at right after a result (`ask_child`, `remove_background`): at most `max`, only when this
/// turn's model sees images natively and the request has room. `None` when it cannot see them here at all (no scope,
/// another route), so the text can say to read_file them instead.
pub(crate) async fn show_inline(env: &dyn AgentEnv, ctx: &AgentCtx, images: &[Attachment], max: usize) -> Option<Vec<MediaInput>> {
    let scope = current_scope()?;
    if scope.routes.image != Route::Native {
        return None;
    }
    let mut out = Vec::new();
    for a in images.iter().filter(|a| a.mime.starts_with("image/")).take(max) {
        let Ok(m) = env.attachment_media(ctx, a).await else { continue };
        if !scope.take(m.data.len()) {
            break;
        }
        out.push(m);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{CutFile, Subject};

    #[test]
    fn cutout_arguments_are_taken_in_the_shapes_small_models_send() {
        let w = Path::new("/w");
        let r = parse_cutout(&json!({"input": "/w/art/sheet.jpg", "output": "./art/fox.png", "subjects": [1, 3], "crop": "true", "region": "10, 20, 400, 600"}), w).unwrap();
        assert_eq!((r.input.as_str(), r.output.as_str()), ("art/sheet.jpg", "art/fox.png"));
        assert_eq!((r.subjects.as_deref(), r.crop), (Some("1,3"), Some(true)));
        assert_eq!(r.region, Some(Region { x: 10, y: 20, w: 400, h: 600 }));
        let r = parse_cutout(&json!({"input": "a.png", "output": "a.png", "subjects": 2, "region": {"x": "0", "y": 0, "w": 16, "h": 16.0}}), w).unwrap();
        assert_eq!((r.subjects.as_deref(), r.region), (Some("2"), Some(Region { x: 0, y: 0, w: 16, h: 16 })));
        assert_eq!(parse_cutout(&json!({"input": "a.png", "output": "b.png", "region": [1, 2, 30, 40]}), w).unwrap().region, Some(Region { x: 1, y: 2, w: 30, h: 40 }));

        for (input, needle) in [
            (json!({"output": "b.png"}), "input"),
            (json!({"input": "a.png"}), "output"),
            (json!({"input": "a.png", "output": "b.jpg"}), ".png"),
            (json!({"input": "a.jpg", "output": "a.jpg"}), ".png"),
            (json!({"input": "../x/a.png", "output": "b.png"}), "outside your workspace"),
            (json!({"input": "a.png", "output": "/tmp/b.png"}), "outside your workspace"),
            (json!({"input": "a.png", "output": "b.png", "subjects": "biggest"}), "subjects"),
            (json!({"input": "a.png", "output": "b.png", "subjects": true}), "subjects"),
            (json!({"input": "a.png", "output": "b.png", "crop": 1}), "crop"),
            (json!({"input": "a.png", "output": "b.png", "region": {"x": 0, "y": 0, "w": 8, "h": 8}}), "16"),
            (json!({"input": "a.png", "output": "b.png", "region": "1,2,3"}), "region"),
            (json!({"input": "a.png", "output": "b.png", "region": {"x": -1, "y": 0, "w": 20, "h": 20}}), "region"),
        ] {
            let e = parse_cutout(&input, w).unwrap_err();
            assert!(e.contains(needle), "{input}: {e}");
        }
    }

    #[test]
    fn a_cutout_reply_gives_each_file_with_its_place_in_the_input() {
        let req = RemoveBackgroundInput { input: "art/sheet.png".into(), output: "art/part.png".into(), subjects: Some("each".into()), ..Default::default() };
        let r = RemoveBackgroundReport {
            files: vec![
                CutFile { path: "art/part-1.png".into(), subject: 1, x: 120, y: 40, w: 412, h: 880, offset_x: 120, offset_y: 40 },
                CutFile { path: "art/part-2.png".into(), subject: 2, x: 700, y: 60, w: 300, h: 500, offset_x: 700, offset_y: 60 },
            ],
            subjects: vec![Subject { n: 1, x: 120, y: 40, w: 412, h: 880, share: 0.7 }, Subject { n: 2, x: 700, y: 60, w: 300, h: 500, share: 0.3 }],
            kept: 0.34,
            warnings: vec!["subject 2 is small".into()],
            attachments: vec![],
        };
        let t = render_cutout(&req, &r, 2);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "Cut out of art/sheet.png: 2 transparent PNGs:");
        assert_eq!(lines[1], "- art/part-1.png (subject 1, 412x880 at 120,40; place its top-left at 120,40 of the input)");
        assert!(t.contains("Subjects found, in reading order: 1: 412x880 at 120,40 (70%); 2: 300x500 at 700,60 (30%).") && t.contains("Kept 34%"), "{t}");
        assert!(t.contains("Warning: subject 2 is small") && t.contains("Look at the result below"), "{t}");
        assert!(render_cutout(&req, &RemoveBackgroundReport::default(), 0).starts_with("Nothing was cut out"));
    }

    #[test]
    fn not_available_says_not_to_work_around_it() {
        let t = cutout_refusal(&anyhow::anyhow!("background removal is not available on this Mac"));
        assert!(t.starts_with("background removal is not available on this Mac\n") && t.contains("no regenerating"), "{t}");
        assert_eq!(cutout_refusal(&anyhow::anyhow!("Vision found no subject in a.png")), "Vision found no subject in a.png");
    }
}

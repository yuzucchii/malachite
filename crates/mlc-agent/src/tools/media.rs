//! `send_media` and `convert_media` (docs/specs/skills.md section 11).
//!
//! The daemon validates the path (inside the working copy, not a secret, regular file, size cap), sniffs the mime and
//! stores the bytes; the converters (ImageMagick, sips, ffmpeg) are detected at run time over there. This module
//! checks the shape of the arguments and turns the stored [`mlc_protocol::Attachment`]s into the parts of the turn's
//! message: the caption first, then each file.

use super::{def, obj, ToolRun, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::media::{CAPTION_MAX, MAX_ITEMS_PER_REPLY};
use mlc_protocol::{ConvertInput, Part, SendMediaInput, ToolDef};
use serde_json::{json, Value};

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
            "Convert an image, audio or video file of your workspace with the converter installed here (ImageMagick, sips or ffmpeg). The output extension picks the format; the result is shown in the chat.",
            obj(json!({
                "input": {"type": "string"},
                "output": {"type": "string", "description": "New file in your workspace, e.g. out/photo.jpg."},
                "resize": {"type": "string", "description": "800x600, 800x, x600 or 50%."},
                "quality": {"type": "integer", "minimum": 1, "maximum": 100},
                "at_seconds": {"type": "number", "description": "Video to image: the frame."},
                "max_seconds": {"type": "number", "description": "Audio or video: keep this much from the start."}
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

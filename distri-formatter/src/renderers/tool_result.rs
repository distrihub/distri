use super::RESULT_PREFIX;
use super::data::render_data_compact;
use crate::colors::{COLOR_GRAY, COLOR_RESET};
use distri_shared::{Part, ToolResponse};
use std::io::Write;

/// Generic part-by-part tool result rendering (fallback for unrecognized tools).
pub fn render_tool_result(out: &mut dyn Write, result: &ToolResponse) {
    for part in &result.parts {
        match part {
            Part::Text(text) => {
                let lines: Vec<&str> = text.lines().take(2).collect();
                let preview = lines.join("\n       ");
                if text.lines().count() > 2 {
                    outln!(
                        out,
                        "{}{}{}\n       …{}",
                        COLOR_GRAY,
                        RESULT_PREFIX,
                        preview,
                        COLOR_RESET
                    );
                } else {
                    outln!(
                        out,
                        "{}{}{}{}",
                        COLOR_GRAY,
                        RESULT_PREFIX,
                        preview,
                        COLOR_RESET
                    );
                }
            }
            Part::Data(value) => {
                render_data_compact(out, value);
            }
            Part::Artifact(meta) => {
                outln!(
                    out,
                    "{}{}artifact: {} ({}){}",
                    COLOR_GRAY,
                    RESULT_PREFIX,
                    meta.original_filename
                        .as_deref()
                        .unwrap_or(&meta.relative_path),
                    meta.content_type.as_deref().unwrap_or("unknown"),
                    COLOR_RESET,
                );
            }
            Part::Image(file) => {
                let label = match file {
                    distri_shared::FileType::Bytes {
                        name, mime_type, ..
                    } => {
                        format!("{} ({})", name.as_deref().unwrap_or("image"), mime_type)
                    }
                    distri_shared::FileType::Url { url, .. } => url.clone(),
                };
                outln!(
                    out,
                    "{}{}image: {}{}",
                    COLOR_GRAY,
                    RESULT_PREFIX,
                    label,
                    COLOR_RESET
                );
            }
            _ => {
                outln!(
                    out,
                    "{}{}[{}]{}",
                    COLOR_GRAY,
                    RESULT_PREFIX,
                    part.type_name(),
                    COLOR_RESET
                );
            }
        }
    }
}

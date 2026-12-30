//! Port of upstream `packages/core/src/tool/plugin/write.ts`: create or
//! overwrite a file, creating missing parent directories.
use serde_json::{Value, json};

use crate::contract::{Tool, ToolContext, ToolOutput};
use crate::file_state::Verdict;
use ox_schema::wire::ToolDef;

use super::diff::{self as Diff, DiffStatus};
use super::{fail, object_param, ok_text, param, required_str, resolve_path, resource_of};

pub struct WriteTool;

impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(
            "write",
            "Writes a new file to the local filesystem and creates missing parent \
             directories automatically.\n\nUse this tool only to create new files. To modify an \
             existing file, use the edit tool instead.\n\n\
             When to use: add a new file whose full contents you have already decided.\n\
             When NOT to use: modify or overwrite an existing file (use edit), write a file you \
             have not read, or append output that belongs in shell.",
            object_param(
                vec![
                    ("path", param("string", "Path to the file to write to")),
                    ("content", param("string", "Content to write to the file")),
                    (
                        "criterion",
                        param(
                            "string",
                            "The approved acceptance criterion authorizing this write",
                        ),
                    ),
                ],
                &["path", "content", "criterion"],
            ),
        )
    }

    fn execute(
        &self,
        ctx: ToolContext,
        input: Value,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolOutput> + Send + '_>> {
        crate::contract::blocking(ctx, input, run)
    }
}

fn run(ctx: &ToolContext, input: &Value) -> ToolOutput {
    if let Err(output) = super::authorize_scope(ctx, "write", input) {
        return output;
    }
    let path = match required_str("write", input, "path") {
        Ok(path) => path,
        Err(output) => return output,
    };
    let content = match required_str("write", input, "content") {
        Ok(content) => content,
        Err(output) => return output,
    };
    let absolute = resolve_path(&ctx.directory, path);
    // Refuse to overwrite a file that changed since this session read it. A new
    // path has no record and passes; a recorded path whose metadata cannot be
    // read now counts as changed, so the guard fails closed.
    if ctx.registry.files.check(&ctx.session_id, &absolute) == Verdict::Changed {
        return fail(format!(
            "Failed to write {path}: the file changed since your last read of it. Read it again before writing."
        ));
    }
    // Read the previous contents only when the file exists: the diff needs the
    // "before" side, and a created file has none.
    let before = std::fs::read_to_string(&absolute).ok();
    let existed = before.is_some() || absolute.exists();
    // Cancellation only gates entry; once allowed, finish writing and stamping.
    if ctx.cancellation.is_cancelled() {
        return fail("Tool execution interrupted");
    }
    // Upstream's description promises automatic parent creation.
    if let Some(parent) = absolute.parent()
        && let Err(_) = std::fs::create_dir_all(parent)
    {
        return fail(format!("Unable to write {path}"));
    }
    if std::fs::write(&absolute, content.as_bytes()).is_err() {
        return fail(format!("Unable to write {path}"));
    }
    ctx.registry.files.record(&ctx.session_id, &absolute);
    let resource = resource_of(&ctx.directory, &absolute);
    let before = before.unwrap_or_default();
    let status = if existed {
        DiffStatus::Modified
    } else {
        DiffStatus::Added
    };
    let diff = Diff::file_diff(&resource, &before, content, status);
    ok_text(format!(
        "{} file successfully: {resource}",
        if existed { "Wrote" } else { "Created" }
    ))
    .with_metadata(json!({ "files": [diff] }))
}

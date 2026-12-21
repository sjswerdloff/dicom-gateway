/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! The pipeline cards of the configuration page: one per pipeline, with the
//! fields its script declares.

use std::path::PathBuf;

use dicom_gateway::config_edit::draft::PipelineEdit;

use super::*;
use crate::pipeline::params::{to_form, ParamKind, ParamSpec};

/// The pipelines: one card per entry, plus add and remove.
///
/// A card's parameters are rendered from what its script declares, so the
/// page compiles each script it shows. Choosing another script (or folder)
/// re-renders the form from the values on screen — the "Load parameters"
/// button, which the page also presses when the script field changes.
pub(super) fn render_pipelines(body: &mut String, draft: &ConfigDraft, read_only: bool, config_path: &Path) {
    let disabled = if read_only { " disabled" } else { "" };
    let prefix = form::PIPELINE_PREFIX;
    let base = config_path.parent().unwrap_or(Path::new("."));

    let _ = write!(
        body,
        r#"<div class="move-dests pipelines">
        <p class="note">Senders choose a pipeline by calling its AE title. The script's
        <code>parameters()</code> decide the fields below; see the manual's Pipelines chapter.</p>
        <input type="hidden" name="{marker}" value="1">"#,
        marker = form::list_marker(prefix)
    );
    if draft.pipelines.is_empty() {
        body.push_str(r#"<p class="note">No pipelines yet.</p>"#);
    }

    for (row, pipeline) in draft.pipelines.iter().enumerate() {
        render_pipeline(body, row, pipeline, base, disabled);
    }

    let _ = write!(
        body,
        r#"<button type="submit" name="action" value="add-pipeline" class="add"{disabled}>Add pipeline</button></div>"#
    );
}

/// A path from the form, relative to the configuration's folder.
fn resolve(base: &Path, p: &str) -> PathBuf {
    let p = Path::new(p.trim());
    if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
}

/// The name of one field of a pipeline row: `pipeline.<row>.<field>`.
fn pipeline_field(row: usize, field: &str) -> String {
    format!("{}.{row}.{field}", form::PIPELINE_PREFIX)
}

/// One pipeline's card: its AE title, script and folder, then its parameters.
fn render_pipeline(body: &mut String, row: usize, pipeline: &PipelineEdit, base: &Path, disabled: &str) {
    let name = |field: &str| pipeline_field(row, field);
    let reload = format!("pipeline-reload-{row}");
    let files_dir = (!pipeline.files.trim().is_empty()).then(|| resolve(base, &pipeline.files));
    let _ = write!(
        body,
        r#"<div class="move-dest pipeline"><div class="move-dest-head"><h4>{title}</h4>
            <button type="submit" name="action" value="remove-pipeline:{row}"{disabled}>Remove</button></div>
            <div class="fields-grid">"#,
        title = if pipeline.ae_title.trim().is_empty() {
            format!("Pipeline {}", row + 1)
        } else {
            escape(pipeline.ae_title.trim())
        }
    );
    for (field, label, value, browse, hint) in [
        ("ae_title", "AE title", &pipeline.ae_title, false, "the called AE title senders use"),
        ("script", "Script", &pipeline.script, true, "a .rhai file"),
        ("files", "Files folder", &pipeline.files, true, "optional: the only folder the script may load() from"),
    ] {
        let id = format!("f-{}", name(field));
        let reload_attr = if browse { format!(r#" data-reload="{reload}""#) } else { String::new() };
        let input = format!(
            r#"<input type="text" id="{id}" name="{n}" value="{v}"{reload_attr}{disabled}>"#,
            n = escape(&name(field)),
            v = escape(value)
        );
        let input = if browse {
            // The files folder is a folder: its picker offers folders.
            let pick = if field == "files" { r#" data-pick="dir""# } else { "" };
            format!(r#"<span class="with-button">{input}<button type="button" class="browse" data-for="{id}"{pick}{disabled}>Browse</button></span>"#)
        } else {
            input
        };
        let _ = write!(
            body,
            r#"<div class="field"><label for="{id}">{label}</label>{input}<span class="hint">{hint}</span></div>"#,
            hint = escape(hint)
        );
    }
    body.push_str("</div>");
    let _ = write!(
        body,
        r#"<div class="pipeline-params"><h5>Parameters
            <button type="submit" name="action" value="reload-pipeline:{row}" id="{reload}"{disabled}>Load parameters</button></h5>"#
    );
    render_pipeline_params(body, row, pipeline, base, files_dir.as_deref(), disabled);
    body.push_str("</div></div>");
}

/// A pipeline's parameters: a field for each one its script declares, or the
/// TOML text box when the script declares none or does not load.
fn render_pipeline_params(
    body: &mut String,
    row: usize,
    pipeline: &PipelineEdit,
    base: &Path,
    files_dir: Option<&Path>,
    disabled: &str,
) {
    let name = |field: &str| pipeline_field(row, field);
    let given = pipeline.params_table();
    let empty = toml::Table::new();
    let inspection = (!pipeline.script.trim().is_empty()).then(|| {
        crate::pipeline::inspect(&resolve(base, &pipeline.script), files_dir, given.as_ref().unwrap_or(&empty))
    });
    let raw_box = |body: &mut String, note: &str| {
        let id = format!("f-{}", name("params"));
        let _ = write!(
            body,
            r#"<p class="note">{note}</p><div class="field"><label for="{id}">params (TOML)</label>
                <textarea id="{id}" name="{n}" rows="4" spellcheck="false"{disabled}>{v}</textarea></div>"#,
            n = escape(&name("params")),
            v = escape(&pipeline.params)
        );
    };
    match inspection.as_ref().map(|i| &i.declared) {
        None => raw_box(body, "Choose a script to see the parameters it declares."),
        Some(Err(e)) => {
            let _ = write!(body, r#"<p class="banner error">The script does not load: {}</p>"#, escape(e));
            raw_box(body, "Until it loads, the parameters are edited as text.");
        }
        Some(Ok(None)) => raw_box(body, "This script declares no parameters(); they are handed to it as written."),
        Some(Ok(Some(specs))) => {
            let _ = write!(
                body,
                r#"<input type="hidden" name="{}" value="1"><div class="fields-grid">"#,
                escape(&name("declared"))
            );
            let given = given.as_ref().ok();
            if specs.is_empty() {
                body.push_str(r#"<p class="note">This script takes no parameters.</p>"#);
            }
            for spec in specs {
                render_param(body, row, spec, given.and_then(|g| g.get(&spec.name)), files_dir, disabled);
            }
            body.push_str("</div>");
            if let Some(given) = given {
                let stray: Vec<&str> = given
                    .keys()
                    .map(String::as_str)
                    .filter(|k| !specs.iter().any(|s| s.name == *k))
                    .collect();
                if !stray.is_empty() {
                    let _ = write!(
                        body,
                        r#"<p class="note">Not declared by the script, removed on save: {}</p>"#,
                        escape(&stray.join(", "))
                    );
                }
            }
        }
    }
    if let Err(e) = &given {
        let _ = write!(body, r#"<p class="banner error">{}</p>"#, escape(&format!("{e:#}")));
    }
    if let Some(problem) = inspection.as_ref().and_then(|i| i.params_problem.as_ref()) {
        let _ = write!(
            body,
            r#"<p class="banner warn">Parameter problems (the pipeline starts anyway, but may fail when it runs): {}</p>"#,
            escape(problem)
        );
    }
}

/// One declared parameter, as the input its kind calls for.
fn render_param(
    body: &mut String,
    row: usize,
    spec: &ParamSpec,
    configured: Option<&toml::Value>,
    files_dir: Option<&Path>,
    disabled: &str,
) {
    let name = |field: &str| pipeline_field(row, field);
    let field = name(&format!("param.{}.{}", spec.kind.name(), spec.name));
    let id = format!("f-{field}");
    let current = configured.map(to_form).unwrap_or_default();
    let default = spec.default.as_ref().map(to_form).unwrap_or_default();
    let input = match spec.kind {
        ParamKind::Bool => {
            let on = configured.or(spec.default.as_ref()).and_then(toml::Value::as_bool).unwrap_or(false);
            format!(
                r#"<input type="hidden" name="{marker}" value="1"><input type="checkbox" id="{id}" name="{f}"{checked}{disabled}>"#,
                marker = escape(&name(&format!("bool.{}", spec.name))),
                f = escape(&field),
                checked = if on { " checked" } else { "" }
            )
        }
        ParamKind::List | ParamKind::Map => format!(
            r#"<textarea id="{id}" name="{f}" rows="3" spellcheck="false" placeholder="{ph}"{disabled}>{v}</textarea>"#,
            f = escape(&field),
            ph = escape(&default),
            v = escape(&current)
        ),
        ParamKind::File => format!(
            r#"<span class="with-button"><input type="text" id="{id}" name="{f}" value="{v}" placeholder="{ph}" data-base="{base}"{disabled}><button type="button" class="browse" data-for="{id}"{disabled}>Browse</button></span>"#,
            f = escape(&field),
            v = escape(&current),
            ph = escape(&default),
            base = escape(&files_dir.map(|d| d.display().to_string()).unwrap_or_default())
        ),
        _ => format!(
            r#"<input type="text" id="{id}" name="{f}" value="{v}" placeholder="{ph}"{disabled}>"#,
            f = escape(&field),
            v = escape(&current),
            ph = escape(&default)
        ),
    };
    let mut hints: Vec<String> = Vec::new();
    if !spec.help.is_empty() {
        hints.push(spec.help.clone());
    }
    match spec.kind {
        ParamKind::List => hints.push("one per line".into()),
        ParamKind::Map => hints.push("one key = value per line".into()),
        ParamKind::File => hints.push("a file in the files folder".into()),
        _ => {}
    }
    if spec.required {
        hints.push("required".into());
    }
    if !default.is_empty() && spec.kind != ParamKind::Bool {
        hints.push("empty uses the default".into());
    }
    let _ = write!(
        body,
        r#"<div class="field"><label for="{id}">{label}</label>{input}<span class="hint">{hint}</span></div>"#,
        label = escape(&spec.label),
        hint = escape(&hints.join("; "))
    );
}

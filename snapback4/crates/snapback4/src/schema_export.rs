//! Static machine-readable schema export (`snapback4 schema`).
//!
//! Compiles `snapback/*.q` from disk without starting a server and emits either
//! Snapback's canonical JSON descriptor (`--format snapback`) or a portable
//! static schema descriptor (`--format exact`) for external UI compilers.

use crate::project::Project;
use crate::verbs::Options;
use serde_json::{json, Map, Value as Json};
use snapback4_core::ir::ProgramKind;
use snapback4_core::schema::{ColumnType, Schema};
use snapback4_lang::{types::Ty, Bound};
use std::collections::BTreeMap;
use std::path::Path;

pub fn command(options: &Options) -> i32 {
    let format = options.flags.get("format").map(String::as_str).unwrap_or("snapback");
    if !matches!(format, "snapback" | "exact") {
        eprintln!("E_INPUT: schema --format must be `snapback` or `exact`, got `{format}`");
        return 2;
    }
    let start = match options.positionals.first() {
        Some(dir) => Path::new(dir).to_path_buf(),
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!("schema: cannot determine current directory: {error}");
                return 2;
            }
        },
    };
    let Some(project) = Project::locate(&start) else {
        eprintln!("schema: no snapback/*.q found at or above {}", start.display());
        return 2;
    };
    let bound = match project.compile() {
        Ok(bound) => bound,
        Err(error) => {
            eprintln!("schema: failed to read sources: {error}");
            return 2;
        }
    };
    if !bound.diagnostics.is_empty() {
        for problem in &bound.diagnostics {
            eprintln!("schema: {problem}");
        }
        return 1;
    }
    let value = match format {
        "exact" => export_exact(&project, &bound),
        _ => export_snapback(&bound),
    };
    let text = match serde_json::to_string_pretty(&value) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("schema: failed to serialize JSON: {error}");
            return 1;
        }
    };
    if let Some(out) = options.flags.get("out") {
        let out_path = Path::new(out);
        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            eprintln!("schema: cannot create {}: {error}", parent.display());
            return 1;
        }
        if let Err(error) = std::fs::write(out_path, format!("{text}\n")) {
            eprintln!("schema: cannot write {}: {error}", out_path.display());
            return 1;
        }
    } else {
        println!("{text}");
    }
    0
}

pub(crate) fn export_snapback(bound: &Bound) -> Json {
    let public = bound.schema.public_projection();
    let ops: Vec<Json> = bound
        .programs
        .iter()
        .filter(|p| p.program.kind != ProgramKind::Job)
        .map(|p| {
            json!({
                "name": p.program.name,
                "kind": p.program.kind.word(),
                "args": p.program.args,
                "aliases": p.program.arg_aliases,
            })
        })
        .collect();
    let tables: Vec<Json> = bound
        .schema
        .visible_tables()
        .map(|(name, table)| {
            let fields: BTreeMap<_, _> = table
                .columns
                .iter()
                .filter(|(column, _)| !table.private_field(column) && !table.engine_field(column))
                .collect();
            json!({
                "name": name,
                "sync": table.sync.as_ref().map(|s| s.line_in(table)),
                "fields": fields,
            })
        })
        .collect();
    json!({
        "snapback4": env!("CARGO_PKG_VERSION"),
        "device_compatibility": snapback4_core::device_protocol::compatibility(&public),
        "tables": tables,
        "ops": ops,
        "schema": public,
    })
}

pub(crate) fn export_exact(project: &Project, bound: &Bound) -> Json {
    let raw_name = project
        .root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("snapback");
    export_exact_from_bound(raw_name, bound)
}

pub(crate) fn export_exact_from_bound(raw_name: &str, bound: &Bound) -> Json {
    let public = bound.schema.public_projection();
    let compat = snapback4_core::device_protocol::compatibility(&public);
    let schema_name = sanitize_schema_name(raw_name);

    let mut shapes = Map::new();
    let mut table_shapes: BTreeMap<String, String> = BTreeMap::new();
    for (table_name, table) in bound.schema.visible_tables() {
        let shape_name = to_pascal_ident(table_name);
        table_shapes.insert(table_name.clone(), shape_name.clone());
        let mut fields = Map::new();
        for (column, kind) in table.columns.iter().filter(|(col, _)| {
            col.as_str() != "$global"
                && !table.private_field(col)
                && !table.engine_field(col)
                && !snapback4_core::schema::timeline::is_slot(col)
        }) {
            let base = column_exact_type(kind);
            let ty = if table.read_optional(column) && !base.starts_with("option<") {
                format!("option<{base}>")
            } else {
                base
            };
            fields.insert(column.clone(), Json::String(ty));
        }
        fields.insert("pending".into(), Json::String("option<bool>".into()));
        shapes.insert(shape_name, Json::Object(fields));
    }

    let mut sources = Vec::new();
    let mut mutations = Vec::new();
    for program in &bound.programs {
        if !matches!(program.program.kind, ProgramKind::Query | ProgramKind::Mutation) {
            continue;
        }
        let op_name = to_snake_ident(&program.program.name);
        let mut params = Map::new();
        for (arg_name, arg_ty) in &program.args {
            let ty_str = ty_to_exact(
                arg_ty,
                &format!("{}Arg{}", to_pascal_ident(&op_name), to_pascal_ident(arg_name)),
                &bound.schema,
                &table_shapes,
                &mut shapes,
            );
            params.insert(to_snake_ident(arg_name), Json::String(ty_str));
        }
        let result = match (&program.program.kind, &program.result) {
            (ProgramKind::Mutation, Ty::Null) => Json::Null,
            _ => Json::String(ty_to_exact(
                &program.result,
                &format!("{}Result", to_pascal_ident(&op_name)),
                &bound.schema,
                &table_shapes,
                &mut shapes,
            )),
        };
        let mut entry = Map::new();
        entry.insert("name".into(), Json::String(op_name));
        entry.insert("params".into(), Json::Object(params));
        entry.insert("result".into(), result);
        if let Some(fact) = bound.schema.operations.get(&program.program.name)
            && !fact.requires.is_empty()
        {
            entry.insert(
                "refusals".into(),
                Json::Array(
                    fact.requires
                        .iter()
                        .map(|r| Json::String(r.clone()))
                        .collect(),
                ),
            );
        }
        match program.program.kind {
            ProgramKind::Query => sources.push(Json::Object(entry)),
            ProgramKind::Mutation => mutations.push(Json::Object(entry)),
            _ => {}
        }
    }

    json!({
        "kind": "schema",
        "name": schema_name,
        "compatibility": {
            "version": compat.server_version,
            "capabilities": compat.capabilities,
        },
        "shapes": shapes,
        "sources": sources,
        "mutations": mutations,
    })
}

fn column_exact_type(kind: &ColumnType) -> String {
    match kind {
        ColumnType::Bool => "bool".into(),
        ColumnType::Int
        | ColumnType::IntRange { .. }
        | ColumnType::Time
        | ColumnType::Decimal { .. }
        | ColumnType::Money { .. } => "number".into(),
        ColumnType::Enum { variants } if !variants.is_empty() => {
            format!("enum<{}>", variants.join("|"))
        }
        ColumnType::Id
        | ColumnType::Principal
        | ColumnType::Text { .. }
        | ColumnType::Bytes { .. }
        | ColumnType::Image { .. }
        | ColumnType::Video { .. }
        | ColumnType::File { .. }
        | ColumnType::Enum { .. }
        | ColumnType::Ref { .. }
        | ColumnType::Json { .. } => "string".into(),
        ColumnType::Optional(inner) => {
            let base = column_exact_type(inner);
            if base.starts_with("option<") {
                base
            } else {
                format!("option<{base}>")
            }
        }
        ColumnType::List { of, .. } | ColumnType::ListRange { of, .. } => {
            format!("{}[]", column_exact_type(of))
        }
    }
}

fn ty_to_exact(
    ty: &Ty,
    hint: &str,
    schema: &Schema,
    table_shapes: &BTreeMap<String, String>,
    shapes: &mut Map<String, Json>,
) -> String {
    match ty {
        Ty::Bool => "bool".into(),
        Ty::Int | Ty::Time | Ty::Decimal(_) | Ty::Money(_, _) => "number".into(),
        Ty::Enum(variants) if !variants.is_empty() => format!("enum<{}>", variants.join("|")),
        Ty::Text(_)
        | Ty::Id
        | Ty::Principal
        | Ty::Ref(_)
        | Ty::Bytes
        | Ty::Json
        | Ty::Image
        | Ty::Video
        | Ty::File
        | Ty::Enum(_)
        | Ty::Cursor
        | Ty::Unknown
        | Ty::Null => "string".into(),
        Ty::Optional(inner) | Ty::Omittable(inner) => {
            let base = ty_to_exact(inner, hint, schema, table_shapes, shapes);
            if base.starts_with("option<") {
                base
            } else {
                format!("option<{base}>")
            }
        }
        Ty::List(item, _) | Ty::Collection(item, _) => {
            let inner = ty_to_exact(item, &format!("{hint}Item"), schema, table_shapes, shapes);
            format!("{inner}[]")
        }
        Ty::Row(table) | Ty::WriteRow(table) => table_shapes
            .get(table)
            .cloned()
            .unwrap_or_else(|| "string".into()),
        Ty::Page(table, _) => {
            let item = table_shapes
                .get(table)
                .cloned()
                .unwrap_or_else(|| "string".into());
            format!("{item}[]")
        }
        Ty::Object(fields) | Ty::RowShape(fields) | Ty::RowObject(fields) => {
            let shape_name = to_pascal_ident(hint);
            if !shapes.contains_key(&shape_name) {
                let mut map = Map::new();
                for (field, field_ty) in fields {
                    let sub_hint = format!("{shape_name}{}", to_pascal_ident(field));
                    let exact = ty_to_exact(field_ty, &sub_hint, schema, table_shapes, shapes);
                    map.insert(field.to_string(), Json::String(exact));
                }
                if map.is_empty() {
                    map.insert("ok".into(), Json::String("bool".into()));
                }
                shapes.insert(shape_name.clone(), Json::Object(map));
            }
            shape_name
        }
    }
}

fn sanitize_schema_name(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "snapback".into()
    } else {
        trimmed.to_owned()
    }
}

fn to_pascal_ident(raw: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if cap {
                out.push(ch.to_ascii_uppercase());
                cap = false;
            } else {
                out.push(ch);
            }
        } else {
            cap = true;
        }
    }
    if out.is_empty() || !out.chars().next().unwrap().is_ascii_uppercase() {
        format!("S{out}")
    } else {
        out
    }
}

fn to_snake_ident(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || !out.chars().next().unwrap().is_ascii_alphabetic() {
        format!("op_{out}")
    } else {
        out
    }
}

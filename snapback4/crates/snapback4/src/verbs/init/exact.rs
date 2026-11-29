//! Exact3 Contract starter for `snapback4 init --exact` and `snapback4 new --exact`.

use super::starter::{Body, Shape};
use serde_json::{Value, json};
use std::path::Path;

const TODOS_SCHEMA: &str = include_str!("starter/schema.q");
const CHAT_SCHEMA: &str = include_str!("../../../../../apps/chat/snapback/schema.q");
const CHAT_CONTRACT: &str = include_str!("../../../../../examples/exact3-chat/app.contract");
const CHAT_TEST_CONTRACT: &str = include_str!("../../../../../examples/exact3-chat/app.test.contract");

const TODOS_CONTRACT: &str = r#"use Todos, list, add from "./snapback/generated/schema.exact.json"

routes nav
  home "/"
  notfound

component TodosApp
  state draft = ""
  resource todos = list() as shape Todos[] else empty()
  mutation added as shape Todos refreshes todos

  action goHome
    nav = go(nav, path("home"))

  action editDraft(v: string)
    draft = v

  action addTodo
    if draft != ""
      send added = add(title=draft)
      draft = ""

  view
    main navigationKey=`${top(nav).id}`
      if top(nav).name == "home"
        column navigationKey=`${top(nav).id}` padding=16 gap=12 testId="todos-screen"
          row gap=8
            h1 "Todos" testId="app-title"
            if pending(todos)
              text "Loading…" testId="todos-loading"
            if failed(todos)
              text "Access denied" testId="todos-denied"
            if not pending(todos) and not failed(todos)
              text "Ready" testId="todos-ready"
          if failed(todos)
            text "Connect a Snapback backend to load your todos." testId="denied-banner"
          if not pending(todos) and not failed(todos)
            column gap=8 testId="todo-list"
              for item in todos.slice(0, 50) key=item.id
                row padding=8 gap=8 testId=`todo-${item.id}`
                  text item.done ? "Done" : "Todo" testId=`status-${item.id}`
                  text item.title testId=`title-${item.id}`
                  if match item.pending { case some(v) => v, case none => false }
                    text "Pending" font-size=12 testId=`pending-${item.id}`
          row gap=8 testId="composer"
            input value=draft input=editDraft aria-label="New todo" placeholder="Add a todo…" testId="composer-input"
            button press=addTodo testId="add-button"
              text "Add"
          if pending(added)
            text "Adding…" testId="add-pending"
          if failed(added)
            text "Could not add todo." testId="add-error"
      if top(nav).name == "notfound"
        column navigationKey=`${top(nav).id}` padding=16 gap=8 testId="not-found"
          h1 "Page not found" testId="not-found-title"
          text `No route matches ${top(nav).url}.` testId="not-found-message"
          button press=goHome testId="not-found-home"
            text "Back to todos"
"#;

const TODOS_TEST_CONTRACT: &str = r#"test "Todos screen renders heading, denied fallback without backend, and composer"
  at "/"
  expect tree has "todos-screen"
  expect text "app-title" == "Todos"
  expect text "todos-denied" == "Access denied"
  expect tree has "denied-banner"
  expect tree has "composer-input"
  expect text "add-button" == "Add"

test "Submitting an empty draft leaves no add error"
  at "/"
  before data
  tap "add-button"
  expect tree missing "add-error"
  expect tree missing "add-pending"

test "Unknown route renders not-found view and returns to todos"
  at "/unknown/path"
  expect text "not-found-title" == "Page not found"
  tap "not-found-home"
  expect text "app-title" == "Todos"
  expect tree has "todos-screen"
"#;

const HOME_CONTRACT: &str = r#"routes nav
  home "/"
  notfound

component App
  action goHome
    nav = go(nav, path("home"))

  view
    main navigationKey=`${top(nav).id}`
      if top(nav).name == "home"
        column navigationKey=`${top(nav).id}` padding=16 gap=12 testId="home-screen"
          h1 "Snapback + Exact3" testId="app-title"
          text "Import shapes, queries, and mutations from ./snapback/generated/schema.exact.json." testId="home-subtitle"
      if top(nav).name == "notfound"
        column navigationKey=`${top(nav).id}` padding=16 gap=8 testId="not-found"
          h1 "Page not found" testId="not-found-title"
          text `No route matches ${top(nav).url}.` testId="not-found-message"
          button press=goHome testId="not-found-home"
            text "Back home"
"#;

const HOME_TEST_CONTRACT: &str = r#"test "Home screen renders"
  at "/"
  expect tree has "home-screen"
  expect text "app-title" == "Snapback + Exact3"

test "Unknown route renders not-found view and returns home"
  at "/unknown/path"
  expect text "not-found-title" == "Page not found"
  tap "not-found-home"
  expect tree has "home-screen"
"#;

pub(super) fn files(
    dir: &Path,
    shape: &Shape,
    chat: bool,
    own_sources: Option<&[(String, String)]>,
) -> Vec<(&'static str, String)> {
    let raw_name = dir_name(dir);
    let slug = slugify(&raw_name);
    let schema_source = if chat {
        super::core_expo_schema(CHAT_SCHEMA)
    } else {
        TODOS_SCHEMA.to_owned()
    };

    let compile_sources: Vec<(String, String)> = match own_sources {
        Some(sources) if !sources.is_empty() => sources.to_vec(),
        _ => vec![("schema.q".into(), schema_source.clone())],
    };
    let bound = snapback4_lang::compile(&compile_sources);
    let exact_schema_json = if bound.diagnostics.is_empty() {
        Some(super::pretty(&crate::schema_export::export_exact_from_bound(
            &raw_name, &bound,
        )))
    } else {
        None
    };

    let exact_pkg: Value = serde_json::from_str(include_str!(
        "../../../../../packages/snapback4-exact/package.json"
    ))
    .unwrap();
    let exact_version = exact_pkg["version"].as_str().unwrap_or(env!("CARGO_PKG_VERSION"));

    let package_json = super::pretty(&json!({
        "name": slug,
        "version": "0.1.0",
        "private": true,
        "type": "module",
        "dependencies": {
            "snapback4": env!("CARGO_PKG_VERSION"),
            "snapback4-exact": exact_version
        },
        "scripts": {
            "schema": "snapback4 schema . --format exact --out ./snapback/generated/schema.exact.json",
            "verify": "exact verify --sim-backend \"snapback4 sim . --clock 1700000000000\" --json",
            "test": "exact test --json",
            "backend": "snapback4 dev --port 4400"
        }
    }));

    let app_title = if chat {
        format!("{} Chat", shape.title)
    } else {
        shape.title.clone()
    };
    let app_id = format!("dev.snapback.{slug}");
    let app_json = super::pretty(&json!({
        "name": app_title,
        "short_name": shape.title,
        "id": app_id,
        "start_url": "/",
        "display": "standalone",
        "theme_color": "#ffffff",
        "background_color": "#ffffff",
        "app": {
            "id": app_id,
            "name": app_title
        },
        "host": {
            "web": {}
        }
    }));

    let (contract, test_contract) = if chat {
        (
            CHAT_CONTRACT.replace(
                "./snapback/generated/chat.exact.json",
                "./snapback/generated/schema.exact.json",
            ),
            CHAT_TEST_CONTRACT.to_owned(),
        )
    } else if own_sources.is_some() && matches!(shape.body, Body::Home(_)) {
        (HOME_CONTRACT.to_owned(), HOME_TEST_CONTRACT.to_owned())
    } else {
        (TODOS_CONTRACT.to_owned(), TODOS_TEST_CONTRACT.to_owned())
    };

    let readme = format!(
        "# {app_title}\n\n\
         Exact3 Contract starter backed by Snapback 4.\n\n\
         ## Files\n\n\
         - `snapback/schema.q`: Quarry backend schema, rules, queries, and mutations.\n\
         - `snapback/generated/schema.exact.json`: Static Exact3 schema descriptor generated by `snapback4 schema --format exact`.\n\
         - `app.contract` and `app.test.contract`: Typed Exact3 Contract UI and hostless tests.\n\
         - `app.json`: Exact3 app manifest.\n\n\
         ## Workflow\n\n\
         ```bash\n\
         npx snapback4 schema . --format exact --out ./snapback/generated/schema.exact.json\n\
         exact test --json\n\
         exact verify --sim-backend \"snapback4 sim . --clock 1700000000000\" --json\n\
         npx snapback4 dev  # serves http://127.0.0.1:4400\n\
         ```\n"
    );

    let mut out = vec![
        ("snapback/schema.q", schema_source),
        ("app.json", app_json),
        ("package.json", package_json),
        ("app.contract", contract),
        ("app.test.contract", test_contract),
        ("README.md", readme),
    ];
    if let Some(schema_json) = exact_schema_json {
        out.push(("snapback/generated/schema.exact.json", schema_json));
    }
    out
}

fn dir_name(dir: &Path) -> String {
    let path = std::fs::canonicalize(dir)
        .unwrap_or_else(|_| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()));
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("snapback-exact-app")
        .to_owned()
}

fn slugify(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "snapback-exact-app".into()
    } else {
        trimmed.to_owned()
    }
}

//! Starter files are embedded at build time; the packaged binary needs no checkout.

use super::Options;
use crate::project::{GENERATED_PACKAGE, GITIGNORE};
use serde_json::{Value, json};
use std::{io::Write, path::Path};

mod web;
mod exact;
mod verify;
mod social;
mod starter;
mod adapt;
mod production;
mod ports;
mod proof;
mod frozen;
mod password_proof;
mod password_online;
mod proof_advice;
mod expo_toolchain;
pub(crate) use adapt::{report as starter_leftovers, report_json as starter_leftovers_json};

fn usage() -> String { format!("usage: {}", crate::cli_flags::synopsis("init")) }

pub fn init(options: &Options) -> i32 {
    let usage = usage();
    // @ref LLP 3000.011.003.000#7.2 — the init-first path: fit the starter already written to the schema written since.
    if options.flags.contains_key("adapt") {
        if options.positionals.len() > 1 || options.flags.keys().any(|flag| !matches!(flag.as_str(), "adapt" | "production" | "web" | "expo" | "dry-run" | "apply" | "day2")) {
            eprintln!("{usage}\n  --adapt fits the starter files init wrote to your snapback/*.q; it takes no other starter flags");
            return 2;
        }
        if options.flags.contains_key("dry-run") && options.flags.contains_key("apply") { eprintln!("E_INPUT: --dry-run and --apply are mutually exclusive"); return 2; }
        if options.flags.contains_key("production") {
            if ["web", "expo", "day2"].iter().any(|flag| options.flags.contains_key(*flag)) {
                eprintln!("E_INPUT: --production does not take --web, --expo or --day2; run schema production adaptation separately from starter adaptation");
                return 2;
            }
            return production::adapt(options.positionals.first().map(Path::new).unwrap_or_else(|| Path::new(".")), options.flags.contains_key("apply"));
        }
        return adapt::adapt(options.positionals.first().map(Path::new).unwrap_or_else(|| Path::new(".")), options.flags.contains_key("dry-run"), options.flags.contains_key("apply"), options.flags.contains_key("day2"));
    }
    if options.flags.contains_key("production") {
        eprintln!("E_INPUT: --production requires init --adapt; preview with init --adapt --production");
        return 2;
    }
    let template = options.flags.get("template").map(String::as_str);
    let modes = ["online", "expo", "web", "exact"].iter().filter(|flag| options.flags.contains_key(**flag)).count();
    // `--template social` is a whole app; `--template chat` is the reference
    // chat app for one client, `--web`, `--expo` or `--exact`.
    let template_ok = match template {
        None => true,
        Some("social") => modes == 0,
        Some("chat") => modes == 1 && !options.flags.contains_key("online"),
        Some(_) => false,
    };
    if !template_ok || (template.is_some() && options.flags.contains_key("recipe")) {
        eprintln!("{usage}\n  templates: --template social (no client flags), --template chat (--web, --expo or --exact)");
        return 2;
    }
    let social = template == Some("social");
    let chat = template == Some("chat");
    // @ref LLP 3000.007.003#7 — new apps declare timelines; installed recipes retain their library support.
    let retired = ["prefix", "authors", "edges", "public-profiles", "public-posts", "public-follows", "public-reposts"];
    if options.flags.get("recipe").is_some_and(|name| name == "feeds")
        || retired.iter().any(|flag| options.flags.contains_key(*flag)) {
        eprintln!("E_RECIPE_RETIRED: the Following recipe installer is retired; no files written\n  rewrite: maintain feed: timeline\n    events posts by authorId, at removed by removed\n    reposts reposts by actorId, postId, at\n    edges follows by followerId, followedId\n  use a fresh feed name; dev adopts retained sources and deploy requires --allow-feed-adoption; see snapback4 guide feeds");
        return 2;
    }
    if options.flags.contains_key("recipe") {
        eprintln!("{usage}\nE_RECIPE_RETIRED: recipe is a retired spelling; no files written\n  rewrite: use `snapback4 init [dir] --web` for todos, or `snapback4 init [dir] --web --template chat` for chat; use --expo for Expo. See snapback4 guide recipes for schema patterns.");
        return 2;
    }
    let online_web = modes == 2 && options.flags.contains_key("online") && (options.flags.contains_key("web") || options.flags.contains_key("expo"));
    if options.flags.contains_key("expo") && options.flags.contains_key("online") && !options.flags.contains_key("password") {
        eprintln!("{usage}\nE_INPUT: --expo already selects the online client in Expo Go and for schemas without synced tables; use --expo --online --password for the password starter");return 2;
    }
    if options.flags.contains_key("day2") && !(social || options.flags.contains_key("web") || options.flags.contains_key("expo")) {
        eprintln!("E_INPUT: --day2 adds saved-release proofs to a UI starter; use `snapback4 init --web --day2` or `snapback4 init --expo --day2`"); return 2;
    }
    if options.positionals.len() > 1 || (modes > 1 && !online_web) || options.flags.contains_key("recipe") || options.flags.contains_key("apply") {
        eprintln!("{usage}");
        return 2;
    }
    match ports::environment() {
        Err(error) => { eprintln!("E_INPUT: {error}"); return 2; }
        Ok(Some((lo, hi))) if lo == hi && (social || options.flags.contains_key("web") || options.flags.contains_key("expo")) => {
            eprintln!("E_INPUT: a UI starter needs at least two runtime ports for its backend and frontend"); return 2;
        }
        _ => {},
    }
    let range = match ports::range(options) {
        Ok(range) => range,
        Err(error) => { eprintln!("E_INPUT: {error}"); return 2; }
    };
    let port = match options.flags.get("port").map(|port| port.parse::<u16>()) {
        None => range.map(|(low, _)| low),
        Some(Ok(port)) if port > 0 => Some(port),
        Some(_) => {
            eprintln!("E_INPUT at init --port: expected a port number from 1 to 65535\n  rewrite: snapback4 init --web --port 4401");
            return 2;
        }
    };
    let skip_existing = options.flags.contains_key("skip-existing");
    let dir = options.positionals.first().map(Path::new).unwrap_or_else(|| Path::new("."));
    let online = options.flags.contains_key("online");
    let expo = social || options.flags.contains_key("expo");
    let web = options.flags.contains_key("web");
    let exact = options.flags.contains_key("exact");
    // The Vite page's own port: explicit, or the one after the backend's so a
    // project confined to a port range stays inside it.
    let web_port = match options.flags.get("web-port").map(|port| port.parse::<u16>()) {
        _ if options.flags.contains_key("web-port") && !web => {
            eprintln!("E_INPUT at init --web-port: only the Vite starters (--web) serve a page of their own; Expo's web runs on `npx expo start --port N`\n  rewrite: snapback4 init --web --port 4401 --web-port 4402");
            return 2;
        }
        Some(Ok(port)) if port > 0 => Some(port),
        Some(_) => {
            eprintln!("E_INPUT at init --web-port: expected a port number from 1 to 65535\n  rewrite: snapback4 init --web --port 4401 --web-port 4402");
            return 2;
        }
        None if web || expo => port.and_then(|port| port.checked_add(1)),
        None => None,
    };
    if web_port.is_some() && web_port == port {
        eprintln!("E_INPUT at init --web-port: the page and the backend need different ports\n  rewrite: snapback4 init --web --port {} --web-port {}", port.unwrap(), port.unwrap().wrapping_add(1).max(1));
        return 2;
    }
    if let Some((low, high)) = range {
        if ((web || expo) && web_port.is_none()) || [port, web_port].into_iter().flatten().any(|port| port < low || port > high) {
            eprintln!("E_INPUT: client/backend/frontend ports must fit --port-range {low}-{high}; allow at least two ports for a UI starter"); return 2;
        }
    }
    // @ref LLP 3000.011.003.000#7.1 — any snapback/*.q is the project's schema: no starter fixtures beside it; its sign-in picks the screen.
    let own = match own_schema(dir) {
        Ok(own) => own,
        Err(error) => { eprintln!("init: {error}"); return 2; }
    };
    if options.flags.contains_key("password") && (social || chat || !(web || expo)) {
        eprintln!("E_INPUT: --password requires --web or --expo without a template"); return 2;
    }
    if options.flags.contains_key("password") && own.as_ref().is_some_and(|s|s.identity!=Some((true,false))) {
        eprintln!("E_INPUT: --password requires the kept schema to declare use identity password without guests"); return 2;
    }
    let password_starter = own.is_none() && options.flags.contains_key("password");
    let shape = starter::Shape {
        title: title(dir),
        password: options.flags.contains_key("password") || own.as_ref().is_some_and(|own| own.identity.is_some_and(|(password, guests)| password && !guests)),
        personas: own.as_ref().filter(|own| own.identity.is_none() && !own.personas.is_empty()).map(|own| own.personas.clone()),
        body: match own.as_ref() { Some(own) if !adapt::fits_todos(own) => starter::Body::Home(own.reads.first().cloned()), _ => starter::Body::Todos },
        offline: own.as_ref().map(|own| own.offline.clone()).unwrap_or_else(|| starter::Offline::Tables { synced: if password_starter {vec![]} else {vec!["todos".into()]}, total: 1 }),
    };
    let home = matches!(shape.body, starter::Body::Home(_));
    let mut files = if social { social::files() }
        else if exact { exact::files(dir, &shape, chat, own.as_ref().map(|o| o.sources.as_slice())) }
        else if chat && web { web::files() } else if chat { expo_files() }
        else if web { starter::web_files(&shape) } else if expo { starter::expo_files(&shape) }
        else if online { online_files() } else { vec![("snapback/schema.q", snapback4_lang::guide::TEMPLATE.to_owned())] };
    if expo { files.extend(expo_toolchain::files()); }
    if password_starter { password_online::configure(&mut files, &shape, web); }
    if online_web {
        for (name, text) in &mut files {
            if *name == "src/client.ts" { *text = starter::online_web_client(text.clone()); }
            if *name == "README.md" { *text = starter::online_readme(text); }
            if *name == "snapback/schema.q" { *text = text.replace("  sync to .ownerId            -- each owner's devices hold their own todos and work offline", "  online only"); }
        }
    }
    if web && !files.iter().any(|(name, _)| *name == "public/favicon.svg") {
        files.push(("public/favicon.svg", include_str!("init/starter/favicon.svg").to_owned()));
        for (name, text) in &mut files { if *name == "index.html" { *text = text.replace("<head>", "<head>\n<link rel=\"icon\" href=\"/favicon.svg\" type=\"image/svg+xml\" />"); } }
    }
    // The starter's rows and cases test its own todos schema; beside a
    // project's schema they name a table it lacks and fail `snapback4 test`.
    let mut skipped = Vec::new();
    // The project's schema is never a conflict: the starter's schema.q stays
    // out, whether or not --skip-existing was given.
    let mut kept: Vec<String> = Vec::new();
    if let Some(own) = &own {
        files.retain(|(name, _)| {
            let starter = starter::FIXTURES.iter().any(|(fixture, _)| fixture == name);
            if starter { skipped.push(*name); }
            !starter && *name != "snapback/schema.q"
        });
        kept.extend(own.files.iter().map(|file| format!("snapback/{file}")));
    }
    for (name, text) in &mut files {
        // Starters copied from the reference apps keep their design notes in
        // this repository; a new project gets the explanation alone.
        if *name != "package.json" { *text = without_design_references(text); }
        *text = localize(name, text, port, web_port);
        if (web || expo) && *name=="README.md" {*text=text.replace("npm install","node scripts/install.mjs");}
    }
    if web || expo {
        // @ref LLP 3000.037.000#14-wave-34-one-verify-loop-ver1 — explicit deferred installs detach their owner, not only the IPC worker.
        files.push(("scripts/install.mjs", include_str!("init/install.mjs").into()));
        ports::scripts(&mut files, port.unwrap_or(4400), web_port.unwrap_or(if web { 5173 } else { 8081 }), range, web);
        if let Err(error) = proof::files(&mut files, options, port.unwrap_or(4400), web_port.unwrap_or(if web { 5173 } else { 8081 }), web, &shape, options.flags.contains_key("day2")) {eprintln!("init proof capture: {error}");return 2;}
        verify::files(&mut files, shape.password);
    }
    for (name, text) in &mut files {
        if name.starts_with("scripts/") && (name.ends_with(".mjs") || name.ends_with(".ts")) && !text.contains("API signatures:") {
            let header = "// API signatures: snapback4 guide api proof | client | auth | generated\n";
            if text.starts_with("#!") { if let Some(at) = text.find('\n') { text.insert_str(at + 1, header); } }
            else { text.insert_str(0, header); }
        }
    }
    let mut conflicts = Vec::new();
    let toolchain_parents_ok = !expo || match expo_toolchain::parents(dir) { Ok(()) => true, Err(error) => { conflicts.push(error); false } };
    // A project's existing introduction is unrelated to the starter. Keep it
    // and place our setup instructions beside it, still without overwriting.
    if dir.join("README.md").symlink_metadata().is_ok() {
        for (name, _) in &mut files {
            if *name == "README.md" { *name = "README.snapback.md"; }
        }
    }
    // @ref LLP 3000.007#20.2 — installed packages can receive a starter; only conflicting required entries refuse.
    let mut pinned = Vec::new();
    let mut kept_scripts = Vec::new();
    for (name, text) in &mut files {
        if *name == "package.json" && dir.join(*name).exists() {
            match merge_package(&dir.join(*name), text, &mut pinned, &mut kept_scripts) {
                Ok(merged) => *text = merged,
                Err(error) => conflicts.push(error),
            }
        } else if *name == "package.json" && dir.is_dir() {
            match inherited_package_type(dir) {
                // A directory with no package above it and no scripts of its
                // own keeps the starter's module type (Vite expects ESM).
                Ok(None) if !has_scripts(dir, 0) => {},
                Ok(kind) => {
                    let mut package: Value = serde_json::from_str(text).unwrap();
                    package.as_object_mut().unwrap().remove("type");
                    if let Some(kind) = kind.flatten() { package["type"] = kind; }
                    *text = pretty(&package);
                }
                Err(error) => conflicts.push(error),
            }
        }
    }
    // Preserve an existing ESM package while keeping Metro and Babel's configs CommonJS.
    if expo && files.iter().any(|(name, text)| *name == "package.json" && serde_json::from_str::<Value>(text).unwrap()["type"] == "module") {
        for (name, _) in &mut files {
            *name = match *name { "metro.config.js" => "metro.config.cjs", "babel.config.js" => "babel.config.cjs", other => other };
        }
    }
    // @ref LLP 3000.007#20.2 — scope generated ESM to its artifacts, preserving existing application scripts' module interpretation.
    files.push(("snapback/generated/package.json", GENERATED_PACKAGE.into()));
    // Check every destination before writing any starter file. An existing
    // file is a conflict, or with --skip-existing is kept exactly as it is.
    let mut existing = Vec::new();
    for (name, text) in &files {
        if expo_toolchain::contains(name) && !toolchain_parents_ok { continue; }
        let parents_ok = match preflight_parents(&dir.join(name)) { Ok(()) => true, Err(error) => { conflicts.push(error); false } };
        // The override must not bind an application-owned or symlinked module.
        if parents_ok && expo_toolchain::contains(name) {
            match dir.join(name).symlink_metadata() {
                Ok(meta) if !meta.is_file() || std::fs::read_to_string(dir.join(name)).ok().as_deref() != Some(text.as_str()) => conflicts.push(format!("{}: patched Expo toolchain file differs; rename the local toolchain directory before retrying; your file is kept", dir.join(name).display())),
                Ok(_) => {},
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(error) => conflicts.push(format!("{}: {error}", dir.join(name).display())),
            }
        }
        let alternate = match *name { "metro.config.cjs" => Some("metro.config.js"), "babel.config.cjs" => Some("babel.config.js"), "metro.config.js" => Some("metro.config.cjs"), "babel.config.js" => Some("babel.config.cjs"), _ => None };
        let mut present = Vec::new();
        if let Some(alternate) = alternate.filter(|name| dir.join(name).symlink_metadata().is_ok()) {
            present.push(format!("{} already exists", dir.join(alternate).display()));
        }
        // `check` and `dev` write snapback/generated/ and rewrite it on every
        // run: an existing file there is init's to replace, never a conflict.
        // @ref LLP 3000.011.003.000#7.4 — schema-first init after `check` (wave 4: E_INIT_CONFLICT on check's own package.json).
        if regenerable(name) && dir.join(name).symlink_metadata().is_ok_and(|metadata| !metadata.is_file()) {
            conflicts.push(format!("{} is not a regular generated file", dir.join(name).display()));
        }
        if *name != "package.json" && !regenerable(name) {
            match dir.join(*name).symlink_metadata() {
                Ok(_) => present.push(format!("{} already exists", dir.join(*name).display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(error) => conflicts.push(format!("{}: {error}", dir.join(*name).display())),
            }
        }
        if present.is_empty() { continue; }
        if skip_existing { kept.push((*name).to_owned()); } else { existing.extend(present); }
    }
    files.retain(|(name, _)| !kept.iter().any(|kept| kept == name));
    let skippable = !existing.is_empty();
    conflicts.extend(existing);
    if let Err(error) = preflight_parents(&dir.join(".gitignore")) { conflicts.push(error); }
    for name in ["package.json", ".gitignore"] {
        if name == "package.json" && !files.iter().any(|(file, _)| *file == name) { continue; }
        if dir.join(name).symlink_metadata().is_ok_and(|m| !m.is_file()) {
            conflicts.push(format!("{} is not a regular file", dir.join(name).display()));
        }
    }
    if !conflicts.is_empty() {
        conflicts.sort(); conflicts.dedup();
        let recipe = if skippable { "rerun with --skip-existing to keep every existing file as it is and write only the missing ones (snapback/*.q is never overwritten), or rename the listed files and rerun; " } else { "" };
        // A second init over the first one's starter: --adapt is what fits it to the schema.
        let refit = skippable && !adapt::leftovers(dir).0.is_empty();
        let recipe = if refit { format!("{recipe}to fit the starter already here to your snapback/*.q, run `snapback4 init --adapt` instead; ") } else { recipe.to_owned() };
        let first = if refit { "; the starter is already here: `snapback4 init --adapt` fits it to your snapback/*.q" }
            else if skippable { "; rerun with --skip-existing to keep your files and write the rest" } else { "" };
        eprintln!("E_INIT_CONFLICT: no files written{first}\n  {}\n  rewrite: {recipe}reconcile any listed package.json entries first. Do not init into another directory and copy it over: that overwrites your files", conflicts.join("\n  "));
        return 1;
    }
    if options.flags.contains_key("dry-run") {
        println!("init: preview only; {} files in {}", files.len(), dir.display());
        for (name, _) in &files { println!("  {name}"); }
        println!("No files written; rerun without --dry-run to create this starter.");
        return 0;
    }
    let readme = files.iter().find(|(name, _)| name.starts_with("README.")).map(|(name, _)| *name);
    let mut overwritten = Vec::new();
    for name in files.iter().filter(|(name, _)| *name == "package.json" || regenerable(name)).map(|(name, _)| *name).chain([".gitignore"]) {
        let path = dir.join(name);
        if path.is_file() {
            match std::fs::read_to_string(&path) {
                Ok(original) => overwritten.push((path, original)),
                Err(error) => { eprintln!("init: could not preserve {}: {error}; no files written", path.display()); return 2; }
            }
        }
    }
    let mut created = Vec::new();
    let mut write = || -> std::io::Result<()> {
        for (name, text) in &files {
            let path = dir.join(*name);
            std::fs::create_dir_all(path.parent().unwrap())?;
            if *name == "package.json" || regenerable(name) {
                let existed = path.symlink_metadata().is_ok();
                replace_file(&path, text)?;
                if !existed { created.push(path); }
            } else {
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
                created.push(path);
                file.write_all(text.as_bytes())?;
            }
        }
        let gitignore = dir.join(".gitignore");
        let existing = match std::fs::read_to_string(&gitignore) { Ok(text) => text, Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(), Err(e) => return Err(e) };
        let original = existing.clone();
        let existing = starter_gitignore(&existing);
        let ignores = format!("{GITIGNORE}{}{}{}", if expo || web || exact { "dist/\n" } else { "" }, if exact { ".exact/\n" } else { "" }, if expo { ".snapback4-witness/\nartifacts/native-smoke/\n" } else { "" });
        let missing = ignores.lines().filter(|line| !existing.lines().any(|old| old == *line)).collect::<Vec<_>>().join("\n");
        if !missing.is_empty() || existing != original { replace_file(&gitignore, &format!("{existing}{}{missing}\n", if existing.is_empty() || existing.ends_with('\n') { "" } else { "\n" }))?; }
        Ok(())
    };
    if let Err(error) = write() {
        eprintln!("init: {error}");
        for path in created.iter().rev() {
            if let Err(error) = std::fs::remove_file(path) { eprintln!("init: could not remove {}: {error}", path.display()); }
        }
        for (path, original) in overwritten.iter().rev() {
            if std::fs::read_to_string(path).ok().as_ref() != Some(original) {
                if let Err(error) = replace_file(path, original) { eprintln!("init: could not restore {}: {error}", path.display()); }
            }
        }
        return 2;
    }
    println!("{}", crate::guide_seen::render_in(dir, "start", snapback4_lang::guide::card("start").unwrap(), false));
    let _ = std::io::stdout().flush();
    // A starter that wrote package.json dependencies needs them installed before
    // its typecheck, build or `npm start` can run.
    let install = if (web || expo) && (options.flags.contains_key("no-install") || std::env::var("SNAPBACK4_INIT_INSTALL").as_deref() == Ok("0")) { "`node scripts/install.mjs`, then " } else if web || expo { "" } else if exact && options.flags.contains_key("no-install") { "" } else if files.iter().any(|(name, _)| *name == "package.json") { "`npm install`, then " } else { "" };
    let dev = port.map(|port| format!("snapback4 dev --port {port}")).unwrap_or_else(|| "snapback4 dev".into());
    let kind = if password_starter {"password app, online reads and journaled writes"} else if social { "Expo Router social app" } else if exact && chat { "Exact3 chat app" } else if exact { "Exact3 todos app" } else if chat && expo { "Expo chat app" } else if chat { "Vite chat app" }
        else if expo && home { &format!("Expo app: sign-in and a Home screen for your snapback/*.q, native when available, online in Expo Go{}", shape.offline.summary()) }
        else if expo { "Expo todos: native when available, online in Expo Go" }
        else if online_web { "Vite + React app, online reads and journaled writes (no device)" }
        else if web && home { &format!("Vite + React app: sign-in and a Home screen for your snapback/*.q{}", shape.offline.summary()) } else if web { "Vite + React todos, offline-capable" }
        else if online { "online-only" } else { "local-first" };
    let verify_loop = if web || expo || exact { "npm run verify" } else { "snapback4 check" };
    println!("init: wrote {} files in {} — {kind} — next: {install}`{verify_loop}`, then `{dev}`{}", files.len(), dir.display(), readme.map(|name| format!("; see {name}")).unwrap_or_default());
    println!("init: files: {}", written_files(&files.iter().map(|(name, _)| *name).collect::<Vec<_>>()));
    // @ref LLP 3000.011.003.000#7.4 — the advisories are read before the install that reports them, not after.
    if expo && files.iter().any(|(name, _)| *name == "package.json") {
        println!("init: Expo dependencies are pinned; next: `node scripts/install.mjs`, then `npm run verify`. Adapter-first installs constrain React Native 0.86.3 and compatible React 19; this starter pins React/React DOM 19.2.3 and supplies the app/scripts.");
        println!("init: `npm install` takes a few minutes; Expo code signing uses patched node-forge 1.4.1. Qualification audits development dependencies too (README)");
    }
    if web {
        let page = web_port.unwrap_or(5173);
        // @ref LLP 3000.011.003.000#7.6 — wave 7 (11 lanes): `--port N` already moved both; the line named only --web-port.
        let flags = if port.is_some() { "" } else { "; `init --web --port N` sets the backend to N and the page to N+1 together" };
        println!("init: the backend is http://127.0.0.1:{}; `npm run dev` serves the page on http://localhost:{page}{flags}", port.unwrap_or(4400));
    } else if expo {
        println!("init: the backend is http://127.0.0.1:{}; `npm run web` serves http://localhost:{}; `--port N` sets the client's backend URL and the README and launchers together", port.unwrap_or(4400), web_port.unwrap_or(8081));
    }
    if (web || expo) && (std::env::var_os("PORT_LO").is_some() || std::env::var_os("PORT_HI").is_some()) { println!("init: PORT_LO/PORT_HI set at init are baked into these defaults; a later runtime pair overrides them through `npm run backend` and the frontend launcher (`npm run dev`/`npm run web`)"); }
    if !pinned.is_empty() {
        println!("init: pinned package.json {} (the starter's exact versions)", pinned.join(", "));
    }
    if !kept_scripts.is_empty() {
        println!("init: kept your package.json {}", kept_scripts.join(", "));
    }
    if !kept.is_empty() {
        println!("init: kept {} existing file{} unchanged: {}", kept.len(), if kept.len() == 1 { "" } else { "s" }, kept.join(", "));
    }
    if !skipped.is_empty() {
        println!("init: skipped the todo starter's {}: they test its todos schema, not yours", skipped.join(" and "));
    }
    // Files an earlier init wrote, kept above, may not fit the schema written since.
    let stale = if own.is_some() { adapt::leftovers(dir).0 } else { Vec::new() };
    if !stale.is_empty() {
        println!("init: kept starter files that do not fit your snapback/*.q: {}; `snapback4 init --adapt` fits them", stale.iter().map(|leftover| leftover.path).collect::<Vec<_>>().join(", "));
    }
    let screens = files.iter().any(|(name, _)| name.starts_with("src/") || name.starts_with("App."));
    if let Some(own) = own.as_ref().filter(|_| screens && (web || expo) && !chat && !social) {
        if matches!(shape.body, starter::Body::Home(_)) {
            println!("init: your snapback/*.q was kept; it has no todo starter operations, so the screen behind the sign-in is a Home that compiles against any schema (the signed-in viewer, your operations and your first query without required arguments) — run `snapback4 check` to write snapback/generated/api.ts, then replace Home with your own screens");
        } else {
            println!("init: your snapback/*.q was kept; the starter screens call the todo starter's operations (list, add, toggle, remove) — adapt them to your schema after `snapback4 check`");
        }
        match own.identity {
            None if shape.personas.is_some() => println!("init: your schema declares `use personas` and no `use identity`, so the screen picks a persona instead of signing in (development only; `snapback4 guide personas`)"),
            None => println!("init: your schema declares no `use identity`: add `use identity` for the starter's guest sign-in (`snapback4 guide personas`)"),
            Some((_, false)) => println!("init: your schema declares `use identity password`, which has no guests: the starter uses `auth.signup`/`auth.login` (`snapback4 guide personas`)"),
            Some(_) => {},
        }
    }
    if web || expo {
        println!("init: optional proof helpers: snapback4 check --proof-draft (one scenario) or --proof-scaffold (exhaustive). verify loop: `npm run verify` (Quarry, TypeScript, acceptance, frontend and probe shutdown; do not run those separately first). `probe:serve` exits after 10s ready without requests; use --hold for deliberate service. For production: deploy production, build, then `npm run prod:check`; `prod:serve` deliberately stays up.");
        if !options.flags.contains_key("no-install") && std::env::var("SNAPBACK4_INIT_INSTALL").as_deref() != Ok("0") {
            match install_frontend(dir) {
                Ok(0) => println!("init: frontend dependencies ready; next: npm run verify (no install join needed)"),
                Ok(code) => return code,
                Err(error) => { eprintln!("init: frontend install could not start: {error}; run node scripts/install.mjs"); return 1; }
            }
        } else { println!("init: frontend install deferred; run node scripts/install.mjs"); }
    }
    0
}

/// The todo starter's fixture file `name` (`todos.jsonl` or `test.cases.jsonl`)
/// exactly as init writes it, so `test` can tell an unmodified sample from a
/// project's own file.
pub(crate) fn starter_fixture(name: &str) -> Option<String> {
    starter::FIXTURES.iter().find(|(path, _)| path.strip_prefix("fixtures/") == Some(name)).map(|(_, text)| without_design_references(text))
}

/// Files under `snapback/generated/`, which `check` and `dev` rewrite.
fn regenerable(name: &str) -> bool { name.starts_with("snapback/generated/") }

/// The project's own schema: every `snapback/*.q` already in the directory.
/// `reads`: the `api` paths of the queries a starter Home may read with
/// `useQuery(api.x, {})` (no required arguments), in declaration order;
/// empty when the schema does not compile.
struct OwnSchema { files: Vec<String>, sources: Vec<(String, String)>, identity: Option<(bool, bool)>, personas: Vec<String>, tables: Vec<String>, operations: Vec<String>, reads: Vec<String>, offline: starter::Offline }

fn own_schema(dir: &Path) -> Result<Option<OwnSchema>, String> {
    let folder = dir.join("snapback");
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", folder.display())),
    };
    let mut own = OwnSchema { files: Vec::new(), sources: Vec::new(), identity: None, personas: Vec::new(), tables: Vec::new(), operations: Vec::new(), reads: Vec::new(), offline: starter::Offline::Unknown };
    let mut sources = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".q") { continue; }
        // An unreadable or unparsable file still counts as the project's; its
        // declarations are whatever parsed.
        let source = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let (document, _) = snapback4_lang::parse_document(&name, &source);
        own.identity = own.identity.or(document.identity);
        own.personas.extend(document.personas);
        own.tables.extend(document.tables.into_iter().map(|table| table.name));
        own.operations.extend(document.programs.into_iter().map(|program| program.name));
        own.files.push(name.clone());
        sources.push((name, source));
    }
    own.files.sort();
    sources.sort();
    let bound = snapback4_lang::compile(&sources);
    own.sources = sources;
    if bound.diagnostics.is_empty() {
        own.reads = snapback4_lang::emit::argument_free_reads(&bound);
        let schema = &bound.schema;
        let tables = || schema.visible_tables().filter(|(name, _)| schema.maintain_for(name).is_none());
        own.offline = starter::Offline::Tables {
            synced: tables().filter(|(_, table)| table.sync.is_some()).map(|(name, _)| name.to_string()).collect(),
            total: tables().count(),
        };
    }
    Ok((!own.files.is_empty()).then_some(own))
}

/// The page and app name: the directory's, as words ("bake-sale" → "Bake Sale").
/// A starter file with init's ports: the backend's (`--port`) and the Vite
/// page's (`--web-port`). A README's `npx snapback4 dev` names the port too.
// @ref LLP 3000.011.003.000#7.4 — wave 6 (042): the README said plain `snapback4 dev` beside a client on another port.
pub(super) fn localize(name: &str, text: &str, port: Option<u16>, web_port: Option<u16>) -> String {
    let mut text = text.to_owned();
    if let Some(port) = port {
        text = text.replace("127.0.0.1:4400", &format!("127.0.0.1:{port}")).replace("localhost:4400", &format!("localhost:{port}"));
        if name.starts_with("README") { text = text.replace("npx snapback4 dev  ", &format!("npx snapback4 dev --port {port}  ")); }
    }
    if let Some(web_port) = web_port {
        text = text.replace("port: 5173", &format!("port: {web_port}")).replace("port: 4173", &format!("port: {web_port}")).replace("localhost:5173", &format!("localhost:{web_port}"));
    }
    text
}

pub(super) fn title(dir: &Path) -> String {
    let path = std::fs::canonicalize(dir).unwrap_or_else(|_| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let words: Vec<String> = name.split(|c: char| c == '-' || c == '_' || c == '.' || c.is_whitespace()).filter(|word| !word.is_empty())
        .map(|word| { let mut chars = word.chars(); chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default() }).collect();
    if words.is_empty() { "My app".into() } else { words.join(" ") }
}

/// Vite's config is `vite.config.mts`, so the reference tsconfig names that.
// @ref LLP 3000.037.000#3-password-online-starters — Expo examples retain strict optional and indexed access checks.
fn strict_expo_config(text: &str) -> String {
    let mut config: Value = serde_json::from_str(text).unwrap();
    config["compilerOptions"]["exactOptionalPropertyTypes"] = json!(true);
    config["compilerOptions"]["noUncheckedIndexedAccess"] = json!(true);
    pretty(&config)
}

fn esm_vite_config(tsconfig: &str) -> String { tsconfig.replace("\"vite.config.ts\"", "\"vite.config.mts\"").replace("\"types\": []", "\"types\": [\"node\"]") }

/// npm scripts compare as commands: the same program and subcommand, then the
/// same options in any order ("tsc --noEmit -p x" is "tsc -p x --noEmit").
/// Spellings that run the same thing are the same command: a leading `npx`
/// (npm scripts already find `node_modules/.bin`), and tsc's default project
/// (`tsc --noEmit` is `tsc -p tsconfig.json --noEmit`).
// @ref LLP 3000.011.003.000#7.4 — wave 4 (094): `tsc --noEmit` refused against the starter's `-p tsconfig.json`.
fn same_command(left: &str, right: &str) -> bool {
    fn shape(script: &str) -> Vec<(Vec<&str>, Vec<Vec<&str>>)> {
        script.split("&&").map(|step| {
            let mut head = Vec::new();
            let mut options: Vec<Vec<&str>> = Vec::new();
            for word in step.split_whitespace() {
                if word.starts_with('-') { options.push(vec![word]); }
                else if let Some(option) = options.last_mut() { option.push(word); }
                else { head.push(word); }
            }
            if head.first() == Some(&"npx") { head.remove(0); }
            if head == ["tsc"] {
                options.retain(|option| !matches!(option.as_slice(), ["-p" | "--project", "tsconfig.json" | "./tsconfig.json" | "." | "./"]));
            }
            options.sort();
            (head, options)
        }).collect()
    }
    shape(left) == shape(right)
}

fn preflight_parents(path: &Path) -> Result<(), String> {
    let ancestors = path.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()).collect::<Vec<_>>();
    for parent in ancestors.into_iter().rev() {
        match std::fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => {},
            Ok(_) => return Err(format!("{} is not a directory; rename it or choose another init directory", parent.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && parent.symlink_metadata().is_err() => {},
            Err(error) => return Err(format!("{}: {error}", parent.display())),
        }
    }
    Ok(())
}

// A new package boundary in an existing directory inherits the nearest
// package's type, including its absence, rather than reinterpreting scripts.
fn inherited_package_type(dir: &Path) -> Result<Option<Option<Value>>, String> {
    let absolute = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    for ancestor in absolute.ancestors().skip(1) {
        let path = ancestor.join("package.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let package: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(Some(package.get("type").cloned()));
    }
    Ok(None)
}

// Existing JavaScript keeps its module interpretation: only a directory
// without scripts can take the starter's `"type"`.
fn has_scripts(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if path.is_dir() { depth < 4 && name != "node_modules" && !name.starts_with('.') && has_scripts(&path, depth + 1) }
        else { name.ends_with(".js") }
    })
}

/// A starter is the user's code: keep each comment's explanation and drop the
/// annotation pointing into this repository's design records.
// @ref LLP 3000.007#20.1 — wave 3: agents guessed `vite.config.ts` and `metro.config.cjs`; init names what it wrote.
/// The files init wrote, compactly: top-level names, then each directory's
/// files in braces (a directory of more than twelve shows its count).
fn written_files(names: &[&str]) -> String {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for name in names {
        let (dir, rest) = name.split_once('/').unwrap_or(("", name));
        match groups.iter_mut().find(|(group, _)| *group == dir) {
            Some((_, members)) => members.push(rest),
            None => groups.push((dir, vec![rest])),
        }
    }
    groups.sort_by_key(|(dir, _)| !dir.is_empty());
    groups.iter().map(|(dir, members)| match (*dir, members.len()) {
        ("", _) => members.join(", "),
        (dir, 1) => format!("{dir}/{}", members[0]),
        (dir, n) if n > 12 => format!("{dir}/ ({n} files)"),
        (dir, _) => format!("{dir}/{{{}}}", members.join(", ")),
    }).collect::<Vec<_>>().join(", ")
}

pub(crate) fn without_design_references(text: &str) -> String {
    const POINTER: &str = concat!("@", "ref LLP ");
    text.split_inclusive('\n').map(|line| {
        let Some(start) = line.find(POINTER) else { return line.to_owned() };
        let rest = &line[start..];
        match rest.find(" — ") {
            Some(gloss) => format!("{}{}", &line[..start], &rest[gloss + " — ".len()..]),
            None => line.to_owned(),
        }
    }).collect()
}

// @ref LLP 3000.007#20.2 — merge an installed package without losing it on a partial write.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::{fs::OpenOptions, io::Write, sync::atomic::{AtomicU64, Ordering}};
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut file) = loop {
        let temporary = path.with_file_name(format!(".{}.{}.{}.tmp", path.file_name().unwrap().to_string_lossy(), std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
        match OpenOptions::new().write(true).create_new(true).open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        if let Ok(metadata) = std::fs::metadata(path) { file.set_permissions(metadata.permissions())?; }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() { let _ = std::fs::remove_file(&temporary); }
    result
}

fn merge_package(path: &Path, starter: &str, pinned: &mut Vec<String>, kept_scripts: &mut Vec<String>) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut existing: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let object = existing.as_object_mut().ok_or("package.json must be an object")?;
    let required: Value = serde_json::from_str(starter).unwrap();
    let mut conflicts = Vec::new();
    if let Some(needed) = required.pointer("/overrides/deepmerge") {
        // npm refuses overriding a direct dependency with a different spec.
        for group in ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"] {
            if object.get(group).and_then(|v| v.get("deepmerge")).is_some_and(|spec| spec != needed) {
                conflicts.push(format!("package.json conflict at {group}.deepmerge: direct dependency differs from the patched local dependency"));
            }
        }
        if let Some(overrides) = object.get_mut("overrides") {
            if !overrides.is_object() { conflicts.push("package.json overrides must be an object".into()); }
            else if expo_toolchain::conflicting_override(overrides) { conflicts.push("package.json conflict at overrides.deepmerge: a nested, scoped or direct rule differs from the patched local dependency".into()); }
            else { overrides.as_object_mut().unwrap().entry("deepmerge").or_insert_with(|| needed.clone()); }
        }
    }
    for (key, value) in required.as_object().unwrap() {
        if matches!(key.as_str(), "dependencies" | "devDependencies" | "scripts") {
            let Some(group) = object.entry(key.clone()).or_insert_with(|| json!({})).as_object_mut() else {
                conflicts.push(format!("package.json {key} must be an object"));
                continue;
            };
            for (name, needed) in value.as_object().unwrap() {
                let equivalent = |old: &Value| key == "scripts" && old.as_str().zip(needed.as_str()).is_some_and(|(old, needed)| same_command(old, needed));
                // `npm i snapback4` saves "^0.4.17"; the starter pins the exact
                // version its binary and client were built together at.
                let admits = |old: &Value| key != "scripts" && old.as_str().zip(needed.as_str()).is_some_and(|(old, needed)| old.strip_prefix(['^', '~']) == Some(needed));
                match group.get(name) {
                    Some(old) if old != needed && equivalent(old) => kept_scripts.push(format!("{key}.{name} {old} (the same command as the starter's {needed})")),
                    Some(old) if admits(old) => {
                        pinned.push(format!("{key}.{name} {old} → \"{}\"", needed.as_str().unwrap()));
                        group.insert(name.clone(), needed.clone());
                    }
                    Some(old) if old != needed && !equivalent(old) => conflicts.push(format!("package.json conflict at {key}.{name}: existing {old}, required {needed}")),
                    Some(_) => {},
                    None => { group.insert(name.clone(), needed.clone()); }
                }
            }
        } else if key == "main" && object.get(key).is_some_and(|old| old != value) {
            conflicts.push(format!("package.json conflict at {key}: existing {}, required {value}", object[key]));
        } else if key != "type" {
            // An absent type is itself the existing package's module policy.
            object.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    if conflicts.is_empty() { Ok(pretty(&existing)) } else { Err(conflicts.join("\n  ")) }
}

// @ref LLP 3000.007#7 — no sync lines and createClient pave the online tier
fn online_files() -> Vec<(&'static str, String)> {
    vec![
        ("snapback/schema.q", snapback4_lang::guide::TEMPLATE_ONLINE.to_owned()),
        ("src/client.ts", "import { createClient } from \"snapback4/client\";\nimport { api } from \"../snapback/generated/api\";\n\n// Development on this machine. In a deployment, pass a session instead of a persona.\nexport const client = createClient({ url: \"http://127.0.0.1:4400\", persona: \"alice\" });\nexport { api };\n".to_owned()),
        ("package.json", pretty(&json!({ "name": "snapback4-online-starter", "private": true, "type": "module", "dependencies": { "snapback4": env!("CARGO_PKG_VERSION") } }))),
        ("README.md", format!("# Online starter\n\n{TWO_WAYS}\n\nInstall with `npm install`, then run `npx snapback4 check` and\n`npx snapback4 dev`. `src/client.ts` exports the client and generated API\nfor your UI. For example: `await client.query(api.list, {{}})` and\n`await client.mutate(api.add, {{ title: \"First task\" }})`.\nThe demo persona is local development only; use a session in production.\nFor headless password seeds, add `use identity password` to the schema and\nrun `snapback4 guide auth`: Node calls `signup`/`login` from `snapback4/auth`,\nthen `createClient({{ url, session }})` to act as each user through `api.add`.\n")),
    ]
}

const TWO_WAYS: &str = "Two ways to run: the default `snapback4 init` declares `sync` so a\nlocal-first client can hold its partition and work offline. `init --online`\nomits `sync` and opens `createClient`: queries run on the server and stay\nlive through `/changes`, with no replica. Both use the same schema, rules\nand meter. Add a sync line and open a local-first client when you need\noffline data.";

fn pretty(value: &Value) -> String { format!("{}\n", serde_json::to_string_pretty(value).unwrap()) }

// @ref LLP 3000.007#8 — the Expo reference app owns the starter's toolchain and tier selection
fn expo_package() -> String {
    let mut package: Value = serde_json::from_str(include_str!("../../../../apps/chat-expo/package.json")).unwrap();
    package["name"] = json!("snapback4-expo-starter");
    package["dependencies"]["snapback4"] = json!(env!("CARGO_PKG_VERSION"));
    let native: Value = serde_json::from_str(include_str!("../../../../packages/snapback4-expo/package.json")).unwrap();
    package["dependencies"]["snapback4-expo"] = native["version"].clone();
    // The reference lock resolves Expo 57's preset at this version; pin it
    // explicitly so an app cannot accidentally select an Expo 54 preset.
    package["devDependencies"]["babel-preset-expo"] = json!("57.0.16");
    package["scripts"]["native:smoke"] = json!("snapback4 witness ios --build . --smoke");
    package["scripts"]["export:ios"] = json!("snapback4-export-ios");
    package["devDependencies"]["@expo/fingerprint"] = json!("0.20.14");
    package["devDependencies"]["playwright-core"] = json!("1.55.1");
    package["scripts"]["build:web"] = json!("expo export -p web --max-workers 2 && snapback4 web-shell dist");
    package["dependencies"]["react-dom"] = json!("19.2.3");
    package["dependencies"]["react-native-web"] = json!("~0.21.0");
    // @ref LLP 3000.011.003.000#7.3 — Expo 57's config plugins pin xcode@3.0.1, whose uuid@7 is deprecated and advised against; uuid 11 keeps the CommonJS `v4` it calls.
    package["overrides"] = json!({ "xcode": { "uuid": "11.1.1" }, "zod": "4.6.7", "decode-uri-component": "0.5.1", "node-forge": "1.4.1", "glob": "14.0.2", "minimatch": "11.0.1", "deepmerge": "file:./toolchain/deepmerge" });
    pretty(&package)
}

fn expo_files() -> Vec<(&'static str, String)> {
    let mut package: Value = serde_json::from_str(&expo_package()).unwrap();
    package["name"] = json!("snapback4-expo-chat");
    let app = include_str!("init/expo-app.tsx").to_owned();
    // @ref LLP 3000.030#13 — copy the reference lifecycle configuration exactly once.
    let config: Value = serde_json::from_str(include_str!("../../../../apps/chat-expo/app.json")).unwrap();
    let client = include_str!("init/expo-client.ts");
    let inbox = include_str!("../../../../apps/chat-expo/src/Inbox.tsx").replace("../../chat/snapback/generated/api", "../snapback/generated/api");
    let thread = include_str!("../../../../apps/chat-expo/src/Thread.tsx").replace("../../chat/snapback/generated/api", "../snapback/generated/api").replace("<FlatList inverted", "<FlatList testID=\"thread-results\" inverted");
    // @ref LLP 3000.009.000#3 — the Expo starter teaches the core; the reference app's invitation worker is optional server work.
    let schema = core_expo_schema(include_str!("../../../../apps/chat/snapback/schema.q"));
    vec![
        ("package.json", pretty(&package)),
        ("app.json", pretty(&config)),
        ("babel.config.js", include_str!("../../../../apps/chat-expo/babel.config.js").to_owned()),
        ("metro.config.js", include_str!("init/metro.config.js").to_owned()),
        ("index.js", include_str!("../../../../apps/chat-expo/index.js").to_owned()),
        ("tsconfig.json", include_str!("../../../../apps/chat-expo/tsconfig.json").to_owned()),
        ("expo-env.d.ts", starter::EXPO_ENV.to_owned()),
        ("App.tsx", app), ("src/client.ts", client.to_owned()), ("src/Inbox.tsx", inbox), ("src/Thread.tsx", thread),
        ("src/intents.ts", include_str!("../../../../apps/chat-expo/src/intents.ts").to_owned()),
        ("src/intent-store.ts", include_str!("../../../../apps/chat-expo/src/intent-store.ts").to_owned()),
        ("src/intent-store.web.ts", include_str!("../../../../apps/chat-expo/src/intent-store.web.ts").to_owned()),
        ("src/intent-store.native.ts", include_str!("../../../../apps/chat-expo/src/intent-store.native.ts").to_owned()),
        ("snapback/schema.q", schema),
        ("README.md", format!("# Expo chat starter\n\n{TWO_WAYS}\n\nThis starter opens the native Rust device in development and production\nbuilds that carry `snapback4-expo`; Expo Go selects the online client through `createApp`, with\nno native module and no wasm. `src/client.ts` exports `tier`.\nWeb selects `webDevice()`; `npm run build:web` exports and installs its offline shell.\nKeep the generated Metro config using snapback4-expo/metro: the package emits the wasm asset URL.\n\nThe reference toolchain is Expo 57.0.30, React Native 0.86.3, React 19.2.3,\nexpo-sqlite 57.0.3 and babel-preset-expo 57.0.16. Keep the Expo and Babel\npreset major versions together; mixing them can fail Hermes compilation.\n`package.json`'s `overrides` moves the config plugins' `xcode` off the\ndeprecated `uuid@7`. The Expo CLI code-signing dependency `node-forge` is pinned to patched 1.4.1.\nGlob 14.0.2 and minimatch 11.0.1 patch the Expo CLI/configuration/fingerprint traversal advisories.\nQualification audits all development dependencies and refuses fixable or unrecorded findings.\nNew Expo starters include the patched configuration merger in toolchain/deepmerge;\ncommit it with the app. Existing apps can add it with init --expo --skip-existing,\nwhich refuses conflicting overrides or modified patch files.\n\nRun `npm install`, `npx snapback4 check`, then `npm run backend` in one\nterminal. In another, run `npm start`\nfor Expo Go, or `npm run ios:dev` for\nthe native development build. The local server URL defaults to\nhttp://127.0.0.1:4400 (the iOS simulator on this machine). Set\nEXPO_PUBLIC_SNAPBACK_URL to your TLS deployment for a physical phone;\nchoose Continue as a guest to sign in. The app restores that session on reopen.\nThe inbox starts empty: seed a conversation and its memberships through\n`POST /seed` during development. Change app.json's bundle IDs before shipping.\nFor password accounts in Node seed scripts and replay adapters, see `snapback4 guide auth`.\nCall `signup`/`login` from `snapback4/auth`, then open one\n`createClient({{ url, session }})` per user; no browser or borrowed UI token is needed.\nThe schema already enables passwords.\n\nAt every milestone, `npm run export:ios` publishes Hermes to `dist/` and returns.\nNative proof runs in the background at background QoS, so you can keep building\nwithout waiting for Xcode or the simulator. A newer export supersedes pending proof.\nThe next export and `npx snapback4 doctor` print its result; for your final report\nrun `npx snapback4 witness status --wait`. Receipts and logs stay in\n`artifacts/native-smoke/<timestamp>`. Failures are reported there and in status,\nwithout failing a successful export. Unavailable native hosts report a skip.\nBackground preparation allows 900 seconds without output activity and at most 60 minutes total. Activity alone does not establish build progress; repeated output can keep a stalled build occupied until that cap.\n`npm run native:smoke` explicitly waits for a full Release build and smoke.\nThe starter uses normal guest sign-in when smoke needs an account.\nSmoke proves the local store opens, acquisition, cold offline reopen and reconnect.\nAn empty starter proves lifecycle only; seed history for nonempty evidence.\nPending write replay, media and application assertions need the deeper scenario\nin `npx snapback4 guide witness`.\n")),
    ]
}

// Derive from parsed declarations and logical lines, so work clauses, comments,
// whitespace and multiline argument lists cannot leave half an invitation behind.
fn core_expo_schema(source: &str) -> String {
    use snapback4_lang::lexer::{Kind, lex};
    let (document, errors) = snapback4_lang::parse_document("schema.q", source);
    assert!(errors.is_empty(), "the embedded Expo schema must parse: {errors:?}");
    let starts: std::collections::BTreeSet<_> = document.actions.iter().filter(|action| action.name == "invite").map(|action| action.site.line)
        .chain(document.schedules.iter().filter(|schedule| schedule.target == "invite").map(|schedule| schedule.site.line)).collect();
    let (tokens, _) = lex("schema.q", source);
    let mut removed = std::collections::BTreeSet::new();
    for (index, token) in tokens.iter().enumerate() {
        if starts.contains(&token.site.line) || (token.value == "use" && tokens.get(index + 1).is_some_and(|next| next.value == "server")) {
            let end = tokens[index..].iter().find(|next| matches!(next.kind, Kind::Newline | Kind::Eof)).unwrap().site.line;
            removed.extend(token.site.line..=end);
        }
    }
    source.lines().enumerate().filter(|(index, _)| !removed.contains(&(*index as u32 + 1)))
        .map(|(_, line)| format!("{line}\n")).collect()
}

#[test]
fn expo_core_derivation_removes_complete_server_declarations() {
    let core = "use identity guests\nquery answer():\n  return 42\n";
    let source = format!("use   server -- opt in\n{core}action invite(\n  email: text <=320\n) returns {{}} secrets [MAIL_KEY] retry 3 deadline 1h\nschedule invitations every 1d as service:mail: invite -- send\nuse server\n");
    assert_eq!(core_expo_schema(&source), core);
    assert_eq!(core_expo_schema(&source.replace('\n', "\r\n")), core);
}

/// Discover the pinned starter even when the builder began with a schema.
// @ref LLP 3000.036.004#19-wave-28-output-and-witness-decisions-dx11 — setup advice fits on the verdict line.
pub(super) fn client_setup_hint(root: &Path) -> Option<&'static str> {
    let package: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("package.json")).ok()?).ok()?;
    let react = package["dependencies"]["react"].is_string() || package["devDependencies"]["react"].is_string();
    let expo = package["dependencies"]["expo"].is_string();
    let wired = package.pointer("/snapback4/starter").is_some()
        || root.join("scripts/launch.mjs").is_file() && root.join("src/client.ts").is_file();
    let reference:serde_json::Value=serde_json::from_str(include_str!("../../../../apps/chat/package.json")).ok()?;
    (react && !expo && !wired && (!package["scripts"]["probe:serve"].is_string() || package["devDependencies"]["vite"] != reference["devDependencies"]["vite"]))
        .then_some("React setup: `snapback4 guide start` has the pinned starter and verification recipe (`init /tmp/my-starter --web`)")
}

// @ref LLP 3000.037.000#3-password-online-starters — preserve the generated runtime API across git copies.
fn starter_gitignore(text: &str) -> String {
    text.split_inclusive('\n').filter(|line| line.trim_end_matches(['\r', '\n']) != "snapback/generated/").collect()
}


// @ref LLP 3000.037.000#13-wave-34-refusal-and-install-calls-calls1 — init owns one blocking, quiet install; tool cleanup cannot reclaim an unjoined child.
fn install_frontend(dir: &Path) -> std::io::Result<i32> {
    println!("init: installing frontend dependencies; guide start and the file map above are readable meanwhile. Allow this command to finish; no status polling. npm output: .snapback4/install.log");
    let status = std::process::Command::new("node").arg("scripts/install.mjs").current_dir(dir).status()?;
    Ok(status.code().unwrap_or(1))
}

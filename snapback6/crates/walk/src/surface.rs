//! Every public function of the core crate that an app can reach is called by
//! the walk and has a rule in the reference. A new public function fails this
//! test until both exist.

/// Sources of the modules an app can name: the client, its handle and the codec.
const CORE: &[(&str, &str)] = &[
    ("client.rs", include_str!("../../core/src/client.rs")),
    (
        "client/admission.rs",
        include_str!("../../core/src/client/admission.rs"),
    ),
    (
        "client/install.rs",
        include_str!("../../core/src/client/install.rs"),
    ),
    (
        "client/recovery.rs",
        include_str!("../../core/src/client/recovery.rs"),
    ),
    ("wire.rs", include_str!("../../core/src/wire.rs")),
    (
        "wire/packets.rs",
        include_str!("../../core/src/wire/packets.rs"),
    ),
];

const WALK: &[&str] = &[
    include_str!("world.rs"),
    include_str!("world/actions.rs"),
    include_str!("world/cuts.rs"),
    include_str!("world/observations.rs"),
    include_str!("world/secondary.rs"),
    include_str!("world/stimulus.rs"),
    include_str!("world/transport.rs"),
];

const REFERENCE: &[&str] = &[
    include_str!("../../reference/src/client.rs"),
    include_str!("../../reference/src/install.rs"),
    include_str!("../../reference/src/lib.rs"),
    include_str!("../../reference/src/observations.rs"),
    include_str!("../../reference/src/server.rs"),
    include_str!("../../reference/src/wire.rs"),
];

/// File, function, the walk's call, and the reference's rule. The codec is
/// reached through the client's calls and the server's door, which the walk
/// drives with packets the reference built.
const SURFACE: &[(&str, &str, &str, &str)] = &[
    ("client.rs", "open", "Client::open(", "pub fn reopen("),
    ("client.rs", "request", ".request()", "pub fn sent_request("),
    ("client.rs", "window", ".window()", "pub fn observe_window("),
    ("client.rs", "write_id", ".write_id()", "pub struct Handle"),
    ("client.rs", "number", ".number()", "pub struct Handle"),
    (
        "client.rs",
        "installation",
        ".installation()",
        "pub struct Handle",
    ),
    ("client.rs", "note_id", ".note_id()", "\"note-{:032x}\""),
    (
        "client/admission.rs",
        "draft",
        ".draft(",
        "pub fn observe_draft(",
    ),
    (
        "client/admission.rs",
        "type_draft",
        ".type_draft(",
        "Action::Type",
    ),
    ("client/admission.rs", "save", ".save(", "Action::Save"),
    (
        "client/admission.rs",
        "submit",
        ".submit(",
        "pub fn action(",
    ),
    (
        "client/admission.rs",
        "submit_with_write_id",
        ".submit_with_write_id(",
        "pub fn action(",
    ),
    (
        "client/install.rs",
        "install",
        ".install(",
        "pub fn delivered_response(",
    ),
    (
        "client/recovery.rs",
        "certify",
        ".certify()",
        "pub fn certify(",
    ),
    (
        "client/recovery.rs",
        "writes",
        ".writes()",
        "pub fn observe_log(",
    ),
    (
        "client/recovery.rs",
        "dismiss",
        ".dismiss(",
        "pub fn dismiss(",
    ),
    (
        "client/recovery.rs",
        "poll",
        ".poll(",
        "pub fn observe_handle(",
    ),
    ("wire.rs", "id", ".submit(", "pub fn id("),
    ("wire.rs", "apply", ".respond(", "fn apply(&self, rows"),
    ("wire.rs", "validate_title", ".respond(", "title.len() > 64"),
    ("wire.rs", "validate_id", ".other(", "id.len() > 128"),
    (
        "wire.rs",
        "from_byte",
        ".install(",
        "invalid refusal reason",
    ),
    ("wire.rs", "new", ".submit(", "pub fn new(number"),
    (
        "wire.rs",
        "edit",
        ".respond(",
        "pub fn edit(&self) -> Option<Edit>",
    ),
    (
        "wire.rs",
        "follows",
        ".respond(",
        "pub fn matches(&self, previous",
    ),
    ("wire.rs", "chain_start", ".request()", "pub fn origin("),
    (
        "wire.rs",
        "chain_next",
        ".submit(",
        "hash(&[&previous, &digest])",
    ),
    (
        "wire.rs",
        "submission_digest",
        ".submit(",
        "b\"road1/submission\"",
    ),
    (
        "wire/packets.rs",
        "encode",
        ".request()",
        "pub fn encode(&self, peer",
    ),
    (
        "wire/packets.rs",
        "decode",
        ".respond(",
        "pub fn decode(raw",
    ),
];

fn public_functions(source: &str) -> Vec<&str> {
    source
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("pub fn "))
        .map(|rest| rest.split(['(', '<']).next().unwrap())
        .collect()
}

#[test]
fn every_public_function_is_walked_and_judged() {
    let mut listed = 0;
    for (file, source) in CORE {
        for name in public_functions(source) {
            let Some((_, _, call, rule)) = SURFACE
                .iter()
                .find(|(at, function, _, _)| at == file && *function == name)
            else {
                panic!("{file}: public `{name}` has no walk call and reference rule");
            };
            assert!(
                WALK.iter().any(|walk| walk.contains(call)),
                "{file}: `{name}` is not called by the walk ({call})"
            );
            assert!(
                REFERENCE.iter().any(|reference| reference.contains(rule)),
                "{file}: `{name}` has no reference rule ({rule})"
            );
            listed += 1;
        }
    }
    for (file, name, _, _) in SURFACE {
        let source = CORE.iter().find(|(at, _)| at == file).unwrap().1;
        assert!(
            public_functions(source).contains(name),
            "{file}: `{name}` is listed but no longer public"
        );
    }
    println!("{listed} public functions, each called by the walk and judged");
}

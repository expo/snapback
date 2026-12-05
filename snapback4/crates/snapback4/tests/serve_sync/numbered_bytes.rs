use super::*;
use std::path::{Path, PathBuf};

const SOURCE: &str = include_str!("../../../snapback4-core/src/engine/numbered/notes.q");

#[derive(Debug, PartialEq, Eq)]
struct LegacyResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

fn selected(response: &str) -> LegacyResponse {
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let mut headers: Vec<_> = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let name = name.to_ascii_lowercase();
            matches!(
                name.as_str(),
                "content-type" | "content-length" | "x-snapback-generation" | "x-snapback-store-id"
            )
            .then(|| (name, value.trim().to_owned()))
        })
        .collect();
    headers.sort_unstable();
    LegacyResponse {
        status: status(response),
        headers,
        body: body.into(),
    }
}

fn legacy_routes(store: &Path) -> Vec<LegacyResponse> {
    let host = Host::with_store(true, snapback4_core::Store::open(store).unwrap(), SOURCE);
    assert!(host.address.ip().is_loopback());
    lock(&host.shared.clock).freeze(1000);
    let request = |method, path, input| host.request(method, path, PERSONA, input);
    let schema = request("GET", "/schema", "");
    let snapshot = request("POST", "/sync", r#"{"from":0,"limit":100,"stream":false}"#);
    let stream = request("POST", "/sync", r#"{"from":0,"limit":100,"stream":true}"#);
    assert!(
        body(&snapshot)["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["data"]["title"] == "seeded")
    );
    assert!(
        body(&stream)["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["data"]["title"] == "seeded")
    );
    let edit = r#"{"id":"legacy-write","args":{"key":"n","title":"updated","bytes":7}}"#;
    let original = request("POST", "/m/replaceTitle", edit);
    let replay = request("POST", "/m/replaceTitle", edit);
    assert_eq!(body(&original)["state"], "sent");
    assert_eq!(body(&replay)["state"], "sent");
    [schema, snapshot, stream, original, replay]
        .iter()
        .map(|response| {
            assert_eq!(status(response), 200, "{response}");
            selected(response)
        })
        .collect()
}

#[test]
#[ignore = "needs the stopped stores from prepare_numbered_legacy_http_fixtures"]
fn numbered_opt_in_preserves_legacy_route_bytes() {
    let dir = PathBuf::from(std::env::var_os("SB6REAL1_LEGACY_FIXTURE").unwrap());
    let legacy = legacy_routes(&dir.join("legacy/store.sqlite"));
    let numbered = legacy_routes(&dir.join("numbered/store.sqlite"));
    assert_eq!(legacy, numbered);
}

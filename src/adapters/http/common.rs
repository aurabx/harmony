//! Common utilities shared between HTTP/1 and HTTP/3 adapters.
//!
//! This module provides a protocol-agnostic helper for building `ProtocolCtx`
//! from HTTP request components (method, URI, headers, body).

use crate::models::protocol::{Protocol, ProtocolCtx};
use http::{HeaderMap, Method, Uri};
use std::collections::HashMap;
use std::net::SocketAddr;

/// Percent-decoding passes before a path counts as hostile. One more than the
/// deepest encoding undone, because the last pass must show no change.
const MAX_DECODE_PASSES: usize = 4;

/// Unicode characters that some upstreams fold to a dot, a dot pair or a slash.
const DOT_AND_SLASH_LOOKALIKES: [(char, &str); 7] = [
    ('\u{ff0e}', "."),
    ('\u{2024}', "."),
    ('\u{fe52}', "."),
    ('\u{2025}', ".."),
    ('\u{ff0f}', "/"),
    ('\u{2215}', "/"),
    ('\u{ff3c}', "\\"),
];

/// Decode `path` until it stops changing. Returns `None` for a path that must be
/// treated as hostile: one still changing after [`MAX_DECODE_PASSES`], one that
/// holds a `%u` escape, or one that decodes to invalid UTF-8.
///
/// Tab, CR and LF go first, because the URL parser removes them and they could
/// otherwise split an escape. The UTF-8 rule covers every overlong encoding of a
/// dot or slash, so they need no list of their own.
fn fully_decoded_path(path: &str) -> Option<String> {
    let mut current = path.to_string();
    for _ in 0..MAX_DECODE_PASSES {
        let cleaned = current
            .chars()
            .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
            .collect::<String>()
            .to_ascii_lowercase();
        if cleaned.contains("%u") {
            return None;
        }
        let decoded =
            String::from_utf8(urlencoding::decode_binary(cleaned.as_bytes()).into_owned()).ok()?;
        if decoded == current {
            return Some(
                DOT_AND_SLASH_LOOKALIKES
                    .iter()
                    .fold(decoded, |text, (from, to)| text.replace(*from, to)),
            );
        }
        current = decoded;
    }
    None
}

/// Return true when a request path holds a `.` or `..` segment, in the forms
/// that Harmony's HTTP client or an upstream may resolve. A query or fragment
/// is ignored, because neither resolves them.
///
/// The HTTP client resolves these segments when it parses the upstream URL, but
/// routing and `path_filter` see them unresolved. A client could use one to
/// leave the backend's base path, with Harmony's credential, or to pass an allow
/// rule. An upstream can resolve more than the HTTP client does, so the path is
/// fully percent-decoded here, and a path that needs too many passes is treated
/// as hostile. After decoding, `/` and `\\` split segments. `;` starts a path
/// parameter, which Tomcat and others strip, as in `..;/`. `?` and `#` also end
/// a name, and control characters and spaces are trimmed from it.
///
/// A run of three or more dots such as `...` is allowed, because it is not a
/// dot segment to a URL parser.
pub fn has_dot_segment(path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let Some(decoded) = fully_decoded_path(path) else {
        return true;
    };
    decoded.split(['/', '\\']).any(|segment| {
        let name = segment.split([';', '?', '#']).next().unwrap_or_default();
        let name = name.trim_matches(|c: char| c <= ' ');
        name == "." || name == ".."
    })
}

/// Build a `ProtocolCtx` from HTTP request components.
///
/// This is a shared helper that can be used by both HTTP/1 (Axum) and HTTP/3 (h3)
/// adapters to construct a consistent `ProtocolCtx` from request data.
///
/// # Arguments
/// * `method` - HTTP method
/// * `uri` - Request URI
/// * `headers` - Request headers
/// * `body` - Request body bytes
/// * `path_prefix` - Optional path prefix to strip (from endpoint options)
/// * `protocol_label` - Protocol label for metadata (e.g., "http" or "http3")
/// * `remote_addr` - Peer socket address, if the adapter exposes it. The IP is
///   recorded under `meta["remote_addr"]` and the port under `meta["remote_port"]`.
pub fn build_protocol_ctx(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Vec<u8>,
    path_prefix: &str,
    protocol_label: &str,
    remote_addr: Option<SocketAddr>,
) -> ProtocolCtx {
    let path_only = uri.path().to_string();

    // Clean trailing semicolons from query strings (some clients/middleware add them)
    let full_path_with_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().trim_end_matches(';').to_string())
        .unwrap_or_else(|| path_only.clone());

    // Strip prefix from path and remove leading slash
    let mut subpath = path_only
        .strip_prefix(path_prefix)
        .unwrap_or(&path_only)
        .to_string();
    if subpath.starts_with('/') {
        subpath = subpath.trim_start_matches('/').to_string();
    }

    // Also create subpath with query string (stripped prefix but includes query)
    let subpath_with_query = full_path_with_query
        .strip_prefix(path_prefix)
        .unwrap_or(&full_path_with_query)
        .trim_end_matches(';')
        .to_string();

    // Headers JSON object
    let headers_obj: serde_json::Value = {
        let map: serde_json::Map<String, serde_json::Value> = headers
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    serde_json::Value::String(v.to_str().unwrap_or_default().to_string()),
                )
            })
            .collect();
        serde_json::Value::Object(map)
    };

    // Cookies JSON object
    let cookies_obj: serde_json::Value = {
        let mut map = serde_json::Map::new();
        for val in headers.get_all(http::header::COOKIE).iter() {
            if let Ok(s) = val.to_str() {
                for part in s.split(';') {
                    let kv = part.trim();
                    if kv.is_empty() {
                        continue;
                    }
                    let mut split = kv.splitn(2, '=');
                    let name = split.next().unwrap_or("").trim();
                    let value = split.next().unwrap_or("").trim();
                    if !name.is_empty() {
                        map.insert(
                            name.to_string(),
                            serde_json::Value::String(value.to_string()),
                        );
                    }
                }
            }
        }
        serde_json::Value::Object(map)
    };

    // Query params JSON object
    // Note: Semicolons in query strings can be alternative separators (RFC 3986)
    // or trailing artifacts from some clients. We strip trailing semicolons from values.
    let query_obj: serde_json::Value = {
        let mut root = serde_json::Map::new();
        if let Some(q) = uri.query() {
            for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
                let clean_value = v.trim_end_matches(';').to_string();
                root.entry(k.to_string())
                    .or_insert_with(|| serde_json::Value::Array(vec![]))
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::Value::String(clean_value));
            }
        }
        serde_json::Value::Object(root)
    };

    // Cache status
    let cache_status = headers
        .get("Cache-Status")
        .or_else(|| headers.get("X-Cache"))
        .or_else(|| headers.get("CF-Cache-Status"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_default();

    // Metadata
    let mut meta_map = HashMap::new();
    meta_map.insert("protocol".to_string(), protocol_label.to_string());
    meta_map.insert("path".to_string(), subpath);
    meta_map.insert("path_with_query".to_string(), subpath_with_query);
    meta_map.insert("full_path".to_string(), full_path_with_query);

    // Peer address, when the adapter exposed it. IP-only under "remote_addr" so
    // the policies middleware can parse it directly; the port is kept separate.
    if let Some(peer) = remote_addr {
        meta_map.insert("remote_addr".to_string(), peer.ip().to_string());
        meta_map.insert("remote_port".to_string(), peer.port().to_string());
    }

    // attrs object
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        "method".to_string(),
        serde_json::Value::String(method.to_string()),
    );
    attrs.insert(
        "uri".to_string(),
        serde_json::Value::String(uri.to_string()),
    );
    attrs.insert("headers".to_string(), headers_obj);
    attrs.insert("cookies".to_string(), cookies_obj);
    attrs.insert("query_params".to_string(), query_obj);
    attrs.insert(
        "cache_status".to_string(),
        serde_json::Value::String(cache_status),
    );

    ProtocolCtx {
        protocol: Protocol::Http,
        payload: body,
        meta: meta_map,
        attrs: serde_json::Value::Object(attrs),
        command: None,
    }
}

/// Extract path_prefix from endpoint options.
pub fn get_path_prefix(options: &HashMap<String, serde_json::Value>) -> &str {
    options
        .get("path_prefix")
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_dot_segment_finds_plain_and_encoded_forms() {
        for path in [
            "/a/../b",
            "/a/./b",
            "/a/..",
            "/a/%2e%2e/b",
            "/a/%2E%2E/b",
            "/a/.%2e/b",
            "/a/%2e./b",
            "/a/%2e/b",
            "/a\\..\\b",
        ] {
            assert!(has_dot_segment(path), "{}", path);
        }
    }

    #[test]
    fn has_dot_segment_reads_the_path_as_the_url_parser_does() {
        for path in [
            "/.\t./admin",
            "/.\n./admin",
            "/.\r\n./admin",
            "/a/.. ",
            "/a/..\u{1}",
            "x/..?y",
            "x/..#y",
        ] {
            assert!(has_dot_segment(path), "{:?}", path);
            let url = url::Url::parse(&format!("https://h/base/{}", path)).unwrap();
            assert!(!url.path().contains(".."), "{:?}", path);
        }
    }

    #[test]
    fn has_dot_segment_finds_forms_an_upstream_would_resolve() {
        for path in [
            "/..%2fadmin",
            "/..%2Fadmin",
            "/..%5cadmin",
            "/x/%2e%2e%2fadmin",
            "/a%2f..%2fb",
            "/..;/admin",
            "/..;v=1/admin",
            "/.;/admin",
            "/..%3b/admin",
            "/%2e%2e;/admin",
            "/.%2\tf",
            "/..%3B/admin",
            "/..%5Cadmin",
            "/..%2F;/admin",
            "/x/%252e%252e/y",
            "/x/..%252fy",
            "/x/..%25252fy",
            "/x/..%00/y",
            "/x/..%20/y",
            "/x/..%09/y",
            "/x/..%3f/y",
            "/x/..%23/y",
            "/x/..%c0%af/y",
            "/x/%c0%ae%c0%ae/y",
            "/x/%u002e%u002e/y",
            "/x/%ef%bc%8e%ef%bc%8e/y",
            "/x/%2525252525252e%2e/y",
            "/x/%e0%80%ae%e0%80%ae/y",
            "/x/%f0%80%80%ae./y",
            "/x/%ff/y",
            "/x/%u0041/y",
            "/x/%e2%80%a5/y",
            "/x/%ef%bc%bcadmin/..",
            "/x/\u{ff0e}\u{ff0e}/y",
        ] {
            assert!(has_dot_segment(path), "{:?}", path);
        }
    }

    #[test]
    fn has_dot_segment_allows_ordinary_encoded_slashes_and_parameters() {
        for path in [
            "/a%2fb",
            "/a;v=1/b",
            "/users;id=..",
            "/;/a",
            "/1.2.840%2f3.4",
            "/a..;/b",
            "/a%2520b",
            "/...",
            "/studies/1.2.840.10008/frames/1,2,3",
            "/f/a%2f.hidden",
            "/a;jsessionid=..",
            "/caf%c3%a9/menu",
            "/caf\u{e9}/menu",
        ] {
            assert!(!has_dot_segment(path), "{:?}", path);
        }
    }

    #[test]
    fn has_dot_segment_ignores_the_query_and_fragment() {
        for path in ["/a?next=/../b", "/a#/../b"] {
            assert!(!has_dot_segment(path), "{}", path);
        }
    }

    #[test]
    fn has_dot_segment_ignores_ordinary_paths() {
        for path in ["/", "/a/b", "/a/..b/c", "/a/b../c", "/file.json"] {
            assert!(!has_dot_segment(path), "{}", path);
        }
    }
    use http::header::COOKIE;

    #[test]
    fn test_build_protocol_ctx_basic() {
        let method = Method::GET;
        let uri: Uri = "/api/test?foo=bar".parse().unwrap();
        let headers = HeaderMap::new();
        let body = vec![];

        let ctx = build_protocol_ctx(&method, &uri, &headers, body, "", "http", None);

        assert_eq!(ctx.protocol, Protocol::Http);
        assert_eq!(ctx.meta.get("protocol").unwrap(), "http");
        assert_eq!(ctx.meta.get("path").unwrap(), "api/test");
        assert_eq!(ctx.meta.get("full_path").unwrap(), "/api/test?foo=bar");
        assert_eq!(ctx.attrs["method"], "GET");
        assert!(ctx.meta.get("remote_addr").is_none());
    }

    #[test]
    fn test_build_protocol_ctx_with_path_prefix() {
        let method = Method::POST;
        let uri: Uri = "/api/v1/users".parse().unwrap();
        let headers = HeaderMap::new();
        let body = b"hello".to_vec();

        let ctx = build_protocol_ctx(
            &method,
            &uri,
            &headers,
            body.clone(),
            "/api/v1",
            "http3",
            None,
        );

        assert_eq!(ctx.meta.get("protocol").unwrap(), "http3");
        assert_eq!(ctx.meta.get("path").unwrap(), "users");
        assert_eq!(ctx.payload, body);
    }

    #[test]
    fn test_build_protocol_ctx_cookies() {
        let method = Method::GET;
        let uri: Uri = "/test".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, "session=abc123; user=john".parse().unwrap());
        let body = vec![];

        let ctx = build_protocol_ctx(&method, &uri, &headers, body, "", "http", None);

        let cookies = &ctx.attrs["cookies"];
        assert_eq!(cookies["session"], "abc123");
        assert_eq!(cookies["user"], "john");
    }

    #[test]
    fn test_build_protocol_ctx_query_params() {
        let method = Method::GET;
        let uri: Uri = "/search?q=test&page=1&page=2".parse().unwrap();
        let headers = HeaderMap::new();
        let body = vec![];

        let ctx = build_protocol_ctx(&method, &uri, &headers, body, "", "http", None);

        let query = &ctx.attrs["query_params"];
        assert!(query["q"].is_array());
        assert_eq!(query["q"][0], "test");
        // Multiple values for same key
        assert!(query["page"].is_array());
    }

    #[test]
    fn test_build_protocol_ctx_records_remote_addr() {
        let method = Method::GET;
        let uri: Uri = "/test".parse().unwrap();
        let headers = HeaderMap::new();
        let body = vec![];
        let peer: SocketAddr = "203.0.113.42:51234".parse().unwrap();

        let ctx = build_protocol_ctx(&method, &uri, &headers, body, "", "http", Some(peer));

        assert_eq!(ctx.meta.get("remote_addr").unwrap(), "203.0.113.42");
        assert_eq!(ctx.meta.get("remote_port").unwrap(), "51234");
    }

    #[test]
    fn test_build_protocol_ctx_records_remote_addr_ipv6() {
        let method = Method::GET;
        let uri: Uri = "/test".parse().unwrap();
        let headers = HeaderMap::new();
        let body = vec![];
        let peer: SocketAddr = "[2001:db8::1]:443".parse().unwrap();

        let ctx = build_protocol_ctx(&method, &uri, &headers, body, "", "http", Some(peer));

        assert_eq!(ctx.meta.get("remote_addr").unwrap(), "2001:db8::1");
        assert_eq!(ctx.meta.get("remote_port").unwrap(), "443");
    }

    #[test]
    fn test_get_path_prefix() {
        let mut options = HashMap::new();
        assert_eq!(get_path_prefix(&options), "");

        options.insert(
            "path_prefix".to_string(),
            serde_json::Value::String("/api".to_string()),
        );
        assert_eq!(get_path_prefix(&options), "/api");
    }
}

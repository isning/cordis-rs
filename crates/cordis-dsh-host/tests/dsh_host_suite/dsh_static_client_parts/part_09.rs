{
    let batch = graph["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|batch| batch["phase"] == "application")
        .expect("application batch");
    let batch_path = batch["url"]
        .as_str()
        .expect("application batch URL")
        .trim_start_matches('/');
    let first = request(port, "GET", batch_path);
    let (headers, body) = response_parts(&first);
    let headers = String::from_utf8_lossy(headers);
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: text/javascript")
    );
    let body = decode_chunked(body);
    assert!(!body.is_empty());
    assert!(
        body.windows(b"sourceMappingURL".len())
            .any(|part| part == b"sourceMappingURL")
    );
    let second = request(port, "GET", batch_path);
    assert_eq!(
        decode_chunked(response_parts(&second).1),
        body,
        "immutable bundle bytes"
    );
    let head = request(port, "HEAD", batch_path);
    let (head_headers, head_body) = response_parts(&head);
    assert!(String::from_utf8_lossy(head_headers).starts_with("HTTP/1.1 200"));
    assert!(head_body.is_empty());
    for batch in graph["batches"].as_array().unwrap() {
        let path = batch["url"].as_str().unwrap().trim_start_matches('/');
        let response = request(port, "GET", path);
        let (headers, encoded) = response_parts(&response);
        let headers = String::from_utf8_lossy(headers).to_ascii_lowercase();
        assert!(headers.starts_with("http/1.1 200"));
        assert!(headers.contains("content-type: text/javascript"));
        let source = decode_chunked(encoded);
        let trailer = source
            .windows(b"//# sourceMappingURL=".len())
            .rposition(|window| window == b"//# sourceMappingURL=")
            .expect("official batch source-map trailer");
        let map = std::str::from_utf8(&source[trailer + b"//# sourceMappingURL=".len()..])
            .unwrap()
            .trim();
        let map_path = if map.starts_with("??") {
            format!("plugins/{map}")
        } else {
            format!(
                "{}/{}",
                path.rsplit_once('/').map_or("", |(base, _)| base),
                map
            )
        };
        let map_response = request(port, "GET", map_path.trim_start_matches('/'));
        let (map_headers, map_body) = response_parts(&map_response);
        let map_headers = String::from_utf8_lossy(map_headers).to_ascii_lowercase();
        assert!(
            map_headers.starts_with("http/1.1 200"),
            "batch {path} trailer {map:?} resolved {map_path:?}: {map_headers}"
        );
        assert!(map_headers.contains("content-type: application/json"));
        let map_body = decode_chunked(map_body);
        let parsed: serde_json::Value = serde_json::from_slice(&map_body).unwrap();
        assert_eq!(parsed["version"], 3);
    }

}

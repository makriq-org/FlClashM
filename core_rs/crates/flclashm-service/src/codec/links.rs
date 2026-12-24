//! Share-link encoder and decoder matching Go `core/profilecodec/{links,decode_links}.go`
//! plus WireGuard share links.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use url::{Url, form_urlencoded};

const SHARE_LINK_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/65.0.3325.162 Safari/537.36";

const VALID_SS_CIPHERS: [&str; 21] = [
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
    "xchacha20-ietf-poly1305",
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-256-gcm",
    "2022-blake3-chacha20-poly1305",
    "aes-128-ctr",
    "aes-192-ctr",
    "aes-256-ctr",
    "aes-128-cfb",
    "aes-192-cfb",
    "aes-256-cfb",
    "rc4-md5",
    "chacha20-ietf",
    "xchacha20",
    "none",
    "plain",
    "dummy",
    "aes-256-ocb",
];

/// Encodes proxy mappings into share links (`""` for unsupported types or options).
pub fn encode_links(mappings: &[Map<String, Value>]) -> Vec<String> {
    mappings.iter().map(encode_share_link).collect()
}

/// Decodes one or more share-link lines (plain or base64-encoded subscription body)
/// into raw Clash proxy mappings.
pub fn decode_links(source: &str) -> Result<Vec<Map<String, Value>>, String> {
    let mut data = source.as_bytes().to_vec();
    if !source.contains("://") {
        let trimmed = source.trim();
        if let Some(decoded) = decode_base64_any(trimmed) {
            data = decoded;
        }
    }
    let text = String::from_utf8_lossy(&data);
    let mut proxies: Vec<Map<String, Value>> = Vec::new();
    let mut names: BTreeMap<String, usize> = BTreeMap::new();

    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches([' ', '\r']);
        if line.is_empty() {
            continue;
        }
        let Some((raw_scheme, body)) = line.split_once("://") else {
            continue;
        };
        let scheme = raw_scheme.to_ascii_lowercase();
        match scheme.as_str() {
            "ss" => decode_ss(&scheme, line, &mut names, &mut proxies),
            "ssr" => decode_ssr(&scheme, body, &mut names, &mut proxies),
            "vmess" => decode_vmess(&scheme, body, line, &mut names, &mut proxies),
            "vless" => decode_vless(&scheme, line, &mut names, &mut proxies),
            "trojan" => decode_trojan(&scheme, line, &mut names, &mut proxies),
            "hysteria" => decode_hysteria(&scheme, line, &mut names, &mut proxies),
            "hysteria2" | "hy2" | "hysteria2+realm" | "hy2+realm" => {
                decode_hysteria2(&scheme, line, &mut names, &mut proxies)
            }
            "tuic" => decode_tuic(&scheme, line, &mut names, &mut proxies),
            "socks" | "socks5" | "socks5h" | "http" | "https" => {
                decode_socks_http(&scheme, line, &mut names, &mut proxies)
            }
            "anytls" => decode_anytls(line, &mut names, &mut proxies),
            "naive+https" | "naive+quic" => decode_naive(&scheme, line, &mut names, &mut proxies),
            "mierus" => decode_mieru(line, &mut names, &mut proxies),
            "wireguard" | "wg" => decode_wireguard(line, &mut names, &mut proxies),
            _ => {}
        }
    }

    if proxies.is_empty() {
        return Err("convert v2ray subscribe error: format invalid".to_owned());
    }
    Ok(proxies)
}

fn decode_base64_any(s: &str) -> Option<Vec<u8>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned: std::borrow::Cow<'_, str> = if trimmed.contains(['\r', '\n']) {
        std::borrow::Cow::Owned(
            trimmed
                .chars()
                .filter(|c| !matches!(c, '\r' | '\n'))
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    if cleaned.is_empty() {
        return None;
    }
    STANDARD_NO_PAD
        .decode(cleaned.as_ref())
        .or_else(|_| STANDARD.decode(cleaned.as_ref()))
        .or_else(|_| URL_SAFE_NO_PAD.decode(cleaned.as_ref()))
        .or_else(|_| URL_SAFE.decode(cleaned.as_ref()))
        .ok()
}

fn decode_base64_std(s: &str) -> Option<Vec<u8>> {
    let trimmed = s.trim();
    STANDARD
        .decode(trimmed)
        .or_else(|_| STANDARD_NO_PAD.decode(trimmed.trim_end_matches('=')))
        .ok()
}

fn decode_base64_url(s: &str) -> Option<Vec<u8>> {
    let trimmed = s.trim();
    URL_SAFE
        .decode(trimmed)
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed.trim_end_matches('=')))
        .ok()
}

fn unique_proxy_name(names: &mut BTreeMap<String, usize>, name: &str) -> String {
    if let Some(&mut mut count) = names.get_mut(name) {
        loop {
            count += 1;
            let candidate = format!("{name}-{count:02}");
            if !names.contains_key(&candidate) {
                names.insert(name.to_owned(), count);
                names.insert(candidate.clone(), 0);
                return candidate;
            }
        }
    }
    names.insert(name.to_owned(), 0);
    name.to_owned()
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

fn truthy(s: &str) -> bool {
    parse_go_bool(s) == Some(true)
}

fn set_non_empty(map: &mut Map<String, Value>, key: &str, value: &str) {
    if !value.is_empty() {
        map.insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

fn set_alpn(map: &mut Map<String, Value>, value: &str) {
    if !value.is_empty() {
        let list: Vec<Value> = value
            .split(',')
            .map(|s| Value::String(s.to_owned()))
            .collect();
        map.insert("alpn".to_owned(), Value::Array(list));
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex_str, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_map(u: &Url) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in u.query_pairs() {
        out.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    out
}

fn query_get<'a>(q: &'a BTreeMap<String, Vec<String>>, key: &str) -> &'a str {
    q.get(key)
        .and_then(|vals| vals.first())
        .map(String::as_str)
        .unwrap_or("")
}

fn url_hostname(u: &Url) -> String {
    u.host_str()
        .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_owned())
        .unwrap_or_default()
}

fn url_port_str(u: &Url) -> String {
    let port = if matches!(u.scheme(), "http" | "https") {
        u.port_or_known_default()
    } else {
        u.port()
    };
    port.map(|p| p.to_string()).unwrap_or_default()
}

fn url_fragment(u: &Url) -> String {
    u.fragment().map(percent_decode).unwrap_or_default()
}

fn url_username(u: &Url) -> String {
    percent_decode(u.username())
}

fn url_password(u: &Url) -> Option<String> {
    u.password().map(percent_decode)
}

fn decode_ss(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(mut u) = Url::parse(line) else {
        return;
    };
    let fragment = url_fragment(&u);
    if u.port().is_none() {
        let host_raw = u.host_str().unwrap_or("");
        let Some(decoded) = decode_base64_any(host_raw.trim_end_matches('=')) else {
            return;
        };
        let Ok(reparsed) = Url::parse(&format!("ss://{}", String::from_utf8_lossy(&decoded)))
        else {
            return;
        };
        u = reparsed;
    }
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let (mut cipher, mut password) = (String::new(), String::new());
    let raw_user = url_username(&u);
    if !raw_user.is_empty() || u.password().is_some() {
        if let Some(pass) = url_password(&u) {
            cipher = raw_user;
            password = pass;
        } else {
            let decoded = decode_base64_url(&raw_user).or_else(|| decode_base64_std(&raw_user));
            let Some(bytes) = decoded else {
                return;
            };
            let decoded_str = String::from_utf8_lossy(&bytes);
            let Some((c, p)) = decoded_str.split_once(':') else {
                return;
            };
            cipher = c.to_owned();
            password = p.to_owned();
            if !VALID_SS_CIPHERS.contains(&cipher.to_ascii_lowercase().as_str())
                && let Some(alt) = decode_base64_std(&raw_user)
            {
                let alt_str = String::from_utf8_lossy(&alt);
                if let Some((c2, p2)) = alt_str.split_once(':') {
                    cipher = c2.to_owned();
                    password = p2.to_owned();
                }
            }
        }
    }
    if cipher.is_empty() {
        return;
    }
    let name = unique_proxy_name(names, &fragment);
    let mut m = Map::new();
    m.insert("name".to_owned(), Value::String(name));
    m.insert("type".to_owned(), Value::String(scheme.to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("cipher".to_owned(), Value::String(cipher));
    m.insert("password".to_owned(), Value::String(password));
    m.insert("udp".to_owned(), Value::Bool(true));

    let q = query_map(&u);
    if query_get(&q, "udp-over-tcp") == "true" || query_get(&q, "uot") == "1" {
        m.insert("udp-over-tcp".to_owned(), Value::Bool(true));
    }
    let plugin = query_get(&q, "plugin");
    if plugin.contains(';') {
        let qs = format!("pluginName={}", plugin.replace(';', "&"));
        let pq: BTreeMap<String, String> =
            form_urlencoded::parse(qs.as_bytes()).into_owned().collect();
        let plugin_name = pq.get("pluginName").map(String::as_str).unwrap_or("");
        if plugin_name.contains("obfs") {
            m.insert("plugin".to_owned(), Value::String("obfs".to_owned()));
            m.insert(
                "plugin-opts".to_owned(),
                json!({
                    "mode": pq.get("obfs").cloned().unwrap_or_default(),
                    "host": pq.get("obfs-host").cloned().unwrap_or_default(),
                }),
            );
        } else if plugin_name.contains("v2ray-plugin") {
            let mode = pq
                .get("mode")
                .filter(|s| !s.is_empty())
                .or_else(|| pq.get("obfs"))
                .cloned()
                .unwrap_or_default();
            let host = pq
                .get("host")
                .filter(|s| !s.is_empty())
                .or_else(|| pq.get("obfs-host"))
                .cloned()
                .unwrap_or_default();
            m.insert(
                "plugin".to_owned(),
                Value::String("v2ray-plugin".to_owned()),
            );
            m.insert(
                "plugin-opts".to_owned(),
                json!({
                    "mode": mode,
                    "host": host,
                    "path": pq.get("path").cloned().unwrap_or_default(),
                    "tls": plugin.contains("tls"),
                }),
            );
        }
    }
    out.push(m);
}

fn decode_ssr(
    scheme: &str,
    body: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Some(decoded) = decode_base64_any(body) else {
        return;
    };
    let text = String::from_utf8_lossy(&decoded);
    let Some((before, after)) = text.split_once("/?") else {
        return;
    };
    let parts: Vec<&str> = before.split(':').collect();
    if parts.len() < 6 {
        return;
    }
    let n = parts.len();
    let server = parts[..n - 5]
        .join(":")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let (port, protocol, cipher, obfs, pass_enc) = (
        parts[n - 5],
        parts[n - 4],
        parts[n - 3],
        parts[n - 2],
        parts[n - 1],
    );
    if server.is_empty() || port.is_empty() {
        return;
    }
    let url_safe = |s: &str| s.replace('+', "-").replace('/', "_");
    let decode_url_safe = |s: &str| -> String {
        decode_base64_url(&url_safe(s))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let safe_after = url_safe(after);
    let q: BTreeMap<String, String> = form_urlencoded::parse(safe_after.as_bytes())
        .into_owned()
        .collect();

    let remarks = decode_url_safe(q.get("remarks").map(String::as_str).unwrap_or(""));
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &remarks)),
    );
    m.insert("type".to_owned(), Value::String(scheme.to_owned()));
    m.insert("server".to_owned(), Value::String(server));
    m.insert("port".to_owned(), Value::String(port.to_owned()));
    m.insert("protocol".to_owned(), Value::String(protocol.to_owned()));
    m.insert("cipher".to_owned(), Value::String(cipher.to_owned()));
    m.insert("obfs".to_owned(), Value::String(obfs.to_owned()));
    m.insert(
        "password".to_owned(),
        Value::String(decode_url_safe(pass_enc)),
    );
    m.insert("udp".to_owned(), Value::Bool(true));
    set_non_empty(
        &mut m,
        "obfs-param",
        &decode_url_safe(q.get("obfsparam").map(String::as_str).unwrap_or("")),
    );
    set_non_empty(
        &mut m,
        "protocol-param",
        &decode_url_safe(q.get("protoparam").map(String::as_str).unwrap_or("")),
    );
    out.push(m);
}

fn build_http_opts(path: &str, host: &str, method: &str) -> Value {
    let mut headers = Map::new();
    if !host.is_empty() {
        headers.insert("Host".to_owned(), json!([host]));
    }
    let p = if path.is_empty() { "/" } else { path };
    let mut opts = Map::new();
    opts.insert("path".to_owned(), json!([p]));
    opts.insert("headers".to_owned(), Value::Object(headers));
    set_non_empty(&mut opts, "method", method);
    Value::Object(opts)
}

fn build_h2_opts(path: &str, host: &str) -> Value {
    let p = if path.is_empty() { "/" } else { path };
    let mut opts = Map::new();
    opts.insert("path".to_owned(), Value::String(p.to_owned()));
    if !host.is_empty() {
        opts.insert("host".to_owned(), json!([host]));
    }
    Value::Object(opts)
}

fn apply_http_upgrade(
    proxy: &mut Map<String, Value>,
    opts: &mut Map<String, Value>,
    network: &str,
) {
    if network == "httpupgrade" {
        proxy.insert("network".to_owned(), Value::String("ws".to_owned()));
        opts.insert("v2ray-http-upgrade".to_owned(), Value::Bool(true));
    }
}

fn apply_ws_early_data(opts: &mut Map<String, Value>, network: &str, early: i64) {
    if network == "ws" {
        opts.insert("max-early-data".to_owned(), json!(early));
        opts.insert(
            "early-data-header-name".to_owned(),
            Value::String("Sec-WebSocket-Protocol".to_owned()),
        );
    } else {
        opts.insert("v2ray-http-upgrade-fast-open".to_owned(), Value::Bool(true));
    }
}

fn client_fingerprint(q: &BTreeMap<String, Vec<String>>) -> String {
    let fp = query_get(q, "fp");
    if fp.is_empty() {
        "chrome".to_owned()
    } else {
        fp.to_owned()
    }
}

fn decode_v_share_link(
    names: &mut BTreeMap<String, usize>,
    u: &Url,
    scheme: &str,
) -> Option<Map<String, Value>> {
    let hostname = url_hostname(u);
    let port = url_port_str(u);
    if hostname.is_empty() || port.is_empty() {
        return None;
    }
    let q = query_map(u);
    let uuid = url_username(u);
    let mut proxy = Map::new();
    proxy.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &url_fragment(u))),
    );
    proxy.insert("type".to_owned(), Value::String(scheme.to_owned()));
    proxy.insert("server".to_owned(), Value::String(hostname));
    proxy.insert("port".to_owned(), Value::String(port));
    proxy.insert("uuid".to_owned(), Value::String(uuid));
    proxy.insert("udp".to_owned(), Value::Bool(true));

    let security = query_get(&q, "security").to_ascii_lowercase();
    if security.ends_with("tls") || security == "reality" {
        proxy.insert("tls".to_owned(), Value::Bool(true));
        proxy.insert(
            "client-fingerprint".to_owned(),
            Value::String(client_fingerprint(&q)),
        );
        set_alpn(&mut proxy, query_get(&q, "alpn"));
        set_non_empty(&mut proxy, "fingerprint", query_get(&q, "pcs"));
    }
    set_non_empty(&mut proxy, "servername", query_get(&q, "sni"));
    let pbk = query_get(&q, "pbk");
    if !pbk.is_empty() {
        let mut reality = Map::new();
        reality.insert("public-key".to_owned(), Value::String(pbk.to_owned()));
        reality.insert(
            "short-id".to_owned(),
            Value::String(query_get(&q, "sid").to_owned()),
        );
        if let Some(enabled) = parse_go_bool(query_get(&q, "support-x25519mlkem768")) {
            reality.insert("support-x25519mlkem768".to_owned(), Value::Bool(enabled));
        }
        proxy.insert("reality-opts".to_owned(), Value::Object(reality));
    }
    match query_get(&q, "packetEncoding") {
        "none" => {}
        "packet" => {
            proxy.insert("packet-addr".to_owned(), Value::Bool(true));
        }
        _ => {
            proxy.insert("xudp".to_owned(), Value::Bool(true));
        }
    }
    let mut network = query_get(&q, "type").to_ascii_lowercase();
    if network.is_empty() {
        network = "tcp".to_owned();
    }
    if network == "tcp" && query_get(&q, "headerType").eq_ignore_ascii_case("http") {
        network = "http".to_owned();
    } else if network == "http" {
        network = "h2".to_owned();
    }
    proxy.insert("network".to_owned(), Value::String(network.clone()));
    match network.as_str() {
        "http" => {
            proxy.insert(
                "http-opts".to_owned(),
                build_http_opts(
                    query_get(&q, "path"),
                    query_get(&q, "host"),
                    query_get(&q, "method"),
                ),
            );
        }
        "h2" => {
            proxy.insert(
                "h2-opts".to_owned(),
                build_h2_opts(query_get(&q, "path"), query_get(&q, "host")),
            );
        }
        "ws" | "httpupgrade" => {
            let mut opts = Map::new();
            opts.insert(
                "path".to_owned(),
                Value::String(query_get(&q, "path").to_owned()),
            );
            opts.insert(
                "headers".to_owned(),
                json!({
                    "User-Agent": SHARE_LINK_USER_AGENT,
                    "Host": query_get(&q, "host"),
                }),
            );
            apply_http_upgrade(&mut proxy, &mut opts, &network);
            let ed = query_get(&q, "ed");
            if !ed.is_empty() {
                let early = ed.parse::<i64>().ok()?;
                apply_ws_early_data(&mut opts, &network, early);
            }
            set_non_empty(&mut opts, "early-data-header-name", query_get(&q, "eh"));
            proxy.insert("ws-opts".to_owned(), Value::Object(opts));
        }
        "grpc" => {
            proxy.insert(
                "grpc-opts".to_owned(),
                json!({ "grpc-service-name": query_get(&q, "serviceName") }),
            );
        }
        "xhttp" => {
            let mut opts = Map::new();
            for key in ["path", "host", "mode"] {
                set_non_empty(&mut opts, key, query_get(&q, key));
            }
            let extra = query_get(&q, "extra").trim();
            if !extra.is_empty() {
                parse_xhttp_extra(&mut opts, extra);
            }
            proxy.insert("xhttp-opts".to_owned(), Value::Object(opts));
        }
        _ => {}
    }
    Some(proxy)
}

fn parse_xhttp_extra(opts: &mut Map<String, Value>, raw: &str) {
    let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    if let Some(Value::Object(headers)) = parsed.get("headers") {
        let mut clean = Map::new();
        for (k, v) in headers {
            if !k.is_empty() && !v.is_null() {
                let text = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                clean.insert(k.clone(), Value::String(text));
            }
        }
        if !clean.is_empty() {
            opts.insert("headers".to_owned(), Value::Object(clean));
        }
    }
    let key_map = [
        ("noGRPCHeader", "no-grpc-header"),
        ("xPaddingBytes", "x-padding-bytes"),
        ("scMaxEachPostBytes", "sc-max-each-post-bytes"),
        ("scMinPostsIntervalMs", "sc-min-posts-interval-ms"),
        ("scMaxBufferedPosts", "sc-max-buffered-posts"),
        ("scStreamUpServerSecs", "sc-stream-up-server-secs"),
        ("xmux", "xmux"),
        ("downloadSettings", "download-settings"),
        ("no-grpc-header", "no-grpc-header"),
        ("x-padding-bytes", "x-padding-bytes"),
        ("sc-max-each-post-bytes", "sc-max-each-post-bytes"),
        ("sc-min-posts-interval-ms", "sc-min-posts-interval-ms"),
        ("sc-max-buffered-posts", "sc-max-buffered-posts"),
        ("sc-stream-up-server-secs", "sc-stream-up-server-secs"),
        ("download-settings", "download-settings"),
    ];
    for (src, dst) in key_map {
        if let Some(val) = parsed.get(src)
            && !val.is_null()
        {
            opts.insert(dst.to_owned(), val.clone());
        }
    }
}

fn decode_vless(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(mut u) = Url::parse(line) else {
        return;
    };
    if u.port().is_none()
        && let Some(host) = u.host_str()
        && let Some(decoded) = decode_base64_any(host)
        && let Ok(reparsed) =
            Url::parse(&format!("{scheme}://{}", String::from_utf8_lossy(&decoded)))
    {
        if let Some(rh) = reparsed.host_str() {
            let _ = u.set_host(Some(rh));
        }
        let _ = u.set_port(reparsed.port());
    }
    let Some(mut proxy) = decode_v_share_link(names, &u, scheme) else {
        return;
    };
    let q = query_map(&u);
    set_non_empty(
        &mut proxy,
        "flow",
        &query_get(&q, "flow").to_ascii_lowercase(),
    );
    set_non_empty(&mut proxy, "encryption", query_get(&q, "encryption"));
    out.push(proxy);
}

fn decode_vmess(
    scheme: &str,
    body: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Some(decoded) = decode_base64_any(body) else {
        let Ok(u) = Url::parse(line) else {
            return;
        };
        let Some(mut proxy) = decode_v_share_link(names, &u, scheme) else {
            return;
        };
        proxy.insert("alterId".to_owned(), json!(0));
        let q = query_map(&u);
        let cipher = query_get(&q, "encryption");
        proxy.insert(
            "cipher".to_owned(),
            Value::String(if cipher.is_empty() {
                "auto".to_owned()
            } else {
                cipher.to_owned()
            }),
        );
        out.push(proxy);
        return;
    };
    let Ok(Value::Object(values)) = serde_json::from_slice::<Value>(&decoded) else {
        return;
    };
    let Some(ps) = values.get("ps").and_then(Value::as_str) else {
        return;
    };
    let str_of = |k: &str| values.get(k).and_then(Value::as_str).unwrap_or("");
    let aid = values.get("aid").cloned().unwrap_or_else(|| json!(0));
    let cipher = str_of("scy");
    let cipher = if cipher.is_empty() { "auto" } else { cipher };

    let mut vmess = Map::new();
    vmess.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, ps)),
    );
    vmess.insert("type".to_owned(), Value::String(scheme.to_owned()));
    if let Some(v) = values.get("add") {
        vmess.insert("server".to_owned(), v.clone());
    }
    if let Some(v) = values.get("port") {
        vmess.insert("port".to_owned(), v.clone());
    }
    if let Some(v) = values.get("id") {
        vmess.insert("uuid".to_owned(), v.clone());
    }
    vmess.insert("alterId".to_owned(), aid);
    vmess.insert("cipher".to_owned(), Value::String(cipher.to_owned()));
    vmess.insert("udp".to_owned(), Value::Bool(true));
    vmess.insert("xudp".to_owned(), Value::Bool(true));
    vmess.insert("tls".to_owned(), Value::Bool(false));
    vmess.insert("skip-cert-verify".to_owned(), Value::Bool(false));
    set_non_empty(&mut vmess, "servername", str_of("sni"));

    let mut network = String::new();
    if let Some(net_str) = values.get("net").and_then(Value::as_str) {
        network = net_str.to_ascii_lowercase();
        if str_of("type") == "http" {
            network = "http".to_owned();
        } else if network == "http" {
            network = "h2".to_owned();
        }
        vmess.insert("network".to_owned(), Value::String(network.clone()));
    }
    if let Some(tls_str) = values.get("tls").and_then(Value::as_str) {
        if tls_str.to_ascii_lowercase().ends_with("tls") {
            vmess.insert("tls".to_owned(), Value::Bool(true));
        }
        set_alpn(&mut vmess, str_of("alpn"));
        set_non_empty(&mut vmess, "client-fingerprint", str_of("fp"));
    }
    let host = str_of("host");
    let path = str_of("path");
    match network.as_str() {
        "http" => {
            vmess.insert("http-opts".to_owned(), build_http_opts(path, host, ""));
        }
        "h2" => {
            vmess.insert("h2-opts".to_owned(), build_h2_opts(path, host));
        }
        "ws" | "httpupgrade" => {
            let mut headers = Map::new();
            set_non_empty(&mut headers, "Host", host);
            let mut opts = Map::new();
            opts.insert("path".to_owned(), Value::String("/".to_owned()));
            opts.insert("headers".to_owned(), Value::Object(headers));
            apply_http_upgrade(&mut vmess, &mut opts, &network);
            if !path.is_empty() {
                let mut final_path = path.to_owned();
                if let Ok(mut pu) = Url::parse(&format!("http://dummy.local{path}")) {
                    let pq = query_map(&pu);
                    let ed = query_get(&pq, "ed");
                    if !ed.is_empty()
                        && let Ok(size) = ed.parse::<i64>()
                    {
                        apply_ws_early_data(&mut opts, &network, size);
                        let mut ser = form_urlencoded::Serializer::new(String::new());
                        for (k, v) in pu.query_pairs() {
                            if k != "ed" {
                                ser.append_pair(&k, &v);
                            }
                        }
                        let remaining = ser.finish();
                        pu.set_query(if remaining.is_empty() {
                            None
                        } else {
                            Some(&remaining)
                        });
                        final_path = if let Some(qs) = pu.query() {
                            format!("{}?{qs}", pu.path())
                        } else {
                            pu.path().to_owned()
                        };
                    }
                    set_non_empty(&mut opts, "early-data-header-name", query_get(&pq, "eh"));
                }
                opts.insert("path".to_owned(), Value::String(final_path));
            }
            vmess.insert("ws-opts".to_owned(), Value::Object(opts));
        }
        "grpc" => {
            vmess.insert(
                "grpc-opts".to_owned(),
                json!({ "grpc-service-name": values.get("path").cloned().unwrap_or(Value::Null) }),
            );
        }
        _ => {}
    }
    out.push(vmess);
}

fn decode_trojan(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let q = query_map(&u);
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &url_fragment(&u))),
    );
    m.insert("type".to_owned(), Value::String(scheme.to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("password".to_owned(), Value::String(url_username(&u)));
    m.insert("udp".to_owned(), Value::Bool(true));
    m.insert(
        "skip-cert-verify".to_owned(),
        Value::Bool(truthy(query_get(&q, "allowInsecure"))),
    );
    m.insert(
        "client-fingerprint".to_owned(),
        Value::String(client_fingerprint(&q)),
    );
    set_non_empty(&mut m, "sni", query_get(&q, "sni"));
    set_alpn(&mut m, query_get(&q, "alpn"));
    let network = query_get(&q, "type").to_ascii_lowercase();
    set_non_empty(&mut m, "network", &network);
    match network.as_str() {
        "ws" | "httpupgrade" => {
            let mut opts = Map::new();
            opts.insert(
                "path".to_owned(),
                Value::String(query_get(&q, "path").to_owned()),
            );
            opts.insert(
                "headers".to_owned(),
                json!({ "User-Agent": SHARE_LINK_USER_AGENT }),
            );
            apply_http_upgrade(&mut m, &mut opts, &network);
            m.insert("ws-opts".to_owned(), Value::Object(opts));
        }
        "grpc" => {
            m.insert(
                "grpc-opts".to_owned(),
                json!({ "grpc-service-name": query_get(&q, "serviceName") }),
            );
        }
        _ => {}
    }
    set_non_empty(&mut m, "fingerprint", query_get(&q, "pcs"));
    out.push(m);
}

fn decode_hysteria(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let q = query_map(&u);
    let up = match query_get(&q, "up") {
        "" => query_get(&q, "upmbps"),
        v => v,
    };
    let down = match query_get(&q, "down") {
        "" => query_get(&q, "downmbps"),
        v => v,
    };
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &url_fragment(&u))),
    );
    m.insert("type".to_owned(), Value::String(scheme.to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert(
        "sni".to_owned(),
        Value::String(query_get(&q, "peer").to_owned()),
    );
    m.insert(
        "obfs".to_owned(),
        Value::String(query_get(&q, "obfs").to_owned()),
    );
    m.insert(
        "auth_str".to_owned(),
        Value::String(query_get(&q, "auth").to_owned()),
    );
    m.insert(
        "protocol".to_owned(),
        Value::String(query_get(&q, "protocol").to_owned()),
    );
    m.insert("down".to_owned(), Value::String(down.to_owned()));
    m.insert("up".to_owned(), Value::String(up.to_owned()));
    m.insert(
        "skip-cert-verify".to_owned(),
        Value::Bool(truthy(query_get(&q, "insecure"))),
    );
    set_alpn(&mut m, query_get(&q, "alpn"));
    out.push(m);
}

fn split_hysteria2_ports(line: &str) -> (String, String) {
    let Some(at) = line.find("://") else {
        return (line.to_owned(), String::new());
    };
    let (head, rest) = (&line[..at + 3], &line[at + 3..]);
    let (mut auth, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let userinfo = if let Some(at_user) = auth.rfind('@') {
        let ui = &auth[..at_user + 1];
        auth = &auth[at_user + 1..];
        ui
    } else {
        ""
    };
    let (host, ports) = if auth.starts_with('[') {
        let Some(close) = auth.find(']') else {
            return (line.to_owned(), String::new());
        };
        if close + 1 >= auth.len() || auth.as_bytes()[close + 1] != b':' {
            return (line.to_owned(), String::new());
        }
        (&auth[..close + 1], &auth[close + 2..])
    } else {
        let Some(colon) = auth.rfind(':') else {
            return (line.to_owned(), String::new());
        };
        (&auth[..colon], &auth[colon + 1..])
    };
    if !ports.contains([',', '-']) {
        return (line.to_owned(), String::new());
    }
    let first_end = ports.find([',', '-']).unwrap_or(ports.len());
    let first = &ports[..first_end];
    if first.is_empty() {
        return (line.to_owned(), String::new());
    }
    (
        format!("{head}{userinfo}{host}:{first}{tail}"),
        ports.to_owned(),
    )
}

fn decode_hysteria2(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let realm = scheme.ends_with("+realm");
    let (hop_line, ports) = split_hysteria2_ports(line);
    let Ok(u) = Url::parse(&hop_line) else {
        return;
    };
    let hostname = url_hostname(&u);
    if hostname.is_empty() {
        return;
    }
    let q = query_map(&u);
    let port = match url_port_str(&u) {
        p if p.is_empty() => "443".to_owned(),
        p => p,
    };
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &url_fragment(&u))),
    );
    m.insert("type".to_owned(), Value::String("hysteria2".to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert(
        "obfs".to_owned(),
        Value::String(query_get(&q, "obfs").to_owned()),
    );
    m.insert(
        "obfs-password".to_owned(),
        Value::String(query_get(&q, "obfs-password").to_owned()),
    );
    m.insert(
        "sni".to_owned(),
        Value::String(query_get(&q, "sni").to_owned()),
    );
    m.insert(
        "skip-cert-verify".to_owned(),
        Value::Bool(truthy(query_get(&q, "insecure"))),
    );
    m.insert(
        "fingerprint".to_owned(),
        Value::String(query_get(&q, "pinSHA256").to_owned()),
    );
    m.insert(
        "down".to_owned(),
        Value::String(query_get(&q, "down").to_owned()),
    );
    m.insert(
        "up".to_owned(),
        Value::String(query_get(&q, "up").to_owned()),
    );
    set_non_empty(&mut m, "ports", &ports);
    set_alpn(&mut m, query_get(&q, "alpn"));

    if realm {
        let mut token = url_username(&u);
        if let Some(p) = url_password(&u) {
            token.push(':');
            token.push_str(&p);
        }
        let host_with_port = match u.port() {
            Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
            None => u.host_str().unwrap_or("").to_owned(),
        };
        let mut opts = Map::new();
        opts.insert("enable".to_owned(), Value::Bool(true));
        opts.insert(
            "server-url".to_owned(),
            Value::String(format!("https://{host_with_port}")),
        );
        set_non_empty(&mut opts, "token", &token);
        set_non_empty(&mut opts, "realm-id", u.path().trim_start_matches('/'));
        if let Some(stuns) = q.get("stun")
            && !stuns.is_empty()
        {
            opts.insert(
                "stun-servers".to_owned(),
                Value::Array(stuns.iter().cloned().map(Value::String).collect()),
            );
        }
        m.insert("realm-opts".to_owned(), Value::Object(opts));
        set_non_empty(&mut m, "password", query_get(&q, "auth"));
    } else if !u.username().is_empty() || u.password().is_some() {
        let mut pass = url_username(&u);
        if let Some(p) = url_password(&u) {
            pass.push(':');
            pass.push_str(&p);
        }
        set_non_empty(&mut m, "password", &pass);
    }
    out.push(m);
}

fn decode_tuic(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let q = query_map(&u);
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &url_fragment(&u))),
    );
    m.insert("type".to_owned(), Value::String(scheme.to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("udp".to_owned(), Value::Bool(true));
    if !u.username().is_empty() || u.password().is_some() {
        if let Some(pass) = url_password(&u) {
            m.insert("uuid".to_owned(), Value::String(url_username(&u)));
            m.insert("password".to_owned(), Value::String(pass));
        } else {
            m.insert("token".to_owned(), Value::String(url_username(&u)));
        }
    }
    set_non_empty(
        &mut m,
        "congestion-controller",
        query_get(&q, "congestion_control"),
    );
    set_alpn(&mut m, query_get(&q, "alpn"));
    set_non_empty(&mut m, "sni", query_get(&q, "sni"));
    if query_get(&q, "disable_sni") == "1" {
        m.insert("disable-sni".to_owned(), Value::Bool(true));
    }
    set_non_empty(&mut m, "udp-relay-mode", query_get(&q, "udp_relay_mode"));
    out.push(m);
}

fn decode_socks_http(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let mut remarks = url_fragment(&u);
    if remarks.is_empty() {
        remarks = format!("{hostname}:{port}");
    }
    let (mut username, mut password) = (String::new(), String::new());
    if !u.username().is_empty() || u.password().is_some() {
        let mut raw = url_username(&u);
        if let Some(p) = url_password(&u) {
            raw.push(':');
            raw.push_str(&p);
        } else if let Some(decoded) = decode_base64_std(&raw) {
            raw = String::from_utf8_lossy(&decoded).into_owned();
        }
        if let Some((user_part, pass_part)) = raw.split_once(':') {
            username = user_part.to_owned();
            password = pass_part.to_owned();
        } else {
            username = raw;
        }
    }
    let kind = if scheme == "http" || scheme == "https" {
        "http"
    } else {
        "socks5"
    };
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &remarks)),
    );
    m.insert("type".to_owned(), Value::String(kind.to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("username".to_owned(), Value::String(username));
    m.insert("password".to_owned(), Value::String(password));
    m.insert("skip-cert-verify".to_owned(), Value::Bool(true));
    if scheme == "https" {
        m.insert("tls".to_owned(), Value::Bool(true));
    }
    out.push(m);
}

fn decode_anytls(
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let mut remarks = url_fragment(&u);
    if remarks.is_empty() {
        remarks = format!("{hostname}:{port}");
    }
    let (username, password) = if !u.username().is_empty() || u.password().is_some() {
        let user = url_username(&u);
        let pass = url_password(&u).unwrap_or_else(|| user.clone());
        (user, pass)
    } else {
        (String::new(), String::new())
    };
    let q = query_map(&u);
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &remarks)),
    );
    m.insert("type".to_owned(), Value::String("anytls".to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("username".to_owned(), Value::String(username));
    m.insert("password".to_owned(), Value::String(password));
    m.insert(
        "sni".to_owned(),
        Value::String(query_get(&q, "sni").to_owned()),
    );
    m.insert(
        "fingerprint".to_owned(),
        Value::String(query_get(&q, "hpkp").to_owned()),
    );
    m.insert(
        "skip-cert-verify".to_owned(),
        Value::Bool(query_get(&q, "insecure") == "1"),
    );
    m.insert("udp".to_owned(), Value::Bool(true));
    out.push(m);
}

fn decode_naive(
    scheme: &str,
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    if hostname.is_empty() {
        return;
    }
    let port = match url_port_str(&u) {
        p if p.is_empty() => "443".to_owned(),
        p => p,
    };
    let mut remarks = url_fragment(&u);
    if remarks.is_empty() {
        remarks = format!("{hostname}:{port}");
    }
    let username = url_username(&u);
    let password = url_password(&u).unwrap_or_default();
    let q = query_map(&u);
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &remarks)),
    );
    m.insert("type".to_owned(), Value::String("naive".to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("username".to_owned(), Value::String(username));
    m.insert("password".to_owned(), Value::String(password));
    m.insert("quic".to_owned(), Value::Bool(scheme == "naive+quic"));

    let raw_headers = query_get(&q, "extra-headers");
    if !raw_headers.is_empty() {
        let mut headers = Map::new();
        for hdr_line in raw_headers.split("\r\n") {
            if let Some((k, v)) = hdr_line.split_once(':') {
                let k = k.trim();
                if !k.is_empty() {
                    headers.insert(k.to_owned(), Value::String(v.trim().to_owned()));
                }
            }
        }
        if !headers.is_empty() {
            m.insert("headers".to_owned(), Value::Object(headers));
        }
    }
    set_non_empty(&mut m, "sni", query_get(&q, "sni"));
    if let Ok(c) = query_get(&q, "insecure-concurrency").parse::<u32>() {
        m.insert("insecure-concurrency".to_owned(), json!(c));
    }
    out.push(m);
}

fn decode_mieru(
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    if hostname.is_empty() {
        return;
    }
    let q = query_map(&u);
    let mut base = url_fragment(&u);
    if base.is_empty() {
        base = query_get(&q, "profile").to_owned();
    }
    if base.is_empty() {
        base = hostname.clone();
    }
    let Some(ports) = q.get("port") else {
        return;
    };
    let Some(protocols) = q.get("protocol") else {
        return;
    };
    if ports.is_empty() || ports.len() != protocols.len() {
        return;
    }
    let username = url_username(&u);
    let password = url_password(&u).unwrap_or_default();
    for (port, protocol) in ports.iter().zip(protocols.iter()) {
        let mut m = Map::new();
        m.insert(
            "name".to_owned(),
            Value::String(unique_proxy_name(
                names,
                &format!("{base}:{port}/{protocol}"),
            )),
        );
        m.insert("type".to_owned(), Value::String("mieru".to_owned()));
        m.insert("server".to_owned(), Value::String(hostname.clone()));
        m.insert("transport".to_owned(), Value::String(protocol.clone()));
        m.insert("udp".to_owned(), Value::Bool(true));
        m.insert("username".to_owned(), Value::String(username.clone()));
        m.insert("password".to_owned(), Value::String(password.clone()));
        if port.contains('-') {
            m.insert("port-range".to_owned(), Value::String(port.clone()));
        } else if let Ok(n) = port.parse::<i64>() {
            m.insert("port".to_owned(), json!(n));
        } else {
            continue;
        }
        for key in ["multiplexing", "handshake-mode", "traffic-pattern"] {
            set_non_empty(&mut m, key, query_get(&q, key));
        }
        out.push(m);
    }
}

fn decode_wireguard(
    line: &str,
    names: &mut BTreeMap<String, usize>,
    out: &mut Vec<Map<String, Value>>,
) {
    let Ok(u) = Url::parse(line) else {
        return;
    };
    let hostname = url_hostname(&u);
    let port = url_port_str(&u);
    if hostname.is_empty() || port.is_empty() {
        return;
    }
    let q = query_map(&u);
    let mut remarks = url_fragment(&u);
    if remarks.is_empty() {
        remarks = format!("{hostname}:{port}");
    }
    let private_key = url_username(&u);
    let mut m = Map::new();
    m.insert(
        "name".to_owned(),
        Value::String(unique_proxy_name(names, &remarks)),
    );
    m.insert("type".to_owned(), Value::String("wireguard".to_owned()));
    m.insert("server".to_owned(), Value::String(hostname));
    m.insert("port".to_owned(), Value::String(port));
    m.insert("private-key".to_owned(), Value::String(private_key));
    m.insert("udp".to_owned(), Value::Bool(true));
    set_non_empty(&mut m, "public-key", query_get(&q, "publickey"));
    let address = query_get(&q, "address");
    for part in address.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let ip = part.split('/').next().unwrap_or(part);
        if ip.contains(':') {
            set_non_empty(&mut m, "ipv6", ip);
        } else {
            set_non_empty(&mut m, "ip", ip);
        }
    }
    if let Ok(mtu) = query_get(&q, "mtu").parse::<i64>() {
        m.insert("mtu".to_owned(), json!(mtu));
    }
    let reserved = query_get(&q, "reserved");
    if !reserved.is_empty() {
        let nums: Vec<Value> = reserved
            .split(',')
            .filter_map(|s| s.trim().parse::<u8>().ok())
            .map(|n| json!(n))
            .collect();
        if !nums.is_empty() {
            m.insert("reserved".to_owned(), Value::Array(nums));
        }
    }
    set_non_empty(&mut m, "pre-shared-key", query_get(&q, "presharedkey"));
    out.push(m);
}

// ============================================================================
// Encoding
// ============================================================================

struct ProxyFields<'a>(&'a Map<String, Value>);

impl<'a> ProxyFields<'a> {
    fn str(&self, key: &str) -> String {
        match self.0.get(key) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    }

    fn flag(&self, key: &str) -> bool {
        match self.0.get(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => s == "true",
            _ => false,
        }
    }

    fn sub(&self, key: &str) -> Option<ProxyFields<'a>> {
        self.0.get(key).and_then(Value::as_object).map(ProxyFields)
    }

    fn list(&self, key: &str) -> Vec<String> {
        match self.0.get(key) {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect(),
            Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
            _ => Vec::new(),
        }
    }

    fn first(&self, key: &str) -> String {
        self.list(key).into_iter().next().unwrap_or_default()
    }
}

fn set_if(query: &mut BTreeMap<String, String>, key: &str, value: String) {
    if !value.is_empty() {
        query.insert(key.to_owned(), value);
    }
}

fn join_host_port(server: &str, port: &str) -> String {
    if server.contains(':') && !server.starts_with('[') {
        format!("[{server}]:{port}")
    } else {
        format!("{server}:{port}")
    }
}

fn share_url(
    scheme: &str,
    user: Option<(&str, Option<&str>)>,
    host: &str,
    query: &BTreeMap<String, String>,
    name: &str,
) -> String {
    let mut url_str = format!("{scheme}://");
    if let Some((username, password)) = user {
        url_str.push_str(&percent_encode_userinfo(username));
        if let Some(pass) = password {
            url_str.push(':');
            url_str.push_str(&percent_encode_userinfo(pass));
        }
        url_str.push('@');
    }
    url_str.push_str(host);
    if !query.is_empty() {
        let mut ser = form_urlencoded::Serializer::new(String::new());
        for (k, v) in query {
            ser.append_pair(k, v);
        }
        url_str.push('?');
        url_str.push_str(&ser.finish());
    }
    if !name.is_empty() {
        url_str.push('#');
        url_str.push_str(&percent_encode_fragment(name));
    }
    url_str
}

fn percent_encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_encode_fragment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
                    | b'?'
            )
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_share_link(map: &Map<String, Value>) -> String {
    let f = ProxyFields(map);
    if f.str("server").is_empty() {
        return String::new();
    }
    match f.str("type").as_str() {
        "ss" => encode_shadowsocks(&f),
        "ssr" => encode_shadowsocksr(&f),
        "vmess" => encode_vmess(&f),
        "vless" => encode_vless(&f),
        "trojan" => encode_trojan(&f),
        "hysteria" => encode_hysteria(&f),
        "hysteria2" => encode_hysteria2(&f),
        "tuic" => encode_tuic(&f),
        "socks5" => encode_socks(&f, "socks5"),
        "http" => {
            if f.flag("tls") {
                encode_socks(&f, "https")
            } else {
                encode_socks(&f, "http")
            }
        }
        "anytls" => encode_anytls(&f),
        "mieru" => encode_mieru(&f),
        "wireguard" => encode_wireguard(&f),
        _ => String::new(),
    }
}

fn encode_shadowsocks(f: &ProxyFields<'_>) -> String {
    let cipher = f.str("cipher");
    let password = f.str("password");
    let mut query = BTreeMap::new();
    if f.flag("udp-over-tcp") {
        query.insert("uot".to_owned(), "1".to_owned());
    }
    let plugin = f.str("plugin");
    match plugin.as_str() {
        "" => {}
        "obfs" => {
            let mode = f
                .sub("plugin-opts")
                .map(|o| o.str("mode"))
                .unwrap_or_default();
            let host = f
                .sub("plugin-opts")
                .map(|o| o.str("host"))
                .unwrap_or_default();
            query.insert(
                "plugin".to_owned(),
                format!("obfs-local;obfs={mode};obfs-host={host}"),
            );
        }
        "v2ray-plugin" => {
            let mode = f
                .sub("plugin-opts")
                .map(|o| o.str("mode"))
                .unwrap_or_default();
            let host = f
                .sub("plugin-opts")
                .map(|o| o.str("host"))
                .unwrap_or_default();
            let path = f
                .sub("plugin-opts")
                .map(|o| o.str("path"))
                .unwrap_or_default();
            let mut val = format!("v2ray-plugin;mode={mode};host={host};path={path}");
            if f.sub("plugin-opts").is_some_and(|o| o.flag("tls")) {
                val.push_str(";tls");
            }
            query.insert("plugin".to_owned(), val);
        }
        _ => return String::new(),
    }
    share_url(
        "ss",
        Some((&cipher, Some(&password))),
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

fn encode_shadowsocksr(f: &ProxyFields<'_>) -> String {
    let server = f.str("server");
    if server.contains(':') {
        return String::new();
    }
    let enc = |v: &str| URL_SAFE_NO_PAD.encode(v.as_bytes());
    let body = format!(
        "{}:{}:{}:{}:{}:{}/?obfsparam={}&protoparam={}&remarks={}",
        server,
        f.str("port"),
        f.str("protocol"),
        f.str("cipher"),
        f.str("obfs"),
        enc(&f.str("password")),
        enc(&f.str("obfs-param")),
        enc(&f.str("protocol-param")),
        enc(&f.str("name")),
    );
    format!("ssr://{}", enc(&body))
}

fn encode_vmess(f: &ProxyFields<'_>) -> String {
    let alter_id = f.str("alterId");
    if alter_id.is_empty() || alter_id == "0" {
        let mut query = v_share_query(f);
        let cipher = f.str("cipher");
        if !cipher.is_empty() && cipher != "auto" {
            query.insert("encryption".to_owned(), cipher);
        }
        let uuid = f.str("uuid");
        return share_url(
            "vmess",
            Some((&uuid, None)),
            &join_host_port(&f.str("server"), &f.str("port")),
            &query,
            &f.str("name"),
        );
    }
    let mut values = Map::new();
    values.insert("v".to_owned(), json!("2"));
    values.insert("ps".to_owned(), json!(f.str("name")));
    values.insert("add".to_owned(), json!(f.str("server")));
    values.insert("port".to_owned(), json!(f.str("port")));
    values.insert("id".to_owned(), json!(f.str("uuid")));
    values.insert(
        "aid".to_owned(),
        json!(if alter_id.is_empty() {
            "0".to_owned()
        } else {
            alter_id
        }),
    );
    values.insert("scy".to_owned(), json!(f.str("cipher")));
    values.insert("net".to_owned(), json!("tcp"));
    values.insert("type".to_owned(), json!("none"));
    values.insert("host".to_owned(), json!(""));
    values.insert("path".to_owned(), json!(""));
    values.insert("tls".to_owned(), json!(""));

    let network = f.str("network");
    match network.as_str() {
        "ws" | "httpupgrade" => {
            if let Some(opts) = f.sub("ws-opts") {
                values.insert("net".to_owned(), json!(network));
                let host = opts
                    .sub("headers")
                    .map(|h| h.str("Host"))
                    .unwrap_or_default();
                values.insert("host".to_owned(), json!(host));
                let mut path = opts.str("path");
                if network == "ws" {
                    let ed = opts.str("max-early-data");
                    if !ed.is_empty() && ed != "0" {
                        if path.contains('?') {
                            path.push_str(&format!("&ed={ed}"));
                        } else {
                            path.push_str(&format!("?ed={ed}"));
                        }
                    }
                }
                values.insert("path".to_owned(), json!(path));
            }
        }
        "http" => {
            if let Some(opts) = f.sub("http-opts") {
                values.insert("type".to_owned(), json!("http"));
                let host = opts
                    .sub("headers")
                    .map(|h| h.first("Host"))
                    .unwrap_or_default();
                values.insert("host".to_owned(), json!(host));
                values.insert("path".to_owned(), json!(opts.first("path")));
            }
        }
        "h2" => {
            if let Some(opts) = f.sub("h2-opts") {
                values.insert("net".to_owned(), json!("h2"));
                values.insert("host".to_owned(), json!(opts.first("host")));
                values.insert("path".to_owned(), json!(opts.str("path")));
            }
        }
        "grpc" => {
            values.insert("net".to_owned(), json!("grpc"));
            let path = f
                .sub("grpc-opts")
                .map(|o| o.str("grpc-service-name"))
                .unwrap_or_default();
            values.insert("path".to_owned(), json!(path));
        }
        _ => {}
    }
    if f.flag("tls") {
        values.insert("tls".to_owned(), json!("tls"));
        values.insert("sni".to_owned(), json!(f.str("servername")));
        values.insert("alpn".to_owned(), json!(f.list("alpn").join(",")));
        values.insert("fp".to_owned(), json!(f.str("client-fingerprint")));
    }
    let data = serde_json::to_vec(&values).unwrap_or_default();
    format!("vmess://{}", STANDARD.encode(&data))
}

fn encode_vless(f: &ProxyFields<'_>) -> String {
    let mut query = v_share_query(f);
    set_if(&mut query, "flow", f.str("flow"));
    set_if(&mut query, "encryption", f.str("encryption"));
    let uuid = f.str("uuid");
    share_url(
        "vless",
        Some((&uuid, None)),
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

fn v_share_query(f: &ProxyFields<'_>) -> BTreeMap<String, String> {
    let mut query = BTreeMap::new();
    if f.flag("tls") {
        let pbk = f
            .sub("reality-opts")
            .map(|r| r.str("public-key"))
            .unwrap_or_default();
        if !pbk.is_empty() {
            query.insert("security".to_owned(), "reality".to_owned());
            query.insert("pbk".to_owned(), pbk);
            if let Some(reality) = f.sub("reality-opts") {
                set_if(&mut query, "sid", reality.str("short-id"));
                set_if(
                    &mut query,
                    "support-x25519mlkem768",
                    reality.str("support-x25519mlkem768"),
                );
            }
        } else {
            query.insert("security".to_owned(), "tls".to_owned());
        }
        set_if(&mut query, "fp", f.str("client-fingerprint"));
        set_if(&mut query, "alpn", f.list("alpn").join(","));
        set_if(&mut query, "pcs", f.str("fingerprint"));
    }
    set_if(&mut query, "sni", f.str("servername"));
    if f.flag("packet-addr") {
        query.insert("packetEncoding".to_owned(), "packet".to_owned());
    } else if !f.flag("xudp") {
        query.insert("packetEncoding".to_owned(), "none".to_owned());
    }
    let network = f.str("network");
    match network.as_str() {
        "" | "tcp" => {}
        "http" => {
            query.insert("type".to_owned(), "tcp".to_owned());
            query.insert("headerType".to_owned(), "http".to_owned());
            if let Some(opts) = f.sub("http-opts") {
                set_if(&mut query, "path", opts.first("path"));
                if let Some(h) = opts.sub("headers") {
                    set_if(&mut query, "host", h.first("Host"));
                }
                set_if(&mut query, "method", opts.str("method"));
            }
        }
        "h2" => {
            query.insert("type".to_owned(), "http".to_owned());
            if let Some(opts) = f.sub("h2-opts") {
                set_if(&mut query, "path", opts.str("path"));
                set_if(&mut query, "host", opts.first("host"));
            }
        }
        "ws" | "httpupgrade" => {
            query.insert("type".to_owned(), network.clone());
            if let Some(opts) = f.sub("ws-opts") {
                set_if(&mut query, "path", opts.str("path"));
                if let Some(h) = opts.sub("headers") {
                    set_if(&mut query, "host", h.str("Host"));
                }
                if network == "ws" {
                    let ed = opts.str("max-early-data");
                    if !ed.is_empty() && ed != "0" {
                        query.insert("ed".to_owned(), ed);
                    }
                    let eh = opts.str("early-data-header-name");
                    if !eh.is_empty() && eh != "Sec-WebSocket-Protocol" {
                        query.insert("eh".to_owned(), eh);
                    }
                } else if opts.flag("v2ray-http-upgrade-fast-open") {
                    query.insert("ed".to_owned(), "0".to_owned());
                }
            }
        }
        "grpc" => {
            query.insert("type".to_owned(), "grpc".to_owned());
            if let Some(opts) = f.sub("grpc-opts") {
                set_if(&mut query, "serviceName", opts.str("grpc-service-name"));
            }
        }
        "xhttp" => {
            query.insert("type".to_owned(), "xhttp".to_owned());
            if let Some(opts) = f.sub("xhttp-opts") {
                set_if(&mut query, "path", opts.str("path"));
                set_if(&mut query, "host", opts.str("host"));
                set_if(&mut query, "mode", opts.str("mode"));
            }
        }
        other => {
            query.insert("type".to_owned(), other.to_owned());
        }
    }
    query
}

fn encode_trojan(f: &ProxyFields<'_>) -> String {
    let mut query = BTreeMap::new();
    if f.flag("skip-cert-verify") {
        query.insert("allowInsecure".to_owned(), "1".to_owned());
    }
    set_if(&mut query, "sni", f.str("sni"));
    set_if(&mut query, "alpn", f.list("alpn").join(","));
    match f.str("network").as_str() {
        "ws" => {
            if let Some(opts) = f.sub("ws-opts") {
                if opts
                    .sub("headers")
                    .is_some_and(|h| !h.str("Host").is_empty())
                {
                    return String::new();
                }
                query.insert("type".to_owned(), "ws".to_owned());
                set_if(&mut query, "path", opts.str("path"));
            }
        }
        "grpc" => {
            query.insert("type".to_owned(), "grpc".to_owned());
            if let Some(opts) = f.sub("grpc-opts") {
                set_if(&mut query, "serviceName", opts.str("grpc-service-name"));
            }
        }
        _ => {}
    }
    set_if(&mut query, "fp", f.str("client-fingerprint"));
    set_if(&mut query, "pcs", f.str("fingerprint"));
    let password = f.str("password");
    share_url(
        "trojan",
        Some((&password, None)),
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

fn encode_hysteria(f: &ProxyFields<'_>) -> String {
    let mut query = BTreeMap::new();
    set_if(&mut query, "peer", f.str("sni"));
    set_if(&mut query, "obfs", f.str("obfs"));
    set_if(&mut query, "alpn", f.list("alpn").join(","));
    let auth = match f.str("auth-str") {
        a if a.is_empty() => f.str("auth_str"),
        a => a,
    };
    set_if(&mut query, "auth", auth);
    set_if(&mut query, "protocol", f.str("protocol"));
    set_if(&mut query, "up", f.str("up"));
    set_if(&mut query, "down", f.str("down"));
    if f.flag("skip-cert-verify") {
        query.insert("insecure".to_owned(), "1".to_owned());
    }
    share_url(
        "hysteria",
        None,
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

fn encode_hysteria2(f: &ProxyFields<'_>) -> String {
    if f.sub("realm-opts").is_some_and(|r| r.flag("enable")) {
        return String::new();
    }
    let ports = f.str("ports");
    let host = if !ports.is_empty() {
        join_host_port(&f.str("server"), &ports)
    } else {
        join_host_port(&f.str("server"), &f.str("port"))
    };
    let password = f.str("password");
    let user = if !password.is_empty() {
        Some((password.as_str(), None))
    } else {
        None
    };
    let mut query = BTreeMap::new();
    set_if(&mut query, "sni", f.str("sni"));
    set_if(&mut query, "obfs", f.str("obfs"));
    set_if(&mut query, "obfs-password", f.str("obfs-password"));
    if f.flag("skip-cert-verify") {
        query.insert("insecure".to_owned(), "1".to_owned());
    }
    set_if(&mut query, "alpn", f.list("alpn").join(","));
    set_if(&mut query, "pinSHA256", f.str("fingerprint"));
    set_if(&mut query, "up", f.str("up"));
    set_if(&mut query, "down", f.str("down"));
    share_url("hysteria2", user, &host, &query, &f.str("name"))
}

fn encode_tuic(f: &ProxyFields<'_>) -> String {
    let uuid = f.str("uuid");
    let password = f.str("password");
    let token = f.str("token");
    let user = if !uuid.is_empty() {
        Some((uuid.as_str(), Some(password.as_str())))
    } else {
        Some((token.as_str(), None))
    };
    let mut query = BTreeMap::new();
    set_if(
        &mut query,
        "congestion_control",
        f.str("congestion-controller"),
    );
    set_if(&mut query, "alpn", f.list("alpn").join(","));
    set_if(&mut query, "sni", f.str("sni"));
    if f.flag("disable-sni") {
        query.insert("disable_sni".to_owned(), "1".to_owned());
    }
    set_if(&mut query, "udp_relay_mode", f.str("udp-relay-mode"));
    share_url(
        "tuic",
        user,
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

fn encode_socks(f: &ProxyFields<'_>, scheme: &str) -> String {
    let username = f.str("username");
    let password = f.str("password");
    let encoded_user: String;
    let user = if !username.is_empty() || !password.is_empty() {
        if username.contains(':') || password.contains(':') {
            return String::new();
        }
        let plain = format!("{username}:{password}");
        let escaped = format!(
            "{}:{}",
            percent_encode_userinfo(&username),
            percent_encode_userinfo(&password)
        );
        if escaped != plain {
            let b64 = STANDARD.encode(plain.as_bytes());
            if b64.contains('/') {
                return String::new();
            }
            encoded_user = b64;
            Some((encoded_user.as_str(), None))
        } else {
            Some((username.as_str(), Some(password.as_str())))
        }
    } else {
        None
    };
    share_url(
        scheme,
        user,
        &join_host_port(&f.str("server"), &f.str("port")),
        &BTreeMap::new(),
        &f.str("name"),
    )
}

fn encode_anytls(f: &ProxyFields<'_>) -> String {
    let mut query = BTreeMap::new();
    set_if(&mut query, "sni", f.str("sni"));
    if f.flag("skip-cert-verify") {
        query.insert("insecure".to_owned(), "1".to_owned());
    }
    set_if(&mut query, "hpkp", f.str("fingerprint"));
    let password = f.str("password");
    share_url(
        "anytls",
        Some((&password, None)),
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

fn encode_mieru(f: &ProxyFields<'_>) -> String {
    let port = match f.str("port-range") {
        p if p.is_empty() => f.str("port"),
        p => p,
    };
    let protocol = match f.str("transport") {
        p if p.is_empty() => "TCP".to_owned(),
        p => p,
    };
    let mut query = BTreeMap::new();
    query.insert("port".to_owned(), port);
    query.insert("protocol".to_owned(), protocol);
    set_if(&mut query, "multiplexing", f.str("multiplexing"));
    set_if(&mut query, "handshake-mode", f.str("handshake-mode"));
    set_if(&mut query, "traffic-pattern", f.str("traffic-pattern"));
    let mut host = f.str("server");
    if host.contains(':') && !host.starts_with('[') {
        host = format!("[{host}]");
    }
    let username = f.str("username");
    let password = f.str("password");
    share_url(
        "mierus",
        Some((&username, Some(&password))),
        &host,
        &query,
        &f.str("name"),
    )
}

fn encode_wireguard(f: &ProxyFields<'_>) -> String {
    let mut query = BTreeMap::new();
    set_if(&mut query, "publickey", f.str("public-key"));
    let mut addrs = Vec::new();
    let ip = f.str("ip");
    if !ip.is_empty() {
        addrs.push(ip);
    }
    let ipv6 = f.str("ipv6");
    if !ipv6.is_empty() {
        addrs.push(ipv6);
    }
    if !addrs.is_empty() {
        query.insert("address".to_owned(), addrs.join(","));
    }
    set_if(&mut query, "mtu", f.str("mtu"));
    set_if(&mut query, "presharedkey", f.str("pre-shared-key"));
    let reserved = f.list("reserved");
    if !reserved.is_empty() {
        query.insert("reserved".to_owned(), reserved.join(","));
    }
    let priv_key = f.str("private-key");
    share_url(
        "wireguard",
        Some((&priv_key, None)),
        &join_host_port(&f.str("server"), &f.str("port")),
        &query,
        &f.str("name"),
    )
}

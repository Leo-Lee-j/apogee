//! HTTP 执行 —— 把 `RequestSpec` 变成真实网络请求（03 文档 §4.5）。
//!
//! # 三条设计约束
//!
//! 1. **响应体边收边写盘。** 全程不在内存里持有完整 body，这是「100MB 响应不崩」
//!    的前提（§4.3）。所以这里用 `chunk().await` 循环 + `SpoolWriter`，
//!    而不是 `response.bytes().await`（后者会把整个 body 读进一个 `Vec`）。
//!
//! 2. **Client 全局单例、按配置分池。** §4.5 要求连接池复用。每次请求新建
//!    `Client` 会丢掉连接池和 DNS 缓存，把「请求发送开销 < 5ms」直接打穿。
//!
//! 3. **取消要能中断等待中的连接。** 只在分块之间查标志位是不够的 —— 请求最常
//!    卡在 connect / TTFB 阶段，那时一个 chunk 都还没到。所以用 `tokio::select!`
//!    把取消信号和网络 future 一起等。

mod preparation;
#[cfg(test)]
mod redirect_tests;
#[cfg(test)]
mod session_tests;
pub use preparation::{execute_prepared, execute_prepared_with_session, PreparedRequest};

use crate::error::{AppError, ErrorKind, Hint};
use crate::model::{ActualRequest, KeyValue, ResponseMeta, Timing, ValueKind};
use crate::public::{is_sensitive_name, is_sensitive_value};
use crate::request::{ApiKeyIn, AuthConfig, Body, HttpVersion, RequestSpec, ResolvedSettings};
use crate::response::Spool;
use crate::vars::Environment;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

/// 单次请求允许落盘的最大 body。超过则截断并置 `truncated`。
///
/// 不设上限的后果是一个 `Transfer-Encoding: chunked` 的无限流能把磁盘写满。
pub const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

// ─────────────────────────────────────────────────────────────────────
// URL 构建
// ─────────────────────────────────────────────────────────────────────

/// 把 spec 里的 URL、path 参数、query 参数拼成最终 URL。
///
/// 独立成纯函数是为了能不联网单测 —— 这段是 §4.5 里「微秒级同步完成」的部分，
/// 也是最容易出边界问题的部分（已有 query 的 URL 该用 `?` 还是 `&`）。
pub fn build_url(spec: &RequestSpec) -> Result<String, AppError> {
    let mut url = spec.url.trim().to_string();
    if url.is_empty() {
        return Err(AppError::new(ErrorKind::Parse, "URL 为空").hint(Hint::new(
            "在地址栏输入完整 URL，例如 https://api.example.com/users",
        )));
    }

    // 没写协议时补 https。用户在地址栏打 `api.example.com/users` 是极常见的输入，
    // 直接报「非法 URL」属于明知用户意图却不做事。补 https 而非 http：
    // 默认走加密，要降级得显式写出来。
    if !url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .contains("://")
    {
        url = format!("https://{url}");
    }

    // fragment 必须最后接回，否则新增 Query 会落进 fragment 而不会发给服务器。
    let fragment = url
        .find('#')
        .map(|index| url.split_off(index))
        .unwrap_or_default();
    let path_end = url.find('?').unwrap_or(url.len());
    let authority_start = url.find("://").map_or(0, |index| index + 3);
    if let Some(relative_start) = url[authority_start..path_end].find('/') {
        let path_start = authority_start + relative_start;
        let path = &url[path_start..path_end];
        static PATH_TOKEN: OnceLock<regex::Regex> = OnceLock::new();
        let pattern = PATH_TOKEN.get_or_init(|| {
            regex::Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_-]*)\}\}|\{([A-Za-z_][A-Za-z0-9_-]*)\}|:([A-Za-z_][A-Za-z0-9_-]*)")
                .expect("valid path token pattern")
        });
        let mut values = HashMap::new();
        for param in spec
            .path_params
            .iter()
            .filter(|item| item.enabled && !item.key.is_empty())
        {
            values
                .entry(param.key.as_str())
                .or_insert_with(|| urlencoding_path(&param.value));
        }
        let replaced = pattern
            .replace_all(path, |captures: &regex::Captures<'_>| {
                let token = captures.get(0).expect("matched path token");
                let colon = captures.get(3);
                let valid = if colon.is_some() {
                    path[..token.start()].ends_with('/')
                } else {
                    !path[..token.start()].ends_with('{') && !path[token.end()..].starts_with('}')
                };
                let name = captures.get(1).or_else(|| captures.get(2)).or(colon);
                if valid {
                    if let Some(value) = name.and_then(|name| values.get(name.as_str())) {
                        return value.clone();
                    }
                }
                token.as_str().to_string()
            })
            .into_owned();
        url.replace_range(path_start..path_end, &replaced);
    }

    // query 参数
    let mut pairs: Vec<String> = spec
        .params
        .iter()
        .filter(|item| item.enabled && !item.key.is_empty())
        .map(|item| {
            format!(
                "{}={}",
                urlencoding_query(&item.key),
                urlencoding_query(&item.value)
            )
        })
        .collect();

    // `location: query` 的 API Key 也是一个 query 参数，必须在这里拼进 URL。
    // 放在这里而不是 `apply_auth` 里：query 段的拼装规则（`?` 还是 `&`、
    // 怎么编码）只应该有一处实现，否则两边迟早漂移。
    if let AuthConfig::ApiKey {
        key,
        value,
        location: ApiKeyIn::Query,
    } = &spec.auth
    {
        if key.trim().is_empty() {
            return Err(AppError::new(ErrorKind::Parse, "API Key 参数名不能为空"));
        }
        pairs.push(format!(
            "{}={}",
            urlencoding_query(key),
            urlencoding_query(value)
        ));
    }

    if !pairs.is_empty() {
        if !url.contains('?') {
            url.push('?');
        } else if !url.ends_with(['?', '&']) {
            url.push('&');
        }
        url.push_str(&pairs.join("&"));
    }
    url.push_str(&fragment);

    Ok(url)
}

/// query 分量的百分号编码。
///
/// 不引 `urlencoding` crate：规则就这几行，且我们需要**自己控制**哪些字符保留
/// （比如 `{{var}}` 未解析时不该被编码成 `%7B%7B`，那会让报错信息变得无法阅读）。
fn urlencoding_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// path 分量：比 query 多保留 `/`，否则 path 参数里带斜杠会被编码成 `%2F`
/// 而打断路径结构。
pub(crate) fn urlencoding_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// 请求体编码
// ─────────────────────────────────────────────────────────────────────

/// 编码后的请求体：字节 + 该带的 `Content-Type`。
///
/// `content_type` 是 `Option` 而不是空串：`None` 表示**不要设这个头**。
/// 对 `Body::None` 来说这两者有区别 —— 发一个带 `Content-Type: ` 空值的 GET
/// 会让某些服务端返回 400。
#[derive(Debug)]
pub struct EncodedBody {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

/// 把 `Body` 编码成字节。
///
/// 注意这里**不流式**：请求体来自用户在编辑器里敲的内容，量级是 KB。
/// 需要流式的是 `Body::Binary`（上传大文件）和 `FormData` 的文件项，
/// 文件 body 由 `apply_body` 走流式路径，不会调用本函数。
pub fn encode_body(body: &Body) -> Result<EncodedBody, AppError> {
    Ok(match body {
        Body::None => EncodedBody {
            bytes: Vec::new(),
            content_type: None,
        },
        Body::Json { content } => EncodedBody {
            bytes: content.as_bytes().to_vec(),
            content_type: Some("application/json".into()),
        },
        Body::Text {
            content,
            content_type,
        } => EncodedBody {
            bytes: content.as_bytes().to_vec(),
            // 用户可能把 content_type 留空，那就不设头，交给服务端猜。
            content_type: (!content_type.trim().is_empty()).then(|| content_type.clone()),
        },
        Body::UrlEncoded { rows } => {
            let joined = rows
                .iter()
                .filter(|row| row.enabled && !row.key.is_empty())
                .map(|row| {
                    format!(
                        "{}={}",
                        urlencoding_query(&row.key),
                        urlencoding_query(&row.value)
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            EncodedBody {
                bytes: joined.into_bytes(),
                content_type: Some("application/x-www-form-urlencoded".into()),
            }
        }
        Body::GraphQl {
            query,
            variables,
            operation_name,
        } => {
            // GraphQL over HTTP 就是一个固定形状的 JSON POST。
            // `variables` 是用户敲的原文，解析失败时不能静默丢掉 —— 那会让
            // 「变量没生效」变成一个查不出原因的问题，所以明确报错。
            let vars: serde_json::Value = if variables.trim().is_empty() {
                serde_json::Value::Object(Default::default())
            } else {
                serde_json::from_str(variables).map_err(|error| {
                    AppError::new(ErrorKind::Parse, "GraphQL variables 不是合法 JSON")
                        .detail(error.to_string())
                        .hint(Hint::new("检查 Variables 面板里的 JSON 语法"))
                })?
            };
            let mut payload = serde_json::json!({ "query": query, "variables": vars });
            if let Some(name) = operation_name.as_ref().filter(|n| !n.trim().is_empty()) {
                payload["operationName"] = serde_json::Value::String(name.clone());
            }
            EncodedBody {
                bytes: serde_json::to_vec(&payload).map_err(|error| {
                    AppError::new(ErrorKind::Parse, "构造 GraphQL 请求体失败")
                        .detail(error.to_string())
                })?,
                content_type: Some("application/json".into()),
            }
        }
        Body::FormData { .. } => {
            return Err(AppError::new(
                ErrorKind::Parse,
                "FormData 必须通过流式请求构造",
            ))
        }
        Body::Binary { .. } => {
            return Err(AppError::new(
                ErrorKind::Parse,
                "Binary 必须通过流式请求构造",
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{KeyValue, ValueKind};

    fn kv(key: &str, value: &str, enabled: bool) -> KeyValue {
        KeyValue {
            enabled,
            key: key.into(),
            value: value.into(),
            description: None,
            kind: ValueKind::Text,
        }
    }

    fn spec(url: &str) -> RequestSpec {
        RequestSpec {
            method: "GET".into(),
            url: url.into(),
            params: Vec::new(),
            path_params: Vec::new(),
            headers: Vec::new(),
            body: Body::None,
            auth: Default::default(),
            settings: Default::default(),
        }
    }

    #[test]
    fn execute_failure_fits_within_clippy_large_error_limit() {
        assert!(std::mem::size_of::<ExecuteFailure>() <= 128);
        let failure = ExecuteFailure::from(
            AppError::new(ErrorKind::Parse, "invalid request")
                .code("INVALID_REQUEST")
                .hint(Hint::new("check URL")),
        );
        assert!(failure.actual_request.is_none());
        assert_eq!(failure.error.code.as_deref(), Some("INVALID_REQUEST"));
        assert_eq!(failure.error.hints[0].label, "check URL");
    }

    #[tokio::test]
    async fn timeout_failure_preserves_boxed_actual_request() {
        // 保持监听端口开放但不发送响应头，稳定触发 TTFB 超时，无需外网。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!("apogee-http-failure-{}", Uuid::new_v4()));
        let spool = Spool::new(&root).unwrap();
        let mut request = spec(&format!("http://{address}/pending"));
        request.headers = vec![kv("X-Test", "snapshot", true)];
        request.settings.timeout_ms = Some(50);
        request.settings.proxy_url = Some("direct://".into());
        let (_sender, cancel) = tokio::sync::oneshot::channel();
        let outcome = execute(Uuid::new_v4(), &request, None, &spool, cancel, |_| {}).await;
        let Outcome::Failed {
            error,
            actual_request,
        } = outcome
        else {
            panic!("expected timeout failure");
        };
        assert_eq!(error.kind, ErrorKind::Timeout);
        assert!(!error.hints.is_empty());
        let actual = actual_request.as_ref().as_ref().unwrap();
        assert_eq!(actual.url, request.url);
        assert_eq!(actual.method, "GET");
        assert!(actual
            .headers
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case("x-test") && value == "snapshot"));
        drop(listener);
        drop(spool);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bare_host_gets_https_not_http() {
        // 用户在地址栏打 `api.example.com/users` 是极常见输入。
        // 补 https 而非 http：默认加密，降级必须显式写。
        let got = build_url(&spec("api.example.com/users")).unwrap();
        assert_eq!(got, "https://api.example.com/users");
    }

    #[test]
    fn existing_scheme_is_left_alone() {
        for url in ["http://localhost:8080/x", "https://a.test/y"] {
            assert_eq!(build_url(&spec(url)).unwrap(), url);
        }
    }

    #[test]
    fn empty_url_is_actionable_error() {
        let error = build_url(&spec("   ")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Parse);
        // 空 hints 是设计缺陷（error.rs 的约定）
        assert!(!error.hints.is_empty());
    }

    #[test]
    fn disabled_params_are_omitted() {
        let mut s = spec("https://a.test/x");
        s.params = vec![kv("keep", "1", true), kv("drop", "2", false)];
        let got = build_url(&s).unwrap();
        assert_eq!(got, "https://a.test/x?keep=1");
    }

    #[test]
    fn url_with_existing_query_appends_with_ampersand() {
        // 粘贴过来的 URL 常常已带 query。用 `?` 接会产生两个 `?`，
        // 服务端把第二个当成参数值的一部分 —— 症状是「参数莫名其妙丢了」。
        let mut s = spec("https://a.test/x?already=1");
        s.params = vec![kv("added", "2", true)];
        assert_eq!(build_url(&s).unwrap(), "https://a.test/x?already=1&added=2");
    }

    #[test]
    fn trailing_question_mark_counts_as_existing_query() {
        let mut s = spec("https://a.test/x?");
        s.params = vec![kv("a", "1", true)];
        assert_eq!(build_url(&s).unwrap(), "https://a.test/x?a=1");
    }

    #[test]
    fn param_values_are_percent_encoded() {
        let mut s = spec("https://a.test/s");
        s.params = vec![kv("q", "hello world&x=1", true)];
        let got = build_url(&s).unwrap();
        assert_eq!(got, "https://a.test/s?q=hello%20world%26x%3D1");
    }

    #[test]
    fn path_params_substitute_and_keep_slashes() {
        let mut s = spec("https://a.test/users/:id/repos/:name");
        s.path_params = vec![kv("id", "42", true), kv("name", "org/repo", true)];
        // path 分量保留 `/`，否则 `org/repo` 会变成 org%2Frepo 而打断路径结构
        assert_eq!(
            build_url(&s).unwrap(),
            "https://a.test/users/42/repos/org/repo"
        );
    }

    #[test]
    fn double_brace_path_params_are_not_environment_variables() {
        let mut s = spec("https://a.test/users/{{id}}");
        s.path_params = vec![kv("id", "42", true)];
        assert_eq!(build_url(&s).unwrap(), "https://a.test/users/42");
    }

    #[test]
    fn query_params_are_appended_before_fragments() {
        for (input, expected) in [
            (
                "https://a.test/x#section",
                "https://a.test/x?added=2#section",
            ),
            (
                "https://a.test/x?already=1#section",
                "https://a.test/x?already=1&added=2#section",
            ),
            (
                "https://a.test/x#section?not_query",
                "https://a.test/x?added=2#section?not_query",
            ),
        ] {
            let mut s = spec(input);
            s.params = vec![kv("added", "2", true)];
            assert_eq!(build_url(&s).unwrap(), expected);
            let wire = reqwest::Client::new()
                .get(build_url(&s).unwrap())
                .build()
                .unwrap();
            assert!(wire.url().query().unwrap().contains("added=2"));
        }
    }

    #[test]
    fn path_parameter_prefixes_never_corrupt_longer_names() {
        let mut s = spec("https://a.test/:id/:identifier/{id}/{{identifier}}/:missing");
        s.path_params = vec![kv("id", "42", true), kv("identifier", "long", true)];
        assert_eq!(
            build_url(&s).unwrap(),
            "https://a.test/42/long/42/long/:missing"
        );
    }

    #[test]
    fn path_parameter_replacement_never_modifies_authority_query_or_fragment() {
        let mut s = spec("https://user:id@a.test/:id?literal=:id#/:id");
        s.path_params = vec![kv("id", "42", true)];
        assert_eq!(
            build_url(&s).unwrap(),
            "https://user:id@a.test/42?literal=:id#/:id"
        );
    }

    #[test]
    fn path_params_preserve_disabled_tokens_and_encode_values() {
        let mut s = spec("https://a.test/:id/{name}");
        s.path_params = vec![kv("id", "42", false), kv("name", "a b?x=1#z", true)];
        assert_eq!(
            build_url(&s).unwrap(),
            "https://a.test/:id/a%20b%3Fx%3D1%23z"
        );
    }

    #[test]
    fn query_api_key_is_inserted_before_the_fragment() {
        let mut s = spec("https://a.test/x#fragment");
        s.auth = AuthConfig::ApiKey {
            key: "token".into(),
            value: "a&b".into(),
            location: ApiKeyIn::Query,
        };
        assert_eq!(
            build_url(&s).unwrap(),
            "https://a.test/x?token=a%26b#fragment"
        );
    }

    #[test]
    fn path_tokens_match_complete_names_and_only_in_path() {
        let mut s =
            spec("https://user:id@a.test/:id2/:id/{id}/{{id}}/literal:id?copy=:id&x={id}#{{id}}");
        s.path_params = vec![kv("id", "42", true), kv("id2", "two", true)];
        assert_eq!(
            build_url(&s).unwrap(),
            "https://user:id@a.test/two/42/42/42/literal:id?copy=:id&x={id}#{{id}}"
        );
    }

    #[test]
    fn unmatched_disabled_and_malformed_path_tokens_are_unchanged() {
        let mut s = spec("https://a.test/:id2/:off/{{{id}}}/{{id}}/{missing}");
        s.path_params = vec![kv("id", "a b/#?", true), kv("off", "hidden", false)];
        assert_eq!(
            build_url(&s).unwrap(),
            "https://a.test/:id2/:off/{{{id}}}/a%20b/%23%3F/{missing}"
        );
    }

    #[test]
    fn query_and_api_key_are_inserted_before_fragment() {
        for (input, expected) in [
            (
                "https://a.test/x#frag?x=1",
                "https://a.test/x?q=one&q=two&token=a%26b#frag?x=1",
            ),
            (
                "https://a.test/x?raw=%2f&#frag",
                "https://a.test/x?raw=%2f&q=one&q=two&token=a%26b#frag",
            ),
        ] {
            let mut s = spec(input);
            s.params = vec![
                kv("q", "one", true),
                kv("q", "two", true),
                kv("drop", "x", false),
                kv("", "blank", true),
            ];
            s.auth = AuthConfig::ApiKey {
                key: "token".into(),
                value: "a&b".into(),
                location: ApiKeyIn::Query,
            };
            assert_eq!(build_url(&s).unwrap(), expected);
        }
    }

    #[test]
    fn authority_and_query_without_path_are_untouched() {
        let mut s = spec("http://[::1]:8080?next=https://a.test/:id#/:id");
        s.path_params = vec![kv("id", "42", true)];
        s.params = vec![kv("q", "", true)];
        assert_eq!(
            build_url(&s).unwrap(),
            "http://[::1]:8080?next=https://a.test/:id&q=#/:id"
        );
    }

    #[test]
    fn json_body_sets_content_type_and_passes_raw() {
        // 刻意不校验 JSON：调试时经常要故意发不合法的 JSON 看服务端反应。
        let got = encode_body(&Body::Json {
            content: "{not valid".into(),
        })
        .unwrap();
        assert_eq!(got.bytes, b"{not valid");
        assert_eq!(got.content_type.as_deref(), Some("application/json"));
    }

    #[test]
    fn none_body_sets_no_content_type() {
        // 发一个带空 Content-Type 的 GET 会让某些服务端返回 400，
        // 所以这里必须是 None（不设头）而不是空串。
        let got = encode_body(&Body::None).unwrap();
        assert!(got.bytes.is_empty());
        assert_eq!(got.content_type, None);
    }

    #[test]
    fn text_body_with_blank_content_type_omits_header() {
        let got = encode_body(&Body::Text {
            content: "hi".into(),
            content_type: "  ".into(),
        })
        .unwrap();
        assert_eq!(got.content_type, None);
    }

    #[test]
    fn urlencoded_skips_disabled_and_encodes() {
        let got = encode_body(&Body::UrlEncoded {
            rows: vec![
                kv("a", "1 2", true),
                kv("skip", "x", false),
                kv("", "y", true),
            ],
        })
        .unwrap();
        assert_eq!(String::from_utf8(got.bytes).unwrap(), "a=1%202");
        assert_eq!(
            got.content_type.as_deref(),
            Some("application/x-www-form-urlencoded")
        );
    }

    #[test]
    fn graphql_bad_variables_is_reported_not_swallowed() {
        // 静默丢掉解析失败的 variables 会让「变量没生效」变成查不出原因的问题。
        let error = encode_body(&Body::GraphQl {
            query: "{ me }".into(),
            variables: "{oops".into(),
            operation_name: None,
        })
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Parse);
        assert!(!error.hints.is_empty());
    }

    #[test]
    fn graphql_empty_variables_becomes_empty_object() {
        let got = encode_body(&Body::GraphQl {
            query: "{ me }".into(),
            variables: "".into(),
            operation_name: Some("Me".into()),
        })
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&got.bytes).unwrap();
        assert_eq!(parsed["variables"], serde_json::json!({}));
        assert_eq!(parsed["operationName"], "Me");
    }

    #[test]
    fn file_bodies_build_streaming_requests() {
        let path = std::env::temp_dir().join(format!("apogee-upload-{}", Uuid::new_v4()));
        std::fs::write(&path, b"stream me").unwrap();

        let mut binary = spec("https://a.test/upload");
        binary.method = "POST".into();
        binary.body = Body::Binary { path: path.clone() };
        let request = built(&binary);
        assert_eq!(header_values(&request, "content-length"), vec!["9"]);
        assert!(request.body().is_some());
        drop(request);

        binary.headers = vec![kv(" cOnTeNt-LeNgTh ", "3", true)];
        let request = built(&binary);
        assert_eq!(header_values(&request, "content-length"), vec!["3"]);
        drop(request);

        binary.headers[0].enabled = false;
        let request = built(&binary);
        assert_eq!(header_values(&request, "content-length"), vec!["9"]);
        drop(request);

        let mut multipart = spec("https://a.test/upload");
        multipart.method = "POST".into();
        multipart.body = Body::FormData {
            rows: vec![KeyValue {
                enabled: true,
                key: "attachment".into(),
                value: path.to_string_lossy().into_owned(),
                description: None,
                kind: ValueKind::File,
            }],
        };
        let request = built(&multipart);
        assert!(header_values(&request, "content-type")[0]
            .starts_with("multipart/form-data; boundary="));
        assert!(request.body().is_some());
        drop(request);
        std::fs::remove_file(path).unwrap();
    }

    // ── 请求组装 ─────────────────────────────────────────────────────
    //
    // 这几条测的是「密钥/头最终去了哪里」。这类错误联网测不出来：请求发得出去、
    // 服务端返回 401 或 400，看起来像对方的问题。

    #[test]
    fn signed_auth_uses_final_url_and_content_type_and_is_redacted() {
        let mut s = spec("http://photos.example.net/:resource?file=vacation.jpg");
        s.path_params = vec![kv("resource", "photos", true)];
        s.params = vec![kv("size", "original", true)];
        s.auth = crate::auth::tests::oauth1();
        let req = built(&s);
        assert!(header_values(&req, "authorization")[0]
            .contains("tR3%2BTy81lMeYAr%2FFid0kMTYa%2FWM%3D"));
        let actual = snapshot_request(&req, &s, &[]);
        assert!(actual
            .sensitive_header_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case("authorization")));
        let preview = crate::public::PublicRequestPreview::from(&s);
        let public =
            preview.redact_actual_request(crate::public::PublicActualRequest::from(&actual));
        let public = serde_json::to_string(&public).unwrap();
        for secret in [
            "dpf43f3p2l4k3l03",
            "kd94hf93k423kf44",
            "nnch734d00sl2jdk",
            "tR3",
        ] {
            assert!(!public.contains(secret));
        }
        s.body = Body::UrlEncoded {
            rows: vec![kv("extra", "b", true)],
        };
        let form = built(&s);
        s.headers = vec![kv("Content-Type", "application/json", true)];
        let raw = built(&s);
        assert_ne!(
            header_values(&form, "authorization"),
            header_values(&req, "authorization")
        );
        assert_eq!(
            header_values(&raw, "authorization"),
            header_values(&req, "authorization")
        );
    }
    #[tokio::test]
    async fn oauth1_execution_returns_redirect_without_forwarding_stale_signature() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0; 8192];
            let mut received = Vec::new();
            while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buffer).unwrap();
                assert!(n > 0);
                received.extend_from_slice(&buffer[..n]);
            }
            stream.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{address}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
            String::from_utf8(received).unwrap()
        });
        let root = std::env::temp_dir().join(format!("apogee-auth-http-{}", Uuid::new_v4()));
        let spool = Spool::new(&root).unwrap();
        let mut s = spec(&format!("http://{address}/original"));
        s.auth = crate::auth::tests::oauth1();
        s.settings.timeout_ms = Some(5000);
        s.settings.follow_redirects = Some(true);
        let (_cancel, receiver) = tokio::sync::oneshot::channel();
        let outcome = execute(Uuid::new_v4(), &s, None, &spool, receiver, |_| {}).await;
        let Outcome::Done(meta) = outcome else {
            panic!("OAuth1 must expose a 302 rather than follow it")
        };
        assert_eq!(meta.status, 302);
        let wire = worker.join().unwrap();
        assert!(wire.starts_with("GET /original "));
        assert!(wire.to_ascii_lowercase().contains("authorization: oauth "));
        let public = serde_json::to_string(&crate::public::PublicActualRequest::from(
            &meta.actual_request,
        ))
        .unwrap();
        assert!(!public.contains("dpf43f3p2l4k3l03"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auth_panel_and_manual_authorization_override_url_userinfo() {
        let mut s = spec("https://user:private-password@example.test/");
        s.auth = crate::auth::tests::oauth1();
        assert!(header_values(&built(&s), "authorization")[0].starts_with("OAuth "));
        s.headers = vec![kv("Authorization", "Manual override", true)];
        assert_eq!(
            header_values(&built(&s), "authorization"),
            vec!["Manual override"]
        );
    }

    #[test]
    fn new_auth_respects_manual_authorization_and_snapshot_provenance() {
        for auth in [
            crate::auth::tests::oauth1(),
            AuthConfig::OAuth2 {
                access_token: "secret".into(),
                header_prefix: "Token".into(),
                token_request: None,
                obtained_at: None,
                expires_at: None,
                auto_refresh: false,
                token_context: None,
            },
            AuthConfig::Jwt {
                secret: "secret".into(),
                payload: "{}".into(),
                header: "{}".into(),
                algorithm: crate::request::JwtAlgorithm::HS256,
                header_prefix: "Bearer".into(),
            },
        ] {
            let mut s = spec("https://example.test/");
            s.auth = auth;
            s.headers = vec![kv("aUThorization", "manual-secret", true)];
            let req = built(&s);
            assert_eq!(header_values(&req, "authorization"), vec!["manual-secret"]);
            assert!(snapshot_request(&req, &s, &[])
                .sensitive_header_names
                .iter()
                .any(|n| n.eq_ignore_ascii_case("authorization")));
            s.headers[0].enabled = false;
            assert_ne!(
                header_values(&built(&s), "authorization"),
                vec!["manual-secret"]
            );
        }
    }

    fn built(spec: &RequestSpec) -> reqwest::Request {
        let client = client_for(&spec.settings.resolve()).expect("建 client");
        build_request(&client, spec).expect("组装请求").0
    }

    fn header_values(request: &reqwest::Request, name: &str) -> Vec<String> {
        request
            .headers()
            .get_all(name)
            .iter()
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
            .collect()
    }

    #[test]
    fn snapshot_preserves_secret_and_api_key_provenance() {
        let mut s = spec("https://a.test/users/:id");
        let mut path = kv("id", "a b", true);
        path.kind = ValueKind::Secret;
        let mut query = kv("q", "query-secret", true);
        query.kind = ValueKind::Secret;
        let mut header = kv("X-My-Key", "header-secret", true);
        header.kind = ValueKind::Secret;
        s.path_params = vec![path];
        s.params = vec![query];
        s.headers = vec![header];
        s.auth = AuthConfig::ApiKey {
            key: "X-Custom-Query".into(),
            value: "api-key-secret".into(),
            location: ApiKeyIn::Query,
        };

        let request = built(&s);
        let actual = snapshot_request(&request, &s, &[]);
        assert_eq!(actual.sensitive_path_param_names, vec!["id"]);
        assert_eq!(actual.sensitive_path_values, vec!["a b"]);
        assert_eq!(actual.sensitive_query_names, vec!["q", "X-Custom-Query"]);
        assert_eq!(actual.sensitive_header_names, vec!["X-My-Key"]);

        let public = crate::public::PublicActualRequest::from(&actual);
        let encoded = serde_json::to_string(&public).unwrap();
        for secret in [
            "a b",
            "a%20b",
            "query-secret",
            "header-secret",
            "api-key-secret",
        ] {
            assert!(
                !encoded.contains(secret),
                "公开请求快照泄露了 {secret}: {encoded}"
            );
        }
    }

    #[test]
    fn snapshot_marks_overridden_custom_api_key_header_as_sensitive() {
        let mut s = spec("https://a.test/x");
        s.auth = AuthConfig::ApiKey {
            key: "X-My-Key".into(),
            value: "configured-api-key-secret".into(),
            location: ApiKeyIn::Header,
        };
        // User headers intentionally override the auth-panel value. The custom name must remain
        // sensitive so this replacement value cannot reach a public request snapshot.
        s.headers = vec![kv("X-My-Key", "manual-header-secret", true)];

        let request = built(&s);
        assert_eq!(
            header_values(&request, "x-my-key"),
            vec!["manual-header-secret"]
        );
        let actual = snapshot_request(&request, &s, &[]);
        assert_eq!(actual.sensitive_header_names, vec!["X-My-Key"]);

        let public = crate::public::PublicActualRequest::from(&actual);
        let encoded = serde_json::to_string(&public).unwrap();
        assert_eq!(
            public
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-my-key"))
                .map(|(_, value)| value.as_str()),
            Some(crate::public::REDACTED)
        );
        assert!(
            !encoded.contains("manual-header-secret"),
            "公开请求快照泄露了覆盖后的 API key header: {encoded}"
        );
    }

    #[test]
    fn secret_variables_are_redacted_from_custom_header_query_and_path_snapshot() {
        let secret = "synthetic-variable-secret-7f3a";
        let environment = crate::vars::Environment {
            id: Uuid::new_v4(),
            name: "合成测试".into(),
            host: String::new(),
            variables: vec![crate::vars::EnvironmentVariable {
                id: Uuid::new_v4(),
                key: "token".into(),
                value: secret.into(),
                enabled: true,
                secret: true,
                has_value: true,
                clear_secret: false,
            }],
        };
        let mut spec = spec("https://a.test/users/:id");
        spec.path_params = vec![kv("id", "{{token}}", true)];
        spec.params = vec![kv("trace", "{{token}}", true)];
        spec.headers = vec![kv("X-Correlation", "prefix-{{token}}", true)];
        let resolution = crate::vars::resolve_request_with_scopes(
            &spec,
            Some(&environment),
            &[],
            &[],
            &[],
            &Default::default(),
        )
        .unwrap();
        let request = built(&resolution.spec);
        let actual = snapshot_request(&request, &resolution.spec, &resolution.sensitive_values);
        let public = crate::public::PublicActualRequest::from(&actual);
        let encoded = serde_json::to_string(&public).unwrap();
        assert!(
            !encoded.contains(secret),
            "公开快照泄露了合成密钥：{encoded}"
        );
        assert!(public.url.contains(crate::public::REDACTED));
        assert_eq!(
            public
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-correlation"))
                .map(|(_, value)| value.as_str()),
            Some(crate::public::REDACTED),
        );
    }

    #[test]
    fn api_key_in_query_lands_in_url_not_in_a_header() {
        let mut s = spec("https://a.test/x");
        s.auth = AuthConfig::ApiKey {
            key: "api_key".into(),
            value: "s3cr3t/=".into(),
            location: ApiKeyIn::Query,
        };
        let request = built(&s);
        assert_eq!(request.url().query(), Some("api_key=s3cr3t%2F%3D"));
        // 密钥绝不能同时以同名 header 的形式漏出去
        assert!(header_values(&request, "api_key").is_empty());
    }

    #[test]
    fn api_key_in_query_appends_after_existing_params() {
        let mut s = spec("https://a.test/x?already=1");
        s.params = vec![kv("p", "2", true)];
        s.auth = AuthConfig::ApiKey {
            key: "k".into(),
            value: "v".into(),
            location: ApiKeyIn::Query,
        };
        assert_eq!(
            built(&s).url().as_str(),
            "https://a.test/x?already=1&p=2&k=v"
        );
    }

    #[test]
    fn api_key_rejects_blank_names_and_cookie_injection_without_leaking_values() {
        let client = client_for(&ResolvedSettings::default()).unwrap();
        for (key, value, location) in [
            ("", "private", ApiKeyIn::Header),
            (" ", "private", ApiKeyIn::Query),
            ("sid", "private; admin=true", ApiKeyIn::Cookie),
            ("sid", "private\r\nX-Evil: y", ApiKeyIn::Cookie),
        ] {
            let mut s = spec("https://example.test/");
            s.auth = AuthConfig::ApiKey {
                key: key.into(),
                value: value.into(),
                location,
            };
            let error = build_request(&client, &s).unwrap_err();
            assert!(!serde_json::to_string(&error).unwrap().contains("private"));
        }
    }

    #[test]
    fn api_key_in_header_and_cookie_go_where_asked() {
        let mut s = spec("https://a.test/x");
        s.auth = AuthConfig::ApiKey {
            key: "X-Api-Key".into(),
            value: "v".into(),
            location: ApiKeyIn::Header,
        };
        assert_eq!(header_values(&built(&s), "x-api-key"), vec!["v"]);
        assert_eq!(built(&s).url().query(), None);

        s.auth = AuthConfig::ApiKey {
            key: "sid".into(),
            value: "v".into(),
            location: ApiKeyIn::Cookie,
        };
        assert_eq!(header_values(&built(&s), "cookie"), vec!["sid=v"]);
    }

    #[test]
    fn user_authorization_header_replaces_auth_panel_one() {
        // `RequestBuilder::header` 是 append 不是 insert：两次设 Authorization
        // 会把两个头一起发出去，多数服务端只取第一个 —— 症状是「手写了 token
        // 还是 401」。所以鉴权面板必须给手写的头让位。
        for auth in [
            AuthConfig::Bearer {
                token: "from-panel".into(),
            },
            AuthConfig::Basic {
                username: "u".into(),
                password: "p".into(),
            },
        ] {
            let mut s = spec("https://a.test/x");
            s.auth = auth;
            s.headers = vec![kv("Authorization", "Bearer from-user", true)];
            assert_eq!(
                header_values(&built(&s), "authorization"),
                vec!["Bearer from-user"]
            );
        }
    }

    #[test]
    fn auth_panel_still_applies_when_user_wrote_no_header() {
        let mut s = spec("https://a.test/x");
        s.auth = AuthConfig::Bearer { token: "t".into() };
        assert_eq!(header_values(&built(&s), "authorization"), vec!["Bearer t"]);
    }

    #[test]
    fn user_content_type_replaces_body_derived_one() {
        // 两个 Content-Type 是明确非法的请求，不少服务端直接 400。
        let mut s = spec("https://a.test/x");
        s.method = "POST".into();
        s.body = Body::Json {
            content: "{}".into(),
        };
        s.headers = vec![kv("content-type", "application/vnd.api+json", true)];
        assert_eq!(
            header_values(&built(&s), "content-type"),
            vec!["application/vnd.api+json"]
        );
    }

    #[test]
    fn disabled_user_header_does_not_suppress_auth() {
        // 勾掉的头等于不存在，此时鉴权面板应该照常生效。
        let mut s = spec("https://a.test/x");
        s.auth = AuthConfig::Bearer { token: "t".into() };
        s.headers = vec![kv("Authorization", "Bearer disabled", false)];
        assert_eq!(header_values(&built(&s), "authorization"), vec!["Bearer t"]);
    }

    #[test]
    fn common_headers_are_part_of_the_actual_request() {
        let request = built(&spec("https://a.test/x"));
        assert_eq!(header_values(&request, "accept"), vec!["*/*"]);
        assert_eq!(
            header_values(&request, "user-agent"),
            vec![concat!("Apogee/", env!("CARGO_PKG_VERSION"))]
        );
    }

    #[test]
    fn user_common_headers_replace_defaults() {
        let mut s = spec("https://a.test/x");
        s.headers = vec![
            kv("Accept", "application/json", true),
            kv("User-Agent", "Custom/1.0", true),
        ];
        let request = built(&s);
        assert_eq!(header_values(&request, "accept"), vec!["application/json"]);
        assert_eq!(header_values(&request, "user-agent"), vec!["Custom/1.0"]);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Client 池
// ─────────────────────────────────────────────────────────────────────

/// 分池的键。
///
/// 只有会改变**连接行为**的设置才配得上一个独立的池。超时是 per-request 的
/// （见 `client_for` 里为什么不设 builder 级 timeout），所以不进这个键 ——
/// 否则每换一次超时值就白建一个连接池，把 §4.5 的连接复用直接废掉。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    verify_tls: bool,
    http_version: HttpVersion,
    follow_redirects: bool,
    same_origin_redirects_only: bool,
    max_redirects: u8,
    proxy_url: Option<String>,
}

static POOL: OnceLock<Mutex<HashMap<PoolKey, reqwest::Client>>> = OnceLock::new();

/// Session-local clients share a bounded jar; the provider owns no clients (no Arc cycle).
#[derive(Default)]
pub struct HttpSession {
    pub cookies: Arc<crate::cookies::CookieJar>,
    pool: Mutex<HashMap<PoolKey, reqwest::Client>>,
}

/// 安装 rustls 的进程级加密后端。**在建任何 `Client` 之前必须调用。**
///
/// reqwest 的 `rustls-no-provider` feature 的含义是「provider 由调用方给」：
/// 它在 `ClientBuilder::build()` 里先看 `CryptoProvider::get_default()`，
/// 取不到就直接 `panic!("No provider set")`
/// （reqwest 0.13 `src/async_impl/client.rs::default_rustls_crypto_provider`，
/// 那条 fallback 只认 `aws-lc-rs`）。
///
/// 关键陷阱：**rustls 自身的 `ring` feature 不足以让 reqwest 找到 provider。**
/// `ring` 只让 `rustls::ClientConfig::builder()` 这条路能用
/// `get_default_or_install_from_crate_features()` 自举；reqwest 走的是
/// `builder_with_provider()`，它不会去碰 crate feature 自举那条逻辑。
/// 漏了这一步的症状是：编译通过、命令注册正常、按钮点下去变「等待中」，
/// 然后进程在 `panic = "abort"` 下直接消失 —— 也就是「闪退」。
///
/// 装不上（别处已经装过）不算错误：进程级默认只需要一个，谁先装谁生效。
fn ensure_crypto_provider() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        if rustls::crypto::ring::default_provider()
            .install_default()
            .is_err()
        {
            tracing::debug!("rustls provider 已由别处安装，跳过");
        }
    });
}

/// 取（或建）一个匹配该配置的 `Client`。
///
/// §4.5 要求连接池复用与 DNS 缓存。每次请求新建 `Client` 会把两者都丢掉，
/// 「请求发送开销 < 5ms」直接打穿。
pub(crate) fn client_for(settings: &ResolvedSettings) -> Result<reqwest::Client, AppError> {
    client_for_session(settings, None, false)
}

fn client_for_session(
    settings: &ResolvedSettings,
    session: Option<&HttpSession>,
    same_origin_redirects_only: bool,
) -> Result<reqwest::Client, AppError> {
    ensure_crypto_provider();

    let key = PoolKey {
        verify_tls: settings.verify_tls,
        http_version: settings.http_version,
        follow_redirects: settings.follow_redirects,
        same_origin_redirects_only,
        max_redirects: settings.max_redirects,
        proxy_url: settings.proxy_url.clone(),
    };

    let pool = session.map_or_else(
        || POOL.get_or_init(|| Mutex::new(HashMap::new())),
        |session| &session.pool,
    );
    // 锁只护 HashMap 的查改，不跨越网络调用。`Client` 自身是 Arc 语义，
    // clone 很便宜，所以持锁时间是常数级。
    let mut guard = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(client) = guard.get(&key) {
        return Ok(client.clone());
    }

    let redirect = if settings.follow_redirects {
        let limited = reqwest::redirect::Policy::limited(settings.max_redirects as usize);
        reqwest::redirect::Policy::custom(move |attempt| {
            // reqwest does not strip custom API-key / Secret headers on redirects.
            // Compare origins (including scheme and port), and return the 3xx response
            // before any credential can leave the original origin.
            if same_origin_redirects_only
                && attempt
                    .previous()
                    .first()
                    .is_some_and(|original| original.origin() != attempt.url().origin())
            {
                attempt.stop()
            } else {
                limited.redirect(attempt)
            }
        })
    } else {
        reqwest::redirect::Policy::none()
    };

    let mut builder = reqwest::Client::builder()
        .redirect(redirect)
        // 刻意**不设** builder 级 timeout：那是「整个请求含 body 下载」的总时限，
        // 会让一个 3 分钟的 500MB 正常下载被判超时。超时改为只覆盖「发出请求到
        // 拿到响应头」，在 execute 里用 tokio::time::timeout 实现。
        //
        // `danger_accept_invalid_certs` 只在用户显式关掉校验时开。默认永远是 true
        // （见 `ResolvedSettings::default`）—— 这个开关是给自签证书的内网环境用的，
        // 不能因为「省事」而默认放开。
        .danger_accept_invalid_certs(!settings.verify_tls);
    if let Some(session) = session {
        builder = builder.cookie_provider(session.cookies.clone());
    }

    if settings.proxy_url.as_deref() == Some("direct://") {
        // reqwest otherwise honors HTTP(S)_PROXY environment variables.
        builder = builder.no_proxy();
    } else if let Some(proxy_url) = settings
        .proxy_url
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|error| {
            AppError::new(ErrorKind::Parse, "代理地址无效")
                .detail(error.to_string())
                .hint(Hint::new("检查代理 URL，例如 http://127.0.0.1:8080"))
        })?;
        builder = builder.proxy(proxy);
    }

    builder = match settings.http_version {
        // 只用 HTTP/1.1：不协商升级。某些老网关看到 ALPN 里的 h2 会直接断连。
        HttpVersion::Http1 => builder.http1_only(),
        // 让 ALPN 自己谈。不用 http2_prior_knowledge —— 那会对不支持 h2 的
        // 服务端直接失败，而绝大多数 API 还是 1.1。
        HttpVersion::Http2 => builder,
    };

    let client = builder.build().map_err(|error| {
        AppError::new(ErrorKind::Io, "初始化 HTTP 客户端失败")
            .detail(error.to_string())
            .hint(Hint::new("这通常是 TLS 后端问题，请反馈日志"))
    })?;
    if guard.len() >= 32 {
        if let Some(cold) = guard.keys().next().cloned() {
            guard.remove(&cold);
        }
    }
    guard.insert(key, client.clone());
    Ok(client)
}

// ─────────────────────────────────────────────────────────────────────
// 执行
// ─────────────────────────────────────────────────────────────────────

/// 下载进度。`total` 来自 `Content-Length`，chunked 编码下没有这个头，
/// 所以是 `Option` —— UI 那时该显示「已收 N MB」而不是一个假的百分比。
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub received: u64,
    pub total: Option<u64>,
}

/// 执行结果。
///
/// 取消**不是**错误，所以单独一个变体。混进 `Err` 会逼前端去猜「这个失败
/// 是用户自己点的取消，还是网络真的断了」，而这两者该有完全不同的 UI。
#[derive(Debug)]
pub enum Outcome {
    Done(Box<ResponseMeta>),
    Cancelled,
    Failed {
        error: AppError,
        /// 请求已经组装完成时保留快照，让网络失败仍能查看最终发送内容。
        ///
        /// 实际请求可能包含较大的 Body；单独装箱，避免所有 Outcome 都为该
        /// 失败分支支付同等大小的栈空间。
        actual_request: Box<Option<ActualRequest>>,
    },
}

/// 组装失败时没有“实际请求”；组装之后的网络或下载失败必须带回该快照。
#[derive(Debug)]
struct ExecuteFailure {
    error: AppError,
    // 与 Outcome::Failed 共用装箱快照，避免内联大对象放大 Result 的 Err 分支。
    actual_request: Box<Option<ActualRequest>>,
}

impl From<AppError> for ExecuteFailure {
    fn from(error: AppError) -> Self {
        Self {
            error,
            actual_request: Box::new(None),
        }
    }
}

/// 发一个请求，body 边收边写进 spool。
///
/// `on_progress` 让调用方决定怎么上报 —— src-tauri 转成 Tauri 事件，CLI 可以
/// 画进度条。核心库因此不必知道 Tauri 的存在（apogee-core 的架构约束）。
pub async fn execute(
    id: Uuid,
    spec: &RequestSpec,
    environment: Option<&Environment>,
    spool: &Spool,
    cancel: tokio::sync::oneshot::Receiver<()>,
    on_progress: impl FnMut(Progress),
) -> Outcome {
    execute_with_session(id, spec, environment, spool, cancel, on_progress, None).await
}

pub async fn execute_with_session(
    id: Uuid,
    spec: &RequestSpec,
    environment: Option<&Environment>,
    spool: &Spool,
    cancel: tokio::sync::oneshot::Receiver<()>,
    on_progress: impl FnMut(Progress),
    session: Option<&HttpSession>,
) -> Outcome {
    execute_with_variable_scopes(
        id,
        spec,
        crate::vars::VariableContext {
            environment,
            scopes: &crate::vars::VariableScopes::default(),
        },
        spool,
        cancel,
        on_progress,
        session,
    )
    .await
}

pub async fn execute_with_variable_scopes(
    id: Uuid,
    spec: &RequestSpec,
    variables: crate::vars::VariableContext<'_>,
    spool: &Spool,
    cancel: tokio::sync::oneshot::Receiver<()>,
    on_progress: impl FnMut(Progress),
    session: Option<&HttpSession>,
) -> Outcome {
    match execute_inner(id, spec, variables, spool, cancel, on_progress, session).await {
        Ok(Some(meta)) => Outcome::Done(Box::new(meta)),
        Ok(None) => Outcome::Cancelled,
        Err(failure) => Outcome::Failed {
            error: failure.error,
            actual_request: failure.actual_request,
        },
    }
}

/// `Ok(None)` 表示被取消。用 `Option` 而不是再加一个错误变体，是为了让整条
/// 正常路径继续能用 `?`。
async fn execute_inner(
    id: Uuid,
    spec: &RequestSpec,
    variables: crate::vars::VariableContext<'_>,
    spool: &Spool,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
    on_progress: impl FnMut(Progress),
    session: Option<&HttpSession>,
) -> Result<Option<ResponseMeta>, ExecuteFailure> {
    let crate::vars::VariableContext {
        environment,
        scopes,
    } = variables;
    let prepare_start = Instant::now();
    // 解析在执行层入口完成，保证 URL、参数、Header、Body 和鉴权共享同一份
    // 环境快照。原始 spec 仍保留模板，不会被解析结果覆盖。
    let resolution = crate::vars::resolve_request_with_scopes(
        spec,
        environment,
        &scopes.global,
        &scopes.collection,
        &scopes.folder,
        &scopes.runtime,
    )?;
    let sensitive_values = resolution.sensitive_values;
    let resolved = resolution.spec;
    let mut settings = resolved.settings.resolve();
    // A signature binds method + URI. A redirected request requires a fresh signature;
    // expose 3xx rather than forwarding a stale credential to another URI.
    if matches!(resolved.auth, AuthConfig::OAuth1 { .. }) {
        settings.follow_redirects = false;
    }
    let session = session.filter(|_| resolved.settings.send_cookies.unwrap_or(true));
    let same_origin_redirects_only = matches!(
        resolved.auth,
        AuthConfig::ApiKey {
            location: ApiKeyIn::Header,
            ..
        }
    ) || resolved.headers.iter().any(|header| {
        header.enabled && !header.key.trim().is_empty() && is_sensitive_snapshot_row(header)
    });
    let client = client_for_session(&settings, session, same_origin_redirects_only)?;
    let (request, url) = build_request(&client, &resolved)?;
    let mut actual_request = snapshot_request(&request, &resolved, &sensitive_values);
    if !request.headers().contains_key(reqwest::header::COOKIE) {
        if let Some(value) = session.and_then(|session| {
            reqwest::cookie::CookieStore::cookies(&*session.cookies, request.url())
        }) {
            if let Ok(value) = value.to_str() {
                actual_request.headers.push(("cookie".into(), value.into()));
            }
        }
    }
    let prepare_ms = prepare_start.elapsed().as_secs_f64() * 1000.0;

    let t0 = Instant::now();

    // 超时只覆盖「发出 → 拿到响应头」。理由见 client_for 里那段注释：
    // 把 body 下载算进超时会让正常的大文件下载被误杀。
    let head = tokio::time::timeout(
        std::time::Duration::from_millis(settings.timeout_ms),
        client.execute(request),
    );

    // 取消必须能中断**等待中**的连接。请求最常卡在 connect / TTFB 阶段，
    // 那时一个 chunk 都还没到，只在分块之间查标志位是查不到的。
    let response = tokio::select! {
        biased;
        _ = &mut cancel => return Ok(None),
        result = head => match result {
            Err(_elapsed) => {
                return Err(ExecuteFailure {
                    error: AppError::new(
                        ErrorKind::Timeout,
                        format!("{} ms 内没有收到响应头", settings.timeout_ms),
                    )
                    .detail(format!("URL: {url}"))
                    .hint(Hint::with_action(
                        "调高该请求的超时",
                        "settings.request.timeout",
                    ))
                    .hint(Hint::new("确认服务地址可达、没被代理或防火墙拦住")),
                    actual_request: Box::new(Some(actual_request.clone())),
                })
            }
            Ok(Err(error)) => return Err(ExecuteFailure {
                error: map_reqwest_error(&error, &url),
                actual_request: Box::new(Some(actual_request.clone())),
            }),
            Ok(Ok(response)) => response,
        },
    };

    let ttfb_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let status = response.status();
    let http_version = format!("{:?}", response.version());
    let headers = collect_headers(response.headers());
    let (content_type, charset) = parse_content_type(response.headers());
    let declared_len = response.content_length();

    let streamed = stream_to_spool(id, response, spool, declared_len, cancel, on_progress)
        .await
        .map_err(|error| ExecuteFailure {
            error,
            actual_request: Box::new(Some(actual_request.clone())),
        })?;
    let Some((size_bytes, truncated)) = streamed else {
        return Ok(None);
    };

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(Some(ResponseMeta {
        id,
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or("").to_string(),
        http_version,
        headers,
        size_bytes,
        body_path: spool.path_for(id),
        content_type,
        charset,
        timing: Timing {
            prepare_ms,
            // reqwest 不公开 DNS / TCP / TLS / 请求发送的独立计时，且连接池复用时
            // 这些阶段可能根本不发生。数值保留给未来的自定义连接器；UI 依据标志位
            // 显示“计入 TTFB”，不能把下面的占位 0 冒充真实耗时。
            network_phases_available: false,
            dns_ms: 0.0,
            tcp_ms: 0.0,
            tls_ms: 0.0,
            request_ms: 0.0,
            ttfb_ms,
            download_ms: (total_ms - ttfb_ms).max(0.0),
            total_ms,
        },
        actual_request,
        from_cache: false,
        truncated,
    }))
}

/// 浏览器、HTTP 客户端或协议层惯例生成的 Header。导入 cURL / HAR 后这些值
/// 也会按名称归类为通用 Header，使默认视图只保留业务自定义 Header。
fn is_known_official_header(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "accept-encoding"
            | "accept-language"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "baggage"
            | "cache-control"
            | "connection"
            | "content-length"
            | "content-type"
            | "cookie"
            | "device-memory"
            | "dnt"
            | "downlink"
            | "dpr"
            | "ect"
            | "expect"
            | "host"
            | "if-match"
            | "if-modified-since"
            | "if-none-match"
            | "if-range"
            | "if-unmodified-since"
            | "origin"
            | "pragma"
            | "priority"
            | "purpose"
            | "range"
            | "referer"
            | "requestid"
            | "rtt"
            | "save-data"
            | "sec-gpc"
            | "sentry-trace"
            | "service-worker-navigation-preload"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "upgrade-insecure-requests"
            | "user-agent"
            | "via"
            | "viewport-width"
            | "warning"
            | "width"
            | "x-client-data"
    ) || name.starts_with("sec-ch-")
        || name.starts_with("sec-fetch-")
}

/// 只保存实际会发送的行；输入中的 disabled 行不属于网络请求快照。
fn snapshot_rows(rows: &[KeyValue]) -> Vec<(String, String)> {
    rows.iter()
        .filter(|row| row.enabled && !row.key.trim().is_empty())
        .map(|row| (row.key.clone(), row.value.clone()))
        .collect()
}

fn is_sensitive_snapshot_row(row: &KeyValue) -> bool {
    matches!(row.kind, ValueKind::File | ValueKind::Secret)
        || is_sensitive_name(&row.key)
        || is_sensitive_value(&row.value)
}

fn push_sensitive_name(names: &mut Vec<String>, name: &str) {
    if !name.is_empty()
        && !names
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name))
    {
        names.push(name.to_string());
    }
}

fn snapshot_sensitive_names(rows: &[KeyValue], trim_name: bool) -> Vec<String> {
    let mut names = Vec::new();
    for row in rows
        .iter()
        .filter(|row| row.enabled && !row.key.trim().is_empty() && is_sensitive_snapshot_row(row))
    {
        let name = if trim_name {
            row.key.trim()
        } else {
            row.key.as_str()
        };
        push_sensitive_name(&mut names, name);
    }
    names
}

fn snapshot_sensitive_path_values(rows: &[KeyValue]) -> Vec<String> {
    rows.iter()
        .filter(|row| {
            row.enabled
                && !row.key.trim().is_empty()
                && is_sensitive_snapshot_row(row)
                && !row.value.is_empty()
        })
        .map(|row| row.value.clone())
        .collect()
}

fn has_configured_header(rows: &[KeyValue], name: &str) -> bool {
    rows.iter().any(|row| {
        row.enabled && !row.key.trim().is_empty() && row.key.trim().eq_ignore_ascii_case(name)
    })
}

fn snapshot_request(
    request: &reqwest::Request,
    resolved: &RequestSpec,
    sensitive_values: &[String],
) -> ActualRequest {
    let mut headers = request
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect::<Vec<_>>();

    fn has_header(headers: &[(String, String)], needle: &str) -> bool {
        headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(needle))
    }
    if !has_header(&headers, "host") {
        if let Some(host) = request.url().host_str() {
            let value = request
                .url()
                .port()
                .map(|port| format!("{host}:{port}"))
                .unwrap_or_else(|| host.to_string());
            headers.push(("host".into(), value));
        }
    }
    if !has_header(&headers, "accept") {
        headers.push(("accept".into(), "*/*".into()));
    }

    let body_bytes = request.body().and_then(reqwest::Body::as_bytes);
    if !has_header(&headers, "content-length") {
        if let Some(bytes) = body_bytes {
            headers.push(("content-length".into(), bytes.len().to_string()));
        }
    }
    headers.sort_by(|left, right| left.0.cmp(&right.0));

    let common_header_names = headers
        .iter()
        .map(|(name, _)| name.to_ascii_lowercase())
        .filter(|name| is_known_official_header(name))
        .fold(Vec::new(), |mut names, name| {
            if !names.contains(&name) {
                names.push(name);
            }
            names
        });

    // `as_bytes` 只对内存 body 可用；文件和流式上传仍不会被读入快照。
    let body = body_bytes.map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    let path_params = snapshot_rows(&resolved.path_params);
    let body_params = match &resolved.body {
        Body::FormData { rows } | Body::UrlEncoded { rows } => snapshot_rows(rows),
        Body::Binary { path } => vec![("文件".into(), path.display().to_string())],
        Body::None | Body::Json { .. } | Body::Text { .. } | Body::GraphQl { .. } => Vec::new(),
    };

    let sensitive_path_param_names = snapshot_sensitive_names(&resolved.path_params, false);
    let sensitive_path_values = snapshot_sensitive_path_values(&resolved.path_params);
    let mut sensitive_query_names = snapshot_sensitive_names(&resolved.params, false);
    let mut sensitive_header_names = snapshot_sensitive_names(&resolved.headers, true);

    match &resolved.auth {
        AuthConfig::Basic { .. }
        | AuthConfig::Bearer { .. }
        | AuthConfig::OAuth1 { .. }
        | AuthConfig::OAuth2 { .. }
        | AuthConfig::Jwt { .. } => {
            push_sensitive_name(&mut sensitive_header_names, "authorization");
        }
        AuthConfig::ApiKey { key, location, .. } => match location {
            // A manual header can intentionally override the configured API-key value, but its
            // value is still a credential under the configured custom header name. Record that
            // name regardless of which source ultimately populated the HTTP header.
            ApiKeyIn::Header if !key.trim().is_empty() => {
                push_sensitive_name(&mut sensitive_header_names, key.trim());
            }
            ApiKeyIn::Cookie if !has_configured_header(&resolved.headers, "cookie") => {
                push_sensitive_name(&mut sensitive_header_names, "cookie");
            }
            ApiKeyIn::Query if !key.trim().is_empty() => {
                push_sensitive_name(&mut sensitive_query_names, key);
            }
            _ => {}
        },
        _ => {}
    }

    ActualRequest {
        method: request.method().as_str().to_string(),
        url: request.url().as_str().to_string(),
        path_params,
        common_header_names,
        headers,
        body,
        body_params,
        sensitive_path_param_names,
        sensitive_path_values,
        sensitive_query_names,
        sensitive_header_names,
        sensitive_values: sensitive_values.to_vec(),
    }
}

/// 组装一个 reqwest 请求：URL、方法、鉴权、头、body。
///
/// 独立出来是为了能不联网单测 —— 「密钥去了哪个位置」「头有没有重复」这类问题
/// 靠联网测是测不出来的，而它们恰恰是最容易静默出错的部分。同时返回最终 URL，
/// 调用方的超时/连接错误信息要用它。
fn build_request(
    client: &reqwest::Client,
    spec: &RequestSpec,
) -> Result<(reqwest::Request, String), AppError> {
    let url = build_url(spec)?;
    let method = reqwest::Method::from_bytes(spec.method.trim().as_bytes()).map_err(|_| {
        AppError::new(
            ErrorKind::Parse,
            format!("非法的 HTTP 方法：{}", spec.method),
        )
        .hint(Hint::new("方法名只能含 token 字符，如 GET / POST / PATCH"))
    })?;

    // Header 面板里的显式配置拥有最高优先级：它会覆盖客户端默认 Header，
    // 以及鉴权和 body 自动生成的同名 Header。
    let user_headers: HashSet<String> = spec
        .headers
        .iter()
        .filter(|h| h.enabled && !h.key.trim().is_empty())
        .map(|h| h.key.trim().to_ascii_lowercase())
        .collect();

    let mut request_url = reqwest::Url::parse(&url)
        .map_err(|_| AppError::new(ErrorKind::Parse, "无法解析请求 URL"))?;
    if user_headers.contains("authorization")
        || matches!(
            spec.auth,
            AuthConfig::Basic { .. }
                | AuthConfig::Bearer { .. }
                | AuthConfig::OAuth1 { .. }
                | AuthConfig::OAuth2 { .. }
                | AuthConfig::Jwt { .. }
        )
    {
        // reqwest extracts URL userinfo into a Basic Authorization header at construction.
        // Remove it before that happens, otherwise it bypasses signed auth or appends a
        // second Authorization alongside the explicit header / Basic / Bearer configuration.
        let _ = request_url.set_username("");
        let _ = request_url.set_password(None);
    }
    let mut builder = client.request(method, request_url);

    if !user_headers.contains("accept") {
        builder = builder.header(reqwest::header::ACCEPT, "*/*");
    }
    if !user_headers.contains("user-agent") {
        builder = builder.header(
            reqwest::header::USER_AGENT,
            concat!("Apogee/", env!("CARGO_PKG_VERSION")),
        );
    }

    builder = apply_auth(builder, &spec.auth, &user_headers)?;

    builder = apply_body(builder, &spec.body, &user_headers)?;
    for header in spec
        .headers
        .iter()
        .filter(|h| h.enabled && !h.key.trim().is_empty())
    {
        builder = builder.header(header.key.trim(), &header.value);
    }
    let mut request = builder.build().map_err(|_| {
        AppError::new(
            ErrorKind::Parse,
            "无法组装 HTTP 请求；请检查 URL、Header 和 Body 配置",
        )
    })?;
    crate::auth::apply_signed_auth(&mut request, &spec.auth)?;
    Ok((request, url))
}

fn open_stream(path: &Path) -> Result<(reqwest::Body, u64), AppError> {
    let file = std::fs::File::open(path).map_err(|error| {
        AppError::new(
            ErrorKind::Io,
            format!("无法打开上传文件：{}", path.display()),
        )
        .detail(error.to_string())
        .hint(Hint::new("检查文件路径、权限以及文件是否仍然存在"))
    })?;
    let length = file
        .metadata()
        .map_err(|error| {
            AppError::new(
                ErrorKind::Io,
                format!("无法读取上传文件信息：{}", path.display()),
            )
            .detail(error.to_string())
        })?
        .len();
    let stream = ReaderStream::new(tokio::fs::File::from_std(file));
    Ok((reqwest::Body::wrap_stream(stream), length))
}

fn apply_body(
    mut builder: reqwest::RequestBuilder,
    body: &Body,
    user_headers: &HashSet<String>,
) -> Result<reqwest::RequestBuilder, AppError> {
    match body {
        Body::Binary { path } => {
            if path.as_os_str().is_empty() {
                return Err(AppError::new(ErrorKind::Parse, "Binary body 尚未选择文件")
                    .hint(Hint::new("在 Body 面板填写要上传的本地文件路径")));
            }
            let (stream, length) = open_stream(path)?;
            builder = builder.body(stream);
            if !user_headers.contains("content-length") {
                builder = builder.header(reqwest::header::CONTENT_LENGTH, length);
            }
            Ok(builder)
        }
        Body::FormData { rows } => {
            if user_headers.contains("content-type") {
                return Err(AppError::new(ErrorKind::Parse, "form-data 不能手动设置 Content-Type")
                    .detail("multipart boundary 必须由客户端生成，手写 Content-Type 会导致服务端无法拆分字段。")
                    .hint(Hint::new("禁用 Header 面板中的 Content-Type 后重试")));
            }
            let mut form = reqwest::multipart::Form::new();
            for row in rows
                .iter()
                .filter(|row| row.enabled && !row.key.trim().is_empty())
            {
                match row.kind {
                    crate::model::ValueKind::File => {
                        let path = Path::new(&row.value);
                        let (stream, length) = open_stream(path)?;
                        let file_name = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("upload.bin")
                            .to_string();
                        let part = reqwest::multipart::Part::stream_with_length(stream, length)
                            .file_name(file_name);
                        form = form.part(row.key.clone(), part);
                    }
                    _ => form = form.text(row.key.clone(), row.value.clone()),
                }
            }
            Ok(builder.multipart(form))
        }
        _ => {
            let encoded = encode_body(body)?;
            if let Some(content_type) = encoded.content_type.as_deref() {
                if !user_headers.contains("content-type") {
                    builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
                }
            }
            if !encoded.bytes.is_empty() {
                builder = builder.body(encoded.bytes);
            }
            Ok(builder)
        }
    }
}

/// 把响应体边收边写盘。返回 `None` 表示被取消。
///
/// 用 `chunk().await` 循环而不是 `response.bytes().await`：后者会把整个 body
/// 收进一个 `Vec`，100MB 响应就是 100MB 常驻堆 —— 那正是 §4.3 要避免的。
async fn stream_to_spool(
    id: Uuid,
    mut response: reqwest::Response,
    spool: &Spool,
    declared_len: Option<u64>,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
    mut on_progress: impl FnMut(Progress),
) -> Result<Option<(u64, bool)>, AppError> {
    let mut writer = spool.writer(id).map_err(|error| {
        AppError::new(ErrorKind::Io, "创建响应缓存文件失败")
            .detail(error.to_string())
            .hint(Hint::new("检查临时目录是否可写、磁盘是否已满"))
    })?;
    let mut truncated = false;

    loop {
        let chunk = tokio::select! {
            biased;
            // 取消时直接 return：writer 的 Drop 会清掉 .part 残片
            _ = &mut cancel => return Ok(None),
            next = response.chunk() => next,
        };

        match chunk {
            Ok(Some(bytes)) => {
                // 不设上限的后果是一个无限 chunked 流能把磁盘写满
                if writer.written() + bytes.len() as u64 > MAX_BODY_BYTES {
                    truncated = true;
                    break;
                }
                writer.write(&bytes).map_err(|error| {
                    AppError::new(ErrorKind::Io, "写入响应缓存失败")
                        .detail(error.to_string())
                        .hint(Hint::new("检查磁盘剩余空间"))
                })?;
                on_progress(Progress {
                    received: writer.written(),
                    total: declared_len,
                });
            }
            Ok(None) => break,
            Err(error) => return Err(map_reqwest_error(&error, "响应体读取中断")),
        }
    }

    let size = writer.finish().map_err(|error| {
        AppError::new(ErrorKind::Io, "发布响应缓存失败")
            .detail(error.to_string())
            .hint(Hint::new("检查临时目录权限"))
    })?;
    Ok(Some((size, truncated)))
}

/// 把鉴权配置贴到请求上。
///
/// `Inherit` 在这里等于 `None`：继承链要在执行**之前**解析掉（同 `ResolvedSettings`
/// 的思路）。执行层收到 `Inherit` 说明上游没解析，那就不加头 —— 静默猜一个
/// 上级配置会更糟。
///
/// `user_headers` 是用户在 Header 面板里显式写的头名（小写）。命中的头一律跳过：
/// 手写的头是更强的意图表达。
///
/// **为什么必须显式跳过而不能靠「后写覆盖」**：`RequestBuilder::header` 内部是
/// `HeaderMap::append` 而不是 `insert`。两次设 `Authorization` 的结果是**两个**
/// `Authorization` 头一起发出去，不是后者覆盖前者。多数服务端只取第一个（也就是
/// 鉴权面板那个），少数直接 400 —— 症状是「我明明手写了 token，怎么还是 401」。
fn apply_auth(
    mut builder: reqwest::RequestBuilder,
    auth: &AuthConfig,
    user_headers: &HashSet<String>,
) -> Result<reqwest::RequestBuilder, AppError> {
    let taken = |name: &str| user_headers.contains(name);

    match auth {
        AuthConfig::Inherit | AuthConfig::None => {}
        AuthConfig::Basic { username, password } if !taken("authorization") => {
            builder = builder.basic_auth(username, Some(password));
        }
        AuthConfig::Bearer { token } if !taken("authorization") => {
            builder = builder.bearer_auth(token);
        }
        AuthConfig::ApiKey {
            key,
            value,
            location,
        } => {
            builder = match location {
                ApiKeyIn::Header if !taken(&key.trim().to_ascii_lowercase()) => {
                    if key.trim().is_empty() {
                        return Err(AppError::new(ErrorKind::Parse, "API Key Header 名不能为空"));
                    }
                    builder.header(key.trim(), value.as_str())
                }
                ApiKeyIn::Cookie if !taken("cookie") => {
                    let valid_name = !key.is_empty()
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
                    let valid_value = value.bytes().all(|b| matches!(b, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e));
                    if !valid_name || !valid_value {
                        return Err(AppError::new(
                            ErrorKind::Parse,
                            "API Key Cookie 名或值不合法；请移除空白、分号、引号或控制字符",
                        ));
                    }
                    builder.header(reqwest::header::COOKIE, format!("{key}={value}"))
                }
                // `location: query` 在 `build_url` 里就拼进 URL 了 —— 那里是 query
                // 段唯一的组装点。这里必须是 no-op，否则密钥会同时出现在 URL 和
                // 一个同名 header 上。
                _ => builder,
            };
        }
        // 用户已手写同名头，鉴权面板让位。
        _ => {}
    }
    Ok(builder)
}

/// 收集响应头。
///
/// 用 `Vec` 而不是 `HashMap`：HTTP 允许同名头重复出现，`Set-Cookie` 就是常态。
/// map 会静默丢掉重复项，而「cookie 少了一个」是极难排查的一类问题。
/// 非 UTF-8 的头值做有损转换而不是丢弃 —— 看到乱码好过看不到这个头存在。
fn collect_headers(map: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// 把 `Content-Type` 拆成 MIME 与 charset。
///
/// 分开是因为用途不同：MIME 决定用哪个查看器（JSON 树 / 图片 / 下载），
/// charset 决定怎么解码字节。前端的 `TextDecoder` 需要后者。
fn parse_content_type(map: &reqwest::header::HeaderMap) -> (Option<String>, Option<String>) {
    let Some(raw) = map
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return (None, None);
    };

    let mut parts = raw.split(';');
    let mime = parts
        .next()
        .map(|item| item.trim().to_ascii_lowercase())
        .filter(|item| !item.is_empty());

    let charset = parts.find_map(|part| {
        let (key, value) = part.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = value.trim().trim_matches('"').trim();
        (!value.is_empty()).then(|| value.to_ascii_lowercase())
    });

    (mime, charset)
}

/// 把 reqwest 的底层错误映射成用户能看懂的可操作错误。
///
/// `context` 是出错时正在干什么，会放进 `detail`，帮用户定位：
/// 「在发送请求时连接被拒」跟「在读取响应体时连接断开」是两种排查方向。
fn map_reqwest_error(error: &reqwest::Error, context: &str) -> AppError {
    // 超时这个细分很重要：如果返回泛化的「网络错误」，用户会去排查 DNS/代理/防火墙，
    // 而真正原因是时限太短。
    if error.is_timeout() {
        return AppError::new(ErrorKind::Timeout, "请求超时")
            .detail(format!("{context}：等待超时"))
            .hint(Hint::with_action("调高超时", "settings.request.timeout"));
    }
    if error.is_connect() {
        return AppError::new(ErrorKind::Connect, "无法建立连接")
            .detail(format!("{context}：{}", error))
            .hint(Hint::new("确认服务地址可达、没被代理或防火墙拦住"))
            .hint(Hint::new("检查 URL 的 host 与端口是否正确"));
    }
    if error.is_redirect() {
        return AppError::new(ErrorKind::Http, "重定向循环或过多")
            .detail(format!("{context}：{}", error))
            .hint(Hint::new("检查重定向链是否形成了环"))
            .hint(Hint::with_action(
                "关闭跟随重定向",
                "request.settings.redirect",
            ));
    }

    // 其余统一落进 Http —— dnstype / tls / io / body 的细分等 Tauri 环境
    // 下能拿到 reqwest 的 source chain 再做。
    let hint = if error.is_body() {
        Hint::new("响应体读取被服务端中断，可能是 Content-Length 不匹配")
    } else if error.is_decode() {
        Hint::new("响应体解码失败，尝试关闭 Accept-Encoding: gzip")
    } else {
        Hint::new("检查网络连接、VPN、代理设置")
    };

    AppError::new(ErrorKind::Http, "网络请求失败")
        .detail(format!("{context}：{error}"))
        .hint(hint)
}

//! The page, served to the WebView from the binary over the `streamdeck` custom protocol: no TCP port
//! is opened. Three files and a 404 for anything else, each with a strict Content-Security-Policy (scripts and
//! styles only from these files, images only from them or `data:` for the QR code, nothing fetched or framed).

use http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderValue, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use http::{Method, Request, Response, StatusCode};
use std::borrow::Cow;

pub const SCHEME: &str = "streamdeck";
#[cfg(target_os = "windows")]
pub const START_URL: &str = "http://streamdeck.localhost/";
#[cfg(not(target_os = "windows"))]
pub const START_URL: &str = "streamdeck://localhost/";

pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
                       connect-src 'none'; font-src 'none'; media-src 'none'; object-src 'none'; frame-src 'none'; \
                       base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLE_CSS: &str = include_str!("../assets/style.css");
const APP_JS: &str = include_str!("../assets/app.js");

/// The embedded file at `path`, with its type.
pub fn lookup(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/" | "/index.html" => Some((INDEX_HTML, "text/html; charset=utf-8")),
        "/style.css" => Some((STYLE_CSS, "text/css; charset=utf-8")),
        "/app.js" => Some((APP_JS, "text/javascript; charset=utf-8")),
        _ => None,
    }
}

fn response(
    status: StatusCode,
    mime: &'static str,
    body: &'static [u8],
) -> Response<Cow<'static, [u8]>> {
    let mut r = Response::new(Cow::Borrowed(body));
    *r.status_mut() = status;
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The answer to a request on the custom protocol.
pub fn respond<B>(request: &Request<B>) -> Response<Cow<'static, [u8]>> {
    if request.method() != Method::GET {
        return response(
            StatusCode::METHOD_NOT_ALLOWED,
            "text/plain; charset=utf-8",
            b"method not allowed",
        );
    }
    let uri = request.uri();
    let ours = (uri.scheme_str() == Some(SCHEME) && uri.host() == Some("localhost"))
        || (matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.host() == Some("streamdeck.localhost"));
    match lookup(uri.path()).filter(|_| ours) {
        Some((body, mime)) => response(StatusCode::OK, mime, body.as_bytes()),
        None => response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            b"not found",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(uri: &str) -> Response<Cow<'static, [u8]>> {
        respond(&Request::get(uri).body(()).unwrap())
    }

    #[test]
    fn serves_the_three_files_with_strict_headers() {
        for (uri, mime) in [
            ("streamdeck://localhost/", "text/html; charset=utf-8"),
            (
                "streamdeck://localhost/index.html",
                "text/html; charset=utf-8",
            ),
            (
                "streamdeck://localhost/style.css",
                "text/css; charset=utf-8",
            ),
            (
                "streamdeck://localhost/app.js",
                "text/javascript; charset=utf-8",
            ),
            ("http://streamdeck.localhost/", "text/html; charset=utf-8"),
            (
                "http://streamdeck.localhost/app.js",
                "text/javascript; charset=utf-8",
            ),
            (
                "https://streamdeck.localhost/style.css",
                "text/css; charset=utf-8",
            ),
        ] {
            let r = get(uri);
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            assert_eq!(r.headers()[CONTENT_TYPE], mime);
            assert_eq!(r.headers()[CONTENT_SECURITY_POLICY], CSP);
            assert_eq!(r.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert!(!r.body().is_empty());
        }
    }

    #[test]
    fn everything_else_is_not_found() {
        for uri in [
            "streamdeck://localhost/../Cargo.toml",
            "streamdeck://localhost/%2e%2e/etc/passwd",
            "streamdeck://localhost/devices.json",
            "streamdeck://evil.example/",
            "http://evil.localhost/",
            "https://localhost/",
            "streamdeck://localhost/app.js/x",
        ] {
            let r = get(uri);
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(r.headers()[CONTENT_SECURITY_POLICY], CSP);
        }
        let post = respond(&Request::post("streamdeck://localhost/").body(()).unwrap());
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[test]
    fn the_page_has_no_inline_script_or_style_and_no_inner_html() {
        assert!(CSP.contains("script-src 'self'") && !CSP.contains("unsafe"));
        let html = lookup("/").unwrap().0;
        assert!(html.contains("<script src=\"app.js\" defer></script>"));
        assert_eq!(
            html.matches("<script").count(),
            1,
            "one external script, nothing inline"
        );
        assert!(
            !html.contains("style=\"") && !html.contains("<style"),
            "no inline styles"
        );
        // No inline event handler attribute (` onclick=` and the like).
        let handler = html.match_indices(" on").any(|(i, _)| {
            let rest = &html[i + 3..];
            let name_len = rest.bytes().take_while(u8::is_ascii_lowercase).count();
            name_len > 0 && rest[name_len..].starts_with('=')
        });
        assert!(!handler, "no inline event handlers");
        let js = lookup("/app.js").unwrap().0;
        for banned in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "new Function",
        ] {
            assert!(!js.contains(banned), "app.js uses {banned}");
        }
    }
}

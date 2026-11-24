//! 内嵌前端资源。
//!
//! `index.html` 在编译期通过 `include_str!` 打包进可执行文件，
//! 因此发布时只需要一个二进制文件，不再需要外部的 `static/` 目录。

use warp::Filter;

/// 浏览器客户端页面（编译期嵌入）。
pub const INDEX_HTML: &str = include_str!("../static/index.html");

/// 首页路由：匹配 `/` 与 `/index.html`，直接返回内嵌页面。
pub fn index_route(
) -> impl warp::Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    fn page() -> warp::reply::WithHeader<&'static str> {
        warp::reply::with_header(INDEX_HTML, "content-type", "text/html; charset=utf-8")
    }

    warp::get()
        .and(warp::path::end())
        .map(page)
        .or(warp::get()
            .and(warp::path("index.html").and(warp::path::end()))
            .map(page))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_index_html_embedded_and_complete() {
        // 文件被真正嵌入，且内容完整（包含页面结束标签）
        assert!(INDEX_HTML.len() > 10_000);
        assert!(INDEX_HTML.contains("<!DOCTYPE html>") || INDEX_HTML.contains("<html"));
        assert!(INDEX_HTML.trim_end().ends_with("</html>"));
    }

    #[test]
    fn test_index_html_contains_client_js() {
        // 关键客户端逻辑必须随二进制一起分发
        assert!(INDEX_HTML.contains("RTCPeerConnection"));
        assert!(INDEX_HTML.contains("/webrtc/offer"));
    }
}

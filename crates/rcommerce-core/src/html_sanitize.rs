//! Allowlist HTML sanitising for trusted-markup fields (product
//! descriptions, SEO blocks). Renderers may insert these as raw HTML,
//! so anything saved through the API must be stripped down to a small
//! set of formatting tags and safe link attributes.

use std::sync::LazyLock;

static CLEANER: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    let mut builder = ammonia::Builder::default();
    builder
        .tags(
            [
                "p",
                "br",
                "hr",
                "b",
                "strong",
                "em",
                "i",
                "u",
                "s",
                "ul",
                "ol",
                "li",
                "blockquote",
                "h2",
                "h3",
                "h4",
                "a",
                "span",
            ]
            .into_iter()
            .collect(),
        )
        .generic_attributes(["class", "title"].into_iter().collect())
        .url_schemes(["https", "http", "mailto"].into_iter().collect())
        .strip_comments(true)
        .link_rel(Some("noopener noreferrer nofollow"));
    builder
});

/// Sanitise an optional HTML field; `None` and empty strings pass through
/// unchanged so absent fields stay absent.
pub fn sanitize_opt_html(input: &Option<String>) -> Option<String> {
    input.as_ref().map(|html| {
        if html.is_empty() {
            String::new()
        } else {
            CLEANER.clean(html).to_string()
        }
    })
}

/// Variant for the double-`Option` shape used by update requests, where
/// `Some(None)` clears the field and `Some(Some(v))` sets it.
pub fn sanitize_opt_opt_html(input: &Option<Option<String>>) -> Option<Option<String>> {
    input.as_ref().map(|inner| match inner {
        None => None,
        Some(html) => Some(if html.is_empty() {
            String::new()
        } else {
            CLEANER.clean(html).to_string()
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_allowlisted_formatting() {
        let input = Some(
            "<p>Hello <strong>world</strong> <a href=\"https://example.com/x\">link</a></p>"
                .to_string(),
        );
        let out = sanitize_opt_html(&input).unwrap();
        assert!(out.contains("<strong>world</strong>"));
        assert!(out.contains("href=\"https://example.com/x\""));
    }

    #[test]
    fn strips_script_and_event_handlers() {
        let input = Some(
            "<p onclick=\"alert(1)\">ok</p><script>alert(1)</script><a href=\"javascript:alert(1)\">x</a>"
                .to_string(),
        );
        let out = sanitize_opt_html(&input).unwrap();
        assert!(!out.contains("script"), "got: {out}");
        assert!(!out.contains("onclick"), "got: {out}");
        assert!(!out.contains("javascript:"), "got: {out}");
    }

    #[test]
    fn strips_non_allowlisted_tags_but_keeps_text() {
        let input = Some(
            "<iframe src=\"https://evil\"></iframe><img src=x onerror=alert(1)>keep".to_string(),
        );
        let out = sanitize_opt_html(&input).unwrap();
        assert!(
            !out.contains("iframe") && !out.contains("img"),
            "got: {out}"
        );
        assert!(out.contains("keep"));
    }

    #[test]
    fn none_and_empty_pass_through() {
        assert_eq!(sanitize_opt_html(&None), None);
        assert_eq!(sanitize_opt_html(&Some(String::new())), Some(String::new()));
        assert_eq!(sanitize_opt_opt_html(&Some(None)), Some(None));
    }
}

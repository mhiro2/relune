//! HTML document generation.
//!
//! Embedded viewer scripts are authored in `ts/` and committed as bundled assets in `src/js/`.

use crate::components::{
    build_detail_drawer_html, build_filter_engine_js, build_filter_reset_bar_html,
    build_group_panel_html, build_group_toggle_js, build_highlight_js, build_hover_popover_html,
    build_load_motion_js, build_minimap_js, build_pan_zoom_js, build_relation_card_html,
    build_review_panel_js, build_search_js, build_search_panel_html, build_shortcuts_js,
    build_sidebar_js, build_sidebar_open_html, build_url_state_js, build_viewer_controls_html,
};
use crate::css::{REVIEW_CSS, build_css};
use crate::options::HtmlRenderOptions;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use relune_render_theme::escape_xml_text;
use std::sync::LazyLock;

static FAVICON_DATA_URI: LazyLock<String> = LazyLock::new(|| {
    let encoded = STANDARD.encode(include_bytes!("../assets/favicon.png"));
    format!("data:image/png;base64,{encoded}")
});

/// Escape JSON content for safe embedding in a script tag.
///
/// The HTML parser treats script end tags case-insensitively, so any
/// `</script` sequence must be neutralized regardless of casing (e.g.
/// `</SCRIPT>`, `</Script foo>`) to prevent premature script termination
/// and XSS via metadata. `<!--` and `-->` are also neutralized to avoid
/// HTML comment issues in legacy parsers.
pub fn escape_json_for_script(json: &str) -> String {
    let bytes = json.as_bytes();
    let mut out = String::with_capacity(json.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'<' && matches_ascii_ci(bytes, i + 1, b"/script") {
            // Preserve the original casing of the matched substring and only
            // insert the inert backslash before the slash.
            out.push_str(&json[copy_from..i]);
            out.push_str("<\\");
            out.push_str(&json[i + 1..i + "</script".len()]);
            i += "</script".len();
            copy_from = i;
        } else if b == b'<' && bytes.get(i + 1..i + 4) == Some(b"!--") {
            // Emit a JSON `\uXXXX` escape for `<` so the HTML parser never sees
            // `<!--`, while `JSON.parse` still recovers the original character.
            // The dashes are scanned again so `<!-->` also loses its `-->`.
            out.push_str(&json[copy_from..i]);
            out.push_str("\\u003C");
            i += 1;
            copy_from = i;
        } else if b == b'-' && bytes.get(i + 1..i + 3) == Some(b"->") {
            // Same approach for `-->`: escape `>` so the runtime string is unchanged.
            out.push_str(&json[copy_from..i]);
            out.push_str("--\\u003E");
            i += "-->".len();
            copy_from = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&json[copy_from..]);
    out
}

/// Returns true when `bytes[start..]` starts with `needle` ignoring ASCII case.
fn matches_ascii_ci(bytes: &[u8], start: usize, needle: &[u8]) -> bool {
    bytes
        .get(start..start + needle.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
}

/// Build the complete HTML document.
#[cfg(test)]
pub fn build_html_document(svg: &str, metadata_json: &str, options: &HtmlRenderOptions) -> String {
    build_html_document_with_review(svg, metadata_json, None, options)
}

/// Build the complete HTML document, with a review findings panel when
/// `review_json` carries a review report.
///
/// The panel lives in the explorer sidebar, so it is only shown when
/// search is enabled.
#[allow(clippy::needless_raw_string_hashes)]
#[allow(clippy::too_many_lines)]
pub fn build_html_document_with_review(
    svg: &str,
    metadata_json: &str,
    review_json: Option<&str>,
    options: &HtmlRenderOptions,
) -> String {
    let title = options.title.as_deref().unwrap_or("Relune ERD");
    let review_json = review_json.filter(|_| options.enable_search);

    let mut css = build_css(
        options.theme,
        options.enable_group_toggles,
        options.enable_search,
        options.enable_highlight,
    );
    if review_json.is_some() {
        css.push_str(REVIEW_CSS);
    }
    // Combine all enabled JS modules
    let mut js_parts: Vec<&str> = Vec::new();
    if options.enable_pan_zoom {
        js_parts.push(build_pan_zoom_js());
        js_parts.push(build_minimap_js());
        js_parts.push(build_shortcuts_js());
    }
    if options.enable_group_toggles {
        js_parts.push(build_group_toggle_js());
    }
    if options.enable_search {
        js_parts.push(build_sidebar_js());
        js_parts.push(build_search_js());
        js_parts.push(build_filter_engine_js());
    }
    if options.enable_highlight {
        js_parts.push(build_highlight_js());
    }
    if review_json.is_some() {
        js_parts.push(build_review_panel_js());
    }
    js_parts.push(build_load_motion_js());
    js_parts.push(build_url_state_js());
    let js = if js_parts.is_empty() {
        None
    } else {
        Some(js_parts.join("\n\n"))
    };

    let heading = options
        .title
        .as_deref()
        .map(|heading| format!("<h1>{}</h1>", escape_xml_text(heading)));

    let group_panel = if options.enable_group_toggles && !options.enable_search {
        Some(build_group_panel_html())
    } else {
        None
    };

    let sidebar_open = if options.enable_search {
        Some(build_sidebar_open_html())
    } else {
        None
    };

    let search_panel = if options.enable_search {
        Some(build_search_panel_html(
            options.enable_group_toggles,
            review_json.is_some(),
        ))
    } else {
        None
    };

    let filter_reset_bar = if options.enable_search {
        Some(build_filter_reset_bar_html())
    } else {
        None
    };

    let viewer_controls = if options.enable_pan_zoom {
        Some(build_viewer_controls_html())
    } else {
        None
    };

    let detail_drawer = if options.enable_highlight {
        Some(build_detail_drawer_html())
    } else {
        None
    };

    let hover_popover = if options.enable_highlight {
        Some(build_hover_popover_html())
    } else {
        None
    };

    let relation_card = if options.enable_highlight {
        Some(build_relation_card_html())
    } else {
        None
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>{title}</title>
  <link rel="icon" href="{favicon_data_uri}">
  <style>
{css}
  </style>
</head>
<body>
{heading}
{search_panel}
{sidebar_open}
{filter_reset_bar}
{group_panel}
{hover_popover}
{relation_card}
{detail_drawer}
{viewer_controls}
  <div class="container">
    <div class="viewport" id="viewport">
      <div class="canvas" id="canvas">
{svg}
      </div>
    </div>
  </div>
  <script type="application/json" id="relune-metadata" data-relune-metadata>
{metadata_json}
  </script>{review_data}
{js}
</body>
</html>"#,
        title = escape_xml_text(title),
        favicon_data_uri = FAVICON_DATA_URI.as_str(),
        heading = heading.unwrap_or_default(),
        search_panel = search_panel.unwrap_or_default(),
        sidebar_open = sidebar_open.unwrap_or_default(),
        filter_reset_bar = filter_reset_bar.unwrap_or_default(),
        group_panel = group_panel.unwrap_or_default(),
        hover_popover = hover_popover.unwrap_or_default(),
        relation_card = relation_card.unwrap_or_default(),
        detail_drawer = detail_drawer.unwrap_or_default(),
        viewer_controls = viewer_controls.unwrap_or_default(),
        css = css,
        svg = indent_svg(svg),
        metadata_json = metadata_json,
        review_data = review_json
            .map(|json| format!(
                "\n  <script type=\"application/json\" id=\"relune-review\">\n{json}\n  </script>"
            ))
            .unwrap_or_default(),
        js = js
            .map(|j| format!("\n  <script>\n{j}\n  </script>"))
            .unwrap_or_default()
    )
}

/// Indent SVG content for proper nesting in HTML.
fn indent_svg(svg: &str) -> String {
    let mut indented = String::with_capacity(svg.len().saturating_add(svg.lines().count() * 8));
    for (index, line) in svg.lines().enumerate() {
        if index > 0 {
            indented.push('\n');
        }
        indented.push_str("        ");
        indented.push_str(line.trim_start());
    }
    indented
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Theme;

    #[test]
    fn test_escape_json_for_script() {
        let input = r#"{"test": "</script>"}"#;
        let escaped = escape_json_for_script(input);
        assert_eq!(escaped, r#"{"test": "<\/script>"}"#);
        assert!(!escaped.contains("</script>"));
    }

    #[test]
    fn test_escape_json_for_script_neutralizes_uppercase_end_tag() {
        // HTML parsers treat </SCRIPT> identically to </script>; the escape
        // must catch it to prevent XSS via metadata that contains uppercase
        // or mixed-case script end tags.
        let input = r#"{"name": "</SCRIPT>"}"#;
        let escaped = escape_json_for_script(input);
        assert_eq!(escaped, r#"{"name": "<\/SCRIPT>"}"#);
        assert!(!escaped.to_ascii_lowercase().contains("</script>"));
    }

    #[test]
    fn test_escape_json_for_script_neutralizes_mixed_case_end_tag() {
        let input = r#"{"name": "</Script>"}"#;
        let escaped = escape_json_for_script(input);
        assert_eq!(escaped, r#"{"name": "<\/Script>"}"#);
    }

    #[test]
    fn test_escape_json_for_script_neutralizes_end_tag_with_attribute() {
        // Browsers still terminate the script when </script foo> appears.
        let input = r#"{"name": "</script foo>"}"#;
        let escaped = escape_json_for_script(input);
        assert_eq!(escaped, r#"{"name": "<\/script foo>"}"#);
    }

    #[test]
    fn test_escape_json_preserves_content() {
        let input = r#"{"key": "value", "number": 42}"#;
        let escaped = escape_json_for_script(input);
        assert_eq!(escaped, input);
    }

    #[test]
    fn test_escape_json_preserves_unicode_content() {
        let input = r#"{"name": "テスト", "emoji": "🚀"}"#;
        let escaped = escape_json_for_script(input);
        assert_eq!(escaped, input);
    }

    #[test]
    fn test_escape_json_neutralizes_html_comments() {
        let input = r#"{"a": "<!--", "b": "-->"}"#;
        let escaped = escape_json_for_script(input);
        // The `<` / `>` forms are valid JSON escapes that hide the raw
        // `<` / `>` from the HTML parser; `JSON.parse` decodes them back losslessly.
        assert_eq!(escaped, r#"{"a": "\u003C!--", "b": "--\u003E"}"#);
        // Output must still be parseable by JSON consumers (e.g. the embedded viewer).
        let parsed: serde_json::Value = serde_json::from_str(&escaped).expect("valid JSON");
        assert_eq!(parsed["a"], "<!--");
        assert_eq!(parsed["b"], "-->");
    }

    #[test]
    fn test_escape_json_neutralizes_comment_opener_that_shares_its_closer() {
        // `<!-->` holds both delimiters, sharing the dashes between them.
        let escaped = escape_json_for_script(r#"{"a": "<!-->"}"#);
        assert_eq!(escaped, r#"{"a": "\u003C!--\u003E"}"#);
    }

    #[test]
    fn test_build_html_document_structure() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions::default();

        let html = build_html_document(svg, metadata, &options);

        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<html lang=\"en\">"));
        assert!(html.contains("</html>"));
        assert!(html.contains("<style>"));
        assert!(html.contains("</style>"));
        assert!(html.contains(r#"<link rel="icon" href="data:image/png;base64,"#));
    }

    #[test]
    fn test_build_html_with_title() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            title: Some("Test Title".to_string()),
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(html.contains("<title>Test Title</title>"));
        assert!(html.contains("<h1>Test Title</h1>"));
    }

    #[test]
    fn test_pan_zoom_bundles_follow_the_option() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let viewport_bundles = [
            build_pan_zoom_js(),
            build_minimap_js(),
            build_shortcuts_js(),
        ];

        let enabled = build_html_document(svg, metadata, &HtmlRenderOptions::default());
        for bundle in viewport_bundles {
            assert!(enabled.contains(bundle));
        }

        let disabled = build_html_document(
            svg,
            metadata,
            &HtmlRenderOptions {
                enable_pan_zoom: false,
                ..Default::default()
            },
        );
        for bundle in viewport_bundles {
            assert!(!disabled.contains(bundle));
        }
        // The other viewer modules stay independent of the option.
        assert!(disabled.contains(build_search_js()));
    }

    #[test]
    fn test_css_dark_theme() {
        let css = build_css(Theme::Dark, true, false, false);

        assert!(css.contains("--bg-color: #0c0f1a"));
        assert!(css.contains("color-scheme: dark"));
        assert!(css.contains("--text-color: #e2e8f0"));
    }

    #[test]
    fn test_css_light_theme() {
        let css = build_css(Theme::Light, true, false, false);

        assert!(css.contains("--bg-color: #f7f8fc"));
        assert!(css.contains("color-scheme: light"));
        assert!(css.contains("--text-color: #1e293b"));
    }

    #[test]
    fn test_group_panel_included_when_enabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_group_toggles: true,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        // Groups are a collapsed section, closed until a reader opens it.
        assert!(html.contains(r#"<details class="sidebar-section group-panel" id="group-panel">"#));
        assert!(html.contains(r#"id="show-all-groups""#));
        assert!(html.contains(r#"id="hide-all-groups""#));
        assert!(html.contains(r#"id="group-panel-meta""#));
        assert!(html.contains("buildGroupList"));
    }

    #[test]
    fn test_group_panel_not_included_when_disabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_group_toggles: false,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(!html.contains(r#"id="group-panel""#));
        assert!(!html.contains("buildGroupList"));
        assert!(!html.contains("toggleGroup"));
    }

    #[test]
    fn test_group_panel_css_included_when_enabled() {
        let css = build_css(Theme::Light, true, false, false);

        assert!(css.contains(".group-panel"));
        assert!(css.contains(".group-item"));
        assert!(css.contains(".hidden-by-group"));
    }

    #[test]
    fn test_standalone_group_panel_keeps_section_scrolling() {
        // Without the search sidebar, the floating Groups panel still needs
        // the collapsible section styles that scroll a long group list.
        let css = build_css(Theme::Light, true, false, false);

        assert!(css.contains(".sidebar-section-body {"));
        assert!(css.contains("overflow-y: auto;"));
    }

    #[test]
    fn test_group_panel_css_not_included_when_disabled() {
        let css = build_css(Theme::Light, false, false, false);

        assert!(!css.contains(".group-item input[type=\"checkbox\"]"));
        assert!(!css.contains(".hidden-by-group"));
    }

    #[test]
    fn test_search_panel_included_when_enabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_search: true,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(html.contains(r#"class="search-panel""#));
        assert!(html.contains(r#"id="table-search""#));
        assert!(html.contains(r#"id="object-browser-list""#));
        assert!(html.contains("filter-section"));
        assert!(html.contains("filter-reset-bar"));
        assert!(html.contains("viewer-controls"));
        assert!(html.contains("detail-drawer"));
    }

    #[test]
    fn test_search_panel_not_included_when_disabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_search: false,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(!html.contains(r#"class="search-panel""#));
        assert!(!html.contains(r#"id="table-search""#));
    }

    #[test]
    fn test_search_css_included_when_enabled() {
        let css = build_css(Theme::Light, false, true, false);

        assert!(css.contains(".search-panel"));
        assert!(css.contains(".search-input"));
        assert!(css.contains(".search-clear"));
        assert!(css.contains(".search-results"));
        assert!(css.contains(".dimmed-by-search"));
        assert!(css.contains(".highlighted-by-search"));
        assert!(css.contains(".dimmed-by-edge-filter"));
        assert!(css.contains(".filter-section"));
    }

    #[test]
    fn test_search_css_not_included_when_disabled() {
        let css = build_css(Theme::Light, false, false, false);

        assert!(!css.contains("/* Explorer sidebar styles */"));
        assert!(!css.contains(".search-container"));
        assert!(!css.contains(".dimmed-by-search"));
    }

    #[test]
    fn test_search_panel_html_structure() {
        let html = build_search_panel_html(true, false);

        assert!(html.contains(r#"class="search-panel""#));
        assert!(html.contains(r#"class="search-icon""#));
        assert!(html.contains(r#"class="search-input""#));
        assert!(html.contains(r#"id="table-search""#));
        assert!(html.contains(r#"class="search-clear""#));
        assert!(html.contains(r#"id="search-clear""#));
        assert!(html.contains(r#"class="search-results""#));
        assert!(html.contains(r#"id="search-results""#));
        assert!(html.contains("filter-section"));
        assert!(html.contains("filter-facets"));
        assert!(html.contains(r#"id="object-browser-list""#));
        assert!(html.contains(r#"id="object-browser-count""#));
        assert!(html.contains(r#"id="group-panel""#));
    }

    #[test]
    fn test_search_panel_html_without_groups() {
        let html = build_search_panel_html(false, false);

        assert!(html.contains(r#"class="search-panel""#));
        assert!(html.contains("filter-section"));
        assert!(!html.contains(r#"id="group-panel""#));
    }

    #[test]
    fn test_search_js_included_when_enabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_search: true,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(html.contains("performSearch"));
        assert!(html.contains("debouncedSearch"));
        assert!(html.contains("table-search"));
        assert!(html.contains("search-clear"));
        assert!(html.contains("search-results"));
        assert!(html.contains("filter-section"));
        assert!(html.contains("detail-drawer"));
        assert!(html.contains("minimap"));
        assert!(html.contains("zoom-fit"));
    }

    #[test]
    fn test_build_viewer_controls_html() {
        let html = build_viewer_controls_html();

        assert!(html.contains(r#"id="zoom-in""#));
        assert!(html.contains(r#"id="zoom-out""#));
        assert!(html.contains(r#"id="zoom-level""#));
        assert!(html.contains(r#"id="zoom-fit""#));
        assert!(html.contains(r#"id="minimap-toggle""#));
        assert!(html.contains(r#"aria-pressed="false""#));
        assert!(html.contains(r#"aria-label="Minimap""#));
        assert!(html.contains(r#"aria-controls="minimap-shell""#));
        assert!(html.contains(r#"aria-keyshortcuts="M""#));
        assert!(html.contains(r#"title="Show minimap (M)""#));
        assert!(html.contains(r#"id="minimap-shell""#));
        assert!(html.contains(r#"id="minimap-shell" aria-label="Diagram minimap" hidden"#));
        assert!(html.contains(r#"id="minimap""#));
        // Verify SVG icons replaced text labels
        assert!(html.contains("<svg"));
        assert!(!html.contains(">+</button>"));
        assert!(!html.contains(">-</button>"));
        assert!(!html.contains(">Fit</button>"));
    }

    #[test]
    fn test_build_detail_drawer_html() {
        let html = build_detail_drawer_html();

        assert!(html.contains(r#"id="detail-drawer""#));
        assert!(html.contains(r#"id="detail-title""#));
        assert!(html.contains(r#"id="detail-columns""#));
        assert!(html.contains(r#"id="detail-relations""#));
    }

    #[test]
    fn test_build_hover_popover_html() {
        let html = build_hover_popover_html();

        assert!(html.contains(r#"id="hover-popover""#));
        assert!(html.contains(r#"id="hover-popover-title""#));
        assert!(html.contains(r#"id="hover-popover-metrics""#));
        assert!(html.contains(r#"id="hover-popover-badges""#));
    }

    #[test]
    fn test_build_relation_card_html() {
        let html = build_relation_card_html();

        assert!(html.contains(r#"id="relation-card""#));
        assert!(html.contains(r#"aria-live="polite""#));
        assert!(html.contains(r#"id="relation-card-pairs""#));
        assert!(html.contains(r#"id="relation-card-open-from""#));
        assert!(html.contains(r#"id="relation-card-open-to""#));
    }

    #[test]
    fn test_build_filter_reset_bar_html() {
        let html = build_filter_reset_bar_html();

        assert!(html.contains(r#"id="filter-reset-bar""#));
        assert!(html.contains(r#"id="filter-reset-button""#));
    }

    #[test]
    fn test_search_js_not_included_when_disabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_search: false,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(!html.contains("performSearch"));
        assert!(!html.contains("debouncedSearch"));
    }

    #[test]
    fn test_highlight_css_included_when_enabled() {
        let css = build_css(Theme::Light, false, false, true);

        assert!(css.contains(".hover-popover"));
        assert!(css.contains(".hover-preview-node"));
        assert!(css.contains(".hover-preview-edge"));
        assert!(css.contains(".highlighted-neighbor"));
        assert!(css.contains(".dimmed-by-highlight"));
        assert!(css.contains(".selected-node"));
        assert!(css.contains(".node.selected-node .table-body {"));
        assert!(css.contains("stroke: var(--selection-color);"));
        assert!(css.contains("--selection-color: #4a6285;"));
        assert!(css.contains("transition: stroke 0.3s"));
        // Table highlights are outlines only.
        assert!(!css.contains("rgba(245, 158, 11, 0.48)"));
    }

    #[test]
    fn test_edge_labels_show_only_for_emphasized_lines() {
        let css = build_css(Theme::Dark, false, false, true);

        assert!(css.contains(
            ".canvas svg .edge-label,\n    .canvas svg .edge-label-pill {\n      opacity: 0;"
        ));
        assert!(css.contains(".canvas svg .edge.selected-edge .edge-label,"));
        assert!(css.contains(".canvas svg .edge:hover .edge-label,"));
        assert!(
            css.contains("pointer-events: none;\n    }\n\n    .canvas svg .edge:focus-visible {")
        );
    }

    #[test]
    fn test_highlight_css_not_included_when_disabled() {
        let css = build_css(Theme::Light, false, false, false);

        assert!(!css.contains("/* Neighbor highlight styles */"));
        assert!(!css.contains(".hover-popover"));
        assert!(!css.contains(".dimmed-by-highlight"));
        assert!(!css.contains(".selected-node"));
    }

    #[test]
    fn test_highlight_js_included_when_enabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_highlight: true,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(html.contains("computeNeighborHighlights"));
        assert!(html.contains("computeHoverPreview"));
        assert!(html.contains("createHighlightPainter"));
        assert!(html.contains("renderHoverPopover"));
        assert!(html.contains("hoveredNode"));
        assert!(html.contains("inboundMap"));
        assert!(html.contains("outboundMap"));
        assert!(html.contains(r#"id="hover-popover""#));
    }

    #[test]
    fn test_highlight_js_not_included_when_disabled() {
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            enable_highlight: false,
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        assert!(!html.contains("computeNeighborHighlights"));
        assert!(!html.contains("computeHoverPreview"));
        assert!(!html.contains("clearHighlightClasses"));
        assert!(!html.contains("inboundMap"));
        assert!(!html.contains("outboundMap"));
        assert!(!html.contains(r#"id="hover-popover""#));
    }

    #[test]
    fn test_viewer_chrome_avoids_orange_accents_and_glows() {
        for theme in [Theme::Dark, Theme::Light] {
            let css = build_css(theme, true, true, true);

            assert!(!css.contains("--accent-color"));
            assert!(!css.contains("radial-gradient(circle at top"));
            assert!(css.contains("--selection-faint:"));
        }
    }

    #[test]
    fn test_sidebar_puts_search_and_objects_before_collapsed_sections() {
        let html = build_search_panel_html(true, false);

        let search = html.find(r#"id="table-search""#).unwrap();
        let objects = html.find(r#"id="object-browser-list""#).unwrap();
        let filters = html
            .find(r#"<details class="sidebar-section filter-section" id="filter-section">"#)
            .unwrap();
        let groups = html.find(r#"id="group-panel""#).unwrap();
        assert!(search < objects && objects < filters && filters < groups);
        // Neither section starts open.
        assert!(!html.contains("<details open"));
        assert!(html.contains(r#"id="sidebar-collapse""#));
    }

    #[test]
    fn test_sidebar_open_button_only_with_search() {
        let svg = "<svg></svg>";
        let with_search = build_html_document(svg, "{}", &HtmlRenderOptions::default());
        let without_search = build_html_document(
            svg,
            "{}",
            &HtmlRenderOptions {
                enable_search: false,
                ..Default::default()
            },
        );

        assert!(with_search.contains(r#"id="sidebar-open""#));
        assert!(with_search.contains("relune-sidebar-collapsed"));
        assert!(!without_search.contains(r#"id="sidebar-open""#));
    }

    #[test]
    fn test_filter_reset_bar_shows_only_without_the_sidebar() {
        let css = build_css(Theme::Light, false, true, false);

        assert!(
            css.contains(".search-panel:not([hidden]) ~ .filter-reset-bar {\n      display: none;")
        );
    }

    #[test]
    fn test_render_html_title_escapes_special_chars() {
        let special_title = r#"<img src=x onerror=alert(1)> & "quotes" 'apos'"#;
        let svg = "<svg></svg>";
        let metadata = "{}";
        let options = HtmlRenderOptions {
            title: Some(special_title.to_string()),
            ..Default::default()
        };

        let html = build_html_document(svg, metadata, &options);

        // The raw payload must never appear unescaped
        assert!(!html.contains(special_title));
        // <title> must contain the escaped form
        let escaped = "&lt;img src=x onerror=alert(1)&gt; &amp; &quot;quotes&quot; &#39;apos&#39;";
        assert!(
            html.contains(&format!("<title>{escaped}</title>")),
            "title tag should contain escaped special characters"
        );
        // <h1> heading must also be escaped
        assert!(
            html.contains(&format!("<h1>{escaped}</h1>")),
            "h1 heading should contain escaped special characters"
        );
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use proptest::sample::select;

        /// Splices script end tags and comment delimiters, in any casing,
        /// into text that also carries JSON escapes and arbitrary characters.
        fn hostile_text() -> impl Strategy<Value = String> {
            prop::collection::vec(
                prop_oneof![
                    select(
                        &[
                            "</script",
                            "</SCRIPT>",
                            "</sCrIpT foo>",
                            "<!--",
                            "-->",
                            "--->",
                            "<",
                            "/",
                            "-",
                            ">",
                            "\\",
                            "\"",
                            "\n",
                            "\u{2028}",
                        ][..]
                    )
                    .prop_map(str::to_string),
                    any::<char>().prop_map(String::from),
                ],
                0..16,
            )
            .prop_map(|parts| parts.concat())
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn escaped_json_cannot_leave_the_script_and_parses_back(
                key in hostile_text(),
                value in hostile_text(),
                items in prop::collection::vec(hostile_text(), 0..3),
            ) {
                let original = serde_json::json!({ key: { "value": value, "items": items } });
                let escaped = escape_json_for_script(&serde_json::to_string(&original).unwrap());

                let lowered = escaped.to_ascii_lowercase();
                prop_assert!(!lowered.contains("</script"), "{escaped}");
                prop_assert!(!escaped.contains("<!--"), "{escaped}");
                prop_assert!(!escaped.contains("-->"), "{escaped}");
                let parsed: serde_json::Value = serde_json::from_str(&escaped)
                    .map_err(|error| TestCaseError::fail(format!("{escaped}: {error}")))?;
                prop_assert_eq!(parsed, original);
            }
        }
    }
}

//! Text encoding helpers and Markdown / HTML / plain-text conversion.

use std::fs;
use std::path::Path;

use anyhow::{Result, bail};

use super::formats::stem_of;

/// Decodes text bytes handling UTF-8 BOM, UTF-16 LE/BE BOM, UTF-8, and Windows legacy ANSI fallback.
pub(crate) fn decode_text_bytes(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return rf_win::encoding::decode_text(rest);
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    rf_win::encoding::decode_text(raw)
}

pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            out.push('&');
            continue;
        };
        let ent = &rest[..semi];
        rest = &rest[semi + 1..];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            "nbsp" => out.push(' '),
            n if n.starts_with("#x") || n.starts_with("#X") => {
                if let Some(ch) = u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            n if n.starts_with('#') => {
                if let Some(ch) = n[1..].parse::<u32>().ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            other => {
                out.push('&');
                out.push_str(other);
                out.push(';');
            }
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn convert_text_markup(src: &Path, src_fmt: &str, target_id: &str, dest: &Path) -> Result<()> {
    let raw = fs::read(src)?;
    let text = decode_text_bytes(&raw);
    let title = stem_of(src);
    let out = match (src_fmt, target_id) {
        ("md", "html") => html_page(&title, &markdown_to_html_body(&text)),
        ("md", "txt") => markdown_to_plain_text(&text),
        ("html", "txt") => html_to_plain_text(&text),
        ("html", "md") => html_to_markdown(&text),
        ("txt", "html") => html_page(&title, &format!("<pre>{}</pre>", xml_escape(&text))),
        ("txt", "md") => text,
        _ => bail!("unsupported text conversion: {src_fmt} -> {target_id}"),
    };
    fs::write(dest, out.as_bytes())?;
    Ok(())
}

fn html_page(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:'Microsoft YaHei','PingFang SC','Segoe UI',sans-serif;max-width:860px;margin:2rem auto;line-height:1.7;padding:0 1rem;color:#222}}\
         table{{border-collapse:collapse;margin:1rem 0}}td,th{{border:1px solid #ccc;padding:4px 8px}}\
         pre,code{{background:#f4f3f8;border-radius:4px;font-family:Consolas,monospace}}code{{padding:0.1rem 0.3rem}}\
         pre{{padding:0.8rem 1rem;overflow:auto}}pre code{{padding:0;background:none}}\
         img{{max-width:100%}}blockquote{{margin-left:0;padding-left:1rem;border-left:3px solid #ccc;color:#555}}</style>\n\
         </head>\n<body>\n{body}\n</body>\n</html>\n",
        xml_escape(title)
    )
}

fn render_md_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(end) = s[i + 1..].find('`') {
                out.push_str("<code>");
                out.push_str(&xml_escape(&s[i + 1..i + 1 + end]));
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }
        if s[i..].starts_with("![") {
            if let Some(mid) = s[i + 2..].find("](") {
                let alt = &s[i + 2..i + 2 + mid];
                let rest = &s[i + 2 + mid + 2..];
                if let Some(end) = rest.find(')') {
                    let url = &rest[..end];
                    out.push_str(&format!("<img src=\"{}\" alt=\"{}\">", xml_escape(url), xml_escape(alt)));
                    i += 2 + mid + 2 + end + 1;
                    continue;
                }
            }
        }
        if bytes[i] == b'[' {
            if let Some(mid) = s[i + 1..].find("](") {
                let label = &s[i + 1..i + 1 + mid];
                let rest = &s[i + 1 + mid + 2..];
                if let Some(end) = rest.find(')') {
                    let url = &rest[..end];
                    out.push_str(&format!("<a href=\"{}\">{}</a>", xml_escape(url), render_md_inline(label)));
                    i += 1 + mid + 2 + end + 1;
                    continue;
                }
            }
        }
        if s[i..].starts_with("**") {
            if let Some(end) = s[i + 2..].find("**") {
                out.push_str("<strong>");
                out.push_str(&render_md_inline(&s[i + 2..i + 2 + end]));
                out.push_str("</strong>");
                i += end + 4;
                continue;
            }
        }
        if bytes[i] == b'*' && !s[i..].starts_with("**") {
            if let Some(end) = s[i + 1..].find('*')
                && end > 0
            {
                out.push_str("<em>");
                out.push_str(&render_md_inline(&s[i + 1..i + 1 + end]));
                out.push_str("</em>");
                i += end + 2;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    out
}

fn markdown_to_html_body(md: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut in_ul = false;
    let mut in_ol = false;
    let close_lists = |out: &mut String, ul: &mut bool, ol: &mut bool| {
        if *ul {
            out.push_str("</ul>\n");
            *ul = false;
        }
        if *ol {
            out.push_str("</ol>\n");
            *ol = false;
        }
    };

    for raw_line in md.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            close_lists(&mut out, &mut in_ul, &mut in_ol);
            if in_code {
                out.push_str("</code></pre>\n");
                in_code = false;
            } else {
                out.push_str("<pre><code>");
                in_code = true;
            }
            continue;
        }
        if in_code {
            out.push_str(&xml_escape(line));
            out.push('\n');
            continue;
        }
        if trimmed.is_empty() {
            close_lists(&mut out, &mut in_ul, &mut in_ol);
            continue;
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            close_lists(&mut out, &mut in_ul, &mut in_ol);
            out.push_str("<hr>\n");
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            close_lists(&mut out, &mut in_ul, &mut in_ol);
            out.push_str(&format!("<h{hashes}>{}</h{hashes}>\n", render_md_inline(trimmed[hashes + 1..].trim())));
            continue;
        }
        if let Some(q) = trimmed.strip_prefix("> ") {
            close_lists(&mut out, &mut in_ul, &mut in_ol);
            out.push_str(&format!("<blockquote>{}</blockquote>\n", render_md_inline(q)));
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")).or_else(|| trimmed.strip_prefix("+ ")) {
            if in_ol {
                out.push_str("</ol>\n");
                in_ol = false;
            }
            if !in_ul {
                out.push_str("<ul>\n");
                in_ul = true;
            }
            out.push_str(&format!("<li>{}</li>\n", render_md_inline(item)));
            continue;
        }
        if let Some(dot) = trimmed.find(". ")
            && dot > 0
            && trimmed[..dot].bytes().all(|b| b.is_ascii_digit())
        {
            if in_ul {
                out.push_str("</ul>\n");
                in_ul = false;
            }
            if !in_ol {
                out.push_str("<ol>\n");
                in_ol = true;
            }
            out.push_str(&format!("<li>{}</li>\n", render_md_inline(&trimmed[dot + 2..])));
            continue;
        }
        close_lists(&mut out, &mut in_ul, &mut in_ol);
        out.push_str(&format!("<p>{}</p>\n", render_md_inline(trimmed)));
    }
    if in_code {
        out.push_str("</code></pre>\n");
    }
    close_lists(&mut out, &mut in_ul, &mut in_ol);
    out
}

fn markdown_to_plain_text(md: &str) -> String {
    html_to_plain_text(&markdown_to_html_body(md))
}

fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if lower[i..].starts_with("<script") {
                if let Some(end) = lower[i..].find("</script>") {
                    i += end + 9;
                    continue;
                }
            } else if lower[i..].starts_with("<style") {
                if let Some(end) = lower[i..].find("</style>") {
                    i += end + 8;
                    continue;
                }
            }
            let Some(close) = html[i..].find('>') else { break };
            let tag_inner = lower[i + 1..i + close].trim();
            let tag_name = tag_inner.trim_start_matches('/').split_whitespace().next().unwrap_or("");
            if matches!(tag_name, "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" | "pre" | "hr") {
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
            }
            i += close + 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'<' {
            i += 1;
        }
        out.push_str(&xml_unescape(&html[start..i]));
    }
    let cleaned: Vec<&str> = out.lines().map(|l| l.trim_end()).collect();
    let mut collapsed = String::new();
    let mut blank_run = 0usize;
    for line in cleaned {
        if line.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !collapsed.is_empty() {
                collapsed.push('\n');
            }
        } else {
            blank_run = 0;
            collapsed.push_str(line);
            collapsed.push('\n');
        }
    }
    collapsed
}

fn html_to_markdown(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut link_href: Option<String> = None;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if lower[i..].starts_with("<script") {
                if let Some(end) = lower[i..].find("</script>") {
                    i += end + 9;
                    continue;
                }
            } else if lower[i..].starts_with("<style") {
                if let Some(end) = lower[i..].find("</style>") {
                    i += end + 8;
                    continue;
                }
            } else if lower[i..].starts_with("<head") {
                if let Some(end) = lower[i..].find("</head>") {
                    i += end + 7;
                    continue;
                }
            }
            let Some(close) = html[i..].find('>') else { break };
            let raw_tag = &html[i + 1..i + close];
            let lower_tag = raw_tag.trim().to_ascii_lowercase();
            let closing = lower_tag.starts_with('/');
            let name = lower_tag.trim_start_matches('/').split_whitespace().next().unwrap_or("");
            match (closing, name) {
                (false, "h1") => out.push_str("\n# "),
                (false, "h2") => out.push_str("\n## "),
                (false, "h3") => out.push_str("\n### "),
                (false, "h4") => out.push_str("\n#### "),
                (false, "h5") => out.push_str("\n##### "),
                (false, "h6") => out.push_str("\n###### "),
                (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "blockquote") => out.push_str("\n\n"),
                (false, "li") => out.push_str("- "),
                (true, "li") | (false, "br") => out.push('\n'),
                (false, "blockquote") => out.push_str("\n> "),
                (false, "hr") => out.push_str("\n---\n"),
                (false, "strong" | "b") | (true, "strong" | "b") => out.push_str("**"),
                (false, "em" | "i") | (true, "em" | "i") => out.push('*'),
                (false, "code") | (true, "code") => out.push('`'),
                (false, "pre") | (true, "pre") => out.push_str("\n```\n"),
                (false, "a") => {
                    if let Some(href_pos) = lower_tag.find("href=") {
                        let after = raw_tag.trim()[href_pos + 5..].trim_start();
                        let href = if let Some(rest) = after.strip_prefix('"') {
                            rest.split('"').next().unwrap_or("")
                        } else if let Some(rest) = after.strip_prefix('\'') {
                            rest.split('\'').next().unwrap_or("")
                        } else {
                            after.split_whitespace().next().unwrap_or("")
                        };
                        if !href.is_empty() {
                            link_href = Some(xml_unescape(href));
                            out.push('[');
                        }
                    }
                }
                (true, "a") => {
                    if let Some(href) = link_href.take() {
                        out.push_str(&format!("]({href})"));
                    }
                }
                _ => {}
            }
            i += close + 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'<' {
            i += 1;
        }
        out.push_str(&xml_unescape(&html[start..i]));
    }
    let mut cleaned = String::new();
    let mut blanks = 0usize;
    for line in out.lines() {
        let t = line.trim_end();
        if t.is_empty() {
            blanks += 1;
            if blanks <= 1 && !cleaned.is_empty() {
                cleaned.push('\n');
            }
        } else {
            blanks = 0;
            cleaned.push_str(t);
            cleaned.push('\n');
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::super::formats::*;
    use super::super::{TempDirGuard, convert_file};
    use super::*;

    #[test]
    fn converts_markdown_and_html() {
        let dir = TempDirGuard::new("rf-conv-test-text").unwrap();
        let md_path = dir.path().join("notes.md");
        fs::write(&md_path, "# Hello\n\nThis is **bold** and a [link](https://example.com).\n\n- Item 1\n- Item 2\n").unwrap();
        let cancel = AtomicBool::new(false);

        let html = convert_file(&md_path, "md", T_HTML, &cancel).unwrap();
        let html_str = fs::read_to_string(&html[0]).unwrap();
        assert!(html_str.contains("<h1>Hello</h1>"));
        assert!(html_str.contains("<strong>bold</strong>"));
        assert!(html_str.contains("<a href=\"https://example.com\">link</a>"));

        let txt = convert_file(&html[0], "html", T_TXT, &cancel).unwrap();
        let txt_str = fs::read_to_string(&txt[0]).unwrap();
        assert!(txt_str.contains("Hello") && txt_str.contains("bold") && !txt_str.contains("<h1>"));

        let md2 = convert_file(&html[0], "html", T_MD, &cancel).unwrap();
        let md2_str = fs::read_to_string(&md2[0]).unwrap();
        assert!(md2_str.contains("# Hello") && md2_str.contains("[link](https://example.com)"));
    }
}

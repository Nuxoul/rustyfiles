//! Structured data conversion across JSON, JSONL, YAML, TOML, XML, CSV, and TSV.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Result, bail};

use super::text::{decode_text_bytes, xml_escape, xml_unescape};

#[derive(Clone, Debug, PartialEq)]
enum DataNode {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<DataNode>),
    Object(Vec<(String, DataNode)>),
}

pub(crate) fn convert_data(src: &Path, src_fmt: &str, target_id: &str, dest: &Path) -> Result<()> {
    let raw = fs::read(src)?;
    let text = decode_text_bytes(&raw);
    let node = match src_fmt {
        "json" => parse_json(&text)?,
        "jsonl" => parse_jsonl(&text)?,
        "toml" => parse_toml(&text)?,
        "yaml" => parse_yaml(&text)?,
        "csv" => parse_delimited(&text, b','),
        "tsv" => parse_delimited(&text, b'\t'),
        "xml" => parse_xml(&text)?,
        _ => bail!("unsupported data input: {src_fmt}"),
    };
    let rendered = match target_id {
        "json" => write_json(&node)?,
        "jsonl" => write_jsonl(&node)?,
        "toml" => write_toml(&node)?,
        "yaml" => write_yaml(&node),
        "csv" => format!("\u{FEFF}{}", write_delimited(&node, ',')),
        "tsv" => write_delimited(&node, '\t'),
        "xml" => write_xml(&node),
        _ => bail!("unsupported data target: {target_id}"),
    };
    fs::write(dest, rendered.as_bytes())?;
    Ok(())
}

fn from_json_value(v: serde_json::Value) -> DataNode {
    match v {
        serde_json::Value::Null => DataNode::Null,
        serde_json::Value::Bool(b) => DataNode::Bool(b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                DataNode::Int(i)
            } else {
                DataNode::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => DataNode::Str(s),
        serde_json::Value::Array(a) => DataNode::Array(a.into_iter().map(from_json_value).collect()),
        serde_json::Value::Object(m) => DataNode::Object(m.into_iter().map(|(k, v)| (k, from_json_value(v))).collect()),
    }
}

fn to_json_value(n: &DataNode) -> serde_json::Value {
    match n {
        DataNode::Null => serde_json::Value::Null,
        DataNode::Bool(b) => serde_json::Value::Bool(*b),
        DataNode::Int(i) => serde_json::Value::Number((*i).into()),
        DataNode::Float(f) => serde_json::Number::from_f64(*f).map(serde_json::Value::Number).unwrap_or(serde_json::Value::Null),
        DataNode::Str(s) => serde_json::Value::String(s.clone()),
        DataNode::Array(a) => serde_json::Value::Array(a.iter().map(to_json_value).collect()),
        DataNode::Object(entries) => {
            let mut map = serde_json::Map::new();
            for (k, v) in entries {
                map.insert(k.clone(), to_json_value(v));
            }
            serde_json::Value::Object(map)
        }
    }
}

fn parse_json(text: &str) -> Result<DataNode> {
    let v: serde_json::Value = serde_json::from_str(text)?;
    Ok(from_json_value(v))
}

fn write_json(node: &DataNode) -> Result<String> {
    Ok(format!("{}\n", serde_json::to_string_pretty(&to_json_value(node))?))
}

fn parse_jsonl(text: &str) -> Result<DataNode> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            rows.push(parse_json(trimmed)?);
        }
    }
    Ok(DataNode::Array(rows))
}

fn write_jsonl(node: &DataNode) -> Result<String> {
    let mut out = String::new();
    match node {
        DataNode::Array(items) => {
            for item in items {
                out.push_str(&serde_json::to_string(&to_json_value(item))?);
                out.push('\n');
            }
        }
        other => {
            out.push_str(&serde_json::to_string(&to_json_value(other))?);
            out.push('\n');
        }
    }
    Ok(out)
}

fn from_toml_value(v: toml::Value) -> DataNode {
    match v {
        toml::Value::String(s) => DataNode::Str(s),
        toml::Value::Integer(i) => DataNode::Int(i),
        toml::Value::Float(f) => DataNode::Float(f),
        toml::Value::Boolean(b) => DataNode::Bool(b),
        toml::Value::Datetime(d) => DataNode::Str(d.to_string()),
        toml::Value::Array(a) => DataNode::Array(a.into_iter().map(from_toml_value).collect()),
        toml::Value::Table(t) => DataNode::Object(t.into_iter().map(|(k, v)| (k, from_toml_value(v))).collect()),
    }
}

fn to_toml_value(n: &DataNode) -> toml::Value {
    match n {
        DataNode::Null => toml::Value::String(String::new()),
        DataNode::Bool(b) => toml::Value::Boolean(*b),
        DataNode::Int(i) => toml::Value::Integer(*i),
        DataNode::Float(f) => toml::Value::Float(*f),
        DataNode::Str(s) => toml::Value::String(s.clone()),
        DataNode::Array(a) => toml::Value::Array(a.iter().map(to_toml_value).collect()),
        DataNode::Object(entries) => {
            let mut table = toml::map::Map::new();
            for (k, v) in entries {
                if !matches!(v, DataNode::Null) {
                    table.insert(k.clone(), to_toml_value(v));
                }
            }
            toml::Value::Table(table)
        }
    }
}

fn parse_toml(text: &str) -> Result<DataNode> {
    let v: toml::Value = toml::from_str(text)?;
    Ok(from_toml_value(v))
}

fn write_toml(node: &DataNode) -> Result<String> {
    let root = match node {
        DataNode::Object(_) => to_toml_value(node),
        other => {
            let mut t = toml::map::Map::new();
            t.insert("items".to_string(), to_toml_value(other));
            toml::Value::Table(t)
        }
    };
    Ok(toml::to_string_pretty(&root)?)
}

fn parse_scalar(raw: &str) -> DataNode {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("null") || s == "~" {
        return DataNode::Null;
    }
    if s.eq_ignore_ascii_case("true") {
        return DataNode::Bool(true);
    }
    if s.eq_ignore_ascii_case("false") {
        return DataNode::Bool(false);
    }
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        if s.starts_with('"') {
            if let Ok(unescaped) = serde_json::from_str::<String>(s) {
                return DataNode::Str(unescaped);
            }
        }
        let inner = &s[1..s.len() - 1];
        return DataNode::Str(inner.replace("''", "'"));
    }
    if let Ok(i) = s.parse::<i64>() {
        return DataNode::Int(i);
    }
    if let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        return DataNode::Float(f);
    }
    if (s.starts_with('[') && s.ends_with(']')) || (s.starts_with('{') && s.ends_with('}')) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
            return from_json_value(v);
        }
    }
    DataNode::Str(s.to_string())
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single && (i == 0 || bytes[i - 1] != b'\\') => in_double = !in_double,
            b'#' if !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return line[..i].trim_end();
            }
            _ => {}
        }
    }
    line.trim_end()
}

fn split_yaml_key_val(s: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single && (i == 0 || bytes[i - 1] != b'\\') => in_double = !in_double,
            b':' if !in_single && !in_double => {
                let next_ok = i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace();
                if next_ok {
                    return Some((s[..i].trim(), s[i + 1..].trim()));
                }
            }
            _ => {}
        }
    }
    None
}

fn unquote_key(k: &str) -> String {
    match parse_scalar(k) {
        DataNode::Str(s) => s,
        _ => k.trim().to_string(),
    }
}

fn parse_yaml(text: &str) -> Result<DataNode> {
    let lines: Vec<(usize, String)> = text
        .lines()
        .filter_map(|raw| {
            let cleaned = strip_yaml_comment(raw);
            let trimmed = cleaned.trim();
            if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
                return None;
            }
            let indent = cleaned.bytes().take_while(|&b| b == b' ').count();
            Some((indent, trimmed.to_string()))
        })
        .collect();
    if lines.is_empty() {
        return Ok(DataNode::Object(Vec::new()));
    }
    let mut idx = 0usize;
    Ok(parse_yaml_block(&lines, &mut idx, lines[0].0))
}

fn parse_yaml_block(lines: &[(usize, String)], idx: &mut usize, base_indent: usize) -> DataNode {
    if *idx >= lines.len() {
        return DataNode::Null;
    }
    if lines[*idx].1.starts_with("- ") || lines[*idx].1 == "-" {
        let mut items = Vec::new();
        while *idx < lines.len() && lines[*idx].0 == base_indent && (lines[*idx].1.starts_with("- ") || lines[*idx].1 == "-") {
            let rest = lines[*idx].1.strip_prefix('-').unwrap_or("").trim().to_string();
            *idx += 1;
            if rest.is_empty() {
                if *idx < lines.len() && lines[*idx].0 > base_indent {
                    let next_indent = lines[*idx].0;
                    items.push(parse_yaml_block(lines, idx, next_indent));
                } else {
                    items.push(DataNode::Null);
                }
            } else if let Some((k, v)) = split_yaml_key_val(&rest) {
                let mut obj = Vec::new();
                let val = if v.is_empty() {
                    if *idx < lines.len() && lines[*idx].0 > base_indent + 2 {
                        let next_indent = lines[*idx].0;
                        parse_yaml_block(lines, idx, next_indent)
                    } else {
                        DataNode::Null
                    }
                } else {
                    parse_scalar(v)
                };
                obj.push((unquote_key(k), val));
                if *idx < lines.len() && lines[*idx].0 > base_indent {
                    let sub_indent = lines[*idx].0;
                    if let DataNode::Object(more) = parse_yaml_block(lines, idx, sub_indent) {
                        obj.extend(more);
                    }
                }
                items.push(DataNode::Object(obj));
            } else {
                items.push(parse_scalar(&rest));
            }
        }
        return DataNode::Array(items);
    }

    if split_yaml_key_val(&lines[*idx].1).is_some() {
        let mut entries = Vec::new();
        while *idx < lines.len() && lines[*idx].0 == base_indent {
            let line = lines[*idx].1.clone();
            let Some((k, v)) = split_yaml_key_val(&line) else { break };
            let key = unquote_key(k);
            let val_str = v.to_string();
            *idx += 1;
            let val = if val_str.is_empty() {
                if *idx < lines.len() && lines[*idx].0 > base_indent {
                    let next_indent = lines[*idx].0;
                    parse_yaml_block(lines, idx, next_indent)
                } else {
                    DataNode::Null
                }
            } else {
                parse_scalar(&val_str)
            };
            entries.push((key, val));
        }
        return DataNode::Object(entries);
    }

    let val = parse_scalar(&lines[*idx].1);
    *idx += 1;
    val
}

fn yaml_scalar(s: &str) -> String {
    let needs_quote = s.is_empty()
        || s.starts_with(' ')
        || s.ends_with(' ')
        || s.contains('\n')
        || s.contains('\r')
        || s.contains(": ")
        || s.contains(" #")
        || s.starts_with(['-', '?', ':', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`'])
        || matches!(s.to_ascii_lowercase().as_str(), "true" | "false" | "null" | "~" | "yes" | "no")
        || s.parse::<f64>().is_ok();
    if needs_quote {
        serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
    } else {
        s.to_string()
    }
}

fn write_yaml(node: &DataNode) -> String {
    let mut out = String::new();
    write_yaml_node(node, 0, &mut out);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn write_yaml_node(node: &DataNode, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match node {
        DataNode::Null => out.push_str("null"),
        DataNode::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        DataNode::Int(i) => out.push_str(&i.to_string()),
        DataNode::Float(f) => out.push_str(&f.to_string()),
        DataNode::Str(s) => out.push_str(&yaml_scalar(s)),
        DataNode::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                out.push_str(&pad);
                match item {
                    DataNode::Array(sub) if !sub.is_empty() => {
                        out.push_str("-\n");
                        write_yaml_node(item, indent + 2, out);
                    }
                    DataNode::Object(sub) if !sub.is_empty() => {
                        out.push_str("- ");
                        for (j, (k, v)) in sub.iter().enumerate() {
                            if j > 0 {
                                out.push('\n');
                                out.push_str(&" ".repeat(indent + 2));
                            }
                            out.push_str(&yaml_scalar(k));
                            match v {
                                DataNode::Array(a) if !a.is_empty() => {
                                    out.push_str(":\n");
                                    write_yaml_node(v, indent + 4, out);
                                }
                                DataNode::Object(o) if !o.is_empty() => {
                                    out.push_str(":\n");
                                    write_yaml_node(v, indent + 4, out);
                                }
                                _ => {
                                    out.push_str(": ");
                                    write_yaml_node(v, indent + 4, out);
                                }
                            }
                        }
                    }
                    _ => {
                        out.push_str("- ");
                        write_yaml_node(item, indent + 2, out);
                    }
                }
            }
        }
        DataNode::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                out.push_str(&pad);
                out.push_str(&yaml_scalar(k));
                match v {
                    DataNode::Array(a) if !a.is_empty() => {
                        out.push_str(":\n");
                        write_yaml_node(v, indent + 2, out);
                    }
                    DataNode::Object(o) if !o.is_empty() => {
                        out.push_str(":\n");
                        write_yaml_node(v, indent + 2, out);
                    }
                    _ => {
                        out.push_str(": ");
                        write_yaml_node(v, indent + 2, out);
                    }
                }
            }
        }
    }
}

fn parse_delimited(text: &str, delim: u8) -> DataNode {
    let rows = parse_delimited_rows(text, delim);
    if rows.is_empty() {
        return DataNode::Array(Vec::new());
    }
    let headers = &rows[0];
    if rows.len() == 1 {
        let obj = headers
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("col{}", i + 1), DataNode::Str(v.clone())))
            .collect();
        return DataNode::Array(vec![DataNode::Object(obj)]);
    }
    let mut out = Vec::with_capacity(rows.len() - 1);
    for row in &rows[1..] {
        if row.iter().all(|c| c.is_empty()) {
            continue;
        }
        let mut obj = Vec::with_capacity(headers.len());
        for (i, h) in headers.iter().enumerate() {
            let key = if h.trim().is_empty() { format!("col{}", i + 1) } else { h.clone() };
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            obj.push((key, parse_csv_cell(cell)));
        }
        out.push(DataNode::Object(obj));
    }
    DataNode::Array(out)
}

fn parse_csv_cell(s: &str) -> DataNode {
    let t = s.trim();
    if t.is_empty() {
        return DataNode::Str(String::new());
    }
    if t.eq_ignore_ascii_case("true") {
        return DataNode::Bool(true);
    }
    if t.eq_ignore_ascii_case("false") {
        return DataNode::Bool(false);
    }
    if let Ok(i) = t.parse::<i64>() {
        return DataNode::Int(i);
    }
    if let Ok(f) = t.parse::<f64>()
        && f.is_finite()
    {
        return DataNode::Float(f);
    }
    DataNode::Str(s.to_string())
}

fn parse_delimited_rows(text: &str, delim: u8) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    let dch = delim as char;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else if c == '"' && field.is_empty() {
            in_quotes = true;
        } else if c == dch {
            row.push(std::mem::take(&mut field));
        } else if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
        } else if c == '\n' {
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
        } else {
            field.push(c);
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn cell_to_string(n: &DataNode) -> String {
    match n {
        DataNode::Null => String::new(),
        DataNode::Bool(b) => b.to_string(),
        DataNode::Int(i) => i.to_string(),
        DataNode::Float(f) => f.to_string(),
        DataNode::Str(s) => s.clone(),
        DataNode::Array(_) | DataNode::Object(_) => serde_json::to_string(&to_json_value(n)).unwrap_or_default(),
    }
}

fn escape_delimited_cell(s: &str, delim: char) -> String {
    if s.contains(delim) || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn write_delimited(node: &DataNode, delim: char) -> String {
    let rows_src: Vec<&DataNode> = match node {
        DataNode::Array(items) => items.iter().collect(),
        DataNode::Object(entries) if entries.len() == 1 => match &entries[0].1 {
            DataNode::Array(items) => items.iter().collect(),
            _ => vec![node],
        },
        other => vec![other],
    };

    let mut headers: Vec<String> = Vec::new();
    let mut header_set: HashSet<String> = HashSet::new();
    let mut any_object = false;
    for r in &rows_src {
        if let DataNode::Object(entries) = r {
            any_object = true;
            for (k, _) in entries {
                if header_set.insert(k.clone()) {
                    headers.push(k.clone());
                }
            }
        }
    }
    let mut out = String::new();
    if any_object {
        out.push_str(&headers.iter().map(|h| escape_delimited_cell(h, delim)).collect::<Vec<_>>().join(&delim.to_string()));
        out.push('\n');
        for r in rows_src {
            let map: BTreeMap<&str, &DataNode> = match r {
                DataNode::Object(entries) => entries.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => BTreeMap::new(),
            };
            let line: Vec<String> = headers
                .iter()
                .map(|h| {
                    let s = map.get(h.as_str()).map(|v| cell_to_string(v)).unwrap_or_default();
                    escape_delimited_cell(&s, delim)
                })
                .collect();
            out.push_str(&line.join(&delim.to_string()));
            out.push('\n');
        }
    } else {
        out.push_str("value\n");
        for r in rows_src {
            out.push_str(&escape_delimited_cell(&cell_to_string(r), delim));
            out.push('\n');
        }
    }
    out
}

fn sanitize_xml_tag(name: &str) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        let ok = if i == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')
        };
        out.push(if ok { ch } else { '_' });
    }
    if out.is_empty() { "item".to_string() } else { out }
}

fn parse_xml(text: &str) -> Result<DataNode> {
    let mut pos = 0usize;
    let bytes = text.as_bytes();
    skip_xml_prolog(text, bytes, &mut pos);
    let Some((tag, node)) = parse_xml_element(text, bytes, &mut pos)? else {
        bail!("invalid XML: no root element");
    };
    Ok(DataNode::Object(vec![(tag, node)]))
}

fn skip_xml_prolog(text: &str, bytes: &[u8], pos: &mut usize) {
    loop {
        while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if text[*pos..].starts_with("<?") {
            if let Some(end) = text[*pos..].find("?>") {
                *pos += end + 2;
                continue;
            }
        } else if text[*pos..].starts_with("<!--") {
            if let Some(end) = text[*pos..].find("-->") {
                *pos += end + 3;
                continue;
            }
        } else if text[*pos..].starts_with("<!DOCTYPE") {
            if let Some(end) = text[*pos..].find('>') {
                *pos += end + 1;
                continue;
            }
        }
        break;
    }
}

fn parse_xml_element(text: &str, bytes: &[u8], pos: &mut usize) -> Result<Option<(String, DataNode)>> {
    skip_xml_prolog(text, bytes, pos);
    if *pos >= bytes.len() || bytes[*pos] != b'<' || text[*pos..].starts_with("</") {
        return Ok(None);
    }
    *pos += 1;
    let name_start = *pos;
    while *pos < bytes.len() && !bytes[*pos].is_ascii_whitespace() && bytes[*pos] != b'>' && bytes[*pos] != b'/' {
        *pos += 1;
    }
    let tag = text[name_start..*pos].to_string();
    if tag.is_empty() {
        bail!("invalid XML tag");
    }
    let mut attrs: Vec<(String, DataNode)> = Vec::new();
    let mut self_closing = false;
    loop {
        while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if *pos >= bytes.len() {
            bail!("unterminated XML start tag <{tag}>");
        }
        if text[*pos..].starts_with("/>") {
            *pos += 2;
            self_closing = true;
            break;
        }
        if bytes[*pos] == b'>' {
            *pos += 1;
            break;
        }
        let a_start = *pos;
        while *pos < bytes.len() && !bytes[*pos].is_ascii_whitespace() && bytes[*pos] != b'=' && bytes[*pos] != b'>' && bytes[*pos] != b'/' {
            *pos += 1;
        }
        let attr_name = text[a_start..*pos].to_string();
        while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if *pos < bytes.len() && bytes[*pos] == b'=' {
            *pos += 1;
            while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
                *pos += 1;
            }
            if *pos < bytes.len() && (bytes[*pos] == b'"' || bytes[*pos] == b'\'') {
                let q = bytes[*pos];
                *pos += 1;
                let v_start = *pos;
                while *pos < bytes.len() && bytes[*pos] != q {
                    *pos += 1;
                }
                let val = xml_unescape(&text[v_start..*pos]);
                if *pos < bytes.len() {
                    *pos += 1;
                }
                if !attr_name.is_empty() {
                    attrs.push((format!("@{attr_name}"), parse_csv_cell(&val)));
                }
            }
        }
    }
    if self_closing {
        let node = if attrs.is_empty() { DataNode::Null } else { DataNode::Object(attrs) };
        return Ok(Some((tag, node)));
    }

    let mut children: Vec<(String, DataNode)> = Vec::new();
    let mut text_buf = String::new();
    loop {
        if *pos >= bytes.len() {
            break;
        }
        if text[*pos..].starts_with("</") {
            if let Some(end) = text[*pos..].find('>') {
                *pos += end + 1;
            } else {
                *pos = bytes.len();
            }
            break;
        }
        if text[*pos..].starts_with("<![CDATA[") {
            *pos += 9;
            if let Some(end) = text[*pos..].find("]]>") {
                text_buf.push_str(&text[*pos..*pos + end]);
                *pos += end + 3;
            }
            continue;
        }
        if text[*pos..].starts_with("<!--") {
            if let Some(end) = text[*pos..].find("-->") {
                *pos += end + 3;
                continue;
            }
        }
        if bytes[*pos] == b'<' {
            if let Some(child) = parse_xml_element(text, bytes, pos)? {
                children.push(child);
                continue;
            }
        }
        let t_start = *pos;
        while *pos < bytes.len() && bytes[*pos] != b'<' {
            *pos += 1;
        }
        text_buf.push_str(&xml_unescape(&text[t_start..*pos]));
    }

    let trimmed = text_buf.trim();
    if children.is_empty() && attrs.is_empty() {
        return Ok(Some((tag, parse_csv_cell(trimmed))));
    }
    let mut merged: Vec<(String, DataNode)> = attrs;
    if !trimmed.is_empty() {
        merged.push(("#text".to_string(), DataNode::Str(trimmed.to_string())));
    }
    for (k, v) in children {
        if let Some((_, existing)) = merged.iter_mut().find(|(ek, _)| ek == &k) {
            if let DataNode::Array(arr) = existing {
                arr.push(v);
            } else {
                let prev = std::mem::replace(existing, DataNode::Null);
                *existing = DataNode::Array(vec![prev, v]);
            }
        } else {
            merged.push((k, v));
        }
    }
    Ok(Some((tag, DataNode::Object(merged))))
}

fn write_xml(node: &DataNode) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    match node {
        DataNode::Object(entries) if entries.len() == 1 => {
            write_xml_node(&entries[0].0, &entries[0].1, 0, &mut out);
        }
        _ => write_xml_node("root", node, 0, &mut out),
    }
    out
}

fn write_xml_node(tag: &str, node: &DataNode, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let clean_tag = sanitize_xml_tag(tag);
    match node {
        DataNode::Null => out.push_str(&format!("{pad}<{clean_tag} />\n")),
        DataNode::Bool(b) => out.push_str(&format!("{pad}<{clean_tag}>{b}</{clean_tag}>\n")),
        DataNode::Int(i) => out.push_str(&format!("{pad}<{clean_tag}>{i}</{clean_tag}>\n")),
        DataNode::Float(f) => out.push_str(&format!("{pad}<{clean_tag}>{f}</{clean_tag}>\n")),
        DataNode::Str(s) => out.push_str(&format!("{pad}<{clean_tag}>{}</{clean_tag}>\n", xml_escape(s))),
        DataNode::Array(items) => {
            out.push_str(&format!("{pad}<{clean_tag}>\n"));
            for item in items {
                write_xml_node("item", item, indent + 1, out);
            }
            out.push_str(&format!("{pad}</{clean_tag}>\n"));
        }
        DataNode::Object(entries) => {
            out.push_str(&format!("{pad}<{clean_tag}>\n"));
            for (k, v) in entries {
                if let DataNode::Array(items) = v {
                    for item in items {
                        write_xml_node(k, item, indent + 1, out);
                    }
                } else {
                    write_xml_node(k, v, indent + 1, out);
                }
            }
            out.push_str(&format!("{pad}</{clean_tag}>\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::super::formats::*;
    use super::super::{TempDirGuard, convert_file};
    use super::*;

    #[test]
    fn converts_structured_data_formats() {
        let dir = TempDirGuard::new("rf-conv-test-data").unwrap();
        let json_path = dir.path().join("records.json");
        fs::write(
            &json_path,
            r#"[{"name":"Alice","age":30,"active":true},{"name":"Bob, Jr.","age":25,"active":false}]"#,
        )
        .unwrap();
        let cancel = AtomicBool::new(false);

        let yaml = convert_file(&json_path, "json", T_YAML, &cancel).unwrap();
        let yaml_text = fs::read_to_string(&yaml[0]).unwrap();
        assert!(yaml_text.contains("Alice") && yaml_text.contains("active: true"));

        let json2 = convert_file(&yaml[0], "yaml", T_JSON, &cancel).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&fs::read_to_string(&json2[0]).unwrap()).unwrap();
        assert_eq!(parsed[0]["name"], "Alice");
        assert_eq!(parsed[1]["age"], 25);

        let csv = convert_file(&json_path, "json", T_CSV, &cancel).unwrap();
        let csv_raw = fs::read_to_string(&csv[0]).unwrap();
        assert!(csv_raw.starts_with('\u{FEFF}'));
        assert!(csv_raw.contains("\"Bob, Jr.\""));

        let tsv = convert_file(&csv[0], "csv", T_TSV, &cancel).unwrap();
        let from_tsv = convert_file(&tsv[0], "tsv", T_JSON, &cancel).unwrap();
        let parsed_tsv: serde_json::Value = serde_json::from_str(&fs::read_to_string(&from_tsv[0]).unwrap()).unwrap();
        assert_eq!(parsed_tsv[1]["name"], "Bob, Jr.");

        let toml_out = convert_file(&json_path, "json", T_TOML, &cancel).unwrap();
        assert!(fs::read_to_string(&toml_out[0]).unwrap().contains("Alice"));
        let xml_out = convert_file(&json_path, "json", T_XML, &cancel).unwrap();
        let from_xml = convert_file(&xml_out[0], "xml", T_JSON, &cancel).unwrap();
        assert!(fs::read_to_string(&from_xml[0]).unwrap().contains("Alice"));
        let jsonl_out = convert_file(&json_path, "json", T_JSONL, &cancel).unwrap();
        assert_eq!(fs::read_to_string(&jsonl_out[0]).unwrap().lines().count(), 2);
    }
}

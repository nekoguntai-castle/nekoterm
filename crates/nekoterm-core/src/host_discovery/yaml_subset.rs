//! Focused, bounded pure-Rust YAML subset DOM parser for static Ansible inventories.
//!
//! Security & resource limits:
//! * Rejects YAML anchors (`&`) and aliases (`*`) outright so alias-expansion bombs are
//!   impossible by construction.
//! * Enforces [`MAX_DEPTH`] (32) and [`MAX_NODES`] (100,000).
//! * Zero external crates.

/// Maximum nesting depth of YAML maps/sequences.
pub const MAX_DEPTH: usize = 32;
/// Hard cap on total AST nodes parsed from one YAML inventory document.
pub const MAX_NODES: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Seq(Vec<YamlValue>),
    Map(Vec<(String, YamlValue)>),
}

impl YamlValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            YamlValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            YamlValue::Int(i) => Some(*i),
            YamlValue::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_map(&self) -> Option<&[(String, YamlValue)]> {
        match self {
            YamlValue::Map(m) => Some(m.as_slice()),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&YamlValue> {
        self.as_map()?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

struct Line<'a> {
    indent: usize,
    trimmed: &'a str,
    line_no: usize,
}

struct Parser<'a> {
    lines: Vec<Line<'a>>,
    pos: usize,
    nodes: usize,
}

/// Parse a bounded YAML subset document.
pub fn parse_yaml(input: &str) -> Result<YamlValue, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines = Vec::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let raw = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if raw.starts_with('\t') {
            return Err(format!(
                "YAML line {}: tabs are not permitted for indentation",
                idx + 1
            ));
        }
        let trimmed_start = raw.trim_start_matches(' ');
        let indent = raw.len() - trimmed_start.len();
        let trimmed = trimmed_start.trim_end();
        lines.push(Line {
            indent,
            trimmed,
            line_no: idx + 1,
        });
    }
    let mut p = Parser {
        lines,
        pos: 0,
        nodes: 0,
    };
    p.skip_blank_and_comments();
    if let Some(l) = p.peek()
        && l.indent == 0
        && (l.trimmed == "---" || l.trimmed.starts_with("--- "))
    {
        p.pos += 1;
        p.skip_blank_and_comments();
    }
    if p.peek().is_none() || p.at_doc_end() {
        return Ok(YamlValue::Null);
    }
    let indent = p.peek().map_or(0, |l| l.indent);
    p.parse_block(indent, 0)
}

impl<'a> Parser<'a> {
    fn bump_node(&mut self) -> Result<(), String> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(format!("YAML inventory exceeds {MAX_NODES} nodes"));
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "YAML inventory nesting exceeds maximum depth ({MAX_DEPTH})"
            ));
        }
        Ok(())
    }

    fn peek(&self) -> Option<&Line<'a>> {
        self.lines.get(self.pos)
    }

    fn at_doc_end(&self) -> bool {
        self.peek()
            .is_some_and(|l| l.indent == 0 && (l.trimmed == "..." || l.trimmed == "---"))
    }

    fn skip_blank_and_comments(&mut self) {
        while let Some(l) = self.peek() {
            if l.trimmed.is_empty() || l.trimmed.starts_with('#') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_block(&mut self, min_indent: usize, depth: usize) -> Result<YamlValue, String> {
        self.check_depth(depth)?;
        self.skip_blank_and_comments();
        let Some(l) = self.peek() else {
            return Ok(YamlValue::Null);
        };
        if self.at_doc_end() || l.indent < min_indent {
            return Ok(YamlValue::Null);
        }
        let indent = l.indent;
        let text = l.trimmed;
        let line_no = l.line_no;
        reject_anchor_or_alias(text, line_no)?;

        if text.starts_with('{') || text.starts_with('[') {
            self.pos += 1;
            return self.parse_flow_inline(text, line_no, depth);
        }
        if is_seq_item(text) {
            return self.parse_block_seq(indent, depth);
        }
        if find_mapping_colon(text).is_some() {
            return self.parse_block_map(indent, depth);
        }
        self.pos += 1;
        self.bump_node()?;
        parse_scalar(text, line_no)
    }

    fn parse_block_seq(&mut self, seq_indent: usize, depth: usize) -> Result<YamlValue, String> {
        self.check_depth(depth)?;
        self.bump_node()?;
        let mut items = Vec::new();
        loop {
            self.skip_blank_and_comments();
            let Some(l) = self.peek() else { break };
            if self.at_doc_end() || l.indent != seq_indent || !is_seq_item(l.trimmed) {
                break;
            }
            let line_no = l.line_no;
            let rest = l.trimmed[1..].trim_start();
            self.pos += 1;
            if rest.is_empty() || rest.starts_with('#') {
                self.skip_blank_and_comments();
                let next_indent = self.peek().map_or(0, |n| n.indent);
                if next_indent > seq_indent && !self.at_doc_end() {
                    items.push(self.parse_block(next_indent, depth + 1)?);
                } else {
                    self.bump_node()?;
                    items.push(YamlValue::Null);
                }
                continue;
            }
            reject_anchor_or_alias(rest, line_no)?;
            if rest.starts_with('{') || rest.starts_with('[') {
                items.push(self.parse_flow_inline(rest, line_no, depth + 1)?);
            } else {
                self.bump_node()?;
                items.push(parse_scalar(rest, line_no)?);
            }
        }
        Ok(YamlValue::Seq(items))
    }

    fn parse_block_map(&mut self, map_indent: usize, depth: usize) -> Result<YamlValue, String> {
        self.check_depth(depth)?;
        self.bump_node()?;
        let mut entries = Vec::new();
        loop {
            self.skip_blank_and_comments();
            let Some(l) = self.peek() else { break };
            if self.at_doc_end() || l.indent != map_indent {
                break;
            }
            let text = l.trimmed;
            let line_no = l.line_no;
            if is_seq_item(text) {
                break;
            }
            let Some(colon_ix) = find_mapping_colon(text) else {
                return Err(format!("YAML line {line_no}: expected mapping key: value"));
            };
            let raw_key = text[..colon_ix].trim();
            reject_anchor_or_alias(raw_key, line_no)?;
            let key = parse_key_scalar(raw_key, line_no)?;
            let val_part = text[colon_ix + 1..].trim();
            self.pos += 1;

            let val = if val_part.is_empty() || val_part.starts_with('#') {
                self.skip_blank_and_comments();
                let next_indent = self.peek().map_or(0, |n| n.indent);
                if next_indent > map_indent && !self.at_doc_end() {
                    self.parse_block(next_indent, depth + 1)?
                } else {
                    self.bump_node()?;
                    YamlValue::Null
                }
            } else {
                reject_anchor_or_alias(val_part, line_no)?;
                if val_part.starts_with('{') || val_part.starts_with('[') {
                    self.parse_flow_inline(val_part, line_no, depth + 1)?
                } else {
                    self.bump_node()?;
                    parse_scalar(val_part, line_no)?
                }
            };
            entries.push((key, val));
        }
        Ok(YamlValue::Map(entries))
    }

    fn parse_flow_inline(
        &mut self,
        text: &str,
        line_no: usize,
        depth: usize,
    ) -> Result<YamlValue, String> {
        let trimmed = strip_inline_comment(text).trim();
        let mut fp = FlowParser {
            src: trimmed,
            pos: 0,
            line_no,
            nodes: &mut self.nodes,
        };
        let val = fp.parse_value(depth)?;
        fp.skip_ws();
        if fp.pos < fp.src.len() {
            return Err(format!("YAML line {line_no}: unexpected trailing tokens"));
        }
        Ok(val)
    }
}

struct FlowParser<'a, 'b> {
    src: &'a str,
    pos: usize,
    line_no: usize,
    nodes: &'b mut usize,
}

impl<'a, 'b> FlowParser<'a, 'b> {
    fn bump_node(&mut self) -> Result<(), String> {
        *self.nodes += 1;
        if *self.nodes > MAX_NODES {
            return Err(format!("YAML inventory exceeds {MAX_NODES} nodes"));
        }
        Ok(())
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.rest().chars().next() {
            if c.is_ascii_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<YamlValue, String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "YAML inventory nesting exceeds maximum depth ({MAX_DEPTH})"
            ));
        }
        self.skip_ws();
        let rest = self.rest();
        if rest.starts_with('&') || rest.starts_with('*') {
            return Err(format!(
                "YAML line {}: anchors and aliases are not permitted",
                self.line_no
            ));
        }
        if rest.starts_with('{') {
            self.parse_flow_map(depth + 1)
        } else if rest.starts_with('[') {
            self.parse_flow_seq(depth + 1)
        } else {
            let token = self.read_flow_scalar(&[',', ']', '}'])?;
            self.bump_node()?;
            parse_scalar(token.trim(), self.line_no)
        }
    }

    fn parse_flow_map(&mut self, depth: usize) -> Result<YamlValue, String> {
        self.bump_node()?;
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        loop {
            self.skip_ws();
            if self.rest().starts_with('}') {
                self.pos += 1;
                break;
            }
            let key_raw = self.read_flow_scalar(&[':', ',', '}'])?;
            self.skip_ws();
            if !self.rest().starts_with(':') {
                return Err(format!(
                    "YAML line {}: expected ':' in flow mapping",
                    self.line_no
                ));
            }
            self.pos += 1;
            let key = parse_key_scalar(key_raw.trim(), self.line_no)?;
            self.skip_ws();
            let val = if self.rest().starts_with(',') || self.rest().starts_with('}') {
                self.bump_node()?;
                YamlValue::Null
            } else {
                self.parse_value(depth)?
            };
            entries.push((key, val));
            self.skip_ws();
            if self.rest().starts_with(',') {
                self.pos += 1;
            } else if self.rest().starts_with('}') {
                self.pos += 1;
                break;
            } else {
                return Err(format!(
                    "YAML line {}: expected ',' or '}}' in flow mapping",
                    self.line_no
                ));
            }
        }
        Ok(YamlValue::Map(entries))
    }

    fn parse_flow_seq(&mut self, depth: usize) -> Result<YamlValue, String> {
        self.bump_node()?;
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.rest().starts_with(']') {
                self.pos += 1;
                break;
            }
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            if self.rest().starts_with(',') {
                self.pos += 1;
            } else if self.rest().starts_with(']') {
                self.pos += 1;
                break;
            } else {
                return Err(format!(
                    "YAML line {}: expected ',' or ']' in flow sequence",
                    self.line_no
                ));
            }
        }
        Ok(YamlValue::Seq(items))
    }

    fn read_flow_scalar(&mut self, stops: &[char]) -> Result<&'a str, String> {
        self.skip_ws();
        let start = self.pos;
        let bytes = self.src.as_bytes();
        if self.pos < bytes.len() && (bytes[self.pos] == b'"' || bytes[self.pos] == b'\'') {
            let quote = bytes[self.pos];
            self.pos += 1;
            let mut escaped = false;
            while self.pos < bytes.len() {
                let b = bytes[self.pos];
                if quote == b'"' {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        self.pos += 1;
                        return Ok(&self.src[start..self.pos]);
                    }
                } else if b == b'\'' {
                    if self.pos + 1 < bytes.len() && bytes[self.pos + 1] == b'\'' {
                        self.pos += 2;
                        continue;
                    }
                    self.pos += 1;
                    return Ok(&self.src[start..self.pos]);
                }
                self.pos += 1;
            }
            return Err(format!(
                "YAML line {}: unterminated quoted string",
                self.line_no
            ));
        }

        while let Some(c) = self.rest().chars().next() {
            if stops.contains(&c) {
                break;
            }
            self.pos += c.len_utf8();
        }
        Ok(&self.src[start..self.pos])
    }
}

fn is_seq_item(trimmed: &str) -> bool {
    trimmed == "-" || trimmed.starts_with("- ")
}

fn reject_anchor_or_alias(text: &str, line_no: usize) -> Result<(), String> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_space = true;
    for ch in text.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            prev_space = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            prev_space = false;
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' if prev_space => break,
            '&' | '*' if prev_space => {
                return Err(format!(
                    "YAML line {line_no}: anchors and aliases are not permitted"
                ));
            }
            _ => {}
        }
        prev_space = ch.is_ascii_whitespace() || matches!(ch, ':' | ',' | '[' | '{');
    }
    Ok(())
}

fn find_mapping_colon(text: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return None,
            b':' if i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace() => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn strip_inline_comment(text: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return &text[..i],
            _ => {}
        }
        i += 1;
    }
    text
}

fn parse_key_scalar(raw: &str, line_no: usize) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("YAML line {line_no}: empty mapping key"));
    }
    if raw.starts_with('"') {
        unquote_double(raw, line_no)
    } else if raw.starts_with('\'') {
        unquote_single(raw, line_no)
    } else {
        Ok(raw.to_string())
    }
}

fn parse_scalar(raw: &str, line_no: usize) -> Result<YamlValue, String> {
    let s = strip_inline_comment(raw).trim();
    if s.is_empty() || matches!(s, "null" | "Null" | "NULL" | "~") {
        return Ok(YamlValue::Null);
    }
    if s.starts_with('"') {
        return Ok(YamlValue::Str(unquote_double(s, line_no)?));
    }
    if s.starts_with('\'') {
        return Ok(YamlValue::Str(unquote_single(s, line_no)?));
    }
    match s {
        "true" | "True" | "TRUE" => Ok(YamlValue::Bool(true)),
        "false" | "False" | "FALSE" => Ok(YamlValue::Bool(false)),
        _ => {
            if let Ok(i) = s.parse::<i64>() {
                Ok(YamlValue::Int(i))
            } else {
                Ok(YamlValue::Str(s.to_string()))
            }
        }
    }
}

fn unquote_double(s: &str, line_no: usize) -> Result<String, String> {
    if s.len() < 2 || !s.starts_with('"') || !s.ends_with('"') {
        return Err(format!("YAML line {line_no}: unterminated double quote"));
    }
    let inner = &s[1..s.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => return Err(format!("YAML line {line_no}: trailing backslash")),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn unquote_single(s: &str, line_no: usize) -> Result<String, String> {
    if s.len() < 2 || !s.starts_with('\'') || !s.ends_with('\'') {
        return Err(format!("YAML line {line_no}: unterminated single quote"));
    }
    Ok(s[1..s.len() - 1].replace("''", "'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ansible_yaml_tree_and_flow_maps() {
        let doc = r#"
---
all:
  vars:
    ansible_user: deploy
  children:
    web:
      hosts:
        web01.example.com:
          ansible_host: 10.0.1.10
          ansible_port: 2222
        web02.example.com: { ansible_host: "10.0.1.11", ansible_port: 22 }
"#;
        let root = parse_yaml(doc).expect("valid yaml");
        let all = root.get("all").expect("all");
        assert_eq!(
            all.get("vars")
                .and_then(|v| v.get("ansible_user"))
                .and_then(YamlValue::as_str),
            Some("deploy")
        );
        let hosts = all
            .get("children")
            .and_then(|c| c.get("web"))
            .and_then(|w| w.get("hosts"))
            .expect("hosts");
        assert_eq!(
            hosts
                .get("web02.example.com")
                .and_then(|h| h.get("ansible_host"))
                .and_then(YamlValue::as_str),
            Some("10.0.1.11")
        );
    }

    #[test]
    fn rejects_anchors_aliases_and_excessive_depth() {
        assert!(parse_yaml("a: &x\n  b: *x\n").is_err());
        assert!(parse_yaml("all: { a: *bomb }\n").is_err());

        let mut deep = String::new();
        for i in 0..=MAX_DEPTH + 2 {
            deep.push_str(&"  ".repeat(i));
            deep.push_str("k:\n");
        }
        assert!(parse_yaml(&deep).is_err());
    }
}

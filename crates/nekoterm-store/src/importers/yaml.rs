//! Focused, bounded pure-Rust YAML subset DOM parser for Tabby `config.yaml` and YAML themes.
//!
//! Supports block mappings/sequences, flow `[...]` / `{...}`, single/double-quoted and plain
//! scalars, literal/folded block scalars (`|`, `>`), document markers (`---`, `...`), and `#`
//! comments. Rejects YAML anchors (`&`) and aliases (`*`) outright so alias-expansion bombs
//! (billion laughs) are impossible by construction, and enforces [`MAX_DEPTH`] and [`MAX_NODES`].

use crate::error::{Error, Result};
use crate::importers::common::MAX_DEPTH;

/// Hard cap on total AST nodes parsed from one YAML document.
pub const MAX_NODES: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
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

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            YamlValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            YamlValue::Int(i) => Some(*i),
            YamlValue::Float(f) if f.is_finite() => Some(*f as i64),
            YamlValue::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_i64().and_then(|v| u64::try_from(v).ok())
    }

    pub fn as_u16(&self) -> Option<u16> {
        self.as_i64().and_then(|v| u16::try_from(v).ok())
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_i64().and_then(|v| u32::try_from(v).ok())
    }

    pub fn as_seq(&self) -> Option<&[YamlValue]> {
        match self {
            YamlValue::Seq(v) => Some(v.as_slice()),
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

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(YamlValue::as_str)
    }

    pub fn is_non_empty_value(&self) -> bool {
        match self {
            YamlValue::Null => false,
            YamlValue::Str(s) => !s.trim().is_empty(),
            YamlValue::Seq(v) => !v.is_empty(),
            YamlValue::Map(m) => !m.is_empty(),
            YamlValue::Bool(_) | YamlValue::Int(_) | YamlValue::Float(_) => true,
        }
    }
}

struct Line<'a> {
    indent: usize,
    raw: &'a str,
    trimmed: &'a str,
    line_no: usize,
}

struct Parser<'a> {
    lines: Vec<Line<'a>>,
    pos: usize,
    nodes: usize,
}

pub fn parse_yaml(input: &str) -> Result<YamlValue> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines = Vec::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let raw = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed_start = raw.trim_start_matches(' ');
        let indent = raw.len() - trimmed_start.len();
        let trimmed = trimmed_start.trim_end();
        lines.push(Line {
            indent,
            raw,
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
    if let Some(l) = p.peek() {
        if l.indent == 0 && (l.trimmed == "---" || l.trimmed.starts_with("--- ")) {
            p.pos += 1;
            p.skip_blank_and_comments();
        }
    }
    if p.peek().is_none() || p.at_doc_end() {
        return Ok(YamlValue::Null);
    }
    let indent = p.peek().map_or(0, |l| l.indent);
    p.parse_block(indent, 0)
}

impl<'a> Parser<'a> {
    fn bump_node(&mut self) -> Result<()> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(Error::BadExport(format!(
                "YAML document exceeds {MAX_NODES} nodes"
            )));
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(Error::BadExport(format!(
                "YAML nesting exceeds maximum depth ({MAX_DEPTH})"
            )));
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

    fn parse_block(&mut self, min_indent: usize, depth: usize) -> Result<YamlValue> {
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
        reject_anchor_or_alias(text, l.line_no)?;

        if text.starts_with('[') || text.starts_with('{') {
            return self.parse_flow_from_current(depth);
        }
        if is_seq_item(text) {
            return self.parse_block_seq(indent, depth);
        }
        if find_mapping_colon(text).is_some() {
            return self.parse_block_map(indent, depth);
        }
        let line_no = l.line_no;
        self.pos += 1;
        self.bump_node()?;
        parse_scalar(text, line_no)
    }

    fn parse_block_seq(&mut self, seq_indent: usize, depth: usize) -> Result<YamlValue> {
        self.check_depth(depth)?;
        self.bump_node()?;
        let mut items = Vec::new();
        loop {
            self.skip_blank_and_comments();
            let Some(l) = self.peek() else {
                break;
            };
            if self.at_doc_end() || l.indent != seq_indent || !is_seq_item(l.trimmed) {
                break;
            }
            let line_no = l.line_no;
            let rest = l.trimmed[1..].trim_start();
            let item_col = seq_indent + 1 + (l.trimmed.len() - 1 - rest.len());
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
            if is_block_scalar_header(rest) {
                let s = self.parse_block_scalar(rest, seq_indent, line_no)?;
                self.bump_node()?;
                items.push(YamlValue::Str(s));
                continue;
            }
            if rest.starts_with('[') || rest.starts_with('{') {
                let val = self.parse_flow_starting_with(rest, line_no, depth + 1)?;
                items.push(val);
                continue;
            }
            if is_seq_item(rest) {
                // Nested compact sequence `- - item`
                let val = self.parse_inline_seq_item(rest, item_col, line_no, depth + 1)?;
                items.push(val);
                continue;
            }
            if let Some(colon) = find_mapping_colon(rest) {
                // Compact mapping inside sequence: `- key: val` followed by indented sibling keys.
                let val = self.parse_compact_map(rest, colon, item_col, line_no, depth + 1)?;
                items.push(val);
                continue;
            }
            self.bump_node()?;
            items.push(parse_scalar(rest, line_no)?);
        }
        Ok(YamlValue::Seq(items))
    }

    fn parse_inline_seq_item(
        &mut self,
        rest: &'a str,
        col: usize,
        line_no: usize,
        depth: usize,
    ) -> Result<YamlValue> {
        self.check_depth(depth)?;
        self.bump_node()?;
        let inner = rest[1..].trim_start();
        reject_anchor_or_alias(inner, line_no)?;
        let mut items = Vec::new();
        if inner.is_empty() || inner.starts_with('#') {
            items.push(YamlValue::Null);
        } else if let Some(colon) = find_mapping_colon(inner) {
            let inner_col = col + 1 + (rest.len() - 1 - inner.len());
            items.push(self.parse_compact_map(inner, colon, inner_col, line_no, depth + 1)?);
        } else {
            self.bump_node()?;
            items.push(parse_scalar(inner, line_no)?);
        }
        // Any additional items at `col`.
        self.skip_blank_and_comments();
        if let Some(l) = self.peek() {
            if !self.at_doc_end() && l.indent == col && is_seq_item(l.trimmed) {
                if let YamlValue::Seq(more) = self.parse_block_seq(col, depth)? {
                    items.extend(more);
                }
            }
        }
        Ok(YamlValue::Seq(items))
    }

    fn parse_compact_map(
        &mut self,
        first_line: &'a str,
        colon: usize,
        map_indent: usize,
        line_no: usize,
        depth: usize,
    ) -> Result<YamlValue> {
        self.check_depth(depth)?;
        self.bump_node()?;
        let mut entries = Vec::new();
        let (key, val) = self.parse_map_entry(first_line, colon, map_indent, line_no, depth)?;
        entries.push((key, val));
        self.parse_block_map_entries(map_indent, depth, &mut entries)?;
        Ok(YamlValue::Map(entries))
    }

    fn parse_block_map(&mut self, map_indent: usize, depth: usize) -> Result<YamlValue> {
        self.check_depth(depth)?;
        self.bump_node()?;
        let mut entries = Vec::new();
        self.parse_block_map_entries(map_indent, depth, &mut entries)?;
        Ok(YamlValue::Map(entries))
    }

    fn parse_block_map_entries(
        &mut self,
        map_indent: usize,
        depth: usize,
        entries: &mut Vec<(String, YamlValue)>,
    ) -> Result<()> {
        loop {
            self.skip_blank_and_comments();
            let Some(l) = self.peek() else {
                break;
            };
            if self.at_doc_end() || l.indent != map_indent || is_seq_item(l.trimmed) {
                break;
            }
            let text = l.trimmed;
            let line_no = l.line_no;
            let Some(colon) = find_mapping_colon(text) else {
                break;
            };
            self.pos += 1;
            let (key, val) = self.parse_map_entry(text, colon, map_indent, line_no, depth)?;
            entries.push((key, val));
        }
        Ok(())
    }

    fn parse_map_entry(
        &mut self,
        line: &'a str,
        colon: usize,
        key_indent: usize,
        line_no: usize,
        depth: usize,
    ) -> Result<(String, YamlValue)> {
        let raw_key = line[..colon].trim();
        reject_anchor_or_alias(raw_key, line_no)?;
        let key = parse_key(raw_key, line_no)?;
        let rest = line[colon + 1..].trim_start();

        if rest.is_empty() || rest.starts_with('#') {
            self.skip_blank_and_comments();
            if let Some(next) = self.peek() {
                if !self.at_doc_end() {
                    if next.indent > key_indent {
                        let next_indent = next.indent;
                        let val = self.parse_block(next_indent, depth + 1)?;
                        return Ok((key, val));
                    }
                    // YAML permits a block sequence at the same indentation as its mapping key.
                    if next.indent == key_indent && is_seq_item(next.trimmed) {
                        let val = self.parse_block_seq(key_indent, depth + 1)?;
                        return Ok((key, val));
                    }
                }
            }
            self.bump_node()?;
            return Ok((key, YamlValue::Null));
        }

        reject_anchor_or_alias(rest, line_no)?;
        if is_block_scalar_header(rest) {
            let s = self.parse_block_scalar(rest, key_indent, line_no)?;
            self.bump_node()?;
            return Ok((key, YamlValue::Str(s)));
        }
        if rest.starts_with('[') || rest.starts_with('{') {
            let val = self.parse_flow_starting_with(rest, line_no, depth + 1)?;
            return Ok((key, val));
        }
        self.bump_node()?;
        Ok((key, parse_scalar(rest, line_no)?))
    }

    fn parse_block_scalar(
        &mut self,
        header: &str,
        parent_indent: usize,
        line_no: usize,
    ) -> Result<String> {
        let header_clean = strip_inline_comment(header).trim();
        let mut chars = header_clean.chars();
        let style = chars
            .next()
            .ok_or_else(|| Error::BadExport(format!("YAML line {line_no}: empty block header")))?;
        let folded = style == '>';
        let mut chomp = ' '; // default clip
        let mut explicit_indent: Option<usize> = None;
        for c in chars {
            match c {
                '-' | '+' => chomp = c,
                '1'..='9' => explicit_indent = Some((c as u8 - b'0') as usize),
                _ => {
                    return Err(Error::BadExport(format!(
                        "YAML line {line_no}: invalid block scalar header"
                    )));
                }
            }
        }

        let mut content_indent: Option<usize> = explicit_indent.map(|d| parent_indent + d);
        let mut raw_lines: Vec<String> = Vec::new();
        while let Some(l) = self.peek() {
            if l.trimmed.is_empty() {
                raw_lines.push(String::new());
                self.pos += 1;
                continue;
            }
            let ci = match content_indent {
                Some(ci) => ci,
                None => {
                    if l.indent <= parent_indent {
                        break;
                    }
                    content_indent = Some(l.indent);
                    l.indent
                }
            };
            if l.indent < ci {
                break;
            }
            let slice = if l.raw.len() >= ci { &l.raw[ci..] } else { "" };
            raw_lines.push(slice.to_string());
            self.pos += 1;
        }

        // Count trailing blank lines for chomping.
        let mut trailing_blanks = 0;
        while raw_lines.last().is_some_and(String::is_empty) {
            raw_lines.pop();
            trailing_blanks += 1;
        }

        let mut out = if folded {
            let mut buf = String::new();
            for (i, line) in raw_lines.iter().enumerate() {
                if i > 0 {
                    if line.is_empty() || raw_lines[i - 1].is_empty() {
                        buf.push('\n');
                    } else {
                        buf.push(' ');
                    }
                }
                buf.push_str(line);
            }
            buf
        } else {
            raw_lines.join("\n")
        };

        match chomp {
            '-' => {}
            '+' => {
                if !out.is_empty() || trailing_blanks > 0 {
                    out.push('\n');
                    for _ in 0..trailing_blanks {
                        out.push('\n');
                    }
                }
            }
            _ => {
                if !out.is_empty() {
                    out.push('\n');
                }
            }
        }
        Ok(out)
    }

    fn parse_flow_from_current(&mut self, depth: usize) -> Result<YamlValue> {
        let l = self
            .peek()
            .ok_or_else(|| Error::BadExport("unexpected end of YAML".into()))?;
        let first = l.trimmed;
        let line_no = l.line_no;
        self.pos += 1;
        self.parse_flow_starting_with(first, line_no, depth)
    }

    fn parse_flow_starting_with(
        &mut self,
        first: &str,
        line_no: usize,
        depth: usize,
    ) -> Result<YamlValue> {
        // Gather lines until balanced `[` / `{` using incremental O(N) scanning.
        let mut buf = String::from(first);
        let mut balance = FlowBalance::default();
        balance.feed_line(first);
        while !balance.is_done() {
            let Some(next) = self.peek() else {
                return Err(Error::BadExport(format!(
                    "YAML line {line_no}: unterminated flow collection"
                )));
            };
            buf.push('\n');
            buf.push_str(next.trimmed);
            balance.feed_line(next.trimmed);
            self.pos += 1;
            if buf.len() > 2 * 1024 * 1024 {
                return Err(Error::BadExport(format!(
                    "YAML line {line_no}: flow collection too large"
                )));
            }
        }
        let mut fp = FlowParser {
            src: &buf,
            pos: 0,
            line_no,
            nodes: &mut self.nodes,
        };
        fp.parse_value(depth)
    }
}

struct FlowParser<'a, 'b> {
    src: &'a str,
    pos: usize,
    line_no: usize,
    nodes: &'b mut usize,
}

impl<'a, 'b> FlowParser<'a, 'b> {
    fn bump(&mut self) -> Result<()> {
        *self.nodes += 1;
        if *self.nodes > MAX_NODES {
            return Err(Error::BadExport(format!(
                "YAML document exceeds {MAX_NODES} nodes"
            )));
        }
        Ok(())
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        loop {
            let bytes = self.src.as_bytes();
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.pos < bytes.len() && bytes[self.pos] == b'#' {
                while self.pos < bytes.len() && bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<YamlValue> {
        if depth > MAX_DEPTH {
            return Err(Error::BadExport(format!(
                "YAML nesting exceeds maximum depth ({MAX_DEPTH})"
            )));
        }
        self.skip_ws();
        let rest = self.rest();
        reject_anchor_or_alias(rest, self.line_no)?;
        match rest.as_bytes().first().copied() {
            Some(b'[') => self.parse_seq(depth),
            Some(b'{') => self.parse_map(depth),
            Some(b'\'') => {
                let s = self.parse_single_quoted()?;
                self.bump()?;
                Ok(YamlValue::Str(s))
            }
            Some(b'"') => {
                let s = self.parse_double_quoted()?;
                self.bump()?;
                Ok(YamlValue::Str(s))
            }
            Some(_) => {
                let start = self.pos;
                let bytes = self.src.as_bytes();
                while self.pos < bytes.len() {
                    let b = bytes[self.pos];
                    if matches!(b, b',' | b']' | b'}' | b'\n') {
                        break;
                    }
                    if b == b'#' && self.pos > start && bytes[self.pos - 1].is_ascii_whitespace() {
                        break;
                    }
                    self.pos += 1;
                }
                let raw = self.src[start..self.pos].trim();
                self.bump()?;
                parse_scalar(raw, self.line_no)
            }
            None => {
                self.bump()?;
                Ok(YamlValue::Null)
            }
        }
    }

    fn parse_seq(&mut self, depth: usize) -> Result<YamlValue> {
        self.pos += 1; // '['
        self.bump()?;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.rest().starts_with(']') {
                self.pos += 1;
                break;
            }
            if self.rest().is_empty() {
                return Err(Error::BadExport(format!(
                    "YAML line {}: unterminated '['",
                    self.line_no
                )));
            }
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            if self.rest().starts_with(',') {
                self.pos += 1;
            } else if self.rest().starts_with(']') {
                self.pos += 1;
                break;
            } else {
                return Err(Error::BadExport(format!(
                    "YAML line {}: expected ',' or ']' in flow sequence",
                    self.line_no
                )));
            }
        }
        Ok(YamlValue::Seq(items))
    }

    fn parse_map(&mut self, depth: usize) -> Result<YamlValue> {
        self.pos += 1; // '{'
        self.bump()?;
        let mut entries = Vec::new();
        loop {
            self.skip_ws();
            if self.rest().starts_with('}') {
                self.pos += 1;
                break;
            }
            if self.rest().is_empty() {
                return Err(Error::BadExport(format!(
                    "YAML line {}: unterminated '{{'",
                    self.line_no
                )));
            }
            reject_anchor_or_alias(self.rest(), self.line_no)?;
            let key = match self.rest().as_bytes().first().copied() {
                Some(b'\'') => self.parse_single_quoted()?,
                Some(b'"') => self.parse_double_quoted()?,
                _ => {
                    let start = self.pos;
                    let bytes = self.src.as_bytes();
                    while self.pos < bytes.len() {
                        let b = bytes[self.pos];
                        if b == b':' || b == b',' || b == b'}' {
                            break;
                        }
                        self.pos += 1;
                    }
                    self.src[start..self.pos].trim().to_string()
                }
            };
            self.skip_ws();
            let val = if self.rest().starts_with(':') {
                self.pos += 1;
                self.skip_ws();
                if self.rest().starts_with(',') || self.rest().starts_with('}') {
                    self.bump()?;
                    YamlValue::Null
                } else {
                    self.parse_value(depth + 1)?
                }
            } else {
                self.bump()?;
                YamlValue::Null
            };
            entries.push((key, val));
            self.skip_ws();
            if self.rest().starts_with(',') {
                self.pos += 1;
            } else if self.rest().starts_with('}') {
                self.pos += 1;
                break;
            } else {
                return Err(Error::BadExport(format!(
                    "YAML line {}: expected ',' or '}}' in flow mapping",
                    self.line_no
                )));
            }
        }
        Ok(YamlValue::Map(entries))
    }

    fn parse_single_quoted(&mut self) -> Result<String> {
        let (s, consumed) = parse_single_quoted_prefix(self.rest(), self.line_no)?;
        self.pos += consumed;
        Ok(s)
    }

    fn parse_double_quoted(&mut self) -> Result<String> {
        let (s, consumed) = parse_double_quoted_prefix(self.rest(), self.line_no)?;
        self.pos += consumed;
        Ok(s)
    }
}

fn reject_anchor_or_alias(s: &str, line_no: usize) -> Result<()> {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix('&').or_else(|| t.strip_prefix('*')) {
        if rest
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && c != ',' && c != ']' && c != '}')
        {
            return Err(Error::BadExport(format!(
                "YAML line {line_no}: anchors and aliases are not supported"
            )));
        }
    }
    Ok(())
}

fn is_seq_item(trimmed: &str) -> bool {
    trimmed == "-"
        || trimmed.starts_with("- ")
        || trimmed.starts_with("-\t")
        || trimmed.starts_with("-\r")
}

fn is_block_scalar_header(rest: &str) -> bool {
    let clean = strip_inline_comment(rest).trim();
    let Some(first) = clean.chars().next() else {
        return false;
    };
    if first != '|' && first != '>' {
        return false;
    }
    clean[1..]
        .chars()
        .all(|c| matches!(c, '-' | '+' | '1'..='9'))
}

#[derive(Default)]
struct FlowBalance {
    depth: i32,
    in_single: bool,
    in_double: bool,
    escaped: bool,
    done: bool,
}

impl FlowBalance {
    fn is_done(&self) -> bool {
        self.done || (!self.in_single && !self.in_double && self.depth <= 0)
    }

    fn feed_line(&mut self, line: &str) {
        if self.done {
            return;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if self.in_single {
                if b == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    self.in_single = false;
                }
                i += 1;
                continue;
            }
            if self.in_double {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.in_double = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'\'' => self.in_single = true,
                b'"' => self.in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    // Comment runs to end of this line.
                    break;
                }
                b'[' | b'{' => self.depth += 1,
                b']' | b'}' => {
                    self.depth -= 1;
                    if self.depth <= 0 {
                        self.done = true;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

/// Find the byte index of the key/value `:` separator in a block mapping line.
/// Respects single/double-quoted keys and requires `:` to be followed by whitespace or EOL.
fn find_mapping_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    if bytes.first() == Some(&b'\'') {
        i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                i += 1;
                break;
            }
            i += 1;
        }
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i < bytes.len()
            && bytes[i] == b':'
            && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
        {
            return Some(i);
        }
        return None;
    }
    if bytes.first() == Some(&b'"') {
        i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                i += 1;
                break;
            }
            i += 1;
        }
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i < bytes.len()
            && bytes[i] == b':'
            && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
        {
            return Some(i);
        }
        return None;
    }
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return None;
        }
        if b == b':' && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_key(raw: &str, line_no: usize) -> Result<String> {
    if raw.starts_with('\'') {
        let (s, _) = parse_single_quoted_prefix(raw, line_no)?;
        Ok(s)
    } else if raw.starts_with('"') {
        let (s, _) = parse_double_quoted_prefix(raw, line_no)?;
        Ok(s)
    } else {
        Ok(raw.to_string())
    }
}

fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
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
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_single = true;
        } else if b == b'"' {
            in_double = true;
        } else if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &s[..i];
        }
        i += 1;
    }
    s
}

fn parse_scalar(raw: &str, line_no: usize) -> Result<YamlValue> {
    let t = raw.trim();
    if t.starts_with('\'') {
        let (s, consumed) = parse_single_quoted_prefix(t, line_no)?;
        let tail = t[consumed..].trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return Err(Error::BadExport(format!(
                "YAML line {line_no}: unexpected text after single-quoted string"
            )));
        }
        return Ok(YamlValue::Str(s));
    }
    if t.starts_with('"') {
        let (s, consumed) = parse_double_quoted_prefix(t, line_no)?;
        let tail = t[consumed..].trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return Err(Error::BadExport(format!(
                "YAML line {line_no}: unexpected text after double-quoted string"
            )));
        }
        return Ok(YamlValue::Str(s));
    }
    let clean = strip_inline_comment(t).trim();
    if clean.is_empty() || matches!(clean, "null" | "Null" | "NULL" | "~") {
        return Ok(YamlValue::Null);
    }
    if matches!(clean, "true" | "True" | "TRUE") {
        return Ok(YamlValue::Bool(true));
    }
    if matches!(clean, "false" | "False" | "FALSE") {
        return Ok(YamlValue::Bool(false));
    }
    if let Some(hex) = clean
        .strip_prefix("0x")
        .or_else(|| clean.strip_prefix("0X"))
    {
        if let Ok(v) = i64::from_str_radix(hex, 16) {
            return Ok(YamlValue::Int(v));
        }
    }
    if let Ok(v) = clean.parse::<i64>() {
        return Ok(YamlValue::Int(v));
    }
    if (clean.contains('.') || clean.contains('e') || clean.contains('E'))
        && !clean.starts_with('.')
    {
        if let Ok(f) = clean.parse::<f64>() {
            if f.is_finite() {
                return Ok(YamlValue::Float(f));
            }
        }
    }
    Ok(YamlValue::Str(clean.to_string()))
}

fn parse_single_quoted_prefix(s: &str, line_no: usize) -> Result<(String, usize)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    let Some((_, '\'')) = chars.next() else {
        return Err(Error::BadExport(format!(
            "YAML line {line_no}: expected single quote"
        )));
    };
    while let Some((i, c)) = chars.next() {
        if c == '\'' {
            if let Some((_, '\'')) = chars.clone().next() {
                chars.next();
                out.push('\'');
                continue;
            }
            return Ok((out, i + 1));
        }
        out.push(c);
    }
    Err(Error::BadExport(format!(
        "YAML line {line_no}: unterminated single-quoted string"
    )))
}

fn parse_double_quoted_prefix(s: &str, line_no: usize) -> Result<(String, usize)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    let Some((_, '"')) = chars.next() else {
        return Err(Error::BadExport(format!(
            "YAML line {line_no}: expected double quote"
        )));
    };
    while let Some((i, c)) = chars.next() {
        if c == '"' {
            return Ok((out, i + 1));
        }
        if c == '\\' {
            let Some((_, esc)) = chars.next() else {
                return Err(Error::BadExport(format!(
                    "YAML line {line_no}: unterminated escape sequence"
                )));
            };
            match esc {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '/' => out.push('/'),
                '0' => out.push('\0'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000C}'),
                ' ' => out.push(' '),
                'x' => {
                    let code = read_hex_escape(&mut chars, 2, line_no)?;
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                }
                'u' => {
                    let code = read_hex_escape(&mut chars, 4, line_no)?;
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                }
                'U' => {
                    let code = read_hex_escape(&mut chars, 8, line_no)?;
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                }
                other => out.push(other),
            }
            continue;
        }
        out.push(c);
    }
    Err(Error::BadExport(format!(
        "YAML line {line_no}: unterminated double-quoted string"
    )))
}

fn read_hex_escape(
    chars: &mut std::str::CharIndices<'_>,
    digits: usize,
    line_no: usize,
) -> Result<u32> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        let Some((_, c)) = chars.next() else {
            return Err(Error::BadExport(format!(
                "YAML line {line_no}: truncated hex escape"
            )));
        };
        hex.push(c);
    }
    u32::from_str_radix(&hex, 16)
        .map_err(|_| Error::BadExport(format!("YAML line {line_no}: invalid hex escape")))
}

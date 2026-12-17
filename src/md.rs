//! A deliberately small markdown subset: headings, paragraphs, bullets, numbered lists,
//! quotes, rules, fenced code and pipe tables, with **bold** and `code` inline.

#[derive(Clone, Debug, PartialEq)]
pub enum BlockKind {
    Heading(u8),
    Para,
    Bullet(u8),
    Numbered(String),
    Quote,
    Code,
    Table,
    Rule,
}

/// Inline ranges are in UTF-16 code units, which is what DirectWrite expects.
#[derive(Clone, Debug)]
pub struct Block {
    pub kind: BlockKind,
    pub text: String,
    pub bold: Vec<(u32, u32)>,
    pub code: Vec<(u32, u32)>,
}

impl Block {
    fn plain(kind: BlockKind, text: String) -> Self {
        Self { kind, text, bold: Vec::new(), code: Vec::new() }
    }

    fn inline(kind: BlockKind, src: &str) -> Self {
        let (text, bold, code) = parse_inline(src);
        Self { kind, text, bold, code }
    }
}

pub fn parse(src: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;

    let flush = |para: &mut Vec<&str>, out: &mut Vec<Block>| {
        if !para.is_empty() {
            out.push(Block::inline(BlockKind::Para, &para.join(" ")));
            para.clear();
        }
    };

    while i < lines.len() {
        let line = lines[i].trim_end();
        let t = line.trim_start();
        let indent = (line.len() - t.len()) as u8 / 2;

        if t.starts_with("```") {
            flush(&mut para, &mut out);
            let mut body = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                body.push(lines[i].trim_end());
                i += 1;
            }
            out.push(Block::plain(BlockKind::Code, body.join("\n")));
            i += 1;
            continue;
        }
        if t.is_empty() {
            flush(&mut para, &mut out);
            i += 1;
            continue;
        }
        if t.starts_with('|') {
            flush(&mut para, &mut out);
            let start = i;
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                i += 1;
            }
            out.push(table(&lines[start..i]));
            continue;
        }
        if let Some((level, rest)) = heading(t) {
            flush(&mut para, &mut out);
            out.push(Block::inline(BlockKind::Heading(level), rest));
        } else if matches!(t, "---" | "***" | "___") {
            flush(&mut para, &mut out);
            out.push(Block::plain(BlockKind::Rule, String::new()));
        } else if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|p| t.strip_prefix(p)) {
            flush(&mut para, &mut out);
            out.push(Block::inline(BlockKind::Bullet(indent.min(3)), rest));
        } else if let Some((num, rest)) = numbered(t) {
            flush(&mut para, &mut out);
            out.push(Block::inline(BlockKind::Numbered(num), rest));
        } else if let Some(rest) = t.strip_prefix("> ").or_else(|| t.strip_prefix('>')) {
            flush(&mut para, &mut out);
            out.push(Block::inline(BlockKind::Quote, rest));
        } else {
            para.push(t);
        }
        i += 1;
    }
    flush(&mut para, &mut out);
    out
}

fn heading(t: &str) -> Option<(u8, &str)> {
    let hashes = t.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) {
        t[hashes..].strip_prefix(' ').map(|rest| (hashes.min(3) as u8, rest))
    } else {
        None
    }
}

fn numbered(t: &str) -> Option<(String, &str)> {
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = t[digits..].strip_prefix(". ").or_else(|| t[digits..].strip_prefix(") "))?;
    Some((format!("{}.", &t[..digits]), rest))
}

/// Pipe tables become aligned monospace text with a bold header row.
fn table(rows: &[&str]) -> Block {
    let parsed: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let r = r.trim().trim_start_matches('|').trim_end_matches('|');
            r.split('|').map(|c| strip_inline_markers(c.trim())).collect()
        })
        .filter(|cells: &Vec<String>| {
            !cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
        })
        .collect();
    let cols = parsed.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in &parsed {
        for (i, c) in row.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let lines: Vec<String> = parsed
        .iter()
        .map(|row| {
            (0..cols)
                .map(|i| {
                    let c = row.get(i).map(String::as_str).unwrap_or("");
                    format!("{c:<w$}", w = widths[i])
                })
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        })
        .collect();
    let text = lines.join("\n");
    let header_len = lines.first().map(|l| l.encode_utf16().count() as u32).unwrap_or(0);
    Block { kind: BlockKind::Table, text, bold: vec![(0, header_len)], code: Vec::new() }
}

fn strip_inline_markers(s: &str) -> String {
    parse_inline(s).0
}

fn parse_inline(src: &str) -> (String, Vec<(u32, u32)>, Vec<(u32, u32)>) {
    let mut text = String::with_capacity(src.len());
    let mut bold = Vec::new();
    let mut code = Vec::new();
    let mut pos: u32 = 0;
    let mut bold_start: Option<u32> = None;
    let mut code_start: Option<u32> = None;
    let mut rest = src;

    while let Some(c) = rest.chars().next() {
        if code_start.is_none() && rest.starts_with("**") {
            match bold_start.take() {
                Some(s) => bold.push((s, pos - s)),
                None => bold_start = Some(pos),
            }
            rest = &rest[2..];
            continue;
        }
        if c == '`' {
            match code_start.take() {
                Some(s) => code.push((s, pos - s)),
                None => code_start = Some(pos),
            }
            rest = &rest[1..];
            continue;
        }
        text.push(c);
        pos += c.len_utf16() as u32;
        rest = &rest[c.len_utf8()..];
    }
    (text, bold, code)
}

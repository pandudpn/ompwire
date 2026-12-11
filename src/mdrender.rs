//! Markdown to Telegram-HTML rendering.
//!
//! Telegram renders HTML for a small tag set (`<b>`, `<i>`, `<s>`, `<code>`, `<pre>`, `<a>`,
//! `<blockquote>`), so agent markdown is converted rather than posted verbatim. Two constraints
//! shape this module:
//!
//! * Streaming: a half-received message can contain an unterminated fence or an unclosed `**`, so
//!   every emitted fragment must still be valid HTML. Unterminated fences are closed at the end of
//!   the text instead of swallowing the rest.
//! * Escaping order: the source is HTML-escaped first, then inline markers are replaced, otherwise
//!   model output containing `<` or `&` breaks parsing.

use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use regex::Regex;

/// A fence opens on its own line: up to three spaces of indent (more under a list item), then
/// three or more backticks or tildes and an optional language. It closes on a line of the same
/// character at least as long, so a ```` block can show a ``` one inside it.
static FENCE_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<indent>[ \t]*)(?P<fence>`{3,}|~{3,})(?P<info>[^`\n]*)$").expect("fence")
});
static INLINE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`\n]+)`").expect("inline code"));
static HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(#{1,6})\s+(.+)$").expect("heading"));
static BOLD_RE: LazyLock<FancyRegex> =
    LazyLock::new(|| FancyRegex::new(r"(?s)\*\*(?=\S)(.+?)(?<=\S)\*\*").expect("bold"));
static ITALIC_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?s)(?<![\w*])\*(?!\*)(?=\S)(.+?)(?<=\S)\*(?!\*)").expect("italic")
});
static STRIKE_RE: LazyLock<FancyRegex> =
    LazyLock::new(|| FancyRegex::new(r"(?s)~~(?=\S)(.+?)(?<=\S)~~").expect("strike"));
static LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]\n]+)\]\((https?://[^)\s]+)\)").expect("link"));
static BULLET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*[-+*][ \t]+").expect("bullet"));
static QUOTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*(?:&gt;|>)[ \t]?(.+)$").expect("quote"));
static TABLE_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\|.*\|\s*$").expect("table row"));
static TABLE_SEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\|[\s:\-|]+\|\s*$").expect("table sep"));
static BAR_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\S.*[█▓▒░▏▎▍▌▋▊▉]").expect("bar line"));
static PARAGRAPH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n").expect("paragraph"));
static RICH_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)(<blockquote>.*?</blockquote>|<pre>.*?</pre>)").expect("rich block")
});
static RENDERED_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<[^>]+>|&#?[0-9a-zA-Z]+;|.").expect("rendered token"));
static RENDERED_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<(/?)([a-zA-Z][\w-]*)[^>]*?(/?)>").expect("rendered tag"));
static MCP_NOISE_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(
        // a failure runs to the restart sentence, the end of its line, or the end of the text
        r#"(?s)MCP (?:srv|server)s?\s+["']?[^\n"'.:]+["']?\s+failed to connect:.*?(?:restarts the session\.|(?=\n)|$)"#,
    )
    .expect("mcp noise")
});
static ENTITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(?:#([0-9]+)|#[xX]([0-9a-fA-F]+)|([a-zA-Z][a-zA-Z0-9]*));").expect("entity")
});

/// Telegram's cap for a rich table.
pub const RICH_TABLE_COLUMNS: usize = 20;

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn escape_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for ch in url.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

/// Python's `len()`: code points, not bytes.
fn text_len(text: &str) -> usize {
    text.chars().count()
}

fn fence(language: &str, body: &str) -> String {
    let stripped = language.trim();
    let language = if stripped.is_empty() {
        ""
    } else {
        stripped.split_whitespace().next().unwrap_or("")
    };
    let (tag, closing) = if language.is_empty() {
        ("<pre>".to_string(), "</pre>")
    } else {
        (
            format!("<pre><code class=\"language-{}\">", escape(language)),
            "</code></pre>",
        )
    };
    format!("{tag}{}{closing}", escape(body.trim_end_matches('\n')))
}

/// One run of the text: prose, or a fenced block with its language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Text,
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub kind: SegmentKind,
    pub body: String,
    pub language: String,
}

/// Split text into prose and code runs.
///
/// The fence's own indent is taken off every line of its body: a fence under a bullet is indented
/// as markdown, not as code. An unterminated fence (a reply still streaming) runs to the end of the
/// text, so the HTML stays valid.
pub fn segments(text: &str) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut index = 0;
    while index < lines.len() {
        let Some(opened) = FENCE_OPEN_RE.captures(lines[index]) else {
            prose.push(lines[index]);
            index += 1;
            continue;
        };
        if !prose.is_empty() {
            out.push(Segment {
                kind: SegmentKind::Text,
                body: prose.join("\n"),
                language: String::new(),
            });
            prose.clear();
        }
        let indent = opened.name("indent").map_or("", |m| m.as_str());
        let marker = opened.name("fence").map_or("", |m| m.as_str());
        let marker_char = marker.chars().next().expect("a fence has a character");
        let mut body: Vec<String> = Vec::new();
        index += 1;
        while index < lines.len() {
            let line = lines[index];
            let stripped = line.trim();
            if !stripped.is_empty()
                && stripped.chars().all(|ch| ch == marker_char)
                && text_len(stripped) >= text_len(marker)
            {
                index += 1;
                break;
            }
            body.push(match line.strip_prefix(indent) {
                Some(rest) => rest.to_string(),
                None => line.trim_start_matches([' ', '\t']).to_string(),
            });
            index += 1;
        }
        out.push(Segment {
            kind: SegmentKind::Code,
            body: body.join("\n"),
            language: opened.name("info").map_or("", |m| m.as_str()).to_string(),
        });
    }
    if !prose.is_empty() {
        out.push(Segment {
            kind: SegmentKind::Text,
            body: prose.join("\n"),
            language: String::new(),
        });
    }
    out
}

fn plain_cell(cell: &str) -> String {
    let mut out = String::with_capacity(cell.len());
    let mut rest = cell;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix("**").or_else(|| rest.strip_prefix("~~")) {
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix('`') {
            rest = tail;
        } else {
            let ch = rest.chars().next().expect("non-empty");
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out.trim().to_string()
}

/// A markdown table becomes a fenced block: pipes and padding need a mono font.
fn table_block(rows: &[String]) -> String {
    let mut grid: Vec<Vec<String>> = Vec::new();
    for row in rows {
        if TABLE_SEP_RE.is_match(row) {
            continue;
        }
        let inner = row.trim().trim_matches('|');
        grid.push(inner.split('|').map(plain_cell).collect());
    }
    if grid.is_empty() {
        return String::new();
    }
    let width = grid.iter().map(Vec::len).max().unwrap_or(0);
    for cells in grid.iter_mut() {
        cells.resize(width, String::new());
    }
    let sizes: Vec<usize> = (0..width)
        .map(|i| {
            grid.iter()
                .map(|cells| text_len(&cells[i]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut lines: Vec<String> = Vec::new();
    for (index, cells) in grid.iter().enumerate() {
        let line = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let mut padded = cell.clone();
                let pad = sizes[i].saturating_sub(text_len(cell));
                padded.extend(std::iter::repeat_n(' ', pad));
                padded
            })
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(line.trim_end().to_string());
        if index == 0 {
            lines.push(
                (0..width)
                    .map(|i| "-".repeat(sizes[i]))
                    .collect::<Vec<_>>()
                    .join("  "),
            );
        }
    }
    format!("```text\n{}\n```", lines.join("\n"))
}

/// Rewrite tables as fences before inline handling, so `code` inside a cell survives.
fn tables_to_fences(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut block: Vec<String> = Vec::new();
    for line in text.split('\n') {
        if TABLE_ROW_RE.is_match(line) {
            block.push(line.to_string());
            continue;
        }
        if !block.is_empty() {
            out.push(if block.len() > 1 {
                table_block(&block)
            } else {
                block[0].clone()
            });
            block.clear();
        }
        out.push(line.to_string());
    }
    if !block.is_empty() {
        out.push(if block.len() > 1 {
            table_block(&block)
        } else {
            block[0].clone()
        });
    }
    out.join("\n")
}

/// Keep bar charts and aligned blocks in a pre block, since they need a monospace font.
fn monospace_runs(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        if BAR_LINE_RE.is_match(line) {
            block.push(line);
            continue;
        }
        if !block.is_empty() {
            out.push(format!("<pre>{}</pre>", block.join("\n")));
            block.clear();
        }
        out.push(line.to_string());
    }
    if !block.is_empty() {
        out.push(format!("<pre>{}</pre>", block.join("\n")));
    }
    out.join("\n")
}

/// `re.sub` for a pattern without lookaround: left to right, non-overlapping.
fn sub_re(
    re: &Regex,
    text: &str,
    mut replace: impl FnMut(&regex::Captures<'_>) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in re.captures_iter(text) {
        let Some(m) = caps.get(0) else { continue };
        out.push_str(&text[last..m.start()]);
        out.push_str(&replace(&caps));
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// `re.sub` for a pattern that needs lookaround (fancy-regex backtracks on those).
fn sub_fancy(
    re: &FancyRegex,
    text: &str,
    mut replace: impl FnMut(&fancy_regex::Captures<'_>) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in re.captures_iter(text) {
        let Ok(caps) = caps else { break };
        let Some(m) = caps.get(0) else { continue };
        out.push_str(&text[last..m.start()]);
        out.push_str(&replace(&caps));
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

fn inline(text: &str) -> String {
    // Inline code is stashed first so a bold span can wrap it: `**not `x` here**` used to break
    // because the code split landed between the asterisks.
    let mut codes: Vec<(String, String)> = Vec::new();

    let work = sub_re(&INLINE_CODE_RE, text, |caps| {
        let key = format!("\x00{}\x00", codes.len());
        let body = escape(caps.get(1).map_or("", |m| m.as_str()));
        codes.push((key.clone(), format!("<code>{body}</code>")));
        key
    });

    let mut work = escape(&work);
    work = sub_re(&HEADING_RE, &work, |caps| format!("<b>{}</b>", &caps[2]));
    work = sub_re(&LINK_RE, &work, |caps| {
        format!("<a href=\"{}\">{}</a>", escape_url(&caps[2]), &caps[1])
    });
    work = sub_fancy(&BOLD_RE, &work, |caps| format!("<b>{}</b>", &caps[1]));
    work = sub_fancy(&ITALIC_RE, &work, |caps| format!("<i>{}</i>", &caps[1]));
    work = sub_fancy(&STRIKE_RE, &work, |caps| format!("<s>{}</s>", &caps[1]));
    work = sub_re(&BULLET_RE, &work, |_| "• ".to_string());
    work = sub_re(&QUOTE_RE, &work, |caps| {
        format!("<blockquote>{}</blockquote>", &caps[1])
    });
    work = monospace_runs(&work);
    for (key, rendered) in &codes {
        work = work.replace(key.as_str(), rendered);
    }
    work
}

/// Convert agent markdown to Telegram-safe HTML.
pub fn to_html(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let text = tables_to_fences(&text.replace("\r\n", "\n"));
    let mut parts: Vec<String> = Vec::new();
    for segment in segments(&text) {
        if segment.kind == SegmentKind::Code {
            // the newlines around a block are layout, already given by <pre>
            if let Some(last) = parts.last_mut()
                && last.ends_with('\n')
            {
                last.pop();
            }
            parts.push(fence(&segment.language, &segment.body));
        } else {
            let body = if parts.is_empty() {
                segment.body
            } else {
                format!("\n{}", segment.body)
            };
            parts.push(inline(&body));
        }
    }
    parts.concat()
}

/// Cut prose into (is_table, lines) runs; one pipe line alone is text, not a table.
fn table_runs(body: &str) -> Vec<(bool, Vec<String>)> {
    let mut runs: Vec<(bool, Vec<String>)> = Vec::new();
    for line in body.split('\n') {
        let row = TABLE_ROW_RE.is_match(line);
        match runs.last_mut() {
            Some(last) if last.0 == row => last.1.push(line.to_string()),
            _ => runs.push((row, vec![line.to_string()])),
        }
    }
    let mut merged: Vec<(bool, Vec<String>)> = Vec::new();
    for (is_table, lines) in runs {
        let is_table = is_table && lines.len() > 1;
        match merged.last_mut() {
            Some(last) if !is_table && !last.0 => last.1.extend(lines),
            _ => merged.push((is_table, lines)),
        }
    }
    merged
}

/// True when the markdown holds a table outside a code fence.
pub fn has_table(text: &str) -> bool {
    segments(&text.replace("\r\n", "\n"))
        .into_iter()
        .filter(|segment| segment.kind == SegmentKind::Text)
        .any(|segment| table_runs(&segment.body).into_iter().any(|(is, _)| is))
}

fn rich_table(rows: &[String]) -> String {
    let grid: Vec<Vec<String>> = rows
        .iter()
        .filter(|row| !TABLE_SEP_RE.is_match(row))
        .map(|row| {
            row.trim()
                .trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_string())
                .collect()
        })
        .collect();
    if grid.is_empty() {
        return String::new();
    }
    let width = grid.iter().map(Vec::len).max().unwrap_or(0);
    if width > RICH_TABLE_COLUMNS {
        return to_html(&table_block(rows));
    }
    let mut out = String::new();
    for (index, cells) in grid.iter().enumerate() {
        let tag = if index == 0 { "th" } else { "td" };
        let mut cells = cells.clone();
        cells.resize(width, String::new());
        out.push_str("<tr>");
        for cell in &cells {
            out.push_str(&format!("<{tag}>{}</{tag}>", inline(cell)));
        }
        out.push_str("</tr>");
    }
    format!("<table>{out}</table>")
}

/// Split `text` into (piece, was_a_block_capture) the way `re.split` with one capturing group does.
fn split_keep(re: &Regex, text: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut last = 0;
    for caps in re.captures_iter(text) {
        let Some(m) = caps.get(0) else { continue };
        out.push((text[last..m.start()].to_string(), false));
        out.push((m.as_str().to_string(), true));
        last = m.end();
    }
    out.push((text[last..].to_string(), false));
    out
}

/// Rich HTML folds bare newlines into spaces: a blank line opens a `<p>`, a single one is `<br/>`.
fn rich_prose(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for (piece, is_block) in split_keep(&RICH_BLOCK_RE, &inline(text)) {
        if is_block {
            out.push(piece);
            continue;
        }
        for paragraph in PARAGRAPH_RE.split(&piece) {
            let paragraph = paragraph.trim_matches('\n');
            if !paragraph.trim().is_empty() {
                out.push(format!("<p>{}</p>", paragraph.replace('\n', "<br/>")));
            }
        }
    }
    out.join("\n")
}

/// Convert agent markdown to the html of a Telegram rich message, tables as real tables.
pub fn to_rich_html(text: &str) -> String {
    let mut blocks: Vec<String> = Vec::new();
    for segment in segments(&text.replace("\r\n", "\n")) {
        if segment.kind == SegmentKind::Code {
            blocks.push(fence(&segment.language, &segment.body));
            continue;
        }
        for (is_table, lines) in table_runs(&segment.body) {
            let rendered = if is_table {
                rich_table(&lines)
            } else {
                rich_prose(&lines.join("\n"))
            };
            if !rendered.is_empty() {
                blocks.push(rendered);
            }
        }
    }
    blocks.join("\n")
}

/// Cut a long answer into messages at line breaks. A cut inside a code block closes the block in
/// this message and opens it again, same fence and language, in the next, so every message renders
/// its code as code instead of one unclosed block and bare lines after it. Splitting happens on the
/// markdown, before any transport converts it.
pub fn split_markdown(text: &str, limit: usize) -> Vec<String> {
    struct Cut {
        out: Vec<String>,
        current: Vec<String>,
        size: i64,
        // the open fence ("```bash", "```"), or nothing outside a code block
        opener: Option<String>,
        marker: String,
    }

    impl Cut {
        fn cut(&mut self) {
            match self.opener.as_deref() {
                Some(opened) => {
                    if self.current.len() > 1
                        && self.current.last().map(String::as_str) == Some(opened)
                    {
                        self.current.pop(); // a fence that just opened moves with its code
                        self.out
                            .push(self.current.join("\n").trim_end_matches('\n').to_string());
                    } else {
                        let mut body = self.current.clone();
                        if !self.marker.is_empty() {
                            body.push(self.marker.clone());
                        }
                        self.out.push(body.join("\n"));
                    }
                    self.current = vec![opened.to_string()];
                    self.size = text_len(opened) as i64 + 1;
                }
                None => {
                    self.out.push(self.current.join("\n"));
                    self.current = Vec::new();
                    self.size = 0;
                }
            }
        }
    }

    let mut state = Cut {
        out: Vec::new(),
        current: Vec::new(),
        size: 0,
        opener: None,
        marker: String::new(),
    };

    for line in text.split('\n') {
        let mut line = line.to_string();
        let closing = if state.marker.is_empty() {
            0
        } else {
            text_len(&state.marker) as i64 + 1
        };
        while state.size + text_len(&line) as i64 + closing > limit as i64 {
            let opener_text = state.opener.as_deref().unwrap_or("");
            let same_as_opener = state.current.len() == 1 && state.current[0] == opener_text;
            if !state.current.is_empty() && !same_as_opener {
                state.cut();
                continue;
            }
            // one line too long even alone
            let room = std::cmp::max(1, limit as i64 - state.size - closing) as usize;
            if line.is_empty() && same_as_opener {
                // An empty line that cannot fit beside a freshly opened fence: taking the room
                // writes nothing, and cutting again returns to this same state. Python spins
                // here; no reachable limit is this small, and stopping is the honest answer.
                state.current.push(String::new());
                state.size += 1;
                break;
            }
            let head: String = line.chars().take(room).collect();
            let tail_start = head.len();
            state.current.push(head);
            state.size += room as i64 + 1;
            line = line[tail_start..].to_string();
            state.cut();
        }
        state.current.push(line.clone());
        state.size += text_len(&line) as i64 + 1;
        let stripped = line.trim();
        if !state.marker.is_empty() {
            let marker_char = state.marker.chars().next().expect("non-empty marker");
            if !stripped.is_empty()
                && stripped.chars().all(|ch| ch == marker_char)
                && text_len(stripped) >= text_len(&state.marker)
            {
                state.opener = None;
                state.marker.clear();
            }
        } else if let Some(opened) = FENCE_OPEN_RE.captures(&line) {
            let marker = opened.name("fence").map_or("", |m| m.as_str());
            state.marker = marker.to_string();
            state.opener = Some(format!(
                "{}{}",
                marker,
                opened.name("info").map_or("", |m| m.as_str())
            ));
        }
    }
    if !state.current.is_empty() {
        state.out.push(state.current.join("\n"));
    }
    if state.out.is_empty() {
        return vec![String::new()];
    }
    state.out
}

/// Split on blank lines so a table or a fence is never cut in half.
///
/// Rendering happens after splitting: a table that lost its header row would be just a line of
/// pipes again.
pub fn split_blocks(text: &str, limit: usize) -> Vec<String> {
    let blank_lines = Regex::new(r"\n{2,}").expect("blank lines");
    let mut blocks: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for block in blank_lines.split(text) {
        let block = block.trim_matches('\n');
        if block.is_empty() {
            continue;
        }
        let mut candidate: Vec<String> = current.clone();
        candidate.push(block.to_string());
        if text_len(&candidate.join("\n\n")) > limit && !current.is_empty() {
            blocks.push(current.join("\n\n"));
            current = vec![block.to_string()];
        } else {
            current.push(block.to_string());
        }
    }
    if !current.is_empty() {
        blocks.push(current.join("\n\n"));
    }

    let mut out: Vec<String> = Vec::new();
    for block in blocks {
        let mut rest = block;
        while text_len(&rest) > limit {
            let head: String = rest.chars().take(limit).collect();
            let head_len = head.len();
            out.push(head);
            rest = rest[head_len..].to_string();
        }
        if !rest.is_empty() {
            out.push(rest);
        }
    }
    out
}

/// Named entities generated HTML can actually contain. Python decodes the whole HTML5 table;
/// nothing we render produces anything outside this set, and unknown names stay as written there
/// too.
const NAMED_ENTITIES: &[(&str, char)] = &[
    ("amp", '&'),
    ("apos", '\''),
    ("deg", '°'),
    ("gt", '>'),
    ("hellip", '…'),
    ("laquo", '«'),
    ("ldquo", '“'),
    ("lsquo", '‘'),
    ("lt", '<'),
    ("mdash", '—'),
    ("middot", '·'),
    ("nbsp", '\u{a0}'),
    ("ndash", '–'),
    ("quot", '"'),
    ("raquo", '»'),
    ("rdquo", '”'),
    ("rsquo", '’'),
    ("times", '×'),
];

fn unescape_html(text: &str) -> String {
    sub_re(&ENTITY_RE, text, |caps| {
        if let Some(m) = caps.get(1) {
            let value: u32 = m.as_str().parse().unwrap_or(0xFFFD);
            return char::from_u32(value).unwrap_or('\u{fffd}').to_string();
        }
        if let Some(m) = caps.get(2) {
            let value = u32::from_str_radix(m.as_str(), 16).unwrap_or(0xFFFD);
            return char::from_u32(value).unwrap_or('\u{fffd}').to_string();
        }
        let name = caps.get(3).map_or("", |m| m.as_str());
        match NAMED_ENTITIES.iter().find(|(key, _)| *key == name) {
            Some((_, ch)) => ch.to_string(),
            None => caps
                .get(0)
                .map_or(String::new(), |m| m.as_str().to_string()),
        }
    })
}

/// Plain-text fallback: drop tags and unescape entities.
pub fn strip_html(text: &str) -> String {
    let tag = Regex::new(r"<[^>]+>").expect("tag");
    unescape_html(&tag.replace_all(text, ""))
}

/// The size Telegram measures: the text the reader gets, in UTF-16 units.
pub fn visible_length(html_text: &str) -> usize {
    strip_html(html_text).encode_utf16().count()
}

/// What one token of rendered HTML adds to the message Telegram measures.
fn token_units(token: &str) -> usize {
    if token.starts_with('<') {
        return 0; // markup is not text
    }
    if text_len(token) > 2 && token.starts_with('&') && token.ends_with(';') {
        return 1; // an entity is one character once Telegram parses it
    }
    match token.chars().next() {
        Some(ch) if (ch as u32) > 0xFFFF => 2,
        _ => 1,
    }
}

/// Cut pre-rendered Telegram HTML into messages of at most `limit` visible characters.
///
/// A card (a plan checklist, a tool block) is rendered before the transport sees it, so no splitter
/// upstream can be trusted to have kept it short. The cut lands just after a line break where one is
/// within reach, never inside a tag or an entity, and every tag still open at the cut is closed here
/// and reopened in the next message, so each message is valid HTML.
pub fn split_html(text: &str, limit: usize) -> Vec<String> {
    let limit = std::cmp::max(2, limit); // two units is one emoji: below that a message could not advance
    if visible_length(text) <= limit {
        return vec![text.to_string()];
    }
    let tokens: Vec<&str> = RENDERED_TOKEN_RE
        .find_iter(text)
        .map(|m| m.as_str())
        .collect();
    let mut out: Vec<String> = Vec::new();
    // the tags open at this message's start, outermost first
    let mut prefix: Vec<(String, String)> = Vec::new();
    let mut start = 0;
    while start < tokens.len() {
        let mut stack = prefix.clone();
        let mut body: Vec<&str> = Vec::new();
        let mut used = 0;
        let mut index = start;
        let mut break_at: Option<usize> = None;
        let mut break_used = 0;
        let mut break_stack = prefix.clone();
        while index < tokens.len() {
            let token = tokens[index];
            let units = token_units(token);
            if used + units > limit {
                break;
            }
            body.push(token);
            used += units;
            if token.starts_with('<')
                && let Some(tag) = RENDERED_TAG_RE.captures(token)
            {
                let closing = tag.get(1).map_or("", |m| m.as_str());
                let name = tag.get(2).map_or("", |m| m.as_str());
                let empty = tag.get(3).map_or("", |m| m.as_str());
                match (!closing.is_empty(), empty.is_empty()) {
                    // a closing tag drops everything opened after its counterpart
                    (true, _) => {
                        if let Some(position) = stack.iter().rposition(|(open, _)| open == name) {
                            stack.truncate(position);
                        }
                    }
                    (false, true) => stack.push((name.to_string(), token.to_string())),
                    (false, false) => {}
                }
            }
            index += 1;
            if token == "\n" {
                break_at = Some(body.len());
                break_used = used;
                break_stack = stack.clone();
            }
        }
        if let Some(at) = break_at {
            // a break too near the start is no break
            if at > 0 && break_used * 2 >= limit {
                index = start + at;
                stack = break_stack;
                body.truncate(at);
            }
        }
        let mut chunk = String::new();
        for (_name, markup) in &prefix {
            chunk.push_str(markup);
        }
        for token in &body {
            chunk.push_str(token);
        }
        for (name, _markup) in stack.iter().rev() {
            chunk.push_str("</");
            chunk.push_str(name);
            chunk.push('>');
        }
        out.push(chunk);
        prefix = stack;
        start = index;
    }
    out
}

/// Split agent markdown so every rendered message fits `limit` visible characters.
///
/// `split_markdown` counts the markdown; the transport counts the rendered message, where an emoji
/// is two units and a padded table is longer than its source. A part that still renders too long is
/// split again with a budget scaled by how far over it went, which ends because every round leaves a
/// shorter part behind.
pub fn fit_markdown(text: &str, limit: usize) -> Vec<String> {
    let mut pending: Vec<String> = vec![text.to_string()];
    let mut out: Vec<String> = Vec::new();
    while !pending.is_empty() {
        let part = pending.remove(0);
        let rendered = visible_length(&to_html(&part));
        let chars = text_len(&part);
        if rendered <= limit || chars < 2 {
            out.push(part);
            continue;
        }
        let budget = std::cmp::max(1, chars * limit / rendered);
        let pieces = split_markdown(&part, std::cmp::min(budget, chars - 1));
        let next = if pieces.len() > 1 {
            pieces
        } else {
            split_markdown(&part, std::cmp::max(1, chars / 2))
        };
        pending.splice(0..0, next);
    }
    out
}

/// omp injects MCP connect failures into the agent's own message stream; they are diagnostics for
/// us, not something to read in the chat. A failure ends at its line, or at the restart sentence, so
/// the agent's own answer after it survives.
pub fn strip_agent_noise(text: &str) -> String {
    sub_fancy(&MCP_NOISE_RE, text, |_| String::new())
        .trim()
        .to_string()
}

/// Strip the markdown markers that look like noise in a plain-text fallback.
pub fn to_plain(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let joined = segments(&text)
        .into_iter()
        .map(|segment| segment.body)
        .collect::<Vec<_>>()
        .join("\n");
    let markers = Regex::new(r"\*\*|~~|`").expect("markers");
    markers.replace_all(&joined, "").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fenced_block_becomes_pre_code_with_language() {
        assert_eq!(
            to_html("```bash\nls -la\n```"),
            "<pre><code class=\"language-bash\">ls -la</code></pre>"
        );
    }

    #[test]
    fn an_unterminated_fence_is_closed_not_swallowed() {
        // a half-streamed reply must still produce valid HTML
        let html = to_html("intro\n\n```python\nprint(1)\n");
        assert!(html.starts_with("intro"));
        assert!(html.ends_with("</code></pre>"));
        assert!(html.contains("print(1)"));
    }

    #[test]
    fn a_fence_inside_a_list_item_keeps_its_code_unindented() {
        // models indent a fence under a bullet; the indent is markdown, not part of the code
        let html = to_html("- step one\n  ```bash\n  ls -la\n  ```\n- step two");
        assert!(html.contains("<pre><code class=\"language-bash\">ls -la</code></pre>"));
        assert!(html.contains("step two"));
    }

    #[test]
    fn a_tilde_fence_is_code_not_strikethrough() {
        assert_eq!(to_html("~~~\nhello\n~~~"), "<pre>hello</pre>");
    }

    #[test]
    fn a_longer_fence_can_hold_a_shorter_one() {
        assert_eq!(
            to_html("````md\n```bash\nls\n```\n````"),
            "<pre><code class=\"language-md\">```bash\nls\n```</code></pre>"
        );
    }

    #[test]
    fn a_fence_with_windows_line_endings_is_code() {
        let html = to_html("x\r\n```bash\r\nls\r\n```\r\n");
        assert!(html.contains("<pre><code class=\"language-bash\">ls</code></pre>"));
    }

    #[test]
    fn a_long_answer_is_split_outside_its_code_blocks() {
        // a cut inside a fence left an unclosed block in one message and bare code in the next
        let code = (0..400)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("Intro paragraph.\n\n```bash\n{code}\n```\n\nOutro.");
        let parts = split_markdown(&text, 1000);
        assert!(parts.len() > 1);
        for part in &parts {
            let html = to_html(part);
            assert_eq!(html.matches("<pre").count(), html.matches("</pre>").count());
            assert!(!html.contains("```"), "{}", &part[..part.len().min(80)]);
            // every code line still reads as code: inside a <pre> of its own message
            let mut outside = html.clone();
            for block in html.split("<pre").skip(1) {
                let whole = format!("<pre{}</pre>", block.split("</pre>").next().unwrap_or(""));
                outside = outside.replace(&whole, "");
            }
            assert!(!outside.contains("line 2") && !outside.contains("line 3"));
        }
    }

    #[test]
    fn a_split_inside_a_four_backtick_block_closes_it() {
        let code = (0..400)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        for part in split_markdown(&format!("````md\n{code}\n````"), 1000) {
            let html = to_html(&part);
            assert!(html.starts_with("<pre") && html.ends_with("</pre>"));
            assert!(!html.contains('`'));
        }
    }

    #[test]
    fn an_overlong_code_line_stays_code_in_every_message() {
        for part in split_markdown(&format!("```text\n{}\n```", "x".repeat(2500)), 1000) {
            let html = to_html(&part);
            assert!(html.starts_with("<pre") && html.ends_with("</pre>"));
            assert!(text_len(&part) <= 1000);
        }
    }

    #[test]
    fn inline_code_and_escaping() {
        let html = to_html("use `parse_mode=HTML` for <b>raw</b> & safe");
        assert!(html.contains("<code>parse_mode=HTML</code>"));
        assert!(html.contains("&lt;b&gt;raw&lt;/b&gt;"));
        assert!(html.contains("&amp; safe"));
    }

    #[test]
    fn headings_bold_italic_strike_links_bullets_quotes() {
        let html = to_html(
            "## Judul\n**tebal** dan *miring* dan ~~coret~~\n- satu\n> kutipan\n\
             [repo](https://example.com/x)",
        );
        assert!(html.contains("<b>Judul</b>"));
        assert!(html.contains("<b>tebal</b>"));
        assert!(html.contains("<i>miring</i>"));
        assert!(html.contains("<s>coret</s>"));
        assert!(html.contains("• satu"));
        assert!(html.contains("<blockquote>kutipan</blockquote>"));
        assert!(html.contains("<a href=\"https://example.com/x\">repo</a>"));
    }

    #[test]
    fn plain_fallback_drops_markers() {
        let plain = to_plain("**bold** and `code` and ```block```");
        assert!(!plain.contains("**"));
        assert!(!plain.contains('`'));
    }

    #[test]
    fn empty_input() {
        assert_eq!(to_html(""), "");
    }

    #[test]
    fn bar_chart_lines_become_a_pre_block() {
        let sample = "Context window: 1048576 tokens (4% used)\n  System prompt    [░░░░░░░░] 1%  6292 tokens\n  Free             [████████] 66%  689874 tokens\n\nTail text";
        let html = to_html(sample);
        assert!(html.contains("Context window"));
        let pre = html
            .split("<pre>")
            .nth(1)
            .unwrap()
            .split("</pre>")
            .next()
            .unwrap();
        assert!(pre.contains("[░░░░░░░░] 1%") && pre.contains("[████████] 66%"));
        assert!(!pre.contains("Tail text"));
    }

    #[test]
    fn agent_mcp_failure_notice_is_stripped() {
        let noise = "MCP srv \"honcho\" failed to connect: MCP subprocess closed stdout before responding. Its tools are unavailable until the client restarts the session.";
        assert_eq!(strip_agent_noise(&noise.repeat(4)), "");
        assert_eq!(
            strip_agent_noise(&format!("{noise}Jawaban asli.")),
            "Jawaban asli."
        );
        assert_eq!(
            strip_agent_noise("MCP servers 'foo' failed to connect: boom\n\nThe answer is 42."),
            "The answer is 42."
        );
    }

    #[test]
    fn a_quote_in_a_url_cannot_break_out_of_the_href() {
        let html = to_html("[click](https://example.com/a\"onmouseover=\"alert(1))");
        assert!(!html.contains("\"onmouseover"));
    }

    #[test]
    fn strip_html_unwraps_a_rendered_tool_block() {
        let body =
            crate::tg_html::tool_block("execute", "", "ls | head -1", "a<b", "", "", &[], "");
        let plain = strip_html(&body);
        assert!(!plain.contains("<pre>") && !plain.contains("<code>"));
        assert!(plain.contains("a<b")); // escaped in HTML, restored by the plain-text fallback
        assert_eq!(plain.split('\n').next().unwrap(), "🔧 execute");
    }

    #[test]
    fn a_markdown_table_becomes_a_monospace_block() {
        let html = to_html("| Provider | Status |\n|---|---|\n| **Z.AI** | `ok` |\n");
        assert!(html.contains("<pre>") && html.contains("</pre>"));
        assert!(!html.contains('|')); // the pipes are gone
        assert!(!html.contains("<b>") && !html.contains("<code>Provider"));
        assert!(html.contains("Z.AI") && html.contains("Provider"));
        assert!(html.starts_with("<pre>") && !html.starts_with("<pre>\n"));
    }

    #[test]
    fn a_single_pipe_line_is_left_alone() {
        assert!(!to_html("| not a table").contains("<pre>"));
    }

    #[test]
    fn bold_can_wrap_inline_code() {
        assert_eq!(
            to_html("no **`MenuBarExtra`** at all"),
            "no <b><code>MenuBarExtra</code></b> at all"
        );
        assert_eq!(
            to_html("**`a/b` is dead.** Do not use it."),
            "<b><code>a/b</code> is dead.</b> Do not use it."
        );
    }

    #[test]
    fn code_content_is_escaped_not_parsed() {
        assert_eq!(
            to_html("a `<tag>` and & here"),
            "a <code>&lt;tag&gt;</code> and &amp; here"
        );
    }

    #[test]
    fn split_blocks_keeps_a_table_together() {
        let body = format!(
            "intro\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n{}",
            "x".repeat(60)
        );
        let chunks = split_blocks(&body, 40);
        let table_chunk = chunks.iter().find(|c| c.contains("| a |")).unwrap();
        assert!(table_chunk.contains("| 1 | 2 |")); // header and body stayed together
        assert!(to_html(table_chunk).contains("<pre>"));
    }

    #[test]
    fn telegram_counts_the_message_not_the_markup() {
        // the cap is on the text after entities are parsed: `&lt;` is one character there, and an
        // emoji outside the BMP is two
        assert_eq!(visible_length("a &lt; b"), 5);
        assert_eq!(visible_length("<b>tebal</b>"), 5);
        assert_eq!(visible_length("🔧"), 2);
        assert_eq!(visible_length(""), 0);
    }

    #[test]
    fn a_rendered_card_is_cut_into_messages_telegram_accepts() {
        let card = format!(
            "📋 <b>Todo</b> · 0/40 done\n{}",
            (0..40)
                .map(|i| format!("⬜ step {i}: port the memory records and check each one"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let parts = split_html(&card, 700);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(visible_length(part) <= 700);
        }
        let joined: String = parts.concat();
        assert_eq!(strip_html(&joined), strip_html(&card)); // nothing lost, nothing repeated
    }

    #[test]
    fn a_cut_inside_a_pre_block_closes_and_reopens_it() {
        let card = format!(
            "🔧 <code>bash</code>\n<pre>{}</pre>",
            (0..120)
                .map(|i| format!("line {i} of output & more"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let parts = split_html(&card, 500);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(visible_length(part) <= 500);
            assert_eq!(part.matches("<pre>").count(), 1);
            assert_eq!(part.matches("</pre>").count(), 1);
        }
        assert!(parts[0].contains("line 0 of output & more"));
        assert!(parts.last().unwrap().contains("line 119 of output & more"));
    }

    #[test]
    fn a_cut_never_lands_inside_a_tag_or_an_entity() {
        let card = format!("<b>{}</b>", "&amp;".repeat(400));
        let parts = split_html(&card, 64);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(visible_length(part) <= 64);
            assert_eq!(part.matches('&').count(), part.matches("&amp;").count());
            assert_eq!(part.matches("<b>").count(), 1);
            assert_eq!(part.matches("</b>").count(), 1);
        }
    }

    #[test]
    fn a_markdown_answer_is_fitted_to_what_telegram_counts() {
        let text = format!(
            "{}\n\n```bash\n{}\n```",
            "🔧".repeat(3000),
            (0..200)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let parts = fit_markdown(&text, 4000);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(visible_length(&to_html(part)) <= 4000);
            let html = to_html(part);
            assert_eq!(html.matches("<pre").count(), html.matches("</pre>").count());
        }
        assert_eq!(
            parts
                .iter()
                .map(|part| part.matches("🔧").count())
                .sum::<usize>(),
            3000
        );
        assert!(parts.iter().any(|part| part.contains("line 199")));
    }

    #[test]
    fn a_markdown_answer_that_already_fits_is_one_message() {
        assert_eq!(
            fit_markdown("jawaban singkat", 4000),
            vec!["jawaban singkat"]
        );
    }

    #[test]
    fn a_table_becomes_a_native_table_with_inline_cells() {
        let out = to_rich_html("intro\n\n| a | b |\n|---|---|\n| `x<1` | **y** |\n\nafter");
        assert!(out.contains("<table><tr><th>a</th><th>b</th></tr>"));
        assert!(out.contains("<td><code>x&lt;1</code></td><td><b>y</b></td>"));
        assert!(out.starts_with("<p>intro</p>") && out.ends_with("<p>after</p>"));
    }

    #[test]
    fn single_newlines_survive_as_breaks() {
        // rich html folds a bare newline into a space, which would glue bullets together
        assert!(to_rich_html("- a\n- b\n\n| h |\n|---|\n| v |").contains("<p>• a<br/>• b</p>"));
    }

    #[test]
    fn a_table_inside_a_fence_is_not_a_table() {
        assert!(!has_table("```\n| a | b |\n|---|---|\n```"));
        assert!(!has_table("| just one pipe line |"));
        assert!(has_table("| a |\n|---|\n| 1 |"));
    }

    #[test]
    fn a_table_wider_than_telegram_allows_stays_monospace() {
        let header = format!(
            "|{}|",
            (0..21)
                .map(|i| format!(" c{i} "))
                .collect::<Vec<_>>()
                .join("|")
        );
        let out = to_rich_html(&format!("{header}\n{header}"));
        assert!(!out.contains("<table>") && out.contains("<pre>"));
    }

    /// `to_html` output captured from the Python implementation; the port must stay
    /// byte-identical.
    const GOLDEN_HTML: &[(&str, &str)] = &[
        // fenced_bash
        (
            r####"```bash
ls -la
```"####,
            r####"<pre><code class="language-bash">ls -la</code></pre>"####,
        ),
        // unterminated_fence
        (
            r####"intro

```python
print(1)
"####,
            r####"intro<pre><code class="language-python">print(1)</code></pre>"####,
        ),
        // fence_in_list
        (
            r####"- step one
  ```bash
  ls -la
  ```
- step two"####,
            r####"• step one<pre><code class="language-bash">ls -la</code></pre>
• step two"####,
        ),
        // tilde_fence
        (
            r####"~~~
hello
~~~"####,
            r####"<pre>hello</pre>"####,
        ),
        // longer_fence
        (
            r####"````md
```bash
ls
```
````"####,
            r####"<pre><code class="language-md">```bash
ls
```</code></pre>"####,
        ),
        // crlf_fence
        (
            r####"x
```bash
ls
```
"####,
            r####"x<pre><code class="language-bash">ls</code></pre>
"####,
        ),
        // table
        (
            r####"| Provider | Status |
|---|---|
| **Z.AI** | `ok` |
"####,
            r####"<pre><code class="language-text">Provider  Status
--------  ------
Z.AI      ok</code></pre>
"####,
        ),
        // single_pipe
        (r####"| not a table"####, r####"| not a table"####),
        // nested_lists
        (
            r####"- one
  - two
    - three
* star
+ plus
> quoted line"####,
            r####"• one
• two
• three
• star
• plus
<blockquote>quoted line</blockquote>"####,
        ),
        // headings_bold
        (
            r####"## Judul
### More
**tebal** dan *miring* dan ~~coret~~
- satu
> kutipan"####,
            r####"<b>Judul</b>
<b>More</b>
<b>tebal</b> dan <i>miring</i> dan <s>coret</s>
• satu
<blockquote>kutipan</blockquote>"####,
        ),
        // links
        (
            r####"[repo](https://example.com/x) and [q](https://example.com/a"onmouseover="alert(1)) and [amp](https://a.example/?a=1&b=2)"####,
            r####"<a href="https://example.com/x">repo</a> and <a href="https://example.com/a&quot;onmouseover=&quot;alert(1">q</a>) and <a href="https://a.example/?a=1&amp;amp;b=2">amp</a>"####,
        ),
        // bold_code
        (
            r####"no **`MenuBarExtra`** at all and **`a/b` is dead.** Do not use it."####,
            r####"no <b><code>MenuBarExtra</code></b> at all and <b><code>a/b</code> is dead.</b> Do not use it."####,
        ),
        // code_escape
        (
            r####"a `<tag>` and & here"####,
            r####"a <code>&lt;tag&gt;</code> and &amp; here"####,
        ),
        // bar_chart
        (
            r####"Context window: 1048576 tokens (4% used)
  System prompt    [░░░░░░░░] 1%  6292 tokens
  Free             [████████] 66%  689874 tokens

Tail text"####,
            r####"Context window: 1048576 tokens (4% used)
<pre>  System prompt    [░░░░░░░░] 1%  6292 tokens
  Free             [████████] 66%  689874 tokens</pre>

Tail text"####,
        ),
        // italic_edges
        (
            r####"a *b* c, 2*3*4 = 24, **bold** then *it* and snake_case_word"####,
            r####"a <i>b</i> c, 2*3*4 = 24, <b>bold</b> then <i>it</i> and snake_case_word"####,
        ),
        // wide_table
        (
            r####"| c0 | c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 | c11 | c12 | c13 | c14 | c15 | c16 | c17 | c18 | c19 | c20 |
| c0 | c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 | c11 | c12 | c13 | c14 | c15 | c16 | c17 | c18 | c19 | c20 |"####,
            r####"<pre><code class="language-text">c0  c1  c2  c3  c4  c5  c6  c7  c8  c9  c10  c11  c12  c13  c14  c15  c16  c17  c18  c19  c20
--  --  --  --  --  --  --  --  --  --  ---  ---  ---  ---  ---  ---  ---  ---  ---  ---  ---
c0  c1  c2  c3  c4  c5  c6  c7  c8  c9  c10  c11  c12  c13  c14  c15  c16  c17  c18  c19  c20</code></pre>"####,
        ),
        // task_list
        (
            r####"- [ ] todo
- [x] done

1. first
2. second"####,
            r####"• [ ] todo
• [x] done

1. first
2. second"####,
        ),
        // fence_no_lang
        (
            r####"```
plain code
```"####,
            r####"<pre>plain code</pre>"####,
        ),
        // multiple_blocks
        (
            r####"intro

```js
const a = 1;
```

mid

```
raw
```

end"####,
            r####"intro<pre><code class="language-js">const a = 1;</code></pre>

mid<pre>raw</pre>

end"####,
        ),
        // table_then_text
        (
            r####"| a | b |
|---|---|
| 1 | 2 |

after the table

| c |
|---|
| 3 |"####,
            r####"<pre><code class="language-text">a  b
-  -
1  2</code></pre>

after the table<pre><code class="language-text">c
-
3</code></pre>"####,
        ),
        // emoji_near_limit
        (
            r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧"####,
            r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧"####,
        ),
        // long_code
        (
            r####"```text
line 0 of output & more
line 1 of output & more
line 2 of output & more
line 3 of output & more
line 4 of output & more
line 5 of output & more
line 6 of output & more
line 7 of output & more
line 8 of output & more
line 9 of output & more
line 10 of output & more
line 11 of output & more
line 12 of output & more
line 13 of output & more
line 14 of output & more
line 15 of output & more
line 16 of output & more
line 17 of output & more
line 18 of output & more
line 19 of output & more
line 20 of output & more
line 21 of output & more
line 22 of output & more
line 23 of output & more
line 24 of output & more
line 25 of output & more
line 26 of output & more
line 27 of output & more
line 28 of output & more
line 29 of output & more
line 30 of output & more
line 31 of output & more
line 32 of output & more
line 33 of output & more
line 34 of output & more
line 35 of output & more
line 36 of output & more
line 37 of output & more
line 38 of output & more
line 39 of output & more
line 40 of output & more
line 41 of output & more
line 42 of output & more
line 43 of output & more
line 44 of output & more
line 45 of output & more
line 46 of output & more
line 47 of output & more
line 48 of output & more
line 49 of output & more
line 50 of output & more
line 51 of output & more
line 52 of output & more
line 53 of output & more
line 54 of output & more
line 55 of output & more
line 56 of output & more
line 57 of output & more
line 58 of output & more
line 59 of output & more
line 60 of output & more
line 61 of output & more
line 62 of output & more
line 63 of output & more
line 64 of output & more
line 65 of output & more
line 66 of output & more
line 67 of output & more
line 68 of output & more
line 69 of output & more
line 70 of output & more
line 71 of output & more
line 72 of output & more
line 73 of output & more
line 74 of output & more
line 75 of output & more
line 76 of output & more
line 77 of output & more
line 78 of output & more
line 79 of output & more
line 80 of output & more
line 81 of output & more
line 82 of output & more
line 83 of output & more
line 84 of output & more
line 85 of output & more
line 86 of output & more
line 87 of output & more
line 88 of output & more
line 89 of output & more
line 90 of output & more
line 91 of output & more
line 92 of output & more
line 93 of output & more
line 94 of output & more
line 95 of output & more
line 96 of output & more
line 97 of output & more
line 98 of output & more
line 99 of output & more
line 100 of output & more
line 101 of output & more
line 102 of output & more
line 103 of output & more
line 104 of output & more
line 105 of output & more
line 106 of output & more
line 107 of output & more
line 108 of output & more
line 109 of output & more
line 110 of output & more
line 111 of output & more
line 112 of output & more
line 113 of output & more
line 114 of output & more
line 115 of output & more
line 116 of output & more
line 117 of output & more
line 118 of output & more
line 119 of output & more
```"####,
            r####"<pre><code class="language-text">line 0 of output &amp; more
line 1 of output &amp; more
line 2 of output &amp; more
line 3 of output &amp; more
line 4 of output &amp; more
line 5 of output &amp; more
line 6 of output &amp; more
line 7 of output &amp; more
line 8 of output &amp; more
line 9 of output &amp; more
line 10 of output &amp; more
line 11 of output &amp; more
line 12 of output &amp; more
line 13 of output &amp; more
line 14 of output &amp; more
line 15 of output &amp; more
line 16 of output &amp; more
line 17 of output &amp; more
line 18 of output &amp; more
line 19 of output &amp; more
line 20 of output &amp; more
line 21 of output &amp; more
line 22 of output &amp; more
line 23 of output &amp; more
line 24 of output &amp; more
line 25 of output &amp; more
line 26 of output &amp; more
line 27 of output &amp; more
line 28 of output &amp; more
line 29 of output &amp; more
line 30 of output &amp; more
line 31 of output &amp; more
line 32 of output &amp; more
line 33 of output &amp; more
line 34 of output &amp; more
line 35 of output &amp; more
line 36 of output &amp; more
line 37 of output &amp; more
line 38 of output &amp; more
line 39 of output &amp; more
line 40 of output &amp; more
line 41 of output &amp; more
line 42 of output &amp; more
line 43 of output &amp; more
line 44 of output &amp; more
line 45 of output &amp; more
line 46 of output &amp; more
line 47 of output &amp; more
line 48 of output &amp; more
line 49 of output &amp; more
line 50 of output &amp; more
line 51 of output &amp; more
line 52 of output &amp; more
line 53 of output &amp; more
line 54 of output &amp; more
line 55 of output &amp; more
line 56 of output &amp; more
line 57 of output &amp; more
line 58 of output &amp; more
line 59 of output &amp; more
line 60 of output &amp; more
line 61 of output &amp; more
line 62 of output &amp; more
line 63 of output &amp; more
line 64 of output &amp; more
line 65 of output &amp; more
line 66 of output &amp; more
line 67 of output &amp; more
line 68 of output &amp; more
line 69 of output &amp; more
line 70 of output &amp; more
line 71 of output &amp; more
line 72 of output &amp; more
line 73 of output &amp; more
line 74 of output &amp; more
line 75 of output &amp; more
line 76 of output &amp; more
line 77 of output &amp; more
line 78 of output &amp; more
line 79 of output &amp; more
line 80 of output &amp; more
line 81 of output &amp; more
line 82 of output &amp; more
line 83 of output &amp; more
line 84 of output &amp; more
line 85 of output &amp; more
line 86 of output &amp; more
line 87 of output &amp; more
line 88 of output &amp; more
line 89 of output &amp; more
line 90 of output &amp; more
line 91 of output &amp; more
line 92 of output &amp; more
line 93 of output &amp; more
line 94 of output &amp; more
line 95 of output &amp; more
line 96 of output &amp; more
line 97 of output &amp; more
line 98 of output &amp; more
line 99 of output &amp; more
line 100 of output &amp; more
line 101 of output &amp; more
line 102 of output &amp; more
line 103 of output &amp; more
line 104 of output &amp; more
line 105 of output &amp; more
line 106 of output &amp; more
line 107 of output &amp; more
line 108 of output &amp; more
line 109 of output &amp; more
line 110 of output &amp; more
line 111 of output &amp; more
line 112 of output &amp; more
line 113 of output &amp; more
line 114 of output &amp; more
line 115 of output &amp; more
line 116 of output &amp; more
line 117 of output &amp; more
line 118 of output &amp; more
line 119 of output &amp; more</code></pre>"####,
        ),
        // blockquote_multi
        (
            r####"> first
> second

normal"####,
            r####"<blockquote>first</blockquote>
<blockquote>second</blockquote>

normal"####,
        ),
        // empty
        (r####""####, r####""####),
    ];

    /// `to_rich_html` output captured from the Python implementation.
    const GOLDEN_RICH: &[(&str, &str)] = &[
        // rich_table
        (
            r####"intro

| a | b |
|---|---|
| `x<1` | **y** |

after"####,
            r####"<p>intro</p>
<table><tr><th>a</th><th>b</th></tr><tr><td><code>x&lt;1</code></td><td><b>y</b></td></tr></table>
<p>after</p>"####,
        ),
        // rich_bullets
        (
            r####"- a
- b

| h |
|---|
| v |"####,
            r####"<p>• a<br/>• b</p>
<table><tr><th>h</th></tr><tr><td>v</td></tr></table>"####,
        ),
        // rich_wide
        (
            r####"| c0 | c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 | c11 | c12 | c13 | c14 | c15 | c16 | c17 | c18 | c19 | c20 |
| c0 | c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 | c11 | c12 | c13 | c14 | c15 | c16 | c17 | c18 | c19 | c20 |"####,
            r####"<pre><code class="language-text">c0  c1  c2  c3  c4  c5  c6  c7  c8  c9  c10  c11  c12  c13  c14  c15  c16  c17  c18  c19  c20
--  --  --  --  --  --  --  --  --  --  ---  ---  ---  ---  ---  ---  ---  ---  ---  ---  ---
c0  c1  c2  c3  c4  c5  c6  c7  c8  c9  c10  c11  c12  c13  c14  c15  c16  c17  c18  c19  c20</code></pre>"####,
        ),
        // rich_fence
        (
            r####"text

```bash
ls
```

more"####,
            r####"<p>text</p>
<pre><code class="language-bash">ls</code></pre>
<p>more</p>"####,
        ),
        // rich_multi_para
        (
            r####"one

two
three


four"####,
            r####"<p>one</p>
<p>two<br/>three</p>
<p>four</p>"####,
        ),
    ];

    /// `to_plain` output captured from the Python implementation.
    const GOLDEN_PLAIN: &[&str] = &[
        // fenced_bash
        r####"ls -la"####,
        // unterminated_fence
        r####"intro

print(1)
"####,
        // fence_in_list
        r####"- step one
ls -la
- step two"####,
        // tilde_fence
        r####"hello"####,
        // longer_fence
        r####"bash
ls
"####,
        // crlf_fence
        r####"x
ls
"####,
        // table
        r####"| Provider | Status |
|---|---|
| Z.AI | ok |
"####,
        // single_pipe
        r####"| not a table"####,
        // nested_lists
        r####"- one
  - two
    - three
* star
+ plus
> quoted line"####,
        // headings_bold
        r####"## Judul
### More
tebal dan *miring* dan coret
- satu
> kutipan"####,
        // links
        r####"[repo](https://example.com/x) and [q](https://example.com/a"onmouseover="alert(1)) and [amp](https://a.example/?a=1&b=2)"####,
        // bold_code
        r####"no MenuBarExtra at all and a/b is dead. Do not use it."####,
        // code_escape
        r####"a <tag> and & here"####,
        // bar_chart
        r####"Context window: 1048576 tokens (4% used)
  System prompt    [░░░░░░░░] 1%  6292 tokens
  Free             [████████] 66%  689874 tokens

Tail text"####,
        // italic_edges
        r####"a *b* c, 2*3*4 = 24, bold then *it* and snake_case_word"####,
        // wide_table
        r####"| c0 | c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 | c11 | c12 | c13 | c14 | c15 | c16 | c17 | c18 | c19 | c20 |
| c0 | c1 | c2 | c3 | c4 | c5 | c6 | c7 | c8 | c9 | c10 | c11 | c12 | c13 | c14 | c15 | c16 | c17 | c18 | c19 | c20 |"####,
        // task_list
        r####"- [ ] todo
- [x] done

1. first
2. second"####,
        // fence_no_lang
        r####"plain code"####,
        // multiple_blocks
        r####"intro

const a = 1;

mid

raw

end"####,
        // table_then_text
        r####"| a | b |
|---|---|
| 1 | 2 |

after the table

| c |
|---|
| 3 |"####,
        // emoji_near_limit
        r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧"####,
        // long_code
        r####"line 0 of output & more
line 1 of output & more
line 2 of output & more
line 3 of output & more
line 4 of output & more
line 5 of output & more
line 6 of output & more
line 7 of output & more
line 8 of output & more
line 9 of output & more
line 10 of output & more
line 11 of output & more
line 12 of output & more
line 13 of output & more
line 14 of output & more
line 15 of output & more
line 16 of output & more
line 17 of output & more
line 18 of output & more
line 19 of output & more
line 20 of output & more
line 21 of output & more
line 22 of output & more
line 23 of output & more
line 24 of output & more
line 25 of output & more
line 26 of output & more
line 27 of output & more
line 28 of output & more
line 29 of output & more
line 30 of output & more
line 31 of output & more
line 32 of output & more
line 33 of output & more
line 34 of output & more
line 35 of output & more
line 36 of output & more
line 37 of output & more
line 38 of output & more
line 39 of output & more
line 40 of output & more
line 41 of output & more
line 42 of output & more
line 43 of output & more
line 44 of output & more
line 45 of output & more
line 46 of output & more
line 47 of output & more
line 48 of output & more
line 49 of output & more
line 50 of output & more
line 51 of output & more
line 52 of output & more
line 53 of output & more
line 54 of output & more
line 55 of output & more
line 56 of output & more
line 57 of output & more
line 58 of output & more
line 59 of output & more
line 60 of output & more
line 61 of output & more
line 62 of output & more
line 63 of output & more
line 64 of output & more
line 65 of output & more
line 66 of output & more
line 67 of output & more
line 68 of output & more
line 69 of output & more
line 70 of output & more
line 71 of output & more
line 72 of output & more
line 73 of output & more
line 74 of output & more
line 75 of output & more
line 76 of output & more
line 77 of output & more
line 78 of output & more
line 79 of output & more
line 80 of output & more
line 81 of output & more
line 82 of output & more
line 83 of output & more
line 84 of output & more
line 85 of output & more
line 86 of output & more
line 87 of output & more
line 88 of output & more
line 89 of output & more
line 90 of output & more
line 91 of output & more
line 92 of output & more
line 93 of output & more
line 94 of output & more
line 95 of output & more
line 96 of output & more
line 97 of output & more
line 98 of output & more
line 99 of output & more
line 100 of output & more
line 101 of output & more
line 102 of output & more
line 103 of output & more
line 104 of output & more
line 105 of output & more
line 106 of output & more
line 107 of output & more
line 108 of output & more
line 109 of output & more
line 110 of output & more
line 111 of output & more
line 112 of output & more
line 113 of output & more
line 114 of output & more
line 115 of output & more
line 116 of output & more
line 117 of output & more
line 118 of output & more
line 119 of output & more"####,
        // blockquote_multi
        r####"> first
> second

normal"####,
        // empty
        r####""####,
    ];

    /// `split_markdown` output captured from the Python implementation, with its limit.
    const GOLDEN_SPLIT_MARKDOWN: &[(&str, usize, &[&str])] = &[
        // split_inside_fence
        (
            r####"Intro paragraph.

```bash
line 0
line 1
line 2
line 3
line 4
line 5
line 6
line 7
line 8
line 9
line 10
line 11
line 12
line 13
line 14
line 15
line 16
line 17
line 18
line 19
line 20
line 21
line 22
line 23
line 24
line 25
line 26
line 27
line 28
line 29
line 30
line 31
line 32
line 33
line 34
line 35
line 36
line 37
line 38
line 39
line 40
line 41
line 42
line 43
line 44
line 45
line 46
line 47
line 48
line 49
line 50
line 51
line 52
line 53
line 54
line 55
line 56
line 57
line 58
line 59
line 60
line 61
line 62
line 63
line 64
line 65
line 66
line 67
line 68
line 69
line 70
line 71
line 72
line 73
line 74
line 75
line 76
line 77
line 78
line 79
line 80
line 81
line 82
line 83
line 84
line 85
line 86
line 87
line 88
line 89
line 90
line 91
line 92
line 93
line 94
line 95
line 96
line 97
line 98
line 99
line 100
line 101
line 102
line 103
line 104
line 105
line 106
line 107
line 108
line 109
line 110
line 111
line 112
line 113
line 114
line 115
line 116
line 117
line 118
line 119
line 120
line 121
line 122
line 123
line 124
line 125
line 126
line 127
line 128
line 129
line 130
line 131
line 132
line 133
line 134
line 135
line 136
line 137
line 138
line 139
line 140
line 141
line 142
line 143
line 144
line 145
line 146
line 147
line 148
line 149
line 150
line 151
line 152
line 153
line 154
line 155
line 156
line 157
line 158
line 159
line 160
line 161
line 162
line 163
line 164
line 165
line 166
line 167
line 168
line 169
line 170
line 171
line 172
line 173
line 174
line 175
line 176
line 177
line 178
line 179
line 180
line 181
line 182
line 183
line 184
line 185
line 186
line 187
line 188
line 189
line 190
line 191
line 192
line 193
line 194
line 195
line 196
line 197
line 198
line 199
line 200
line 201
line 202
line 203
line 204
line 205
line 206
line 207
line 208
line 209
line 210
line 211
line 212
line 213
line 214
line 215
line 216
line 217
line 218
line 219
line 220
line 221
line 222
line 223
line 224
line 225
line 226
line 227
line 228
line 229
line 230
line 231
line 232
line 233
line 234
line 235
line 236
line 237
line 238
line 239
line 240
line 241
line 242
line 243
line 244
line 245
line 246
line 247
line 248
line 249
line 250
line 251
line 252
line 253
line 254
line 255
line 256
line 257
line 258
line 259
line 260
line 261
line 262
line 263
line 264
line 265
line 266
line 267
line 268
line 269
line 270
line 271
line 272
line 273
line 274
line 275
line 276
line 277
line 278
line 279
line 280
line 281
line 282
line 283
line 284
line 285
line 286
line 287
line 288
line 289
line 290
line 291
line 292
line 293
line 294
line 295
line 296
line 297
line 298
line 299
line 300
line 301
line 302
line 303
line 304
line 305
line 306
line 307
line 308
line 309
line 310
line 311
line 312
line 313
line 314
line 315
line 316
line 317
line 318
line 319
line 320
line 321
line 322
line 323
line 324
line 325
line 326
line 327
line 328
line 329
line 330
line 331
line 332
line 333
line 334
line 335
line 336
line 337
line 338
line 339
line 340
line 341
line 342
line 343
line 344
line 345
line 346
line 347
line 348
line 349
line 350
line 351
line 352
line 353
line 354
line 355
line 356
line 357
line 358
line 359
line 360
line 361
line 362
line 363
line 364
line 365
line 366
line 367
line 368
line 369
line 370
line 371
line 372
line 373
line 374
line 375
line 376
line 377
line 378
line 379
line 380
line 381
line 382
line 383
line 384
line 385
line 386
line 387
line 388
line 389
line 390
line 391
line 392
line 393
line 394
line 395
line 396
line 397
line 398
line 399
```

Outro."####,
            1000,
            &[
                r####"Intro paragraph.

```bash
line 0
line 1
line 2
line 3
line 4
line 5
line 6
line 7
line 8
line 9
line 10
line 11
line 12
line 13
line 14
line 15
line 16
line 17
line 18
line 19
line 20
line 21
line 22
line 23
line 24
line 25
line 26
line 27
line 28
line 29
line 30
line 31
line 32
line 33
line 34
line 35
line 36
line 37
line 38
line 39
line 40
line 41
line 42
line 43
line 44
line 45
line 46
line 47
line 48
line 49
line 50
line 51
line 52
line 53
line 54
line 55
line 56
line 57
line 58
line 59
line 60
line 61
line 62
line 63
line 64
line 65
line 66
line 67
line 68
line 69
line 70
line 71
line 72
line 73
line 74
line 75
line 76
line 77
line 78
line 79
line 80
line 81
line 82
line 83
line 84
line 85
line 86
line 87
line 88
line 89
line 90
line 91
line 92
line 93
line 94
line 95
line 96
line 97
line 98
line 99
line 100
line 101
line 102
line 103
line 104
line 105
line 106
line 107
line 108
line 109
line 110
line 111
line 112
line 113
line 114
line 115
line 116
line 117
line 118
line 119
```"####,
                r####"```bash
line 120
line 121
line 122
line 123
line 124
line 125
line 126
line 127
line 128
line 129
line 130
line 131
line 132
line 133
line 134
line 135
line 136
line 137
line 138
line 139
line 140
line 141
line 142
line 143
line 144
line 145
line 146
line 147
line 148
line 149
line 150
line 151
line 152
line 153
line 154
line 155
line 156
line 157
line 158
line 159
line 160
line 161
line 162
line 163
line 164
line 165
line 166
line 167
line 168
line 169
line 170
line 171
line 172
line 173
line 174
line 175
line 176
line 177
line 178
line 179
line 180
line 181
line 182
line 183
line 184
line 185
line 186
line 187
line 188
line 189
line 190
line 191
line 192
line 193
line 194
line 195
line 196
line 197
line 198
line 199
line 200
line 201
line 202
line 203
line 204
line 205
line 206
line 207
line 208
line 209
line 210
line 211
line 212
line 213
line 214
line 215
line 216
line 217
line 218
line 219
line 220
line 221
line 222
line 223
line 224
line 225
line 226
line 227
line 228
```"####,
                r####"```bash
line 229
line 230
line 231
line 232
line 233
line 234
line 235
line 236
line 237
line 238
line 239
line 240
line 241
line 242
line 243
line 244
line 245
line 246
line 247
line 248
line 249
line 250
line 251
line 252
line 253
line 254
line 255
line 256
line 257
line 258
line 259
line 260
line 261
line 262
line 263
line 264
line 265
line 266
line 267
line 268
line 269
line 270
line 271
line 272
line 273
line 274
line 275
line 276
line 277
line 278
line 279
line 280
line 281
line 282
line 283
line 284
line 285
line 286
line 287
line 288
line 289
line 290
line 291
line 292
line 293
line 294
line 295
line 296
line 297
line 298
line 299
line 300
line 301
line 302
line 303
line 304
line 305
line 306
line 307
line 308
line 309
line 310
line 311
line 312
line 313
line 314
line 315
line 316
line 317
line 318
line 319
line 320
line 321
line 322
line 323
line 324
line 325
line 326
line 327
line 328
line 329
line 330
line 331
line 332
line 333
line 334
line 335
line 336
line 337
```"####,
                r####"```bash
line 338
line 339
line 340
line 341
line 342
line 343
line 344
line 345
line 346
line 347
line 348
line 349
line 350
line 351
line 352
line 353
line 354
line 355
line 356
line 357
line 358
line 359
line 360
line 361
line 362
line 363
line 364
line 365
line 366
line 367
line 368
line 369
line 370
line 371
line 372
line 373
line 374
line 375
line 376
line 377
line 378
line 379
line 380
line 381
line 382
line 383
line 384
line 385
line 386
line 387
line 388
line 389
line 390
line 391
line 392
line 393
line 394
line 395
line 396
line 397
line 398
line 399
```

Outro."####,
            ],
        ),
        // split_four_backticks
        (
            r####"````md
line 0
line 1
line 2
line 3
line 4
line 5
line 6
line 7
line 8
line 9
line 10
line 11
line 12
line 13
line 14
line 15
line 16
line 17
line 18
line 19
line 20
line 21
line 22
line 23
line 24
line 25
line 26
line 27
line 28
line 29
line 30
line 31
line 32
line 33
line 34
line 35
line 36
line 37
line 38
line 39
line 40
line 41
line 42
line 43
line 44
line 45
line 46
line 47
line 48
line 49
line 50
line 51
line 52
line 53
line 54
line 55
line 56
line 57
line 58
line 59
line 60
line 61
line 62
line 63
line 64
line 65
line 66
line 67
line 68
line 69
line 70
line 71
line 72
line 73
line 74
line 75
line 76
line 77
line 78
line 79
line 80
line 81
line 82
line 83
line 84
line 85
line 86
line 87
line 88
line 89
line 90
line 91
line 92
line 93
line 94
line 95
line 96
line 97
line 98
line 99
line 100
line 101
line 102
line 103
line 104
line 105
line 106
line 107
line 108
line 109
line 110
line 111
line 112
line 113
line 114
line 115
line 116
line 117
line 118
line 119
line 120
line 121
line 122
line 123
line 124
line 125
line 126
line 127
line 128
line 129
line 130
line 131
line 132
line 133
line 134
line 135
line 136
line 137
line 138
line 139
line 140
line 141
line 142
line 143
line 144
line 145
line 146
line 147
line 148
line 149
line 150
line 151
line 152
line 153
line 154
line 155
line 156
line 157
line 158
line 159
line 160
line 161
line 162
line 163
line 164
line 165
line 166
line 167
line 168
line 169
line 170
line 171
line 172
line 173
line 174
line 175
line 176
line 177
line 178
line 179
line 180
line 181
line 182
line 183
line 184
line 185
line 186
line 187
line 188
line 189
line 190
line 191
line 192
line 193
line 194
line 195
line 196
line 197
line 198
line 199
line 200
line 201
line 202
line 203
line 204
line 205
line 206
line 207
line 208
line 209
line 210
line 211
line 212
line 213
line 214
line 215
line 216
line 217
line 218
line 219
line 220
line 221
line 222
line 223
line 224
line 225
line 226
line 227
line 228
line 229
line 230
line 231
line 232
line 233
line 234
line 235
line 236
line 237
line 238
line 239
line 240
line 241
line 242
line 243
line 244
line 245
line 246
line 247
line 248
line 249
line 250
line 251
line 252
line 253
line 254
line 255
line 256
line 257
line 258
line 259
line 260
line 261
line 262
line 263
line 264
line 265
line 266
line 267
line 268
line 269
line 270
line 271
line 272
line 273
line 274
line 275
line 276
line 277
line 278
line 279
line 280
line 281
line 282
line 283
line 284
line 285
line 286
line 287
line 288
line 289
line 290
line 291
line 292
line 293
line 294
line 295
line 296
line 297
line 298
line 299
line 300
line 301
line 302
line 303
line 304
line 305
line 306
line 307
line 308
line 309
line 310
line 311
line 312
line 313
line 314
line 315
line 316
line 317
line 318
line 319
line 320
line 321
line 322
line 323
line 324
line 325
line 326
line 327
line 328
line 329
line 330
line 331
line 332
line 333
line 334
line 335
line 336
line 337
line 338
line 339
line 340
line 341
line 342
line 343
line 344
line 345
line 346
line 347
line 348
line 349
line 350
line 351
line 352
line 353
line 354
line 355
line 356
line 357
line 358
line 359
line 360
line 361
line 362
line 363
line 364
line 365
line 366
line 367
line 368
line 369
line 370
line 371
line 372
line 373
line 374
line 375
line 376
line 377
line 378
line 379
line 380
line 381
line 382
line 383
line 384
line 385
line 386
line 387
line 388
line 389
line 390
line 391
line 392
line 393
line 394
line 395
line 396
line 397
line 398
line 399
````"####,
            1000,
            &[
                r####"````md
line 0
line 1
line 2
line 3
line 4
line 5
line 6
line 7
line 8
line 9
line 10
line 11
line 12
line 13
line 14
line 15
line 16
line 17
line 18
line 19
line 20
line 21
line 22
line 23
line 24
line 25
line 26
line 27
line 28
line 29
line 30
line 31
line 32
line 33
line 34
line 35
line 36
line 37
line 38
line 39
line 40
line 41
line 42
line 43
line 44
line 45
line 46
line 47
line 48
line 49
line 50
line 51
line 52
line 53
line 54
line 55
line 56
line 57
line 58
line 59
line 60
line 61
line 62
line 63
line 64
line 65
line 66
line 67
line 68
line 69
line 70
line 71
line 72
line 73
line 74
line 75
line 76
line 77
line 78
line 79
line 80
line 81
line 82
line 83
line 84
line 85
line 86
line 87
line 88
line 89
line 90
line 91
line 92
line 93
line 94
line 95
line 96
line 97
line 98
line 99
line 100
line 101
line 102
line 103
line 104
line 105
line 106
line 107
line 108
line 109
line 110
line 111
line 112
line 113
line 114
line 115
line 116
line 117
line 118
line 119
line 120
line 121
````"####,
                r####"````md
line 122
line 123
line 124
line 125
line 126
line 127
line 128
line 129
line 130
line 131
line 132
line 133
line 134
line 135
line 136
line 137
line 138
line 139
line 140
line 141
line 142
line 143
line 144
line 145
line 146
line 147
line 148
line 149
line 150
line 151
line 152
line 153
line 154
line 155
line 156
line 157
line 158
line 159
line 160
line 161
line 162
line 163
line 164
line 165
line 166
line 167
line 168
line 169
line 170
line 171
line 172
line 173
line 174
line 175
line 176
line 177
line 178
line 179
line 180
line 181
line 182
line 183
line 184
line 185
line 186
line 187
line 188
line 189
line 190
line 191
line 192
line 193
line 194
line 195
line 196
line 197
line 198
line 199
line 200
line 201
line 202
line 203
line 204
line 205
line 206
line 207
line 208
line 209
line 210
line 211
line 212
line 213
line 214
line 215
line 216
line 217
line 218
line 219
line 220
line 221
line 222
line 223
line 224
line 225
line 226
line 227
line 228
line 229
line 230
````"####,
                r####"````md
line 231
line 232
line 233
line 234
line 235
line 236
line 237
line 238
line 239
line 240
line 241
line 242
line 243
line 244
line 245
line 246
line 247
line 248
line 249
line 250
line 251
line 252
line 253
line 254
line 255
line 256
line 257
line 258
line 259
line 260
line 261
line 262
line 263
line 264
line 265
line 266
line 267
line 268
line 269
line 270
line 271
line 272
line 273
line 274
line 275
line 276
line 277
line 278
line 279
line 280
line 281
line 282
line 283
line 284
line 285
line 286
line 287
line 288
line 289
line 290
line 291
line 292
line 293
line 294
line 295
line 296
line 297
line 298
line 299
line 300
line 301
line 302
line 303
line 304
line 305
line 306
line 307
line 308
line 309
line 310
line 311
line 312
line 313
line 314
line 315
line 316
line 317
line 318
line 319
line 320
line 321
line 322
line 323
line 324
line 325
line 326
line 327
line 328
line 329
line 330
line 331
line 332
line 333
line 334
line 335
line 336
line 337
line 338
line 339
````"####,
                r####"````md
line 340
line 341
line 342
line 343
line 344
line 345
line 346
line 347
line 348
line 349
line 350
line 351
line 352
line 353
line 354
line 355
line 356
line 357
line 358
line 359
line 360
line 361
line 362
line 363
line 364
line 365
line 366
line 367
line 368
line 369
line 370
line 371
line 372
line 373
line 374
line 375
line 376
line 377
line 378
line 379
line 380
line 381
line 382
line 383
line 384
line 385
line 386
line 387
line 388
line 389
line 390
line 391
line 392
line 393
line 394
line 395
line 396
line 397
line 398
line 399
````"####,
            ],
        ),
        // split_overlong_line
        (
            r####"```text
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```"####,
            1000,
            &[
                r####"```text
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```"####,
                r####"```text
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```"####,
                r####"```text
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```"####,
            ],
        ),
        // split_no_fence
        (
            r####"paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. "####,
            500,
            &[
                r####"paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text he"####,
                r####"re. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph tex"####,
                r####"t here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph"####,
                r####" text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. parag"####,
                r####"raph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. p"####,
                r####"aragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text her"####,
                r####"e. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text"####,
                r####" here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph "####,
                r####"text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. paragraph text here. "####,
            ],
        ),
        // split_empty
        (r####""####, 100, &[r####""####]),
    ];

    /// `split_html` output captured from the Python implementation, with its limit.
    const GOLDEN_SPLIT_HTML: &[(&str, usize, &[&str])] = &[
        // split_html_plan
        (
            r####"📋 <b>Todo</b> · 0/40 done
⬜ step 0: port the memory records and check each one
⬜ step 1: port the memory records and check each one
⬜ step 2: port the memory records and check each one
⬜ step 3: port the memory records and check each one
⬜ step 4: port the memory records and check each one
⬜ step 5: port the memory records and check each one
⬜ step 6: port the memory records and check each one
⬜ step 7: port the memory records and check each one
⬜ step 8: port the memory records and check each one
⬜ step 9: port the memory records and check each one
⬜ step 10: port the memory records and check each one
⬜ step 11: port the memory records and check each one
⬜ step 12: port the memory records and check each one
⬜ step 13: port the memory records and check each one
⬜ step 14: port the memory records and check each one
⬜ step 15: port the memory records and check each one
⬜ step 16: port the memory records and check each one
⬜ step 17: port the memory records and check each one
⬜ step 18: port the memory records and check each one
⬜ step 19: port the memory records and check each one
⬜ step 20: port the memory records and check each one
⬜ step 21: port the memory records and check each one
⬜ step 22: port the memory records and check each one
⬜ step 23: port the memory records and check each one
⬜ step 24: port the memory records and check each one
⬜ step 25: port the memory records and check each one
⬜ step 26: port the memory records and check each one
⬜ step 27: port the memory records and check each one
⬜ step 28: port the memory records and check each one
⬜ step 29: port the memory records and check each one
⬜ step 30: port the memory records and check each one
⬜ step 31: port the memory records and check each one
⬜ step 32: port the memory records and check each one
⬜ step 33: port the memory records and check each one
⬜ step 34: port the memory records and check each one
⬜ step 35: port the memory records and check each one
⬜ step 36: port the memory records and check each one
⬜ step 37: port the memory records and check each one
⬜ step 38: port the memory records and check each one
⬜ step 39: port the memory records and check each one"####,
            700,
            &[
                r####"📋 <b>Todo</b> · 0/40 done
⬜ step 0: port the memory records and check each one
⬜ step 1: port the memory records and check each one
⬜ step 2: port the memory records and check each one
⬜ step 3: port the memory records and check each one
⬜ step 4: port the memory records and check each one
⬜ step 5: port the memory records and check each one
⬜ step 6: port the memory records and check each one
⬜ step 7: port the memory records and check each one
⬜ step 8: port the memory records and check each one
⬜ step 9: port the memory records and check each one
⬜ step 10: port the memory records and check each one
⬜ step 11: port the memory records and check each one
"####,
                r####"⬜ step 12: port the memory records and check each one
⬜ step 13: port the memory records and check each one
⬜ step 14: port the memory records and check each one
⬜ step 15: port the memory records and check each one
⬜ step 16: port the memory records and check each one
⬜ step 17: port the memory records and check each one
⬜ step 18: port the memory records and check each one
⬜ step 19: port the memory records and check each one
⬜ step 20: port the memory records and check each one
⬜ step 21: port the memory records and check each one
⬜ step 22: port the memory records and check each one
⬜ step 23: port the memory records and check each one
"####,
                r####"⬜ step 24: port the memory records and check each one
⬜ step 25: port the memory records and check each one
⬜ step 26: port the memory records and check each one
⬜ step 27: port the memory records and check each one
⬜ step 28: port the memory records and check each one
⬜ step 29: port the memory records and check each one
⬜ step 30: port the memory records and check each one
⬜ step 31: port the memory records and check each one
⬜ step 32: port the memory records and check each one
⬜ step 33: port the memory records and check each one
⬜ step 34: port the memory records and check each one
⬜ step 35: port the memory records and check each one
"####,
                r####"⬜ step 36: port the memory records and check each one
⬜ step 37: port the memory records and check each one
⬜ step 38: port the memory records and check each one
⬜ step 39: port the memory records and check each one"####,
            ],
        ),
        // split_html_pre
        (
            r####"🔧 <code>bash</code>
<pre>line 0 of output & more
line 1 of output & more
line 2 of output & more
line 3 of output & more
line 4 of output & more
line 5 of output & more
line 6 of output & more
line 7 of output & more
line 8 of output & more
line 9 of output & more
line 10 of output & more
line 11 of output & more
line 12 of output & more
line 13 of output & more
line 14 of output & more
line 15 of output & more
line 16 of output & more
line 17 of output & more
line 18 of output & more
line 19 of output & more
line 20 of output & more
line 21 of output & more
line 22 of output & more
line 23 of output & more
line 24 of output & more
line 25 of output & more
line 26 of output & more
line 27 of output & more
line 28 of output & more
line 29 of output & more
line 30 of output & more
line 31 of output & more
line 32 of output & more
line 33 of output & more
line 34 of output & more
line 35 of output & more
line 36 of output & more
line 37 of output & more
line 38 of output & more
line 39 of output & more
line 40 of output & more
line 41 of output & more
line 42 of output & more
line 43 of output & more
line 44 of output & more
line 45 of output & more
line 46 of output & more
line 47 of output & more
line 48 of output & more
line 49 of output & more
line 50 of output & more
line 51 of output & more
line 52 of output & more
line 53 of output & more
line 54 of output & more
line 55 of output & more
line 56 of output & more
line 57 of output & more
line 58 of output & more
line 59 of output & more
line 60 of output & more
line 61 of output & more
line 62 of output & more
line 63 of output & more
line 64 of output & more
line 65 of output & more
line 66 of output & more
line 67 of output & more
line 68 of output & more
line 69 of output & more
line 70 of output & more
line 71 of output & more
line 72 of output & more
line 73 of output & more
line 74 of output & more
line 75 of output & more
line 76 of output & more
line 77 of output & more
line 78 of output & more
line 79 of output & more
line 80 of output & more
line 81 of output & more
line 82 of output & more
line 83 of output & more
line 84 of output & more
line 85 of output & more
line 86 of output & more
line 87 of output & more
line 88 of output & more
line 89 of output & more
line 90 of output & more
line 91 of output & more
line 92 of output & more
line 93 of output & more
line 94 of output & more
line 95 of output & more
line 96 of output & more
line 97 of output & more
line 98 of output & more
line 99 of output & more
line 100 of output & more
line 101 of output & more
line 102 of output & more
line 103 of output & more
line 104 of output & more
line 105 of output & more
line 106 of output & more
line 107 of output & more
line 108 of output & more
line 109 of output & more
line 110 of output & more
line 111 of output & more
line 112 of output & more
line 113 of output & more
line 114 of output & more
line 115 of output & more
line 116 of output & more
line 117 of output & more
line 118 of output & more
line 119 of output & more</pre>"####,
            500,
            &[
                r####"🔧 <code>bash</code>
<pre>line 0 of output & more
line 1 of output & more
line 2 of output & more
line 3 of output & more
line 4 of output & more
line 5 of output & more
line 6 of output & more
line 7 of output & more
line 8 of output & more
line 9 of output & more
line 10 of output & more
line 11 of output & more
line 12 of output & more
line 13 of output & more
line 14 of output & more
line 15 of output & more
line 16 of output & more
line 17 of output & more
line 18 of output & more
line 19 of output & more
</pre>"####,
                r####"<pre>line 20 of output & more
line 21 of output & more
line 22 of output & more
line 23 of output & more
line 24 of output & more
line 25 of output & more
line 26 of output & more
line 27 of output & more
line 28 of output & more
line 29 of output & more
line 30 of output & more
line 31 of output & more
line 32 of output & more
line 33 of output & more
line 34 of output & more
line 35 of output & more
line 36 of output & more
line 37 of output & more
line 38 of output & more
line 39 of output & more
</pre>"####,
                r####"<pre>line 40 of output & more
line 41 of output & more
line 42 of output & more
line 43 of output & more
line 44 of output & more
line 45 of output & more
line 46 of output & more
line 47 of output & more
line 48 of output & more
line 49 of output & more
line 50 of output & more
line 51 of output & more
line 52 of output & more
line 53 of output & more
line 54 of output & more
line 55 of output & more
line 56 of output & more
line 57 of output & more
line 58 of output & more
line 59 of output & more
</pre>"####,
                r####"<pre>line 60 of output & more
line 61 of output & more
line 62 of output & more
line 63 of output & more
line 64 of output & more
line 65 of output & more
line 66 of output & more
line 67 of output & more
line 68 of output & more
line 69 of output & more
line 70 of output & more
line 71 of output & more
line 72 of output & more
line 73 of output & more
line 74 of output & more
line 75 of output & more
line 76 of output & more
line 77 of output & more
line 78 of output & more
line 79 of output & more
</pre>"####,
                r####"<pre>line 80 of output & more
line 81 of output & more
line 82 of output & more
line 83 of output & more
line 84 of output & more
line 85 of output & more
line 86 of output & more
line 87 of output & more
line 88 of output & more
line 89 of output & more
line 90 of output & more
line 91 of output & more
line 92 of output & more
line 93 of output & more
line 94 of output & more
line 95 of output & more
line 96 of output & more
line 97 of output & more
line 98 of output & more
line 99 of output & more
</pre>"####,
                r####"<pre>line 100 of output & more
line 101 of output & more
line 102 of output & more
line 103 of output & more
line 104 of output & more
line 105 of output & more
line 106 of output & more
line 107 of output & more
line 108 of output & more
line 109 of output & more
line 110 of output & more
line 111 of output & more
line 112 of output & more
line 113 of output & more
line 114 of output & more
line 115 of output & more
line 116 of output & more
line 117 of output & more
line 118 of output & more
</pre>"####,
                r####"<pre>line 119 of output & more</pre>"####,
            ],
        ),
        // split_html_entities
        (
            r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
            64,
            &[
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
                r####"<b>&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;&amp;</b>"####,
            ],
        ),
        // split_html_emoji
        (
            r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧
tail"####,
            400,
            &[
                r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧"####,
                r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧
"####,
                r####"tail"####,
            ],
        ),
        // split_html_short
        (r####"<b>short</b>"####, 4000, &[r####"<b>short</b>"####]),
    ];

    /// `fit_markdown` output captured from the Python implementation, with its limit.
    const GOLDEN_FIT: &[(&str, usize, &[&str])] = &[
        // fit_emoji_and_code
        (
            r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧

```bash
line 0
line 1
line 2
line 3
line 4
line 5
line 6
line 7
line 8
line 9
line 10
line 11
line 12
line 13
line 14
line 15
line 16
line 17
line 18
line 19
line 20
line 21
line 22
line 23
line 24
line 25
line 26
line 27
line 28
line 29
line 30
line 31
line 32
line 33
line 34
line 35
line 36
line 37
line 38
line 39
line 40
line 41
line 42
line 43
line 44
line 45
line 46
line 47
line 48
line 49
line 50
line 51
line 52
line 53
line 54
line 55
line 56
line 57
line 58
line 59
line 60
line 61
line 62
line 63
line 64
line 65
line 66
line 67
line 68
line 69
line 70
line 71
line 72
line 73
line 74
line 75
line 76
line 77
line 78
line 79
line 80
line 81
line 82
line 83
line 84
line 85
line 86
line 87
line 88
line 89
line 90
line 91
line 92
line 93
line 94
line 95
line 96
line 97
line 98
line 99
line 100
line 101
line 102
line 103
line 104
line 105
line 106
line 107
line 108
line 109
line 110
line 111
line 112
line 113
line 114
line 115
line 116
line 117
line 118
line 119
line 120
line 121
line 122
line 123
line 124
line 125
line 126
line 127
line 128
line 129
line 130
line 131
line 132
line 133
line 134
line 135
line 136
line 137
line 138
line 139
line 140
line 141
line 142
line 143
line 144
line 145
line 146
line 147
line 148
line 149
line 150
line 151
line 152
line 153
line 154
line 155
line 156
line 157
line 158
line 159
line 160
line 161
line 162
line 163
line 164
line 165
line 166
line 167
line 168
line 169
line 170
line 171
line 172
line 173
line 174
line 175
line 176
line 177
line 178
line 179
line 180
line 181
line 182
line 183
line 184
line 185
line 186
line 187
line 188
line 189
line 190
line 191
line 192
line 193
line 194
line 195
line 196
line 197
line 198
line 199
```"####,
            4000,
            &[
                r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧"####,
                r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧"####,
                r####"🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧🔧

```bash
line 0
line 1
line 2
line 3
line 4
line 5
line 6
line 7
line 8
line 9
line 10
line 11
line 12
line 13
line 14
line 15
line 16
line 17
line 18
line 19
line 20
line 21
line 22
line 23
line 24
line 25
line 26
line 27
line 28
line 29
line 30
line 31
line 32
line 33
line 34
line 35
line 36
line 37
line 38
line 39
line 40
line 41
line 42
line 43
line 44
line 45
line 46
line 47
line 48
line 49
line 50
line 51
line 52
line 53
line 54
line 55
line 56
line 57
line 58
line 59
line 60
line 61
line 62
line 63
line 64
line 65
line 66
line 67
line 68
line 69
line 70
line 71
line 72
line 73
line 74
line 75
line 76
line 77
line 78
line 79
line 80
line 81
line 82
line 83
line 84
line 85
line 86
line 87
line 88
line 89
line 90
line 91
line 92
line 93
line 94
line 95
line 96
line 97
line 98
line 99
line 100
line 101
line 102
line 103
line 104
line 105
line 106
line 107
line 108
line 109
line 110
line 111
line 112
line 113
line 114
line 115
line 116
line 117
line 118
line 119
line 120
line 121
line 122
line 123
line 124
line 125
line 126
line 127
line 128
line 129
line 130
line 131
line 132
line 133
line 134
line 135
line 136
line 137
line 138
line 139
line 140
line 141
line 142
line 143
line 144
line 145
line 146
line 147
line 148
line 149
line 150
line 151
line 152
line 153
line 154
line 155
line 156
line 157
line 158
line 159
line 160
line 161
line 162
line 163
line 164
line 165
line 166
line 167
line 168
line 169
line 170
line 171
line 172
line 173
line 174
line 175
line 176
line 177
line 178
line 179
line 180
line 181
line 182
line 183
line 184
line 185
line 186
line 187
line 188
line 189
line 190
line 191
line 192
line 193
line 194
line 195
line 196
line 197
line 198
line 199
```"####,
            ],
        ),
        // fit_short
        (
            r####"jawaban singkat"####,
            4000,
            &[r####"jawaban singkat"####],
        ),
        // fit_table
        (
            r####"| a | b |
|---|---|
| 1 | 2 |

xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
            800,
            &[
                r####"| a | b |
|---|---|
| 1 | 2 |
"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
                r####"xx"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
                r####"xx"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
                r####"xx"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
                r####"xx"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
                r####"xx"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
                r####"xx"####,
                r####"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"####,
            ],
        ),
    ];

    #[test]
    fn golden_markdown_matches_python() {
        for (input, expected) in GOLDEN_HTML {
            assert_eq!(&to_html(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn golden_rich_html_matches_python() {
        for (input, expected) in GOLDEN_RICH {
            assert_eq!(&to_rich_html(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn golden_plain_text_matches_python() {
        for (expected, input) in GOLDEN_PLAIN.iter().zip(GOLDEN_HTML.iter()) {
            assert_eq!(&to_plain(input.0), expected, "input: {:?}", input.0);
        }
    }

    #[test]
    fn golden_split_markdown_matches_python() {
        for (input, limit, expected) in GOLDEN_SPLIT_MARKDOWN {
            assert_eq!(&split_markdown(input, *limit), expected, "input: {input:?}");
        }
    }

    #[test]
    fn golden_split_html_matches_python() {
        for (input, limit, expected) in GOLDEN_SPLIT_HTML {
            assert_eq!(&split_html(input, *limit), expected, "input: {input:?}");
        }
    }

    #[test]
    fn golden_fit_markdown_matches_python() {
        for (input, limit, expected) in GOLDEN_FIT {
            assert_eq!(&fit_markdown(input, *limit), expected, "input: {input:?}");
        }
    }
}

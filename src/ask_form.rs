//! The HTML form omp's `ask` tool sends, read so a chat can answer it one question at a time.
//!
//! Since omp 19 an RPC host gets the whole form in one `form` request (`html`) and must answer
//! with the submitted `data`, keyed by control name the way a browser submits a form. A chat has
//! no form renderer, so the engine asks each named control as its own question card; this module
//! turns the HTML into those questions and validates the answers the way omp will, since an
//! invalid `data` reply fails the whole ask instead of asking again.
//!
//! The rules mirror omp's own parser (`packages/coding-agent/src/tools/html-form/`): radio and
//! checkbox groups by type and name, `<select>`, text inputs and textareas, hidden inputs, a lone
//! checkbox as a yes/no flag, and `<booldeck>` cards as yes/no questions. A field's question is
//! its own label, else the text right before it, else its fieldset legend, else its name.

// The walk mirrors omp's own parser guard for guard: each nested `if` carries the rule it enforces,
// and collapsing the conditions would bury that reason.
#![allow(clippy::collapsible_if)]

use std::collections::HashMap;

use serde_json::{Map, Value as Json};

/// What one control submits, in the shapes a browser sends.
#[derive(Clone, Debug, PartialEq)]
pub enum FormValue {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
}

impl FormValue {
    pub fn to_json(&self) -> Json {
        match self {
            FormValue::Text(text) => Json::from(text.clone()),
            FormValue::Int(number) => Json::from(*number),
            FormValue::Float(number) => Json::from(*number),
            FormValue::Bool(flag) => Json::from(*flag),
            FormValue::List(items) => Json::from(items.clone()),
        }
    }

    /// A text reading of the value, for the checks omp makes on typed answers.
    fn as_text(&self) -> String {
        match self {
            FormValue::Text(text) => text.clone(),
            FormValue::Int(number) => number.to_string(),
            FormValue::Float(number) => general(*number),
            FormValue::Bool(flag) => flag.to_string(),
            FormValue::List(items) => items.join(", "),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            FormValue::List(items) => items.is_empty(),
            FormValue::Text(text) => text.trim().is_empty(),
            _ => false,
        }
    }
}

/// One choice of a group.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub checked: bool,
    pub disabled: bool,
}

/// A radio/checkbox group or `<select>` (`kind == "choice"`), or a text input/textarea.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Field {
    pub kind: String,
    pub name: String,
    pub label: String,
    pub required: bool,
    pub multi: bool,
    pub select: bool,
    pub other: bool,
    pub options: Vec<Choice>,
    /// text controls only: `text`, `textarea`, `number`, `range`, `email`, `url`, …
    pub field_type: String,
    pub value: String,
    pub placeholder: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub pattern: Option<String>,
    pub minlength: Option<i64>,
    pub maxlength: Option<i64>,
    /// the card's heading and the form text around it, filled in when the walk ends
    pub question: String,
    pub context: String,
}

impl Field {
    /// A checkbox group or multi-select reports a list; a lone checkbox one value.
    pub fn array(&self) -> bool {
        self.kind == "choice" && self.multi && self.options.len() > 1
    }

    /// A lone checkbox: a yes/no question whose yes submits its value.
    pub fn flag(&self) -> bool {
        self.kind == "choice" && self.multi && self.options.len() == 1
    }
}

/// One yes/no question of a `<booldeck>`; skipping it submits nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Card {
    pub name: String,
    pub question: String,
    pub context: String,
    pub yes: String,
    pub no: String,
}

/// The form a `form` request carries, already read into controls and cards.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Form {
    pub fields: Vec<Field>,
    pub hidden: Vec<(String, String)>,
    pub cards: Vec<Card>,
}

impl Form {
    /// The heading a field's card carries.
    pub fn question<'s>(&'s self, item: &'s Field) -> &'s str {
        if item.question.is_empty() {
            &item.name
        } else {
            &item.question
        }
    }

    /// The form text around a field, shown above its heading.
    pub fn context<'s>(&'s self, item: &'s Field) -> &'s str {
        &item.context
    }
}

const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];
const SKIPPED: [&str; 11] = [
    "button", "head", "iframe", "link", "meta", "noscript", "script", "style", "template", "title",
    "svg",
];
const BLOCK: [&str; 22] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "figure",
    "figcaption",
    "footer",
    "header",
    "li",
    "main",
    "nav",
    "p",
    "section",
    "tr",
    "td",
    "th",
    "table",
];
const HEADING: [&str; 7] = ["h1", "h2", "h3", "h4", "h5", "h6", "summary"];
const IGNORED_INPUTS: [&str; 5] = ["button", "file", "image", "reset", "submit"];

fn includes(list: &[&str], tag: &str) -> bool {
    list.contains(&tag)
}

// -------------------------------------------------------------------------------- the tree

#[derive(Clone, Debug, Default)]
struct Node {
    tag: String,
    attrs: HashMap<String, String>,
    children: Vec<Child>,
}

#[derive(Clone, Debug)]
enum Child {
    Text(String),
    Node(Node),
}

impl Node {
    fn new(tag: impl Into<String>, attrs: HashMap<String, String>) -> Node {
        Node {
            tag: tag.into(),
            attrs,
            children: Vec::new(),
        }
    }

    fn attr(&self, name: &str) -> String {
        self.attrs.get(name).cloned().unwrap_or_default()
    }

    fn has(&self, name: &str) -> bool {
        self.attrs.contains_key(name)
    }

    /// Every descendant (not this node) whose tag is in `tags`, in document order.
    fn find_all<'s>(&'s self, tags: &[&str]) -> Vec<&'s Node> {
        let mut found = Vec::new();
        for child in &self.children {
            if let Child::Node(node) = child {
                if includes(tags, &node.tag) {
                    found.push(node);
                }
                found.extend(node.find_all(tags));
            }
        }
        found
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for child in &self.children {
            match child {
                Child::Text(text) => out.push_str(text),
                Child::Node(node) => out.push_str(&node.text()),
            }
        }
        out
    }
}

enum Token {
    Start(String, HashMap<String, String>),
    StartEnd(String, HashMap<String, String>),
    End(String),
    Data(String),
}

/// The tags a browser closes on its own when the sibling starts.
fn auto_closes(open: &str, next: &str) -> bool {
    match open {
        "option" => next == "option",
        "li" => next == "li",
        "p" => matches!(
            next,
            "p" | "div" | "ul" | "ol" | "table" | "fieldset" | "form" | "pre"
        ),
        _ => false,
    }
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => {
                let number = name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        name.strip_prefix('#')
                            .and_then(|digits| digits.parse().ok())
                    })
                    .and_then(char::from_u32);
                number
            }
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn tokenize(html: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        if at > 0 {
            tokens.push(Token::Data(decode_entities(&rest[..at])));
        }
        let tail = &rest[at..];
        if tail.starts_with("<!--") {
            rest = match tail.find("-->") {
                Some(end) => &tail[end + 3..],
                None => "",
            };
            continue;
        }
        if tail.starts_with("<!") || tail.starts_with("<?") {
            rest = match tail.find('>') {
                Some(end) => &tail[end + 1..],
                None => "",
            };
            continue;
        }
        let Some(end) = find_tag_end(tail) else {
            // an unfinished tag is text, as a browser treats it
            tokens.push(Token::Data(decode_entities(tail)));
            return tokens;
        };
        let inner = &tail[1..end];
        let closing = inner.starts_with('/');
        let self_closing = inner.trim_end().ends_with('/');
        let body = inner.trim_start_matches('/').trim_end_matches('/').trim();
        let mut chars = body.char_indices();
        let name_end = chars
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(index, _)| index)
            .unwrap_or(body.len());
        let name = body[..name_end].to_lowercase();
        rest = &tail[end + 1..];
        if name.is_empty() {
            continue;
        }
        if closing {
            tokens.push(Token::End(name));
            continue;
        }
        let attrs = parse_attrs(&body[name_end..]);
        if self_closing {
            tokens.push(Token::StartEnd(name, attrs));
        } else {
            tokens.push(Token::Start(name, attrs));
        }
    }
    if !rest.is_empty() {
        tokens.push(Token::Data(decode_entities(rest)));
    }
    tokens
}

/// The `>` that ends this tag, ignoring one inside a quoted attribute value.
fn find_tag_end(tail: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, ch) in tail.char_indices() {
        match quote {
            Some(open) => {
                if ch == open {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '>' => return Some(index),
                _ => {}
            },
        }
    }
    None
}

fn parse_attrs(body: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let mut chars = body.chars().peekable();
    loop {
        while chars.peek().map(|ch| ch.is_whitespace()).unwrap_or(false) {
            chars.next();
        }
        let Some(first) = chars.peek().copied() else {
            break;
        };
        if first == '/' {
            break;
        }
        let mut name = String::new();
        while let Some(ch) = chars.peek().copied() {
            if ch.is_whitespace() || ch == '=' {
                break;
            }
            name.push(ch);
            chars.next();
        }
        if name.is_empty() {
            chars.next();
            continue;
        }
        while chars.peek().map(|ch| ch.is_whitespace()).unwrap_or(false) {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'=') {
            chars.next();
            while chars.peek().map(|ch| ch.is_whitespace()).unwrap_or(false) {
                chars.next();
            }
            if let Some(quote @ ('"' | '\'')) = chars.peek().copied() {
                chars.next();
                for ch in chars.by_ref() {
                    if ch == quote {
                        break;
                    }
                    value.push(ch);
                }
            } else {
                while let Some(ch) = chars.peek().copied() {
                    if ch.is_whitespace() {
                        break;
                    }
                    value.push(ch);
                    chars.next();
                }
            }
        }
        attrs.insert(name.to_lowercase(), decode_entities(&value));
    }
    attrs
}

fn build_tree(html: &str) -> Node {
    let mut root = Node::new("#root", HashMap::new());
    let mut stack: Vec<Node> = Vec::new();
    for token in tokenize(html) {
        match token {
            Token::Data(text) => {
                let target = stack.last_mut().unwrap_or(&mut root);
                target.children.push(Child::Text(text));
            }
            Token::Start(name, attrs) => {
                while let Some(open) = stack.last() {
                    if auto_closes(&open.tag, &name) {
                        let node = stack.pop().expect("checked above");
                        let target = stack.last_mut().unwrap_or(&mut root);
                        target.children.push(Child::Node(node));
                    } else {
                        break;
                    }
                }
                let node = Node::new(name.clone(), attrs);
                if includes(&VOID, &name) {
                    let target = stack.last_mut().unwrap_or(&mut root);
                    target.children.push(Child::Node(node));
                } else {
                    stack.push(node);
                }
            }
            Token::StartEnd(name, attrs) => {
                let target = stack.last_mut().unwrap_or(&mut root);
                target.children.push(Child::Node(Node::new(name, attrs)));
            }
            Token::End(name) => {
                let Some(index) = stack.iter().rposition(|node| node.tag == name) else {
                    continue;
                };
                while stack.len() > index {
                    let node = stack.pop().expect("inside the stack");
                    let target = stack.last_mut().unwrap_or(&mut root);
                    target.children.push(Child::Node(node));
                }
            }
        }
    }
    while let Some(node) = stack.pop() {
        let target = stack.last_mut().unwrap_or(&mut root);
        target.children.push(Child::Node(node));
    }
    root
}

// ------------------------------------------------------------------------------- the reader

/// Per line, collapse whitespace; empty lines go; the rest is joined by one newline.
fn clean(text: &str) -> String {
    text.split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// A float the way Python prints `{value:g}`: no trailing zeros, no exponent for small values.
pub fn general(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e16 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

fn number(raw: Option<&String>) -> Option<f64> {
    let raw = raw?;
    if raw.trim().is_empty() {
        return None;
    }
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn integer(raw: Option<&String>) -> Option<i64> {
    number(raw).map(|value| value as i64)
}

enum Block {
    Text(String),
    Field(usize),
}

#[derive(Default)]
struct Section {
    title: String,
    blocks: Vec<Block>,
}

struct Reader {
    sections: Vec<Section>,
    inline: String,
    fields: Vec<Field>,
    hidden: Vec<(String, String)>,
    cards: Vec<Card>,
    /// (kind, name) -> index in `fields`: a radio or checkbox group gathers its inputs
    groups: HashMap<(String, String), usize>,
    depth: usize,
    /// control id -> the text of the label that names it (`<label for=…>`)
    label_for: HashMap<String, String>,
    /// addresses of the label nodes that map points at, so their own text is not read twice
    label_nodes: std::collections::HashSet<usize>,
}

impl Reader {
    fn new(root: &Node) -> Reader {
        let ids: Vec<String> = root
            .find_all(&["input", "select", "textarea"])
            .iter()
            .map(|node| node.attr("id"))
            .filter(|id| !id.is_empty())
            .collect();
        let mut label_for: HashMap<String, String> = HashMap::new();
        let mut label_nodes = std::collections::HashSet::new();
        for label in root.find_all(&["label"]) {
            let target = label.attr("for");
            if ids.contains(&target) && !label_for.contains_key(&target) {
                label_for.insert(target, spans(label));
                label_nodes.insert(std::ptr::addr_of!(*label) as usize);
            }
        }
        Reader {
            sections: vec![Section::default()],
            inline: String::new(),
            fields: Vec::new(),
            hidden: Vec::new(),
            cards: Vec::new(),
            groups: HashMap::new(),
            depth: 0,
            label_for,
            label_nodes,
        }
    }

    fn section(&mut self) -> &mut Section {
        self.sections.last_mut().expect("one section always exists")
    }

    fn flush(&mut self) {
        let text = clean(&std::mem::take(&mut self.inline));
        if !text.is_empty() {
            self.section().blocks.push(Block::Text(text));
        }
    }

    fn walk(&mut self, node: &Node) {
        let tag = node.tag.as_str();
        if includes(&SKIPPED, tag) {
            return;
        }
        match tag {
            "br" => self.inline.push('\n'),
            "hr" => self.flush(),
            "input" | "select" | "textarea" => self.control(node, None),
            "label" => self.label(node),
            "fieldset" => self.fieldset(node),
            "booldeck" => self.deck(node),
            "legend" => {
                self.flush();
                for child in &node.children {
                    self.walk_child(child);
                }
                self.flush();
            }
            "ul" | "ol" if node.find_all(&["input", "select", "textarea"]).is_empty() => {
                self.flush();
                let mut items: Vec<String> = node
                    .children
                    .iter()
                    .filter_map(|child| match child {
                        Child::Node(item) if item.tag == "li" => Some(clean(&spans(item))),
                        _ => None,
                    })
                    .filter(|item| !item.is_empty())
                    .collect();
                items.dedup_by(|left, right| left.is_empty() && right.is_empty());
                if !items.is_empty() {
                    let ordered = tag == "ol";
                    let lines: Vec<String> = items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            if ordered {
                                format!("{}. {item}", index + 1)
                            } else {
                                format!("- {item}")
                            }
                        })
                        .collect();
                    self.section().blocks.push(Block::Text(lines.join("\n")));
                }
            }
            "pre" => {
                self.flush();
                let text = node.text().trim_start_matches('\n').trim_end().to_string();
                if !text.is_empty() {
                    self.section().blocks.push(Block::Text(text));
                }
            }
            "img" => {
                let alt = node.attr("alt").trim().to_string();
                if !alt.is_empty() {
                    self.flush();
                    self.section()
                        .blocks
                        .push(Block::Text(format!("[image: {alt}]")));
                }
            }
            _ if includes(&HEADING, tag)
                || includes(&BLOCK, tag)
                || matches!(tag, "ul" | "ol" | "form") =>
            {
                self.flush();
                for child in &node.children {
                    self.walk_child(child);
                }
                self.flush();
            }
            _ => {
                for child in &node.children {
                    self.walk_child(child);
                }
            }
        }
    }

    fn walk_child(&mut self, child: &Child) {
        match child {
            Child::Text(text) => self.inline.push_str(text),
            Child::Node(node) => self.walk(node),
        }
    }
}

/// Text of a node without its controls: a label's own words.
fn spans(node: &Node) -> String {
    {
        fn visit(node: &Node, parts: &mut String) {
            for child in &node.children {
                match child {
                    Child::Text(text) => parts.push_str(text),
                    Child::Node(inner) => {
                        if includes(&SKIPPED, &inner.tag)
                            || matches!(inner.tag.as_str(), "input" | "select" | "textarea")
                        {
                            continue;
                        }
                        if inner.tag == "br" {
                            parts.push('\n');
                            continue;
                        }
                        if inner.tag == "img" {
                            parts.push_str(&inner.attr("alt"));
                            continue;
                        }
                        if includes(&BLOCK, &inner.tag) || includes(&HEADING, &inner.tag) {
                            parts.push(' ');
                        }
                        visit(inner, parts);
                    }
                }
            }
        }
        let mut parts = String::new();
        visit(node, &mut parts);
        parts.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

impl Reader {
    fn label(&mut self, label: &Node) {
        let controls = label.find_all(&["input", "select", "textarea"]);
        if controls.is_empty() {
            if self
                .label_nodes
                .contains(&(std::ptr::addr_of!(*label) as usize))
            {
                return;
            }
            for child in &label.children {
                self.walk_child(child);
            }
            return;
        }
        self.flush();
        let text = spans(label);
        for control in controls {
            self.control(control, Some(text.clone()));
        }
    }

    fn fieldset(&mut self, node: &Node) {
        self.flush();
        let legend = node.children.iter().find_map(|child| match child {
            Child::Node(inner) if inner.tag == "legend" => Some(inner),
            _ => None,
        });
        if self.depth > 0 {
            if let Some(legend) = legend {
                self.walk(legend);
            }
        } else {
            let title = legend.map(|legend| spans(legend)).unwrap_or_default();
            let fresh = self.section().blocks.is_empty() && self.section().title.is_empty();
            if fresh {
                self.section().title = title;
            } else {
                self.sections.push(Section {
                    title,
                    blocks: Vec::new(),
                });
            }
        }
        self.depth += 1;
        for child in &node.children {
            if let (Child::Node(inner), Some(legend)) = (child, legend) {
                if std::ptr::eq(inner, legend) {
                    continue;
                }
            }
            self.walk_child(child);
        }
        self.flush();
        self.depth -= 1;
        if self.depth == 0 {
            self.sections.push(Section::default());
        }
    }

    fn deck(&mut self, deck: &Node) {
        self.flush();
        let deck_yes = {
            let value = deck
                .attr("yes")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if value.is_empty() {
                "Yes".to_string()
            } else {
                value
            }
        };
        let deck_no = {
            let value = deck
                .attr("no")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if value.is_empty() {
                "No".to_string()
            } else {
                value
            }
        };
        for card in deck.find_all(&["card"]) {
            let mut blocks: Vec<String> = Vec::new();
            let mut buffer = String::new();
            fn emit(buffer: &mut String, blocks: &mut Vec<String>) {
                let text = clean(buffer);
                buffer.clear();
                if !text.is_empty() {
                    blocks.push(text);
                }
            }
            fn visit(node: &Node, buffer: &mut String, blocks: &mut Vec<String>) {
                for child in &node.children {
                    match child {
                        Child::Text(text) => buffer.push_str(text),
                        Child::Node(inner) => {
                            if includes(&SKIPPED, &inner.tag)
                                || matches!(
                                    inner.tag.as_str(),
                                    "input" | "select" | "textarea" | "card"
                                )
                            {
                                continue;
                            }
                            if inner.tag == "br" {
                                buffer.push('\n');
                            } else if inner.tag == "img" {
                                let alt = inner.attr("alt").trim().to_string();
                                if !alt.is_empty() {
                                    emit(buffer, blocks);
                                    blocks.push(alt);
                                }
                            } else if includes(&BLOCK, &inner.tag)
                                || includes(&HEADING, &inner.tag)
                                || matches!(inner.tag.as_str(), "ul" | "ol" | "pre")
                            {
                                emit(buffer, blocks);
                                visit(inner, buffer, blocks);
                                emit(buffer, blocks);
                            } else {
                                visit(inner, buffer, blocks);
                            }
                        }
                    }
                }
            }
            visit(card, &mut buffer, &mut blocks);
            emit(&mut buffer, &mut blocks);
            let name = card.attr("name");
            let question = blocks
                .first()
                .map(|block| block.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_else(|| name.clone());
            let context = blocks[1..].join("\n\n");
            let yes = {
                let value = card
                    .attr("yes")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if value.is_empty() {
                    deck_yes.clone()
                } else {
                    value
                }
            };
            let no = {
                let value = card
                    .attr("no")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if value.is_empty() {
                    deck_no.clone()
                } else {
                    value
                }
            };
            self.cards.push(Card {
                name,
                question,
                context,
                yes,
                no,
            });
        }
    }

    fn detached_label(&self, control: &Node) -> String {
        let id = control.attr("id");
        if let Some(text) = self.label_for.get(&id) {
            return text.clone();
        }
        let raw = if control.has("aria-label") {
            control.attr("aria-label")
        } else {
            control.attr("title")
        };
        raw.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn add(&mut self, item: Field) {
        let index = self.fields.len();
        self.fields.push(item);
        self.section().blocks.push(Block::Field(index));
    }

    fn control(&mut self, control: &Node, wrapping: Option<String>) {
        self.flush();
        let label = match wrapping {
            Some(text) => text,
            None => self.detached_label(control),
        };
        let name = control.attr("name");
        let required = control.has("required");
        if control.tag == "select" {
            let multi = control.has("multiple");
            let mut options: Vec<Choice> = Vec::new();
            for option in control.find_all(&["option"]) {
                let text = option
                    .text()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let value = if option.has("value") {
                    option.attr("value")
                } else {
                    text.clone()
                };
                options.push(Choice {
                    value,
                    label: text,
                    checked: option.has("selected"),
                    disabled: option.has("disabled"),
                });
            }
            if !multi && !options.iter().any(|option| option.checked) {
                if let Some(first) = options.iter_mut().find(|option| !option.disabled) {
                    first.checked = true;
                }
            }
            self.add(Field {
                kind: "choice".into(),
                name,
                label,
                required,
                multi,
                select: true,
                options,
                ..Field::default()
            });
            return;
        }
        if control.tag == "textarea" {
            let fallback = label_or_name(&label, &name);
            // a textarea's text starts on the line after its opening tag
            let raw = control.text();
            let value = raw
                .strip_prefix("\r\n")
                .or_else(|| raw.strip_prefix('\n'))
                .unwrap_or(&raw)
                .to_string();
            self.add(Field {
                kind: "text".into(),
                name,
                label: fallback,
                required,
                field_type: "textarea".into(),
                value,
                placeholder: control
                    .attr("placeholder")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                minlength: integer(Some(&control.attr("minlength"))),
                maxlength: integer(Some(&control.attr("maxlength"))),
                ..Field::default()
            });
            return;
        }
        let kind = {
            let raw = control.attr("type").trim().to_lowercase();
            if raw.is_empty() {
                "text".to_string()
            } else {
                raw
            }
        };
        let value = control.attrs.get("value").cloned();
        if kind == "hidden" {
            if !name.is_empty() {
                self.hidden.push((name, value.unwrap_or_default()));
            }
            return;
        }
        if includes(&IGNORED_INPUTS, &kind) {
            return;
        }
        if kind == "radio" || kind == "checkbox" {
            let option = Choice {
                value: value.clone().unwrap_or_else(|| "on".to_string()),
                label: if label.is_empty() {
                    value.clone().unwrap_or_else(|| name.clone())
                } else {
                    label.clone()
                },
                checked: control.has("checked"),
                disabled: control.has("disabled"),
            };
            let key = (kind.clone(), name.clone());
            if let Some(index) = self.groups.get(&key).copied() {
                let group = &mut self.fields[index];
                group.options.push(option);
                group.required = group.required || required;
                return;
            }
            let group = Field {
                kind: "choice".into(),
                name: name.clone(),
                required,
                multi: kind == "checkbox",
                options: vec![option],
                ..Field::default()
            };
            let index = self.fields.len();
            self.groups.insert(key, index);
            self.add(group);
            return;
        }
        self.add(Field {
            kind: "text".into(),
            name: name.clone(),
            label: label_or_name(&label, &name),
            required,
            field_type: kind,
            value: value.unwrap_or_default(),
            placeholder: control
                .attr("placeholder")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            min: number(control.attrs.get("min")),
            max: number(control.attrs.get("max")),
            pattern: control.attrs.get("pattern").cloned(),
            minlength: integer(Some(&control.attr("minlength"))),
            maxlength: integer(Some(&control.attr("maxlength"))),
            ..Field::default()
        });
    }

    fn build(mut self) -> Form {
        // the root's children are walked one by one so the walk can borrow them for a whole call
        // a section's blocks are appended in document order, which is what the questions read
        let mut collected: Vec<Field> = std::mem::take(&mut self.fields);
        for field in collected.iter_mut() {
            if field.kind == "choice" && !field.select && field.options.len() >= 2 {
                field.other = !field.options.iter().any(|option| {
                    let trimmed = option.label.trim_start().to_lowercase();
                    trimmed
                        .strip_prefix("other")
                        .map(|rest| {
                            rest.is_empty() || rest.starts_with(|ch: char| !ch.is_alphanumeric())
                        })
                        .unwrap_or(false)
                });
            }
        }
        let mut questions: Vec<String> = vec![String::new(); collected.len()];
        let mut contexts: Vec<Vec<String>> = vec![Vec::new(); collected.len()];
        let mut pending: Vec<String> = Vec::new();
        let mut last: Option<usize> = None;
        for section in &self.sections {
            let title = section.title.trim().to_string();
            if !title.is_empty() {
                pending.push(title.clone());
            }
            let mut caption = String::new();
            for block in &section.blocks {
                match block {
                    Block::Field(index) => {
                        let field = &collected[*index];
                        let lone = if field.flag() {
                            field.options[0].label.clone()
                        } else {
                            String::new()
                        };
                        let question = first_question(&[
                            field.label.clone(),
                            caption.clone(),
                            title.clone(),
                            lone,
                            field.name.clone(),
                        ]);
                        questions[*index] = question.clone();
                        caption.clear();
                        if field.name.is_empty() {
                            continue;
                        }
                        let own: Vec<String> = pending
                            .iter()
                            .filter(|part| {
                                part.split_whitespace().collect::<Vec<_>>().join(" ") != question
                            })
                            .cloned()
                            .collect();
                        contexts[*index] = own;
                        pending.clear();
                        last = Some(*index);
                    }
                    Block::Text(text) => {
                        caption = text.clone();
                        pending.push(text.clone());
                    }
                }
            }
        }
        if let Some(index) = last {
            contexts[index].extend(pending.clone());
        }
        for (index, field) in collected.iter_mut().enumerate() {
            field.question = questions[index].clone();
            field.context = contexts[index].join("\n\n");
        }
        Form {
            fields: collected,
            hidden: self.hidden.clone(),
            cards: self.cards.clone(),
        }
    }
}

fn label_or_name(label: &str, name: &str) -> String {
    if !label.is_empty() {
        return label.to_string();
    }
    name.replace(['_', '-'], " ")
}

/// The first of `candidates` that says something, whitespace-collapsed.
fn first_question(candidates: &[String]) -> String {
    for candidate in candidates {
        let text = candidate.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

/// Read the first `<form>` of `html` (the whole document when it has none).
pub fn parse(html: &str) -> Form {
    let root = build_tree(html);
    let form = root.find_all(&["form"]).into_iter().next();
    let scope = form.unwrap_or(&root);
    let mut reader = Reader::new(scope);
    for child in &scope.children {
        match child {
            Child::Text(text) => reader.inline.push_str(text),
            Child::Node(inner) => reader.walk(inner),
        }
    }
    reader.flush();
    reader.build()
}

// ------------------------------------------------------------ values, as omp checks them

/// What a choice field submits for the checked option indices and any "Other" text.
pub fn choice_value(item: &Field, checked: &[usize], other: &str) -> Option<FormValue> {
    let typed = if item.other { other.trim() } else { "" };
    let values: Vec<String> = item
        .options
        .iter()
        .enumerate()
        .filter(|(index, option)| checked.contains(index) && !option.disabled)
        .map(|(_, option)| option.value.clone())
        .collect();
    if item.array() {
        let mut out = values;
        if !typed.is_empty() {
            out.push(typed.to_string());
        }
        return Some(FormValue::List(out));
    }
    if !typed.is_empty() {
        return Some(FormValue::Text(typed.to_string()));
    }
    values.into_iter().next().map(FormValue::Text)
}

/// A number for a non-empty numeric `number`/`range` input, else the text.
pub fn text_value(item: &Field, text: &str) -> FormValue {
    if matches!(item.field_type.as_str(), "number" | "range") && !text.trim().is_empty() {
        if let Some(number) = number(Some(&text.to_string())) {
            return if number == number.trunc() && number.abs() < 9_007_199_254_740_992.0 {
                FormValue::Int(number as i64)
            } else {
                FormValue::Float(number)
            };
        }
    }
    FormValue::Text(text.to_string())
}

/// What the form submits untouched: hidden inputs, preselected options, prefilled text.
pub fn defaults(form: &Form) -> HashMap<String, FormValue> {
    let mut data: HashMap<String, FormValue> = form
        .hidden
        .iter()
        .map(|(name, value)| (name.clone(), FormValue::Text(value.clone())))
        .collect();
    for item in &form.fields {
        if item.name.is_empty() {
            continue;
        }
        if item.kind == "text" {
            data.insert(item.name.clone(), text_value(item, &item.value));
            continue;
        }
        let checked: Vec<usize> = item
            .options
            .iter()
            .enumerate()
            .filter(|(_, option)| option.checked)
            .map(|(index, _)| index)
            .collect();
        if let Some(value) = choice_value(item, &checked, "") {
            data.insert(item.name.clone(), value);
        }
    }
    data
}

/// Why omp would refuse `value` for `item`; empty when it is acceptable.
pub fn field_error(item: &Field, value: Option<&FormValue>) -> String {
    if item.kind == "choice" {
        let empty = value.map(FormValue::is_empty).unwrap_or(true);
        if item.required && empty {
            return if item.array() {
                "pick at least one".to_string()
            } else {
                "an answer is required".to_string()
            };
        }
        return String::new();
    }
    let text = value.map(FormValue::as_text).unwrap_or_default();
    if text.trim().is_empty() {
        return if item.required {
            "an answer is required".to_string()
        } else {
            String::new()
        };
    }
    if matches!(item.field_type.as_str(), "number" | "range") {
        let Some(number) = number(Some(&text)) else {
            return "enter a number".to_string();
        };
        if let Some(min) = item.min {
            if number < min {
                return format!("must be at least {}", general(min));
            }
        }
        if let Some(max) = item.max {
            if number > max {
                return format!("must be at most {}", general(max));
            }
        }
    }
    if let Some(minlength) = item.minlength {
        if (text.chars().count() as i64) < minlength {
            return format!("needs at least {minlength} characters");
        }
    }
    if let Some(maxlength) = item.maxlength {
        if (text.chars().count() as i64) > maxlength {
            return format!("at most {maxlength} characters");
        }
    }
    if item.field_type == "email" && !is_email(&text) {
        return "enter an email address".to_string();
    }
    if item.field_type == "url" && !is_url(&text) {
        return "enter a full URL".to_string();
    }
    if let Some(pattern) = item.pattern.as_deref() {
        if let Ok(compiled) = fancy_regex::Regex::new(&format!("^(?:{pattern})$")) {
            if !matches!(compiled.is_match(&text), Ok(true)) {
                return format!(
                    "must match {}",
                    pattern.chars().take(40).collect::<String>()
                );
            }
        } // an invalid pattern is ignored, as in the browser
    }
    String::new()
}

fn is_email(text: &str) -> bool {
    let mut parts = text.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !local.chars().any(char::is_whitespace)
        && !domain.chars().any(char::is_whitespace)
}

fn is_url(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
        && !rest.is_empty()
        && !rest.chars().any(char::is_whitespace)
}

/// The enabled option a typed answer names: its label or value, ignoring case.
pub fn match_option(item: &Field, text: &str) -> Option<usize> {
    let wanted = text.trim().to_lowercase();
    item.options.iter().enumerate().find_map(|(index, option)| {
        if option.disabled {
            return None;
        }
        let label = option.label.to_lowercase();
        let value = option.value.to_lowercase();
        if wanted == label || wanted == value {
            Some(index)
        } else {
            None
        }
    })
}

/// A form's data as the JSON body omp reads (`{"data": {…}}`).
pub fn data_json(data: &HashMap<String, FormValue>) -> Json {
    let mut map = Map::new();
    let mut keys: Vec<&String> = data.keys().collect();
    keys.sort();
    for key in keys {
        map.insert(key.clone(), data[key].to_json());
    }
    Json::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORM: &str = r#"
<form>
  <p>Sessions live in memory and are lost on restart.</p>
  <fieldset>
    <legend>Session store</legend>
    <label><input type="radio" name="store" value="sqlite" checked> SQLite: one file</label>
    <label><input type="radio" name="store" value="redis"> Redis: shared</label>
  </fieldset>
  <label>Session lifetime (days) <input type="number" name="ttl_days" value="30" min="1"></label>
  <p>Which extras?</p>
  <label><input type="checkbox" name="extras" value="ci"> CI</label>
  <label><input type="checkbox" name="extras" value="docs"> Docs</label>
  <input type="hidden" name="ticket" value="APP-1">
</form>
"#;

    fn values(form: &Form) -> Vec<(String, Json)> {
        let mut rows: Vec<(String, Json)> = defaults(form)
            .into_iter()
            .map(|(name, value)| (name, value.to_json()))
            .collect();
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        rows
    }

    #[test]
    fn parse_reads_groups_text_hidden_and_questions() {
        let form = parse(FORM);
        let store = &form.fields[0];
        assert_eq!(store.kind, "choice");
        assert_eq!(store.name, "store");
        assert_eq!(
            store
                .options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>(),
            vec!["sqlite", "redis"]
        );
        assert!(
            store.other,
            "a radio group of two options gets omp's free-text Other answer"
        );
        assert_eq!(form.question(store), "Session store");
        assert!(form.context(store).contains("Sessions live in memory"));
        let ttl = &form.fields[1];
        assert_eq!(
            (ttl.kind.as_str(), ttl.field_type.as_str()),
            ("text", "number")
        );
        assert_eq!(form.question(ttl), "Session lifetime (days)");
        let extras = &form.fields[2];
        assert!(extras.array());
        assert_eq!(form.question(extras), "Which extras?");
        assert_eq!(
            values(&form),
            vec![
                ("extras".to_string(), serde_json::json!([])),
                ("store".to_string(), serde_json::json!("sqlite")),
                ("ticket".to_string(), serde_json::json!("APP-1")),
                ("ttl_days".to_string(), serde_json::json!(30)),
            ]
        );
    }

    #[test]
    fn parse_select_lone_checkbox_and_booldeck() {
        let form = parse(
            r#"<form><label>Env <select name="env"><option>dev</option><option selected>prod</option>
            </select></label>
            <label><input type="checkbox" name="force" value="yes"> Force push</label></form>"#,
        );
        let env = &form.fields[0];
        let force = &form.fields[1];
        assert!(env.select && !env.other);
        assert_eq!(defaults(&form)["env"].to_json(), serde_json::json!("prod"));
        assert!(force.flag());
        assert_eq!(form.question(force), "Force push");
        assert!(
            !defaults(&form).contains_key("force"),
            "an unchecked lone checkbox submits nothing"
        );

        let deck = parse(
            r#"<form><booldeck yes="Fix" no="Ignore">
            <card name="n1"><p>N+1 queries in /orders</p><p>three per row</p></card>
            </booldeck></form>"#,
        );
        let card = &deck.cards[0];
        assert_eq!(card.name, "n1");
        assert_eq!(card.question, "N+1 queries in /orders");
        assert_eq!(card.context, "three per row");
        assert_eq!((card.yes.as_str(), card.no.as_str()), ("Fix", "Ignore"));
    }

    #[test]
    fn field_error_mirrors_omps_checks() {
        let form = parse(
            r#"<form><input type="number" name="n" min="1" max="5" required>
            <input type="email" name="e"></form>"#,
        );
        let n = &form.fields[0];
        let e = &form.fields[1];
        assert_eq!(field_error(n, None), "an answer is required");
        assert_eq!(
            field_error(n, Some(&FormValue::Int(9))),
            "must be at most 5"
        );
        assert_eq!(field_error(n, Some(&FormValue::Int(3))), "");
        assert_eq!(
            field_error(e, Some(&FormValue::Text("not-mail".into()))),
            "enter an email address"
        );
        assert_eq!(field_error(e, Some(&FormValue::Text(String::new()))), "");
    }

    #[test]
    fn an_option_is_matched_by_its_label_or_value_ignoring_case() {
        let form = parse(
            r#"<form><label><input type="radio" name="s" value="sqlite"> SQLite: one file</label>
            <label><input type="radio" name="s" value="redis"> Redis: shared</label></form>"#,
        );
        let store = &form.fields[0];
        assert_eq!(match_option(store, " redis: shared "), Some(1));
        assert_eq!(match_option(store, "REDIS"), Some(1));
        assert_eq!(match_option(store, "mysql"), None);
    }
}

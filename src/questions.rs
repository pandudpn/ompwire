//! Optional answers the agent offers at the end of a turn.
//!
//! omp has no picker a chat can answer (its `ask` dialog is TUI-only), so the transport asks the
//! model for a machine-readable tail instead:
//!
//! ```text
//! <<options: postgres | mysql | sqlite>>
//! ```
//!
//! The marker is stripped from the message the chat sees and turned into buttons. Any wording the
//! model forgets to mark still arrives as plain text, so this degrades to today's behaviour instead
//! of losing the question.

use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use std::sync::LazyLock;

/// A marker counts when it starts a line, as the protocol hint asks, or when it closes the whole
/// message: models often end the last sentence with it ("Mau yang mana? <<options: a | b>>").
/// Anywhere else it is a mention (`<<options: …>>` explained in a sentence) and stays text; that
/// used to become a "…" button. Its body cannot contain `>>`, so two markers in one turn (a steered
/// turn holds two answers) never merge into one.
const MARKER: &str = r"<<\s*options?\s*:((?:(?!>>).)+?)>>";

static STARTS_A_LINE: LazyLock<FancyRegex> =
    LazyLock::new(|| FancyRegex::new(&format!(r"(?ims)^[ \t]*{MARKER}")).expect("marker regex"));
static ENDS_THE_MESSAGE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(&format!(r"(?is)(?<!`)[ \t]*{MARKER}[ \t]*\z")).expect("marker regex")
});
static PARTIAL: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?ism)(?:^|(?<=[^\s`]))[ \t]*<<\s*options?\s*:(?:(?!>>).)*\z")
        .expect("partial marker regex")
});

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w").expect("word regex"));
static BULLET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-*+•]|\d+[.)])\s+").expect("bullet regex"));
static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]*)`").expect("code regex"));
static EMPHASIS: LazyLock<FancyRegex> =
    LazyLock::new(|| FancyRegex::new(r"(\*\*|__)(?=\S)|(?<=\S)(\*\*|__)").expect("emphasis regex"));

pub const MAX_OPTIONS: usize = 6;

/// Return (message without the marker, options in order).
pub fn extract(text: &str) -> (String, Vec<String>) {
    let markers = markers(text);
    if markers.is_empty() {
        return (text.to_string(), Vec::new());
    }
    // the question is asked at the end of the turn
    let body = markers
        .last()
        .map(|marker| marker.body.as_str())
        .unwrap_or_default();
    // an option with no letter or digit ("…", "-") is a placeholder, not a choice to offer
    let options: Vec<String> = body
        .split(['|', '\n'])
        .filter(|part| WORD.is_match(part))
        .map(|part| part.trim().to_string())
        .collect();
    // every marker leaves the text, not only the one that became buttons
    let cleaned = without_markers(text, &markers).trim().to_string();
    let mut deduped: Vec<String> = Vec::new();
    for option in options {
        if !deduped.contains(&option) {
            deduped.push(option);
        }
    }
    deduped.truncate(MAX_OPTIONS);
    (cleaned, deduped)
}

/// The question an answer's options reply to, for the heading of their card.
///
/// The marker carries only the choices, so the card used to say "pick an answer" and the reader
/// scrolled up to find what was asked. The last line ending in "?" is the question; without one,
/// the closing paragraph stands in, since that is what the choices follow.
pub fn question_of(text: &str) -> String {
    let (cleaned, _) = extract(text);
    let Some(paragraph) = cleaned
        .rsplit("\n\n")
        .find(|block| !block.trim().is_empty())
    else {
        return String::new();
    };
    let lines: Vec<String> = paragraph
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(unmark)
        .collect();
    let mut asked = lines
        .iter()
        .rev()
        .find(|line| line.ends_with('?'))
        .cloned()
        .unwrap_or_default();
    if asked.is_empty() {
        asked = lines.join(" ");
    }
    headline(&asked)
}

/// Plain text for a card heading: a list marker and markdown go, the words stay.
///
/// Stripping every `*` and `_` used to turn `quiet_minutes` into `quietminutes`, so the heading said
/// something the answer never did. Code spans keep their content untouched and only their
/// backticks leave.
fn unmark(line: &str) -> String {
    let text = BULLET.replace(line.trim(), "");
    let text = CODE.replace_all(&text, "$1");
    let text = EMPHASIS.replace_all(&text, "");
    text.trim().to_string()
}

/// The heading, whole: a question cut mid-sentence is a question the reader has to go looking for.
fn headline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Streaming: don't show half a marker while the model is still writing it.
pub fn hide_partial(text: &str, final_pass: bool) -> String {
    if final_pass {
        return extract(text).0;
    }
    let full = without_markers(text, &markers(text));
    PARTIAL.replace_all(&full, "").trim_end().to_string()
}

struct Marker {
    start: usize,
    end: usize,
    body: String,
}

/// Every marker the full pattern finds, left to right and non-overlapping like Python's scan.
fn markers(text: &str) -> Vec<Marker> {
    let mut found: Vec<Marker> = Vec::new();
    for pattern in [&*STARTS_A_LINE, &*ENDS_THE_MESSAGE] {
        for caps in pattern.captures_iter(text).flatten() {
            let Some(whole) = caps.get(0) else {
                continue;
            };
            found.push(Marker {
                start: whole.start(),
                end: whole.end(),
                body: caps
                    .get(1)
                    .map(|body| body.as_str().to_string())
                    .unwrap_or_default(),
            });
        }
    }
    found.sort_by_key(|marker| marker.start);
    let mut kept: Vec<Marker> = Vec::new();
    for marker in found {
        let overlaps = kept
            .last()
            .map(|last| marker.start < last.end)
            .unwrap_or(false);
        if !overlaps {
            kept.push(marker);
        }
    }
    kept
}

fn without_markers(text: &str, markers: &[Marker]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for marker in markers {
        if marker.start < cursor {
            continue;
        }
        out.push_str(&text[cursor..marker.start]);
        cursor = marker.end;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_becomes_options_and_leaves_the_text() {
        let (text, options) = extract("Which database?\n\n<<options: postgres | mysql | sqlite>>");
        assert_eq!(text, "Which database?");
        assert_eq!(options, ["postgres", "mysql", "sqlite"]);
    }

    #[test]
    fn newlines_separate_options_too() {
        let (_, options) = extract("pick\n<<options:\nredis\nvalkey\n>>");
        assert_eq!(options, ["redis", "valkey"]);
    }

    #[test]
    fn a_marker_is_case_insensitive_and_tolerates_spacing() {
        let (_, options) = extract("<< OPTION :  a  |  b >>");
        assert_eq!(options, ["a", "b"]);
    }

    #[test]
    fn duplicates_collapse_in_order() {
        let (_, options) = extract("<<options: a | b | a>>");
        assert_eq!(options, ["a", "b"]);
    }

    #[test]
    fn at_most_six_options() {
        let body = (0..12)
            .map(|index| format!("opt{index}"))
            .collect::<Vec<_>>()
            .join(" | ");
        let (_, options) = extract(&format!("<<options: {body}>>"));
        assert_eq!(options.len(), MAX_OPTIONS);
    }

    #[test]
    fn no_marker_changes_nothing() {
        let (text, options) = extract("just prose, no marker");
        assert_eq!(text, "just prose, no marker");
        assert!(options.is_empty());
    }

    #[test]
    fn an_empty_marker_is_not_an_option() {
        let (text, options) = extract("question\n<<options:  >>");
        assert!(options.is_empty());
        assert_eq!(text, "question");
    }

    #[test]
    fn text_around_the_marker_is_kept_and_stripped() {
        let (text, options) = extract("before\n<<options: yes | no>>\nafter");
        assert_eq!(text, "before\n\nafter");
        assert_eq!(options, ["yes", "no"]);
    }

    #[test]
    fn a_marker_mentioned_inside_a_sentence_is_not_a_question() {
        // An answer that explains the marker produced one "…" button and lost the real one.
        let (text, options) = extract(
            "- a marker like `<<options: …>>` is held back\n\n\
             Pick one:\n<<options: Discord | WhatsApp | stop>>",
        );
        assert_eq!(options, ["Discord", "WhatsApp", "stop"]);
        assert!(text.contains("`<<options: …>>`"), "{text}"); // the explanation keeps its example
    }

    #[test]
    fn a_placeholder_marker_offers_nothing() {
        let (text, options) = extract("pick one\n<<options: … | ->>");
        assert!(options.is_empty());
        assert_eq!(text, "pick one"); // the marker is still removed
    }

    #[test]
    fn only_a_mention_is_no_question_at_all() {
        let (text, options) = extract("write `<<options: a | b>>` on its own line");
        assert!(options.is_empty());
        assert_eq!(text, "write `<<options: a | b>>` on its own line");
    }

    #[test]
    fn a_marker_that_ends_the_last_sentence_is_a_question() {
        // Seen live: the model asked inline and the marker reached the chat as raw text.
        let (text, options) = extract(
            "Open question satu: layanannya apa? <<options: Cuci biasa | Cuci + wax | Full interior>>",
        );
        assert_eq!(options, ["Cuci biasa", "Cuci + wax", "Full interior"]);
        assert_eq!(text, "Open question satu: layanannya apa?");
    }

    #[test]
    fn a_marker_followed_by_more_text_on_its_line_is_a_mention() {
        let (text, options) = extract("the <<options: a | b>> marker becomes buttons");
        assert!(options.is_empty());
        assert_eq!(text, "the <<options: a | b>> marker becomes buttons");
    }

    #[test]
    fn a_half_written_marker_is_hidden_while_streaming() {
        assert_eq!(
            hide_partial("Which one?\n<<options: a | b", false),
            "Which one?"
        );
    }

    #[test]
    fn a_complete_marker_is_replaced_by_nothing_while_streaming() {
        assert_eq!(hide_partial("Choose\n<<options: a | b>>", false), "Choose");
    }

    #[test]
    fn a_mentioned_marker_is_shown_while_streaming() {
        assert_eq!(
            hide_partial("use `<<options: a | b>>` like this", false),
            "use `<<options: a | b>>` like this"
        );
    }

    #[test]
    fn a_half_written_trailing_marker_is_hidden_while_streaming() {
        assert_eq!(
            hide_partial("Mau yang mana? <<options: Cuci bi", false),
            "Mau yang mana?"
        );
    }

    #[test]
    fn final_text_drops_the_marker() {
        assert_eq!(hide_partial("Choose\n<<options: a | b>>", true), "Choose");
    }

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(hide_partial("no marker here", false), "no marker here");
    }

    #[test]
    fn the_last_line_ending_in_a_question_mark_is_the_question() {
        assert_eq!(
            question_of(
                "Two fixes are possible.\n\nWhich one do you want?\nThe second is cheaper.\n\n\
                 <<options: first | second>>"
            ),
            "Which one do you want?"
        );
    }

    #[test]
    fn without_a_question_mark_the_last_paragraph_stands_in() {
        assert_eq!(
            question_of(
                "Done.\n\nPick the fix to ship:\npinned key or meta fetch\n<<options: pinned | fetch>>"
            ),
            "Pick the fix to ship: pinned key or meta fetch"
        );
    }

    #[test]
    fn a_trailing_marker_on_the_question_line_is_not_part_of_it() {
        assert_eq!(
            question_of("Mau yang mana? <<options: a | b>>"),
            "Mau yang mana?"
        );
    }

    #[test]
    fn chat_markdown_does_not_reach_the_heading() {
        assert_eq!(
            question_of("Use **`main`** or `dev`?\n<<options: main | dev>>"),
            "Use main or dev?"
        );
    }

    #[test]
    fn a_long_question_arrives_whole() {
        // A heading cut mid-sentence is a question the reader has to go looking for.
        let asked = question_of(&format!("{}?\n<<options: a | b>>", "x".repeat(500)));
        assert_eq!(asked, format!("{}?", "x".repeat(500)));
    }

    #[test]
    fn an_answer_that_is_only_the_marker_has_no_question() {
        assert_eq!(question_of("<<options: a | b>>"), "");
    }

    #[test]
    fn an_inline_code_name_keeps_its_underscores_in_the_heading() {
        // Heading text must say what the answer said: `quiet_minutes`, not `quietminutes`.
        let text = "Ringkasan.\n\n- `quiet_minutes = 0.4` di gateway.toml, dikembalikan ke 5 menit?\n\n\
                    <<options: ya | tidak>>";
        assert_eq!(
            question_of(text),
            "quiet_minutes = 0.4 di gateway.toml, dikembalikan ke 5 menit?"
        );
    }

    #[test]
    fn a_bullet_marker_never_reaches_the_heading() {
        assert_eq!(
            question_of("- Pilih durasi?\n\n<<options: 24 detik | 5 menit>>"),
            "Pilih durasi?"
        );
    }

    #[test]
    fn a_sentence_heading_keeps_every_word() {
        let text = format!("{}?\n\n<<options: a | b>>", "kata ".repeat(80));
        let heading = question_of(&text);
        assert!(heading.ends_with('?'));
        assert!(!heading.ends_with('…'));
        assert_eq!(heading.matches("kata").count(), 80);
    }
}

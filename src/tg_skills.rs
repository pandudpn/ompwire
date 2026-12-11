//! Browse and read the agent's skills: `/skills` and its buttons.
//!
//! A sibling `impl Transport`: it uses the transport's `api`, `agent_for`, `gate` and `deny`, the
//! way the Python mixin used the transport's attributes.

use std::path::Path;

use crate::catalog::{Skill, list_skills, skill_body};
use crate::mdrender::split_blocks;
use crate::telegram::{ChatMessage, Transport, command_args, message_of};
use crate::tg_html::{card, esc, paginate, two_columns};
use crate::tg_surface::{Button, Keyboard, SendOptions};

/// Two columns x five rows, same shape as the model picker.
pub const SKILL_PAGE: usize = 10;
/// `SKILL.md` is read whole into a chat: 12000 characters is already four messages.
pub const SKILL_BODY_LIMIT: usize = 12000;
/// How many 3200-character chunks of a skill are posted before the path is offered instead.
pub const SKILL_CHUNKS: usize = 4;

/// What the skills screen shows: the card and its page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SkillsView {
    pub text: String,
    pub rows: Vec<Vec<Button>>,
}

/// One screen of the skill list. `page` is 1-based, as `/skills 2` reads.
pub fn skills_view(skills: &[Skill], page: i64, per_page: usize) -> (SkillsView, i64, i64) {
    let (window, index, pages) = paginate(skills, page.max(1) - 1, per_page);
    let offset = (index as usize) * per_page;
    let buttons: Vec<Button> = window
        .iter()
        .enumerate()
        .map(|(position, skill)| {
            Button::callback(clip(&skill.name, 28), format!("skv:{}", offset + position))
        })
        .collect();
    let mut rows = two_columns(buttons);
    let nav = page_nav(index, pages, "skl", "sk:noop");
    if !nav.is_empty() {
        rows.push(nav);
    }
    let view = SkillsView {
        text: card(
            "🧩 skills",
            &format!("{} available · page {}/{}", skills.len(), index + 1, pages),
            [],
            "tap one to read its SKILL.md",
        ),
        rows,
    };
    (view, index, pages)
}

/// The arrows and the page counter every paged card carries.
pub fn page_nav(index: i64, pages: i64, prefix: &str, counter: &str) -> Vec<Button> {
    let mut nav: Vec<Button> = Vec::new();
    if pages <= 1 {
        return nav;
    }
    if index > 0 {
        nav.push(Button::callback("◀", format!("{prefix}:{index}")));
    }
    nav.push(Button::callback(
        format!("{}/{}", index + 1, pages),
        counter,
    ));
    if index < pages - 1 {
        nav.push(Button::callback("▶", format!("{prefix}:{}", index + 2)));
    }
    nav
}

impl Transport {
    pub(crate) async fn cmd_skills(
        self: &std::sync::Arc<Self>,
        update: &frankenstein::updates::Update,
    ) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let dirs = crate::catalog::skill_dirs();
        let cwd = agent.cwd();
        let skills =
            match tokio::task::spawn_blocking(move || list_skills(&dirs, Some(Path::new(&cwd))))
                .await
            {
                Ok(skills) => skills,
                Err(error) => {
                    tracing::warn!("skills listing failed: {error}");
                    Vec::new()
                }
            };
        let empty = skills.is_empty();
        self.skill_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(chat_id, skills.clone());
        let target = message_of(update).and_then(crate::telegram::target_of);
        if empty {
            self.reply(target, "no skills found", false).await;
            return;
        }
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let page = args
            .first()
            .filter(|value| value.chars().all(|next| next.is_ascii_digit()))
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(1);
        let (view, index, pages) = skills_view(&skills, page, SKILL_PAGE);
        tracing::info!(
            "skills listed chat={chat_id} count={} page={}/{}",
            skills.len(),
            index + 1,
            pages
        );
        let options = SendOptions {
            html: true,
            keyboard: Some(Keyboard::new(view.rows)),
            ..Default::default()
        };
        if let Err(error) = self.api().send_message(chat_id, &view.text, &options).await {
            tracing::warn!("skills card failed chat={chat_id}: {error}");
        }
    }

    pub async fn show_skill(&self, chat_id: i64, index: usize) {
        let skills = self
            .skill_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .cloned()
            .unwrap_or_default();
        if index >= skills.len() {
            let options = SendOptions::default();
            let _ = self
                .api()
                .send_message(chat_id, "unknown skill, open /skills again", &options)
                .await;
            return;
        }
        let skill = skills[index].clone();
        let body = tokio::task::spawn_blocking(move || skill_body(&skill, SKILL_BODY_LIMIT))
            .await
            .unwrap_or_default();
        let skill = &skills[index];
        tracing::info!(
            "skill opened chat={chat_id} name={} chars={}",
            skill.name,
            body.chars().count()
        );
        let subtitle = if skill.description.is_empty() {
            skill.path.display().to_string()
        } else {
            clip(&skill.description, 160)
        };
        let head = card(
            &format!("🧩 {}", skill.name),
            &subtitle,
            [
                ("file".to_string(), skill.path.display().to_string()),
                (
                    "size".to_string(),
                    format!("{} chars", body.chars().count()),
                ),
            ],
            "",
        );
        self.send_html(chat_id, &head).await;
        let chunks = split_blocks(&body, 3200);
        for chunk in chunks.iter().take(SKILL_CHUNKS) {
            self.send_md(chat_id, chunk).await;
        }
        if chunks.len() > SKILL_CHUNKS {
            let options = SendOptions::html();
            let _ = self
                .api()
                .send_message(
                    chat_id,
                    &format!(
                        "<i>truncated · full text in {}</i>",
                        esc(skill.path.display().to_string())
                    ),
                    &options,
                )
                .await;
        }
    }

    pub async fn render_skills(&self, chat_id: i64, page: i64, message: Option<ChatMessage>) {
        let skills = self
            .skill_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .cloned()
            .unwrap_or_default();
        if skills.is_empty() {
            return;
        }
        let (view, _, _) = skills_view(&skills, std::cmp::max(0, page), SKILL_PAGE);
        let Some(message) = message else {
            return;
        };
        let options = SendOptions {
            html: true,
            keyboard: Some(Keyboard::new(view.rows)),
            ..Default::default()
        };
        if let Err(error) = self
            .api()
            .edit_message(chat_id, message.message_id, &view.text, &options)
            .await
        {
            tracing::debug!("skills page edit failed: {error}");
        }
    }
}

/// Python's `text[:limit]`.
fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn skills(count: usize) -> Vec<Skill> {
        (0..count)
            .map(|index| Skill {
                name: format!("skill-{index}"),
                description: String::new(),
                path: PathBuf::from(format!("/skills/skill-{index}/SKILL.md")),
            })
            .collect()
    }

    #[test]
    fn the_list_pages_ten_skills_and_counts_the_pages() {
        let (view, index, pages) = skills_view(&skills(25), 1, SKILL_PAGE);
        assert_eq!((index, pages), (0, 3));
        assert!(
            view.text.contains("25 available · page 1/3"),
            "{}",
            view.text
        );
        // two columns x five rows, then the nav
        assert_eq!(view.rows.len(), 6);
        assert_eq!(view.rows[0][0].text(), "skill-0");
        assert_eq!(view.rows[4][1].text(), "skill-9");
        let nav: Vec<String> = view.rows[5]
            .iter()
            .map(|button| button.text().to_string())
            .collect();
        assert_eq!(nav, ["1/3", "▶"]);
    }

    #[test]
    fn a_tap_carries_the_index_in_the_whole_list() {
        let (view, _, _) = skills_view(&skills(25), 3, SKILL_PAGE);
        let data: Vec<String> = view
            .rows
            .iter()
            .flatten()
            .filter_map(|button| match button {
                Button::Callback { data, .. } => Some(data.clone()),
                Button::Url { .. } => None,
            })
            .collect();
        assert_eq!(data[0], "skv:20");
        assert_eq!(data[4], "skv:24");
    }

    #[test]
    fn a_single_page_has_no_navigation() {
        let (view, _, pages) = skills_view(&skills(3), 1, SKILL_PAGE);
        assert_eq!(pages, 1);
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn the_page_nav_marks_the_counter_as_a_noop() {
        let nav = page_nav(1, 3, "skl", "sk:noop");
        let data: Vec<String> = nav
            .iter()
            .map(|button| match button {
                Button::Callback { data, .. } => data.clone(),
                Button::Url { url, .. } => url.clone(),
            })
            .collect();
        assert_eq!(data, ["skl:1", "sk:noop", "skl:3"]);
    }
}

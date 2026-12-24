//! The model, mode and thinking pickers: one keyboard per config option the agent offers.
//!
//! A sibling `impl Transport`: it uses the transport's `api`, `config`, `agent_for`, `gate` and
//! `deny`, the way the Python mixin used the transport's attributes.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::config::value_text;
use crate::engine::{ChatAgent, PREF_KEYS};
use crate::telegram::{ChatMessage, Transport};
use crate::tg_surface::{Button, Keyboard, SendOptions};

/// Options per picker page, one per row. The model list used two columns, which cut a name like
/// "DeepSeek V4.1 Flash 1214" to "DeepSe…sh 1214" on a phone; the version suffix is what tells
/// two models of one family apart, so every option gets the full width.
pub const PAGE_SIZE: usize = 8;
/// `/model <words>` with more hits than this still answers with a picker, just a shorter one.
pub const SEARCH_LIMIT: usize = 8;

/// What one picker screen shows: the heading line and its buttons.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PickerView {
    pub text: String,
    pub rows: Vec<Vec<Button>>,
}

impl Transport {
    /// The option values the agent advertised for one config id.
    pub fn values(options: &Value, config_id: &str) -> Vec<String> {
        option_entries(options, config_id)
            .iter()
            .map(|entry| value_text(entry.get("value").unwrap_or(&Value::Null)))
            .collect()
    }

    /// Display name per option value; models report a friendlier name than their id.
    pub fn names(options: &Value, config_id: &str) -> BTreeMap<String, String> {
        option_entries(options, config_id)
            .iter()
            .map(|entry| {
                let value = value_text(entry.get("value").unwrap_or(&Value::Null));
                let name = value_text(entry.get("name").unwrap_or(&Value::Null));
                (value.clone(), if name.is_empty() { value } else { name })
            })
            .collect()
    }

    pub fn current(options: &Value, config_id: &str) -> String {
        let current = options
            .get(config_id)
            .and_then(|option| option.get("currentValue"))
            .map(value_text)
            .unwrap_or_default();
        if current.is_empty() {
            "?".to_string()
        } else {
            current
        }
    }

    /// Group option values by the provider prefix of their id.
    pub fn providers(options: &Value, config_id: &str) -> Vec<(String, Vec<usize>)> {
        let mut grouped: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, value) in Self::values(options, config_id).iter().enumerate() {
            let provider = match value.split_once('/') {
                Some((provider, _)) => provider.to_string(),
                None => "other".to_string(),
            };
            grouped.entry(provider).or_default().push(index);
        }
        grouped.into_iter().collect()
    }

    /// Return (window, clamped page, total pages) for a fixed-size page.
    pub fn page_slice(values: &[String], page: i64, size: usize) -> (Vec<String>, i64, i64) {
        let size = size.max(1) as i64;
        let pages = std::cmp::max(1, (values.len() as i64 + size - 1) / size);
        let page = std::cmp::max(0, std::cmp::min(page, pages - 1));
        let start = (page * size) as usize;
        let end = std::cmp::min(start + size as usize, values.len());
        let window = if start < end {
            values[start..end].to_vec()
        } else {
            Vec::new()
        };
        (window, page, pages)
    }

    /// One screen of a picker. `screen` is `p` (the providers), `l` (a list) or `s` (a selection).
    pub fn config_view(
        options: &Value,
        config_id: &str,
        screen: &str,
        provider: i64,
        page: i64,
    ) -> PickerView {
        let current = Self::current(options, config_id);
        let providers = Self::providers(options, config_id);
        let multi_provider = providers.len() > 1;
        let all_values = Self::values(options, config_id);

        if screen == "p" && multi_provider {
            let current_provider = match current.split_once('/') {
                Some((provider, _)) => provider.to_string(),
                None => "other".to_string(),
            };
            let mut rows: Vec<Vec<Button>> = Vec::new();
            let mut row: Vec<Button> = Vec::new();
            for (index, (name, indices)) in providers.iter().enumerate() {
                let mut label = format!("{name} ({})", indices.len());
                if *name == current_provider {
                    label = format!("• {label}");
                }
                row.push(Button::callback(
                    crate::telegram::clip_text(&label, 60),
                    format!("o:{config_id}:l:{index}:0"),
                ));
                if row.len() == 2 {
                    rows.push(row);
                    row = Vec::new();
                }
            }
            if !row.is_empty() {
                rows.push(row);
            }
            return PickerView {
                text: format!(
                    "{config_id}: {current}\n{} providers · pick one",
                    providers.len()
                ),
                rows,
            };
        }

        let (provider, provider_name, indices, subset) = if multi_provider {
            let provider = if provider >= 0 && (provider as usize) < providers.len() {
                provider as usize
            } else {
                0
            };
            let (name, indices) = &providers[provider];
            let subset = indices
                .iter()
                .map(|index| all_values[*index].clone())
                .collect::<Vec<_>>();
            (provider as i64, name.clone(), indices.clone(), subset)
        } else {
            (
                0,
                config_id.to_string(),
                (0..all_values.len()).collect::<Vec<_>>(),
                all_values.clone(),
            )
        };
        let (window, page, pages) = Self::page_slice(&subset, page, PAGE_SIZE);
        let names = Self::names(options, config_id);
        let start = (page * PAGE_SIZE as i64) as usize;
        let mut rows: Vec<Vec<Button>> = Vec::new();
        for (offset, value) in window.iter().enumerate() {
            let global_index = indices[start + offset];
            let label = option_label(config_id, value, &names);
            let mark = if *value == current { "• " } else { "" };
            rows.push(vec![Button::callback(
                crate::telegram::clip_text(&format!("{mark}{label}"), 64),
                format!("o:{config_id}:s:{global_index}:0"),
            )]);
        }
        let mut nav: Vec<Button> = Vec::new();
        if multi_provider {
            nav.push(Button::callback(
                "◀ providers",
                format!("o:{config_id}:p:0:0"),
            ));
        }
        if pages > 1 {
            if page > 0 {
                nav.push(Button::callback(
                    "◀",
                    format!("o:{config_id}:l:{provider}:{}", page - 1),
                ));
            }
            nav.push(Button::callback(format!("{}/{pages}", page + 1), "o:noop"));
            if page < pages - 1 {
                nav.push(Button::callback(
                    "▶",
                    format!("o:{config_id}:l:{provider}:{}", page + 1),
                ));
            }
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
        let shown = names
            .get(&current)
            .cloned()
            .unwrap_or_else(|| current.clone());
        let text = format!(
            "{config_id}: {shown}\n{provider_name} · {} option(s){}",
            subset.len(),
            if pages > 1 {
                format!(" · page {}/{}", page + 1, pages)
            } else {
                String::new()
            }
        );
        PickerView { text, rows }
    }

    /// `/model <words>`: the models whose id or name holds every word, as one screen of buttons.
    /// With dozens of models per provider the one you want sat on page 5 of 7; a date or version
    /// from its name (`/model 1214`) finds it directly. A hit's button selects the option itself.
    pub fn search_view(options: &Value, config_id: &str, query: &str) -> PickerView {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let current = Self::current(options, config_id);
        let names = Self::names(options, config_id);
        let hits: Vec<(usize, String)> = Self::values(options, config_id)
            .into_iter()
            .enumerate()
            .filter(|(_, value)| {
                let haystack = format!(
                    "{} {}",
                    value.to_lowercase(),
                    names
                        .get(value)
                        .map(|name| name.to_lowercase())
                        .unwrap_or_default()
                );
                words.iter().all(|word| haystack.contains(word))
            })
            .collect();
        let rows: Vec<Vec<Button>> = hits
            .iter()
            .take(SEARCH_LIMIT)
            .map(|(index, value)| {
                let mark = if *value == current { "• " } else { "" };
                // the provider stays on the label: one search spans every provider
                let name = names.get(value).cloned().unwrap_or_else(|| value.clone());
                let provider = value.split_once('/').map(|(p, _)| p).unwrap_or("");
                let label = if provider.is_empty() || name.contains('/') {
                    name
                } else {
                    format!("{name} · {provider}")
                };
                vec![Button::callback(
                    crate::telegram::clip_text(&format!("{mark}{label}"), 64),
                    format!("o:{config_id}:s:{index}:0"),
                )]
            })
            .collect();
        let text = match hits.len() {
            0 => format!(
                "{config_id}: no option matches \"{query}\"\nsend /{config_id} for the full list"
            ),
            n if n > SEARCH_LIMIT => format!(
                "{config_id}: {n} options match \"{query}\", showing {SEARCH_LIMIT}\nadd a word to narrow it"
            ),
            n => format!("{config_id}: {n} option(s) match \"{query}\""),
        };
        PickerView { text, rows }
    }

    /// Draw one screen, editing the card that was pressed when there is one.
    #[allow(clippy::too_many_arguments)]
    pub async fn show_config(
        &self,
        agent: &ChatAgent,
        chat_id: i64,
        config_id: &str,
        screen: &str,
        provider: i64,
        page: i64,
        edit: Option<ChatMessage>,
    ) {
        let view = Self::config_view(&agent.options(), config_id, screen, provider, page);
        if let Some(edit) = edit {
            let options = SendOptions {
                keyboard: Some(Keyboard::new(view.rows.clone())),
                ..Default::default()
            };
            if self
                .api()
                .edit_message(chat_id, edit.message_id, &view.text, &options)
                .await
                .is_ok()
            {
                return;
            }
        }
        let options = SendOptions {
            keyboard: Some(Keyboard::new(view.rows)),
            ..Default::default()
        };
        if let Err(error) = self.api().send_message(chat_id, &view.text, &options).await {
            tracing::warn!("picker send failed chat={chat_id}: {error}");
        }
    }

    /// Set a config option; returns (previous, current) so the caller can render once.
    pub async fn apply_pick(
        &self,
        agent: &ChatAgent,
        config_id: &str,
        value: &str,
    ) -> (String, String) {
        let previous = Self::current(&agent.options(), config_id);
        if let Err(error) = agent.set_option(config_id, value).await {
            tracing::warn!("config change {config_id} failed: {error}");
        }
        let current = Self::current(&agent.options(), config_id);
        let persisted = PREF_KEYS.contains(&config_id);
        if persisted && !current.is_empty() {
            let _ = agent.store().set_pref(agent.key(), config_id, &current);
        }
        tracing::info!(
            "config change {config_id}: {previous} -> {current} (session={}, persisted={persisted})",
            agent.session_id().chars().take(8).collect::<String>()
        );
        (previous, current)
    }

    pub(crate) async fn cmd_model(
        self: &std::sync::Arc<Self>,
        update: &frankenstein::updates::Update,
    ) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let text = crate::telegram::message_of(update).and_then(|message| message.text.clone());
        let query = crate::telegram::command_args(text.as_deref().unwrap_or("")).join(" ");
        if query.trim().eq_ignore_ascii_case("refresh") {
            // a subcommand, not a search: no model is named "refresh"
            return self.refresh_models(&agent, gate.chat_id).await;
        }
        if let Err(error) = agent.ensure().await {
            tracing::warn!("model picker: agent did not start: {error}");
        }
        agent.models_ready().await;
        if query.trim().is_empty() {
            self.show_config(&agent, gate.chat_id, "model", "p", 0, 0, None)
                .await;
            return;
        }
        let view = Self::search_view(&agent.options(), "model", query.trim());
        let options = SendOptions {
            keyboard: (!view.rows.is_empty()).then(|| Keyboard::new(view.rows)),
            ..Default::default()
        };
        if let Err(error) = self
            .api()
            .send_message(gate.chat_id, &view.text, &options)
            .await
        {
            tracing::warn!("model search send failed chat={}: {error}", gate.chat_id);
        }
    }

    /// `/model refresh`: a model a provider added since this chat's omp started shows without a
    /// gateway restart. Only this chat's process restarts, on the same session.
    async fn refresh_models(&self, agent: &crate::engine::ChatAgent, chat_id: i64) {
        self.announce(chat_id, "refreshing the model list…").await;
        match agent.reload_models().await {
            Ok(count) => {
                tracing::info!("model list refreshed chat={chat_id} models={count}");
                self.announce(
                    chat_id,
                    &format!(
                        "model list refreshed: {count} model(s). /model &lt;words&gt; to find one"
                    ),
                )
                .await;
            }
            Err(error) => {
                tracing::warn!("model refresh failed chat={chat_id}: {error}");
                let line = crate::tg_html::esc(&error);
                self.announce(chat_id, &format!("model list not refreshed: {line}"))
                    .await;
            }
        }
    }

    pub(crate) async fn cmd_mode(
        self: &std::sync::Arc<Self>,
        update: &frankenstein::updates::Update,
    ) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        if let Err(error) = agent.ensure().await {
            tracing::warn!("mode picker: agent did not start: {error}");
        }
        self.show_config(&agent, gate.chat_id, "mode", "l", 0, 0, None)
            .await;
    }

    pub(crate) async fn cmd_thinking(
        self: &std::sync::Arc<Self>,
        update: &frankenstein::updates::Update,
    ) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        if let Err(error) = agent.ensure().await {
            tracing::warn!("thinking picker: agent did not start: {error}");
        }
        self.show_config(&agent, gate.chat_id, "thinking", "l", 0, 0, None)
            .await;
    }
}

fn option_entries(options: &Value, config_id: &str) -> Vec<Value> {
    options
        .get(config_id)
        .and_then(|option| option.get("options"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// A picker button's text: a model's display name without its provider (the screen already
/// names it), any other option as its value.
fn option_label(config_id: &str, value: &str, names: &BTreeMap<String, String>) -> String {
    if config_id != "model" {
        return value.to_string();
    }
    let name = names
        .get(value)
        .cloned()
        .unwrap_or_else(|| value.to_string());
    match name.split_once('/') {
        Some((_, rest)) => rest.to_string(),
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn providers_group_by_slash_prefix() {
        let options = json!({"model": {"currentValue": "zai/glm-4.6", "options": [
            {"value": "zai/glm-4.6"},
            {"value": "zai/glm-5.1"},
            {"value": "commandcode/claude-fable-5"},
            {"value": "bare-model"},
        ]}});
        let providers = Transport::providers(&options, "model");
        let names: Vec<&str> = providers.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["commandcode", "other", "zai"]);
        let counts: BTreeMap<String, Vec<usize>> = providers.into_iter().collect();
        assert_eq!(counts["zai"].len(), 2);
        assert_eq!(counts["other"].len(), 1);
        assert_eq!(Transport::current(&options, "model"), "zai/glm-4.6");
        assert_eq!(Transport::values(&options, "model")[0], "zai/glm-4.6");
    }

    #[test]
    fn a_single_provider_stays_on_one_list() {
        let options = json!({"mode": {"currentValue": "default", "options": [
            {"value": "default"}, {"value": "plan"}]}});
        let names: Vec<String> = Transport::providers(&options, "mode")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["other"]);
    }

    #[test]
    fn page_slice_clamps_and_pages() {
        let values: Vec<String> = (0..20).map(|value| value.to_string()).collect();
        let (window, page, pages) = Transport::page_slice(&values, 0, 8);
        assert_eq!(
            (window[0].as_str(), window.len(), page, pages),
            ("0", 8, 0, 3)
        );
        let (window, page, pages) = Transport::page_slice(&values, 2, 8);
        assert_eq!(
            (window[0].as_str(), window.len(), page, pages),
            ("16", 4, 2, 3)
        );
        // out of range clamps instead of raising
        let (_, page, pages) = Transport::page_slice(&values, 99, 8);
        assert_eq!((page, pages), (2, 3));
        assert_eq!(Transport::page_slice(&[], 0, 8), (Vec::new(), 0, 1));
    }

    #[test]
    fn pick_indices_map_to_the_full_option_list() {
        // a page inside a provider must select the global option, not a local one
        let options = json!({"model": {"currentValue": "zai/a", "options": [
            {"value": "commandcode/x"}, {"value": "zai/a"}, {"value": "zai/b"}]}});
        let providers: BTreeMap<String, Vec<usize>> = Transport::providers(&options, "model")
            .into_iter()
            .collect();
        let values = Transport::values(&options, "model");
        let zai: Vec<String> = providers["zai"]
            .iter()
            .map(|index| values[*index].clone())
            .collect();
        assert_eq!(zai, ["zai/a", "zai/b"]);
        assert_eq!(providers["zai"], vec![1, 2]);
    }

    #[test]
    fn the_model_picker_gives_each_option_a_full_row() {
        // Two columns cut "DeepSeek V4.1 Flash 1214" to "DeepSe…sh 1214" on a phone, so the
        // versions of one family could not be told apart (ollama-cloud, 64 options).
        let entries: Vec<Value> = (0..18)
            .map(|index| json!({"value": format!("zai/m{index}")}))
            .collect();
        let options = json!({"model": {"currentValue": "zai/a", "options": entries}});
        let view = Transport::config_view(&options, "model", "l", 0, 0);
        assert_eq!(view.rows.len(), PAGE_SIZE + 1, "one model per row + nav");
        assert_eq!(row_texts(&view.rows[0]), ["m0"]);
        assert_eq!(row_texts(&view.rows[PAGE_SIZE - 1]), ["m7"]);
        assert!(view.text.contains("page 1/3"), "{}", view.text);
    }

    #[test]
    fn the_model_picker_shows_display_names() {
        let options = json!({"model": {"currentValue": "omniroute/coding-max", "options": [
            {"value": "omniroute/coding-max", "name": "Claude Coding Max"},
            {"value": "omniroute/ollama/qwen3", "name": "Qwen3 4B"}]}});
        let view = Transport::config_view(&options, "model", "l", 0, 0);
        assert_eq!(row_texts(&view.rows[0]), ["• Claude Coding Max"]);
        assert_eq!(row_texts(&view.rows[1]), ["Qwen3 4B"]);
    }

    fn ollama_models() -> Value {
        json!({"model": {"currentValue": "ollama-cloud/deepseek-v4-flash", "options": [
            {"value": "ollama-cloud/deepseek-v4-flash", "name": "DeepSeek V4 Flash"},
            {"value": "ollama-cloud/deepseek-v4.1-flash:1017", "name": "DeepSeek V4.1 Flash 1017"},
            {"value": "ollama-cloud/deepseek-v4.1-flash:1214", "name": "DeepSeek V4.1 Flash 1214"},
            {"value": "ollama-cloud/glm-5.2", "name": "GLM 5.2"},
            {"value": "zai/glm-5.2", "name": "zai/glm-5.2"}]}})
    }

    #[test]
    fn model_search_finds_a_version_by_any_word_and_selects_it() {
        let view = Transport::search_view(&ollama_models(), "model", "1214");
        assert_eq!(view.rows.len(), 1, "{:?}", view.rows);
        assert_eq!(
            row_texts(&view.rows[0]),
            ["DeepSeek V4.1 Flash 1214 · ollama-cloud"]
        );
        // the button selects the global option, through the same callback as the picker
        match &view.rows[0][0] {
            Button::Callback { data, .. } => assert_eq!(data, "o:model:s:2:0"),
            other => panic!("not a callback button: {other:?}"),
        }
        assert!(view.text.contains("1 option(s)"), "{}", view.text);
    }

    #[test]
    fn model_search_needs_every_word_and_ignores_case() {
        let view = Transport::search_view(&ollama_models(), "model", "GLM 5.2");
        let labels: Vec<String> = view
            .rows
            .iter()
            .flatten()
            .map(|b| b.text().to_string())
            .collect();
        assert_eq!(labels, ["GLM 5.2 · ollama-cloud", "zai/glm-5.2"]);
        let view = Transport::search_view(&ollama_models(), "model", "flash 1017");
        assert_eq!(view.rows.len(), 1);
    }

    #[test]
    fn model_search_marks_the_current_model_and_says_when_nothing_matches() {
        let view = Transport::search_view(&ollama_models(), "model", "v4-flash");
        assert_eq!(
            row_texts(&view.rows[0]),
            ["• DeepSeek V4 Flash · ollama-cloud"]
        );
        let none = Transport::search_view(&ollama_models(), "model", "llama9");
        assert!(none.rows.is_empty());
        assert!(none.text.contains("no option matches"), "{}", none.text);
    }

    #[test]
    fn the_mode_picker_stays_single_column() {
        let options = json!({"mode": {"currentValue": "default", "options": [
            {"value": "default"}, {"value": "plan"}]}});
        let view = Transport::config_view(&options, "mode", "l", 0, 0);
        assert_eq!(view.rows.len(), 2);
        assert_eq!(row_texts(&view.rows[0]), ["• default"]);
        assert_eq!(row_texts(&view.rows[1]), ["plan"]);
    }

    #[test]
    fn the_providers_screen_marks_the_current_one() {
        let options = json!({"model": {"currentValue": "zai/a", "options": [
            {"value": "zai/a"}, {"value": "zai/b"}, {"value": "other/c"}]}});
        let view = Transport::config_view(&options, "model", "p", 0, 0);
        let labels: Vec<String> = view
            .rows
            .iter()
            .flatten()
            .map(|button| button.text().to_string())
            .collect();
        assert_eq!(labels, ["other (1)", "• zai (2)"]);
        assert!(view.text.contains("providers · pick one"), "{}", view.text);
    }

    fn row_texts(row: &[Button]) -> Vec<String> {
        row.iter().map(|button| button.text().to_string()).collect()
    }

    #[test]
    fn a_long_label_is_cut_at_the_button_limit() {
        assert_eq!(
            crate::telegram::clip_text(&"x".repeat(80), 64)
                .chars()
                .count(),
            64
        );
    }
}

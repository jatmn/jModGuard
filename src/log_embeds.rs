//! Discord log presentation shared with the WebUI. No Discord client dependency.
use std::collections::BTreeMap;

use serde::Serialize;

pub const RED: u32 = 0xff6666;
pub const YELLOW: u32 = 0xfdfd96;
pub const ORANGE: u32 = 0xffb347;
pub const GREEN: u32 = 0x77dd77;

/// Presentation metadata, also supplied to the live template preview.
#[derive(Debug, Clone, Serialize)]
pub struct Style {
    pub title: String,
    pub color: u32,
    pub action_colors: BTreeMap<&'static str, u32>,
    pub removal_color: Option<u32>,
}

pub fn style(event: &str) -> Style {
    let title = crate::defaults::rendered_log_template(event)
        .map(|template| template.lines().next().unwrap_or("Log event"))
        .unwrap_or("Log event");
    let color = match event {
        "member_ban"
        | "timeout_add"
        | "message_delete"
        | "message_bulk_delete"
        | "automod_delete"
        | "member_leave"
        | "thread_delete"
        | "voice_leave" => RED,
        "member_join" | "member_unban" | "timeout_remove" | "voice_join" | "thread_create" => GREEN,
        "member_rejoin" | "system" => YELLOW,
        _ => ORANGE,
    };
    let action_colors = match event {
        "role_change" => BTreeMap::from([("created", GREEN), ("deleted", RED)]),
        "mod_action" | "automod" => BTreeMap::from([("warn", YELLOW), ("warning", YELLOW)]),
        _ => BTreeMap::new(),
    };
    Style {
        title: title.into(),
        color,
        action_colors,
        removal_color: (event == "member_role_update").then_some(RED),
    }
}

impl Style {
    pub fn accent(&self, vars: &BTreeMap<String, String>) -> u32 {
        if let Some(color) = self.removal_color
            && vars
                .get("removed")
                .is_some_and(|v| !v.is_empty() && v != "none")
        {
            return color;
        }
        vars.get("action")
            .and_then(|v| {
                self.action_colors
                    .get(v.trim().to_ascii_lowercase().as_str())
            })
            .copied()
            .unwrap_or(self.color)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub value: String,
    pub inline: bool,
}

/// One embed only. No author/footer are emitted, so their limits cannot be exceeded.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogEmbed {
    pub title: String,
    pub color: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub fields: Vec<Field>,
    /// Title link. Log reports leave it unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Joiners, presentation selectors and modifiers that continue an emoji sequence.
fn continues_sequence(ch: char) -> bool {
    matches!(
        ch,
        '\u{200D}' | '\u{FE0E}' | '\u{FE0F}' | '\u{20E3}' | '\u{1F3FB}'..='\u{1F3FF}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Clip Unicode scalar boundaries, counting UTF-16 units like Discord content.
/// A cut never splits an emoji sequence such as `🧑‍⚖️` or `ℹ️`.
pub fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let mut used = 0;
    let mut cut = None;
    for (index, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used >= limit && cut.is_none() {
            cut = Some((index, ch));
        }
        if used > limit {
            if limit == 0 {
                return String::new();
            }
            let (mut end, mut next) = cut.expect("the prefix reached the limit");
            for (index, previous) in text[..end].char_indices().rev() {
                if !continues_sequence(next) && previous != '\u{200D}' {
                    break;
                }
                end = index;
                next = previous;
            }
            let mut out = String::with_capacity(end + '…'.len_utf8());
            out.push_str(&text[..end]);
            out.push('…');
            return out;
        }
    }
    text.into()
}

impl LogEmbed {
    /// Deterministic title, description, then field-order budget. Empty or excess
    /// fields are omitted. Reapply after edits as well as initial rendering.
    pub fn bounded(mut self) -> Self {
        let mut left = 6000;
        self.title = clip(&self.title, 256);
        left -= self.title.encode_utf16().count();
        self.description = clip(&self.description, 4096.min(left));
        left -= self.description.encode_utf16().count();
        let mut fields = Vec::new();
        for mut field in self.fields.into_iter().take(25) {
            if left < 2 {
                break;
            }
            field.name = clip(&field.name, 256.min(left - 1));
            left -= field.name.encode_utf16().count();
            field.value = clip(&field.value, 1024.min(left));
            left -= field.value.encode_utf16().count();
            if !field.name.is_empty() && !field.value.is_empty() {
                fields.push(field);
            }
        }
        self.fields = fields;
        self
    }
}

/// Only exact shipped strings are layouts. Parse the trusted template BEFORE
/// substituting values; message text resembling a field cannot inject fields.
/// Custom text remains a description, including old defaults deliberately restored.
/// Bot embeds only: shipped titles and labels gain [`crate::emoji`] entries here,
/// while [`style`] (served to the WebUI preview) stays emoji-free.
pub fn render(event: &str, template: &str, vars: &BTreeMap<String, String>) -> LogEmbed {
    let style = style(event);
    let mut embed = LogEmbed {
        color: style.accent(vars),
        title: style.title,
        description: String::new(),
        fields: Vec::new(),
        url: None,
    };
    let shipped = crate::defaults::rendered_log_templates()
        .any(|(name, text)| name == event && text == template);
    let mut edit_times = if event == "message_edit" {
        vars.get("time")
            .zip(vars.get("edit_observed_at"))
            .map(|(edited, observed)| {
                [("Edited at", edited), ("Observed at", observed)].map(|(name, value)| Field {
                    name: crate::emoji::decorate(crate::emoji::label("Time"), name),
                    value: format!("`{value}`"),
                    inline: false,
                })
            })
    } else {
        None
    };
    if shipped {
        // Discord-only decoration from the shared map; stored text stays emoji-free.
        embed.title = crate::emoji::decorate(crate::emoji::title(event, vars), &embed.title);
        for line in template.lines().skip(1).filter(|line| !line.is_empty()) {
            if let Some((name, value)) = line.strip_prefix("**").and_then(|s| s.split_once(":** "))
            {
                if name == "Time"
                    && let Some(times) = edit_times.take()
                {
                    embed.fields.extend(times);
                    continue;
                }
                let value = crate::templates::render_bounded(value, vars, 1024);
                embed.fields.push(Field {
                    name: crate::emoji::decorate(crate::emoji::label(name), name),
                    value: if value.is_empty() {
                        "—".into()
                    } else {
                        value
                    },
                    inline: false,
                });
            }
        }
    } else {
        // Custom wording is unchanged unless it opts in with `{emoji}`.
        let opted = template
            .contains("{emoji}")
            .then(|| crate::emoji::with_var(event, vars))
            .flatten();
        embed.description =
            crate::templates::render_bounded(template, opted.as_ref().unwrap_or(vars), 4096);
        if let Some(times) = edit_times {
            embed.fields.extend(times);
        }
    }
    embed.bounded()
}

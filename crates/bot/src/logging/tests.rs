use super::*;

// Inspect the real builder payload while retaining the existing evidence assertions.
pub(crate) fn log_text(message: &serde_json::Value) -> String {
    assert!(
        message.get("content").is_none(),
        "log content must be an embed"
    );
    assert!(
        message.get("flags").is_none(),
        "the log embed must remain visible"
    );
    assert_eq!(message["embeds"].as_array().unwrap().len(), 1);
    let embed = &message["embeds"][0];
    assert!(embed["color"].as_u64().is_some());
    let fields = embed["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let title = embed["title"].as_str().unwrap();
    // Shipped layouts carry one map emoji per title and label; custom text stays plain.
    let mut text = if fields.is_empty() {
        assert_eq!(map_emoji_prefix(title), None, "custom title: {title}");
        title.to_string()
    } else {
        let emoji = map_emoji_prefix(title).expect(title);
        assert!(
            jmodguard::emoji::EVENTS
                .iter()
                .chain(jmodguard::emoji::ACTIONS)
                .any(|(_, known)| *known == emoji),
            "{title}"
        );
        title[emoji.len() + 1..].to_string()
    };
    if let Some(description) = embed["description"].as_str() {
        text.push_str("\n\n");
        text.push_str(description);
    }
    for (index, field) in fields.iter().enumerate() {
        let name = field["name"].as_str().unwrap();
        let emoji = map_emoji_prefix(name).expect(name);
        let label = &name[emoji.len() + 1..];
        assert_eq!(jmodguard::emoji::label(label), Some(emoji), "{name}");
        text.push_str(if index == 0 { "\n\n" } else { "\n" });
        text.push_str(&format!(
            "**{}:** {}",
            label,
            field["value"].as_str().unwrap()
        ));
    }
    text
}

/// The map emoji (followed by one space) that starts `text`, if any.
pub(crate) fn map_emoji_prefix(text: &str) -> Option<&'static str> {
    jmodguard::emoji::all().find(|emoji| {
        text.strip_prefix(emoji)
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

use crate::config::BotProcessConfig;
use crate::db::Db;
use crate::db::SqlExecutor;
use crate::state::BotState;
use parking_lot::Mutex;

fn snapshot_row(content: Option<&str>, author_id: Option<i64>) -> MessageSnapshot {
    MessageSnapshot {
        guild_id: 789,
        channel_id: 456,
        message_id: 123,
        fields: crate::db::guild_data::SnapshotFields {
            content: content.map(str::to_string),
            author_id,
            ..Default::default()
        },
        created_at_ms: 1,
        first_observed_at_ms: 1,
        last_observed_at_ms: 2,
        edit_at_ms: None,
        expires_at_ms: 86_400_001,
        generation: 1,
        coverage_epoch: 1,
        continuous: false,
        content_supplied: false,
        attachments_supplied: false,
    }
}

fn stub_message_report(event: &'static str) -> MessageReport {
    MessageReport {
        retained_expiries: Default::default(),
        guild_id: GuildId::new(789),
        event,
        vars: message_vars(GuildId::new(789), ChannelId::new(456), MessageId::new(123)),
    }
}

fn test_user(id: u64, name: &str) -> serenity::model::user::User {
    let mut user = serenity::model::user::User::default();
    user.id = serenity::model::id::UserId::new(id);
    user.name = name.into();
    user
}

fn vars_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

async fn poll_once<F: std::future::Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx))).await
}

#[test]
fn bulk_transcript_and_fallback_formatting_and_limits() {
    let long_text = "message text ".repeat(300);
    let row = snapshot_row(Some(&long_text), None);
    let mut transcript = BulkTranscript::new(1000);
    for id in 1..=1000 {
        transcript.push(MessageId::new(id), Some(&row));
    }
    assert_eq!(transcript.retained, 1000);
    assert!(transcript.omitted > 0);
    let bytes = transcript.finish();
    assert!(bytes.len() <= 256 * 1024);
    assert!(
        String::from_utf8(bytes)
            .unwrap()
            .contains("entries omitted")
    );

    let ids = crate::snapshot_capture::unique_ids(&[
        MessageId::new(123),
        MessageId::new(123),
        MessageId::new(456),
        MessageId::new(789),
    ]);
    let mut mixed = BulkTranscript::new(ids.len());
    mixed.push(ids[0], None);
    mixed.push_filtered();
    mixed.push_unknown(ids[2]);
    assert_eq!(
        (
            mixed.total,
            mixed.unavailable,
            mixed.unknown,
            mixed.filtered,
            mixed.retained
        ),
        (3, 1, 1, 1, 0)
    );
    let output = String::from_utf8(mixed.finish()).unwrap();
    assert_eq!(
        output
            .matches("Message 123 | retained content unavailable")
            .count(),
        1
    );
    assert!(output.contains("Message 789 | snapshot storage unavailable"));

    let mut small = BulkTranscript::new(9);
    for id in 1..=9 {
        small.push(MessageId::new(id), None);
    }
    let display = vars_map(&[("details", "transcript attached")]);
    let parts = fallback_bulk_parts("{details}", &display, &small);
    assert!(parts.len() <= 3);
    assert!(parts.iter().all(|part| part.encode_utf16().count() <= 2000));
    assert!(parts[0].contains("Discord rejected the transcript attachment (HTTP 403)"));
    assert!(parts[0].contains("bounded text fallback"));
    assert!(!parts[0].contains("plain-message fallback"));
    assert!(!parts[0].contains("transcript attached"));
    let shown: usize = parts
        .iter()
        .map(|part| part.matches(" | retained content unavailable").count())
        .sum();
    assert_eq!(shown, 9);
    assert!(parts[0].contains("entries omitted: 0"));

    let mut long = BulkTranscript::new(200);
    for id in 1..=200 {
        long.push(MessageId::new(id), None);
    }
    let bounded = fallback_bulk_parts("{details}", &display, &long);
    assert_eq!(bounded.len(), 3, "large transcripts stop after three parts");
    let shown: usize = bounded
        .iter()
        .map(|part| part.matches(" | retained content unavailable").count())
        .sum();
    assert!(shown < 200);
    assert!(bounded[0].contains(&format!("entries omitted: {}", 200 - shown)));
    assert!(
        bounded
            .iter()
            .all(|part| part.encode_utf16().count() <= 2000)
    );
}

#[test]
fn retained_edit_and_delete_reports_handle_empty_missing_gap_and_refused_filter() {
    let mut before = snapshot_row(Some("A"), Some(42));
    let mut after = before.clone();
    after.fields.content = Some("B".into());
    let mut edit = edit_report(&edited(serde_json::json!({"content":"B"})), Some(42)).unwrap();
    apply_retained_edit(&mut edit, Some(&before), Some(&after));
    assert_eq!(edit.vars["before"], "A");
    assert_eq!(edit.vars["after"], "B");
    assert!(edit.vars["coverage"].contains("gap"));

    let mut refused = stub_message_report("message_edit");
    refused.vars.insert("after".into(), "B".into());
    apply_retained_edit(&mut refused, Some(&before), None);
    assert_eq!(refused.vars["after"], "B");
    assert_eq!(refused.vars["user_id"], "42");
    assert_eq!(refused.vars["mention"], "<@42>");
    assert!(excluded(
        &db::LogFilter {
            users: vec!["42".into()],
            channels: Vec::new(),
        },
        &refused.vars
    ));

    after.fields.content = Some(String::new());
    let mut deletion = stub_message_report("message_delete");
    apply_retained_delete(&mut deletion, Some(&after));
    assert_eq!(deletion.vars["content"], "empty");
    before.fields.content = None;
    apply_retained_delete(&mut deletion, Some(&before));
    assert_eq!(deletion.vars["content"], "not supplied to capture");
}

#[test]
fn shipped_edit_and_delete_templates_preserve_unicode_truncation_and_coverage() {
    let mut before = snapshot_row(Some(&"🦀".repeat(700)), Some(42));
    before.fields.content_truncated = true;
    let mut after = before.clone();
    after.fields.content = Some("🌕".repeat(700));
    after.fields.attachments = Some(vec![crate::db::guild_data::SnapshotAttachment {
        description: None,
        id: 1,
        filename: "f".repeat(256),
        size: 5,
        content_type: Some("image/jpeg".into()),
        url: "https://cdn.discordapp.com/attachments/".to_string() + &"x".repeat(1000),
    }]);
    after.fields.attachments_truncated = true;
    after.fields.attachments_omitted = Some(0);
    let mut report = edit_report(&edited(serde_json::json!({"content":"new"})), Some(42)).unwrap();
    apply_retained_edit(&mut report, Some(&before), Some(&after));
    bound_default_message_vars("message_edit", &mut report.vars);
    let rendered = templates::render_bounded(default_template("message_edit"), &report.vars, 2000);
    for expected in [
        "**Before (last observed):**",
        "**After:**",
        "**Coverage:** last observed; observation gap",
        "display clipped; retained text truncated",
        "**Attachments:**",
        "attachment metadata truncated during capture",
    ] {
        assert!(
            rendered.contains(expected),
            "{expected} missing: {rendered}"
        );
    }
    assert!(!rendered.contains("0 attachment(s) omitted"));
    assert!(rendered.encode_utf16().count() <= 2000);

    let render_delete = |event: &'static str, row: &MessageSnapshot| {
        let mut report = stub_message_report(event);
        if event == "automod_delete" {
            report.vars.insert("rule".into(), "Bad words".into());
            report.vars.insert("rule_id".into(), "badword".into());
        }
        report
            .vars
            .insert("time".into(), "2026-10-27T00:00:00Z".into());
        apply_retained_delete(&mut report, Some(row));
        bound_default_message_vars(event, &mut report.vars);
        let rendered = templates::render_bounded(default_template(event), &report.vars, 2000);
        assert!(
            rendered.encode_utf16().count() <= 2000,
            "{event}: {rendered}"
        );
        assert!(
            rendered.contains("**Last observed text:** old retained text"),
            "{rendered}"
        );
        assert!(!rendered.contains("{coverage}"), "{rendered}");
        rendered
    };

    let mut row = snapshot_row(Some("old retained text"), Some(42));
    row.content_supplied = true;
    for (continuous, expected) in [
        (
            false,
            "**Coverage:** last observed; observation gap or restart",
        ),
        (
            true,
            "**Coverage:** last observed; later edits may be missing",
        ),
    ] {
        row.continuous = continuous;
        let automod = render_delete("automod_delete", &row);
        let plain = render_delete("message_delete", &row);
        assert!(automod.contains(expected), "{automod}");
        assert!(plain.contains(expected), "{plain}");
        if !continuous {
            assert!(!automod.contains("**Text:**"), "{automod}");
        }
    }
}

#[tokio::test]
async fn committed_snapshot_transition_reaches_edit_and_delete_delivery() {
    use crate::db::guild_data::{SnapshotFields, SnapshotObservation, SnapshotOutcome};
    let f = Fixture::new();
    let enrollment = f.enroll(789, 100).await;
    f.app.tenant.activate(enrollment.clone()).await.unwrap();
    let (store, scope) = f.app.tenant.live(enrollment).await.unwrap();
    f.set_log_channel("message_edit", 456).await;
    f.set_log_channel("message_delete", 456).await;
    // The store compares retention with its real write clock, so this fixture
    // message is created in the future and stays unexpired for the whole test.
    let now = 4_102_444_800_000;
    let observation = SnapshotObservation {
        channel_id: 456,
        message_id: 123,
        created_at_ms: now - 1000,
        observed_at_ms: now,
        edit_at_ms: None,
        coverage_epoch: 7,
        fields: SnapshotFields {
            content: Some("before text".into()),
            attachments: Some(Vec::new()),
            author_id: Some(42),
            author_name: Some("human".into()),
            ..Default::default()
        },
    };
    assert_eq!(
        store
            .observe_snapshot(scope.clone(), observation.clone())
            .await
            .unwrap(),
        SnapshotOutcome::Stored
    );
    let mut edit_obs = observation;
    edit_obs.fields.author_id = None;
    edit_obs.fields.author_name = None;
    let sink = Sink::default();
    for (step, text, ts, expected_before) in [
        (1, "after text", FIRST_EDIT, "before text"),
        (2, "final text", SECOND_EDIT, "after text"),
    ] {
        edit_obs.observed_at_ms = now + step;
        edit_obs.edit_at_ms = Some(now + step);
        edit_obs.fields.content = Some(text.into());
        let transition = store
            .apply_snapshot_edit_existing(scope.clone(), edit_obs.clone())
            .await
            .unwrap();
        assert_eq!(transition.outcome, SnapshotOutcome::Stored);
        assert_eq!(
            transition
                .before
                .as_ref()
                .unwrap()
                .fields
                .content
                .as_deref(),
            Some(expected_before)
        );
        assert_eq!(
            transition.after.as_ref().unwrap().fields.content.as_deref(),
            Some(text)
        );
        let mut edit = edit_report(
            &edited_at(serde_json::json!({"content": text}), ts),
            Some(42),
        )
        .unwrap();
        apply_retained_edit(
            &mut edit,
            transition.before.as_ref(),
            transition.after.as_ref(),
        );
        assert_eq!(
            emit_to(&f.app, &sink, edit.guild_id, edit.event, edit.vars).await,
            Delivery::Sent
        );
    }
    // Ordinary handler callbacks may finish in reverse order. They update only
    // bounded identity hints; the retained transition has already committed.
    remember_message_update(
        &f.app,
        &edited_at(serde_json::json!({"content":"final text"}), SECOND_EDIT),
        Some(42),
    );
    remember_message_update(
        &f.app,
        &edited_at(serde_json::json!({"content":"after text"}), FIRST_EDIT),
        Some(42),
    );
    let deleted = store
        .take_snapshot_at_epoch(scope, 456, 123, now + 3, 7)
        .await
        .unwrap()
        .unwrap();
    let mut deletion = stub_message_report("message_delete");
    apply_retained_delete(&mut deletion, Some(&deleted));
    assert_eq!(
        emit_to(
            &f.app,
            &sink,
            deletion.guild_id,
            deletion.event,
            deletion.vars
        )
        .await,
        Delivery::Sent
    );
    let messages = sink.messages.lock();
    let texts: Vec<_> = messages.iter().map(|(_, m)| log_text(m)).collect();
    assert!(texts[0].contains("before text") && texts[0].contains("after text"));
    assert!(texts[1].contains("after text") && texts[1].contains("final text"));
    assert!(texts[2].contains("final text") && texts[2].contains("<@42>"));
}

const FIRST_EDIT: &str = "2026-09-21T00:00:01.000Z";
const SECOND_EDIT: &str = "2026-09-21T00:00:02.000Z";
const THIRD_EDIT: &str = "2026-09-21T00:00:03.000Z";

fn update(fields: serde_json::Value) -> MessageUpdateEvent {
    let mut value = serde_json::json!({"id":"123", "channel_id":"456", "guild_id":"789"});
    value
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

fn edited(fields: serde_json::Value) -> MessageUpdateEvent {
    edited_at(fields, FIRST_EDIT)
}

fn edited_at(mut fields: serde_json::Value, timestamp: &str) -> MessageUpdateEvent {
    fields.as_object_mut().unwrap().insert(
        "edited_timestamp".into(),
        serde_json::Value::String(timestamp.to_string()),
    );
    update(fields)
}

fn dedup_report(dedup: &EditReportDedup, event: &MessageUpdateEvent) -> bool {
    let Some((guild, at)) = event.guild_id.zip(event.edited_timestamp) else {
        return false;
    };
    dedup
        .window((guild, event.channel_id, event.id))
        .is_some_and(|window| window.claim(at.timestamp_millis()))
}

fn edit_report(event: &MessageUpdateEvent, known_author_id: Option<u64>) -> Option<MessageReport> {
    message_update_report(event, known_author_id, None, None)
}

#[test]
fn message_update_report_filters_non_edits_dms_and_bot_own_logs() {
    let report = edit_report(&edited(serde_json::json!({"content":"new text"})), None).unwrap();
    assert_eq!(report.vars["after"], "new text");
    assert_eq!(report.vars["before"], "unavailable (not captured)");
    assert_eq!(report.vars["mention"], "unavailable");
    assert_eq!(
        report.vars["message_url"],
        "https://discord.com/channels/789/456/123"
    );
    let attachment_only =
        edit_report(&edited(serde_json::json!({"attachments":[]})), None).unwrap();
    assert_eq!(attachment_only.vars["attachments"], "0");
    assert_eq!(attachment_only.vars["after"], "not supplied in this update");
    assert_eq!(
        edit_report(&edited(serde_json::json!({"content":""})), None)
            .unwrap()
            .vars["after"],
        ""
    );

    let mut dm = edited(serde_json::json!({"content":"private"}));
    dm.guild_id = None;
    let ignored = [
        dm,
        update(serde_json::json!({"embeds":[],"pinned":true})),
        update(serde_json::json!({
            "content":"https://tenor.com/view/example-gif-21572821",
            "attachments":[],
            "embeds":[{"url":"https://tenor.com/view/example.gif"}]
        })),
        update(serde_json::json!({"content":"new text"})),
        update(serde_json::json!({"attachments":[]})),
        update(serde_json::json!({
            "content":"replying to that gif",
            "attachments":[],
            "type": 19,
            "timestamp":"2026-09-22T14:52:00.000Z",
            "message_reference": {"message_id":"111","channel_id":"456","guild_id":"789"}
        })),
    ];
    let dedup = EditReportDedup::default();
    for event in &ignored {
        assert!(edit_report(event, None).is_none());
        if event.guild_id.is_some() {
            assert!(!dedup_report(&dedup, event));
        }
    }

    let real = edited(serde_json::json!({"content":"actually edited"}));
    assert_eq!(
        edit_report(&real, None).unwrap().vars["after"],
        "actually edited"
    );
    assert!(dedup_report(&dedup, &real));
    let edited_reply = edited_at(
        serde_json::json!({
            "content":"edited the reply",
            "type": 19,
            "message_reference": {"message_id":"111","channel_id":"456","guild_id":"789"}
        }),
        SECOND_EDIT,
    );
    assert_eq!(
        edit_report(&edited_reply, None).unwrap().vars["after"],
        "edited the reply"
    );
    assert!(dedup_report(&dedup, &edited_reply));

    let nested =
        "**:pencil2: Message updated in <#456>**\nCurrent text: https://tenor.com/view/example";
    let mut log_update = edited(serde_json::json!({"content": nested}));
    log_update.author = Some(test_user(99, "jModGuard"));
    assert!(message_update_report(&log_update, None, Some(99), None).is_none());
    assert_eq!(
        message_update_report(&log_update, None, Some(1), None)
            .unwrap()
            .vars["after"],
        nested
    );
    let mut anonymous = edited(serde_json::json!({"content": nested}));
    anonymous.author = None;
    assert!(message_update_report(&anonymous, Some(99), Some(99), None).is_none());
    assert_eq!(
        message_update_report(&anonymous, Some(99), Some(1), None)
            .unwrap()
            .vars["user_id"],
        "99"
    );
}

#[test]
fn edit_report_dedup_tracks_timestamps_partial_fields_channels_and_attachments() {
    let attachment = |description: &str, timestamp: &str| {
        edited_at(
            serde_json::json!({"attachments":[{
                "id":"555", "filename":"image.png", "description":description,
                "proxy_url":"https://cdn.example/proxy", "url":"https://cdn.example/image",
                "size":100
            }]}),
            timestamp,
        )
    };

    let dedup = EditReportDedup::default();
    let first = edited(serde_json::json!({"content":"first"}));
    assert!(dedup_report(&dedup, &first));
    assert!(!dedup_report(&dedup, &first));
    assert!(!dedup_report(
        &dedup,
        &edited(serde_json::json!({"attachments":[]}))
    ));
    assert!(!dedup_report(
        &dedup,
        &edited(serde_json::json!({"content":"first","attachments":[]}))
    ));
    let second = edited_at(serde_json::json!({"content":"second"}), SECOND_EDIT);
    assert!(dedup_report(&dedup, &second));
    assert!(!dedup_report(&dedup, &second));
    assert!(
        !dedup_report(&dedup, &first),
        "a replay of an earlier timestamp is still the same reported edit"
    );
    assert!(dedup_report(
        &dedup,
        &edited_at(serde_json::json!({"content":"third"}), THIRD_EDIT)
    ));
    let mut other_channel = first.clone();
    other_channel.channel_id = ChannelId::new(999);
    assert!(dedup_report(&dedup, &other_channel));

    // Reverse arrival order for partial fields of the same edit.
    let reverse = EditReportDedup::default();
    let attachments_only = edited(serde_json::json!({"attachments":[]}));
    assert!(dedup_report(&reverse, &attachments_only));
    assert!(!dedup_report(&reverse, &first));
    assert!(!dedup_report(
        &reverse,
        &edited(serde_json::json!({"content":"edited","attachments":[]}))
    ));
    assert!(dedup_report(&reverse, &second));

    // Combined initial update followed by content+attachment split on second timestamp.
    let two_fields = EditReportDedup::default();
    assert!(dedup_report(
        &two_fields,
        &edited(serde_json::json!({"content":"before","attachments":[]}))
    ));
    assert!(dedup_report(&two_fields, &second));
    assert!(!dedup_report(&two_fields, &attachment("new", SECOND_EDIT)));

    // Distinct attachment descriptions across timestamps.
    let metadata = EditReportDedup::default();
    assert!(dedup_report(&metadata, &attachment("before", FIRST_EDIT)));
    assert!(!dedup_report(&metadata, &attachment("before", FIRST_EDIT)));
    assert!(dedup_report(&metadata, &attachment("after", SECOND_EDIT)));

    // Untimestamped refresh never suppresses a subsequent timestamped edit.
    let refreshed = EditReportDedup::default();
    assert!(!dedup_report(
        &refreshed,
        &update(serde_json::json!({"content":"after"}))
    ));
    assert!(dedup_report(&refreshed, &second));
    assert!(!dedup_report(
        &refreshed,
        &edited_at(serde_json::json!({"attachments":[]}), SECOND_EDIT)
    ));
    assert!(dedup_report(
        &refreshed,
        &edited_at(serde_json::json!({"content":"third"}), THIRD_EDIT)
    ));
}

#[tokio::test(start_paused = true)]
async fn edit_window_capacity_preserves_pending_claims_and_evicts_oldest_idle() {
    let key = |id| (GuildId::new(7), ChannelId::new(8), MessageId::new(id));
    let dedup = EditReportDedup::default();
    let mut pending: Vec<_> = (1..=EDIT_REPORT_LIMIT as u64)
        .map(|id| dedup.window(key(id)).unwrap())
        .collect();
    assert!(pending[0].claim(42));
    let new_key = key(EDIT_REPORT_LIMIT as u64 + 1);
    assert!(dedup.window(new_key).is_none());
    pending.pop();
    assert!(dedup.window(new_key).unwrap().claim(42));
    assert!(!dedup.window(key(1)).unwrap().claim(42));
    drop(pending);
    tokio::time::advance(EDIT_REPORT_KEEP).await;
    assert!(dedup.window(key(1)).unwrap().claim(42));

    let evict = EditReportDedup::default();
    let pinned = evict.window(key(1)).unwrap();
    assert!(pinned.claim(7));
    for id in 2..=EDIT_REPORT_LIMIT as u64 {
        assert!(evict.window(key(id)).unwrap().claim(7));
        if id <= 3 {
            tokio::time::advance(Duration::from_millis(1)).await;
        }
    }
    assert!(!evict.window(key(2)).unwrap().claim(7));
    assert!(evict.window(new_key).unwrap().claim(7));
    assert!(!evict.window(key(1)).unwrap().claim(7));
    assert!(!evict.window(key(2)).unwrap().claim(7));
    assert!(evict.window(key(3)).unwrap().claim(7));
}

#[tokio::test(start_paused = true)]
async fn edit_replay_history_survives_while_fresh_or_pinned() {
    let key = (GuildId::new(7), ChannelId::new(8), MessageId::new(9));
    let tick = Duration::from_millis(1);
    for elapsed in [
        EDIT_REPORT_KEEP - tick,
        EDIT_REPORT_KEEP,
        EDIT_REPORT_KEEP + tick,
    ] {
        for pinned in [false, true] {
            for prune in [false, true] {
                let dedup = EditReportDedup::default();
                let window = dedup.window(key).unwrap();
                for stamp in 0..65 {
                    assert!(window.claim(stamp));
                }
                let pending = pinned.then_some(window);
                tokio::time::advance(elapsed).await;
                if prune {
                    dedup.prune();
                }
                let current = dedup.window(key).unwrap();
                if let Some(pending) = pending {
                    assert!(Arc::ptr_eq(&current, &pending));
                }
                for stamp in (1..65).rev() {
                    assert_eq!(current.claim(stamp), !pinned && elapsed >= EDIT_REPORT_KEEP);
                }
                assert!(
                    current.claim(0),
                    "only the last 64 distinct claims are retained"
                );
            }
        }
    }
}

#[test]
fn message_edit_author_and_log_filter_matching_rules() {
    let mut event = edited(serde_json::json!({"content":"edited"}));
    event.author = Some(test_user(42, "otherbot"));
    let report = edit_report(&event, None).unwrap();
    assert_eq!(report.vars["user_id"], "42");
    assert!(excluded(
        &db::LogFilter {
            users: vec!["42".into()],
            channels: vec![]
        },
        &report.vars
    ));
    assert!(!excluded(
        &db::LogFilter {
            users: vec!["otherbot".into()],
            channels: vec![]
        },
        &report.vars
    ));

    let f = Fixture::new();
    remember_message(
        &f.app,
        789,
        456,
        123,
        Some(42),
        Some("the other bot's report"),
        None,
    );
    let known = known_message_author(&f.app, 789, 456, 123);
    assert_eq!(known, Some(42));
    let authorless = edited(serde_json::json!({"content":"edited report"}));
    let observed = edit_report(&authorless, known).unwrap();
    assert_eq!(observed.vars["user_id"], "42");
    assert_eq!(observed.vars["user"], "unavailable");
    assert_eq!(observed.vars["mention"], "unavailable");
    assert_eq!(observed.vars["after"], "edited report");
    assert!(excluded(
        &db::LogFilter {
            users: vec!["42".into()],
            channels: vec![]
        },
        &observed.vars
    ));
    assert_eq!(known_message_author(&f.app, 789, 456, 999), None);
    assert_eq!(
        edit_report(&authorless, None).unwrap().vars["user_id"],
        "unavailable"
    );

    let filter = db::LogFilter {
        users: vec!["123".into(), "999".into()],
        channels: vec!["456".into()],
    };
    for (pairs, expected) in [
        (&[("user_id", "123")][..], true),
        (&[("actor_id", "999")], true),
        (&[("target_id", "123")], true),
        (&[("channel_id", "456")], true),
        (&[("source_channel_id", "456"), ("channel", "<#789>")], true),
        (
            &[("source_channel_id", "789"), ("channel", "<#456>")],
            false,
        ),
        (
            &[
                ("user_id", "unavailable"),
                ("username", "123"),
                ("user", "999"),
            ],
            false,
        ),
    ] {
        assert_eq!(excluded(&filter, &vars_map(pairs)), expected, "{pairs:?}");
    }
    // Render labels are not user identities, even if another user's ID is ignored.
    assert!(!excluded(
        &db::LogFilter {
            users: vec!["555".into()],
            channels: vec![]
        },
        &vars_map(&[
            ("user_id", "999"),
            ("actor_id", "999"),
            ("user", "messages"),
        ])
    ));
}

#[test]
fn delete_reports_and_snippet_identity_rules() {
    let f = Fixture::new();
    let delete = |id| {
        message_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(id),
        )
    };

    let cold = delete(123);
    assert_eq!(cold.vars["message_id"], "123");
    assert_eq!(cold.vars["mention"], "unavailable");
    assert_eq!(cold.vars["content"], "unavailable (not captured)");
    let rendered = templates::render(default_template(cold.event), &cold.vars);
    assert!(rendered.contains("123") && rendered.contains("unavailable (not captured)"));
    assert!(!rendered.contains("{mention}"));

    remember_message(&f.app, 789, 456, 124, Some(1), Some("hello there"), None);
    let observed = delete(124);
    assert_eq!(observed.vars["content"], "unavailable (not captured)");
    assert_eq!(observed.vars["user_id"], "1");
    assert_eq!(delete(124).vars["content"], "unavailable (not captured)");

    let urls = vec!["https://cdn.discordapp.com/attachments/456/1/secret.jpg".into()];
    remember_message(
        &f.app,
        789,
        456,
        125,
        Some(42),
        Some("not retained"),
        Some(&urls),
    );
    let mut update_125 = edited(serde_json::json!({"content":"also not retained"}));
    update_125.id = MessageId::new(125);
    remember_message_update(&f.app, &update_125, Some(42));
    let filtered = delete(125);
    assert_eq!(filtered.vars["user_id"], "42");
    assert_eq!(filtered.vars["content"], "unavailable (not captured)");
    assert_eq!(filtered.vars["attachments"], "unavailable (not captured)");
    assert!(
        !filtered
            .vars
            .values()
            .any(|value| value.contains("secret.jpg"))
    );

    remember_message(&f.app, 789, 456, 126, Some(42), Some("hello there"), None);
    remember_message(&f.app, 789, 456, 126, None, Some("edited text"), None);
    let preserved = delete(126);
    assert_eq!(preserved.vars["content"], "unavailable (not captured)");
    assert_eq!(preserved.vars["user_id"], "42");

    remember_message(&f.app, 789, 456, 127, None, Some("orphan edit"), None);
    let unattributed = delete(127);
    assert_eq!(unattributed.vars["content"], "unavailable (not captured)");
    assert_eq!(unattributed.vars["user_id"], "unavailable");
}

#[test]
fn message_identity_snippets_expire_and_evict_only_within_their_guild() {
    let f = Fixture::new();
    let author = |guild, message| known_message_author(&f.app, guild, 456, message);
    remember_message(&f.app, 789, 456, 1, Some(42), None, None);
    remember_message_create(&f.app, 790, 456, 1, Some(43), true);
    {
        let mut snippets = f.app.log_snippets.inner.lock();
        snippets.get_mut((789, 456, 1)).unwrap().at -= Duration::from_secs(1);
    }
    for id in 2..=64 {
        remember_message(&f.app, 789, 456, id, Some(42), None, None);
    }
    assert_eq!(author(789, 1), Some(42));
    remember_message(&f.app, 789, 456, 65, Some(42), None, None);
    assert_eq!(author(789, 1), None);
    for id in 2..=65 {
        assert_eq!(author(789, id), Some(42));
    }
    assert_eq!(author(790, 1), Some(43));

    let stored_at = f
        .app
        .log_snippets
        .inner
        .lock()
        .get((790, 456, 1))
        .unwrap()
        .at;
    assert_eq!(
        known_message_identity_at(&f.app, 790, 456, 1, || stored_at + Duration::from_secs(599)),
        Some((43, true))
    );
    assert_eq!(
        known_message_identity_at(&f.app, 790, 456, 1, || stored_at + Duration::from_secs(600)),
        None
    );
}

#[tokio::test(start_paused = true)]
async fn snippet_expiry_order_stays_bounded_across_guilds() {
    let start = tokio::time::Instant::now().into_std();
    let mut cache = SnippetEntries::default();
    let refreshed = (1, 10, 1);
    let inserted = (1, 10, 65);
    for message in 1..=64 {
        for guild in 1..=100 {
            cache.remember(
                (guild, 10, message),
                Some(guild),
                (guild, 10, message) == refreshed,
                start + Duration::from_millis(message),
            );
        }
    }

    let refresh_time = start + Duration::from_millis(100);
    for _ in 0..1024 {
        cache.remember(refreshed, None, false, refresh_time);
    }
    let preserved = cache.get(refreshed).unwrap();
    assert_eq!(preserved.author, 1);
    assert!(preserved.origin == MessageOrigin::Webhook);
    assert_eq!(preserved.at, refresh_time);
    cache.remember(
        inserted,
        Some(99),
        false,
        refresh_time + Duration::from_millis(1),
    );
    assert!(cache.get((1, 10, 2)).is_none());
    assert!(cache.get((2, 10, 2)).is_some());
    for entries in cache.by_guild.values() {
        assert_eq!(entries.len(), SNIPPETS_PER_GUILD);
    }

    let mut previous = None;
    let mut current = cache.oldest;
    for _ in 0..6400 {
        let entry = cache.get(current.unwrap()).unwrap();
        assert_eq!(entry.older, previous);
        previous = current;
        current = entry.newer;
    }
    assert_eq!(previous, Some(inserted));
    assert_eq!(previous, cache.newest);
    assert!(current.is_none());

    cache.expire(start + SNIPPET_KEEP + Duration::from_millis(1));
    assert!(cache.get((2, 10, 1)).is_none());
    assert!(cache.get((2, 10, 2)).is_some());
    assert!(cache.get(refreshed).is_some());
    cache.expire(start + SNIPPET_KEEP + Duration::from_millis(64));
    assert_eq!(cache.by_guild.len(), 1);
    assert_eq!(cache.by_guild[&1].len(), 2);
    assert_eq!(cache.oldest, Some(refreshed));
    assert_eq!(cache.newest, Some(inserted));

    cache.remember(refreshed, Some(0), false, refresh_time + SNIPPET_KEEP);
    assert!(cache.get(refreshed).is_none());
    assert_eq!(cache.remove(inserted).unwrap().author, 99);
    assert!(cache.by_guild.is_empty());
    assert!(cache.oldest.is_none());
    assert!(cache.newest.is_none());
}

#[test]
fn delivery_uses_visible_embed_suppresses_mentions_and_bounds_unicode() {
    let payload = serde_json::to_value(log_message(
        "system",
        "{content}",
        &vars_map(&[(
            "content",
            &format!("@everyone <@123> <@&456> {}", "🦀".repeat(3000)),
        )]),
    ))
    .unwrap();
    assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
    assert_eq!(payload["allowed_mentions"]["replied_user"], false);
    assert!(payload.get("flags").is_none());
    assert!(payload.get("content").is_none());
    assert_eq!(payload["embeds"][0]["title"], "System notice");
    assert_eq!(payload["embeds"][0]["color"], jmodguard::log_embeds::YELLOW);
    let text = payload["embeds"][0]["description"].as_str().unwrap();
    assert!(text.encode_utf16().count() <= 4096);
    assert!(text.starts_with("@everyone <@123> <@&456>"));
    assert!(text.ends_with('…'));
}

struct Fixture {
    app: Arc<BotState>,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        Self::with_timeout(1)
    }
    fn with_timeout(timeout_secs: u64) -> Self {
        let path =
            std::env::temp_dir().join(format!("jmodguard_logs_{:032x}.db", rand::random::<u128>()));
        Self::open_at(path, timeout_secs)
    }
    fn from_core(core: &CoreTemplate, timeout_secs: u64) -> Self {
        let path =
            std::env::temp_dir().join(format!("jmodguard_logs_{:032x}.db", rand::random::<u128>()));
        core.copy_to(&path);
        Self::open_at(path, timeout_secs)
    }
    fn open_at(path: std::path::PathBuf, timeout_secs: u64) -> Self {
        let db = Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.log.discord_concurrency = 1;
        cfg.log.discord_timeout_secs = timeout_secs;
        let app = BotState::new(cfg, db).unwrap();
        app.activation.mark_lock_held(true);
        Self { app, path }
    }

    async fn enroll(&self, guild_id: i64, revision: i64) -> db::GuildEnrollment {
        db::enroll_guild(&self.app.db, guild_id, revision)
            .await
            .unwrap()
            .unwrap()
    }

    async fn set_log_channel(&self, event: &str, channel: i64) {
        self.set_guild_log_channel(789, event, channel).await;
    }

    async fn set_guild_log_channel(&self, guild_id: i64, event: &str, channel: i64) {
        db::upsert_log_channel(&self.app.db, guild_id, event, channel)
            .await
            .unwrap();
    }

    async fn set_filter(&self, event: &str, data: &str) {
        self.set_guild_filter(789, event, data).await;
    }

    async fn set_guild_filter(&self, guild_id: i64, event: &str, data: &str) {
        let (event, data) = (event.to_string(), data.to_string());
        self.app
            .db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO log_filters(guild_id,event_type,data) VALUES(?1,?2,?3)",
                    db::params![guild_id, event, data],
                    65_536,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn emit(&self, sink: &impl LogDelivery, event: &str) -> Delivery {
        self.emit_vars(sink, event, BTreeMap::new()).await
    }

    async fn emit_vars(
        &self,
        sink: &impl LogDelivery,
        event: &str,
        vars: BTreeMap<String, String>,
    ) -> Delivery {
        emit_to(&self.app, sink, GuildId::new(789), event, vars).await
    }

    async fn list_bans(&self, enrollment: db::GuildEnrollment) -> Vec<db::BanRow> {
        db::list_enrolled_bans(&self.app.db, enrollment, 10)
            .await
            .unwrap()
    }

    async fn set_template(&self, event: &str, template: &str) {
        let (event, template) = (event.to_string(), template.to_string());
        self.app
            .db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO templates(guild_id,event_type,template) VALUES(789,?1,?2)",
                    db::params![event, template],
                    65_536,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        self.app.invalidate_configs();
    }

    async fn exec_sql(&self, sql: &'static str) {
        self.app
            .db
            .with_conn(move |conn| conn.execute_batch_bounded(sql, 65_536))
            .await
            .unwrap();
    }

    async fn set_system_destination(
        &self,
        enrollment: db::GuildEnrollment,
        channel_id: Option<i64>,
    ) {
        let reply = db::apply_control(
            &self.app.db,
            None,
            db::ControlOp::SetSystemLogDestination {
                enrollment,
                channel_id,
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(reply, db::ControlReply::Saved { .. }), "{reply:?}");
    }

    async fn configure_automod_with_member_sync(&self) {
        self.app
            .member_sync_bot_id
            .store(42, std::sync::atomic::Ordering::Relaxed);
        self.set_log_channel("automod", 456).await;
    }

    async fn emit_automod_if(
        &self,
        http: &serenity::http::Http,
        commit: impl Fn() -> bool + Sync,
    ) -> Delivery {
        emit_to_if_after_rate_limit(
            &self.app,
            http,
            GuildId::new(789),
            "automod",
            BTreeMap::new(),
            commit,
        )
        .await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        crate::tenant::remove_sidecars(&self.path);
    }
}

#[derive(Default)]
struct Sink {
    messages: Mutex<Vec<(ChannelId, serde_json::Value)>>,
}

#[serenity::async_trait]
impl LogDelivery for Sink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.messages
            .lock()
            .push((channel, serde_json::to_value(message)?));
        Ok(())
    }
}

struct StalledSink;
#[serenity::async_trait]
impl LogDelivery for StalledSink {
    async fn send(&self, _: ChannelId, _: CreateMessage) -> anyhow::Result<()> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn persisted_event_filter_blocks_matching_reports_only() {
    let f = Fixture::new();
    f.set_log_channel("message_edit", 456).await;
    f.set_log_channel("message_delete", 456).await;
    f.set_filter("message_edit", r#"{"users":["123"],"channels":["999"]}"#)
        .await;
    let sink = Sink::default();
    for (event, key, val, expected) in [
        ("message_edit", "user_id", "123", Delivery::Unconfigured),
        ("message_edit", "channel_id", "999", Delivery::Unconfigured),
        ("message_edit", "user_id", "124", Delivery::Sent),
        ("message_delete", "user_id", "123", Delivery::Sent),
    ] {
        assert_eq!(
            f.emit_vars(&sink, event, vars_map(&[(key, val)])).await,
            expected
        );
    }
    assert_eq!(sink.messages.lock().len(), 2);
}

#[tokio::test]
async fn member_rejoin_delivers_when_indexed_case_exceeds_read_budget() {
    use crate::db::guild_data::{
        CaseAction, CaseData, CaseError, CaseEvidence, CaseId, CaseLimits, CaseOutcome, CaseSource,
    };
    const GUILD: i64 = 10;
    const SUBJECT: i64 = 91;
    assert_eq!(CaseLimits::default().max_record_bytes, 65_536);

    let f = Fixture::new();
    let enrollment = f.enroll(GUILD, 100).await;
    f.app.tenant.activate(enrollment.clone()).await.unwrap();
    let (store, scope) = f.app.tenant.live(enrollment).await.unwrap();
    store
        .initialize_member_directory(scope.clone(), 100, 1_000)
        .await
        .unwrap();
    while !store
        .backfill_member_case_index(scope.clone(), 100, 100)
        .await
        .unwrap()
    {}
    let write_limits = CaseLimits {
        max_record_bytes: 1_048_576,
        ..CaseLimits::default()
    };
    store
        .record_case(
            scope.clone(),
            CaseId::new(),
            CaseData {
                redacted: Default::default(),
                ban_attempt_tag: None,
                source: CaseSource::Application {
                    operation_id: CaseId::new(),
                },
                action: CaseAction::Ban,
                outcome: CaseOutcome::Succeeded,
                subject_id: SUBJECT,
                actor_id: Some(7),
                occurred_at_ms: 3_000,
                reason: Some("z".repeat(262_144)),
                evidence: CaseEvidence::Unavailable,
            },
            write_limits,
        )
        .await
        .unwrap();
    let read_error = store
        .member_case_entries(scope, SUBJECT, 8, CaseLimits::default())
        .await
        .unwrap_err();
    assert!(
        read_error
            .downcast_ref::<CaseError>()
            .is_some_and(|error| matches!(error, CaseError::Limit)),
        "default read budget must still refuse the oversize case: {read_error:#}"
    );

    db::upsert_log_channel(&f.app.db, GUILD, "member_rejoin", 456)
        .await
        .unwrap();
    let user = test_user(SUBJECT as u64, "member");
    let vars = crate::templates::user_vars(user.id.get(), &user.name, &user.name);
    let sink = Sink::default();
    let (delivery, _) = super::emit_to_observed_with_audit(
        &f.app,
        &sink,
        GuildId::new(GUILD as u64),
        "member_rejoin",
        vars,
        || true,
        AuditEmitOptions {
            rejoin_enrich_user: Some(&user),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(delivery, Delivery::Sent);
    let messages = sink.messages.lock();
    assert_eq!(messages.len(), 1);
    let content = log_text(&messages[0].1);
    assert!(
        content.contains("read budget"),
        "rejoin note omitted the budget notice: {content}"
    );
    assert!(
        !content.contains(&"z".repeat(32)),
        "rejoin note included the oversize reason"
    );
    assert!(content.contains("91"), "{content}");
}

fn proxy_http(addr: std::net::SocketAddr, ratelimiter_disabled: bool) -> serenity::http::Http {
    let mut builder = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{addr}"))
        .application_id(serenity::model::id::ApplicationId::new(1));
    if ratelimiter_disabled {
        builder = builder.ratelimiter_disabled(true);
    }
    builder.build()
}

async fn emit_sys(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: u64,
    text: &str,
) -> Delivery {
    emit_system_notice_to(
        app,
        sink,
        GuildId::new(guild_id),
        text.into(),
        Admission::Immediate,
    )
    .await
}

async fn system_fixture(core: &CoreTemplate) -> (Fixture, db::GuildEnrollment) {
    let f = Fixture::from_core(core, 1);
    let enrollment = f.enroll(789, 100).await;
    f.set_system_destination(enrollment.clone(), Some(456))
        .await;
    (f, enrollment)
}

async fn set_system_log_test_move_fence(db: &db::Db, guild_id: i64, fenced: bool) {
    let destination = db::guild_stores::StoreId::new();
    if fenced {
        db::guild_stores::register_store(
            db,
            destination.clone(),
            db::guild_stores::StorePolicy::Dedicated { guild_id },
        )
        .await
        .unwrap();
    }
    db.with_conn(move |conn| {
        if fenced {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(guild_id,generation,phase,
                      destination_store_id,destination_revision,created_at)
                 VALUES (?1,?2,'freeze',?3,?2,unixepoch())",
                db::params![guild_id, "a".repeat(32), destination.as_str()],
                65_536,
            )?;
        } else {
            conn.execute_bounded(
                "DELETE FROM guild_write_fences WHERE guild_id=?1",
                db::params![guild_id],
                65_536,
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn system_log_membership_fencing_and_transport_recheck() {
    use std::sync::atomic::Ordering;

    struct ChangingDestinationSink<'a> {
        f: &'a Fixture,
        enrollment: db::GuildEnrollment,
        http: serenity::http::Http,
        install_fence: bool,
    }

    #[serenity::async_trait]
    impl LogDelivery for ChangingDestinationSink<'_> {
        async fn send(&self, _: ChannelId, _: CreateMessage) -> anyhow::Result<()> {
            panic!("system logs must use the fenced transport");
        }

        async fn send_after_rate_limit(
            &self,
            channel: ChannelId,
            message: CreateMessage,
            attachment: Option<CreateAttachment>,
            still_current: &(dyn Fn() -> bool + Sync),
            on_global_rate_limit: &crate::discord::OnGlobalRateLimitCallback,
            attempt: Option<&mut crate::discord::LogAttempt<'_>>,
        ) -> anyhow::Result<bool> {
            // Simulate a change while the report waits for the transport.
            if self.install_fence {
                set_system_log_test_move_fence(&self.f.app.db, self.enrollment.guild_id, true)
                    .await;
            } else {
                self.f
                    .set_system_destination(self.enrollment.clone(), None)
                    .await;
            }
            self.http
                .send_after_rate_limit(
                    channel,
                    message,
                    attachment,
                    still_current,
                    on_global_rate_limit,
                    attempt,
                )
                .await
        }
    }

    let core = CoreTemplate::new();

    // 1. Approved current membership required; legacy destinations/filters ignored.
    let f = Fixture::from_core(&core, 1);
    let enrollment = f.enroll(789, 100).await;
    f.enroll(790, 100).await;
    f.exec_sql(
        "INSERT INTO system_log_destinations(guild_id,channel_id) VALUES (789,111),(790,222);",
    )
    .await;
    f.set_filter("system", r#"{"users":["123"],"channels":[]}"#)
        .await;
    assert!(
        db::upsert_log_channel(&f.app.db, 789, "system", 333)
            .await
            .is_err()
    );
    let sink = Sink::default();
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 790, "fixture").await,
        Delivery::Unconfigured
    );
    f.set_system_destination(enrollment.clone(), Some(456))
        .await;
    assert_eq!(
        f.emit_vars(&sink, "system", vars_map(&[("user_id", "123")]))
            .await,
        Delivery::Sent,
        "the platform route must ignore the old guild filter"
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 790, "fixture").await,
        Delivery::Unconfigured
    );
    db::retire_guild_enrollment(&f.app.db, 789, 100)
        .await
        .unwrap();
    assert_ne!(enrollment, f.enroll(789, 101).await);
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );
    assert_eq!(sink.messages.lock().len(), 1);
    assert_eq!(sink.messages.lock()[0].0, ChannelId::new(456));

    // 2. Guild move fence pauses system logs and blocks control/enrollment mutations.
    let (f, enrollment) = system_fixture(&core).await;
    let db = &f.app.db;
    let sink = Sink::default();
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Sent
    );

    set_system_log_test_move_fence(db, 789, true).await;
    assert!(
        db::enroll_guild(db, 789, 101)
            .await
            .unwrap_err()
            .is::<db::guild_stores::GuildWriteFenced>()
    );
    assert_eq!(
        db::guild_enrollment(db, 789).await.unwrap(),
        Some(enrollment.clone())
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );
    let revoke = db::ControlOp::SetSystemLogDestination {
        enrollment: enrollment.clone(),
        channel_id: None,
    };
    assert!(
        db::apply_control(db, None, revoke.clone(), None)
            .await
            .unwrap_err()
            .is::<db::guild_stores::GuildWriteFenced>()
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );

    set_system_log_test_move_fence(db, 789, false).await;
    assert!(matches!(
        db::apply_control(db, None, revoke, None).await.unwrap(),
        db::ControlReply::Saved { .. }
    ));
    assert_ne!(
        db::enroll_guild(db, 789, 101).await.unwrap(),
        Some(enrollment)
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );
    assert_eq!(sink.messages.lock().len(), 1);

    // 3. Approval is rechecked at the transport boundary for both revocation and fencing.
    for install_fence in [false, true] {
        let (f, enrollment) = system_fixture(&core).await;
        let (http, calls, server) = discord_status_proxy(404, 10003).await;
        let sink = ChangingDestinationSink {
            f: &f,
            enrollment,
            http,
            install_fence,
        };
        assert_eq!(
            emit_sys(&f.app, &sink, 789, "fixture").await,
            Delivery::Dropped
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

#[tokio::test]
async fn graceful_shutdown_notices_routing_cutoff_capacity_and_startup_cancellation() {
    let core = CoreTemplate::new();
    let g789 = || vec![GuildId::new(789)];

    // 1. Compact uptime formatting and system route isolation.
    let (f, _) = system_fixture(&core).await;
    let sink = Sink::default();
    let expected = format!(
        "Bot shutting down (v{}). Uptime: 1h 1m 1s",
        env!("CARGO_PKG_VERSION")
    );
    let content = shutdown_notice_content(3_661);
    assert_eq!(content, expected);
    assert_eq!(emit_sys(&f.app, &sink, 789, &content).await, Delivery::Sent);
    assert_eq!(
        emit_sys(&f.app, &sink, 790, "not configured").await,
        Delivery::Unconfigured
    );
    {
        let messages = sink.messages.lock();
        assert_eq!((messages.len(), messages[0].0), (1, ChannelId::new(456)));
        let rendered = log_text(&messages[0].1);
        assert!(
            rendered.starts_with("System notice\n\n**Time:** `") && rendered.ends_with(&expected)
        );
    }

    // 2. WaitForShutdown queues behind busy delivery capacity and sends once released.
    let wait_sink = Sink::default();
    let permit = f.app.log_delivery_slots.acquire().await.unwrap();
    let mut notice = Box::pin(emit_system_notice_to(
        &f.app,
        &wait_sink,
        GuildId::new(789),
        shutdown_notice_content(61),
        Admission::WaitForShutdown,
    ));
    assert!(poll_once(&mut notice).await.is_pending() && wait_sink.messages.lock().is_empty());
    drop(permit);
    assert_eq!(notice.await, Delivery::Sent);
    {
        let messages = wait_sink.messages.lock();
        assert_eq!((messages.len(), messages[0].0), (1, ChannelId::new(456)));
        assert!(log_text(&messages[0].1).contains(&format!(
            "Bot shutting down (v{}). Uptime: 1m 1s",
            env!("CARGO_PKG_VERSION")
        )));
    }

    // 3. Pending startup notices are stopped before sending shutdown notice; late spawn ignored.
    let stop_sink = Arc::new(Sink::default());
    let release_sync = Arc::new(tokio::sync::Notify::new());
    let (sync_started, sync_started_rx) = tokio::sync::oneshot::channel();
    let (app_c, startup_sink, startup_release) = (
        Arc::clone(&f.app),
        Arc::clone(&stop_sink),
        Arc::clone(&release_sync),
    );
    f.app
        .spawn_startup_notice_task(async move {
            let _ = sync_started.send(());
            startup_release.notified().await;
            emit_sys(&app_c, startup_sink.as_ref(), 789, "Bot started").await;
        })
        .await;
    sync_started_rx.await.unwrap();
    f.app.stop_startup_notice_task().await;
    release_sync.notify_waiters();
    assert_eq!(
        emit_shutdown_notices_to(
            &f.app,
            Arc::clone(&stop_sink),
            g789(),
            shutdown_notice_content(61),
            Duration::from_secs(1),
        )
        .await,
        1
    );
    let late_task_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran = Arc::clone(&late_task_ran);
    f.app
        .spawn_startup_notice_task(async move {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
    tokio::task::yield_now().await;
    assert!(!late_task_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(stop_sink.messages.lock().len(), 1);
    assert!(log_text(&stop_sink.messages.lock()[0].1).contains("Bot shutting down"));

    // 4. drain_for_shutdown_notices emits before cutoff, then cuts off.
    let drain_sink = Arc::new(Sink::default());
    let (app_c, delivery) = (Arc::clone(&f.app), Arc::clone(&drain_sink));
    assert!(f.app.activation.may_record());
    crate::activation::drain_for_shutdown_notices(&f.app.activation, async move {
        assert!(app_c.activation.may_record());
        assert_eq!(
            emit_shutdown_notices_to(
                &app_c,
                delivery,
                g789(),
                shutdown_notice_content(1),
                SHUTDOWN_NOTICE_PHASE,
            )
            .await,
            1
        );
    })
    .await;
    assert!(!f.app.activation.may_record() && drain_sink.messages.lock().len() == 1);

    // 5. Lease-loss cutoff emits no shutdown notices.
    let (f, _) = system_fixture(&core).await;
    f.app.activation.note_lease_lost();
    let lost_sink = Arc::new(Sink::default());
    assert_eq!(
        emit_shutdown_notices_to(
            &f.app,
            Arc::clone(&lost_sink),
            g789(),
            shutdown_notice_content(1),
            SHUTDOWN_NOTICE_PHASE,
        )
        .await,
        0
    );
    assert!(lost_sink.messages.lock().is_empty() && !f.app.activation.may_record());

    // 6. Multi-guild shutdown phase shares capacity; busy slots expire within phase budget.
    let f = Fixture::from_core(&core, 1);
    for guild in 789..793 {
        let enrollment = f.enroll(guild, 100).await;
        f.set_system_destination(enrollment, Some(guild + 100))
            .await;
    }
    let multi_sink = Arc::new(Sink::default());
    let guilds: Vec<_> = (789..793).map(GuildId::new).collect();
    assert_eq!(
        emit_shutdown_notices_to(
            &f.app,
            Arc::clone(&multi_sink),
            guilds.clone(),
            shutdown_notice_content(61),
            Duration::from_secs(1),
        )
        .await,
        4
    );
    {
        let messages = multi_sink.messages.lock();
        assert_eq!(messages.len(), 4);
        for channel in 889..893 {
            assert!(
                messages
                    .iter()
                    .any(|(id, _)| *id == ChannelId::new(channel))
            );
        }
    }
    let permit = f.app.log_delivery_slots.acquire().await.unwrap();
    let expired = tokio::time::timeout(
        Duration::from_millis(500),
        emit_shutdown_notices_to(
            &f.app,
            Arc::new(Sink::default()),
            guilds,
            shutdown_notice_content(61),
            Duration::from_millis(20),
        ),
    )
    .await
    .expect("whole shutdown phase must expire before a stuck per-notice deadline");
    assert_eq!(expired, 0);
    drop(permit);

    // 7. Default shutdown phase spends at most 3 seconds waiting for capacity.
    let f = Fixture::from_core(&core, 60);
    let _busy = f.app.log_delivery_slots.acquire().await.unwrap();
    let http = Arc::new(serenity::http::HttpBuilder::new("fixture").build());
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    assert_eq!(
        emit_shutdown_notices(&f.app, http, g789(), shutdown_notice_content(1)).await,
        0
    );
    let elapsed = start.elapsed();
    assert!(
        (Duration::from_secs(3)..Duration::from_millis(3010)).contains(&elapsed),
        "phase budget elapsed after {elapsed:?}"
    );
}

#[tokio::test]
async fn configured_routine_delivery_needs_no_history_tables_and_keeps_guild_routes_separate() {
    let f = Fixture::new();
    for (guild, channel) in [(789, 456), (790, 457)] {
        f.set_guild_log_channel(guild, "message_edit", channel)
            .await;
    }
    // Removing these tables makes any accidental history access fail immediately.
    f.exec_sql("DROP TABLE IF EXISTS messages; DROP TABLE IF EXISTS members; DROP TABLE IF EXISTS users; DROP TABLE events;").await;
    let sink = Sink::default();
    for guild in [789, 790] {
        let mut event = edited(serde_json::json!({"content":"hello"}));
        event.guild_id = Some(GuildId::new(guild));
        let report = edit_report(&event, None).unwrap();
        assert_eq!(
            emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await,
            Delivery::Sent
        );
    }
    // A warm valid config is sufficient during DB failure; do not query history.
    f.exec_sql("DROP TABLE meta;").await;
    assert_eq!(f.emit(&sink, "message_edit").await, Delivery::Sent);
    let sent = sink.messages.lock();
    assert_eq!(
        sent.iter().map(|(ch, _)| ch.get()).collect::<Vec<_>>(),
        [456, 457, 456]
    );
}

#[tokio::test]
async fn log_delivery_cutoff_admission_queue_and_timeout_controls() {
    use std::sync::atomic::Ordering;
    use std::task::Poll;

    let core = CoreTemplate::new();

    // 1. Cutoff drops configured delivery without sending.
    let f = Fixture::from_core(&core, 1);
    f.set_log_channel("message_edit", 456).await;
    f.app.activation.cut_off();
    let sink = Sink::default();
    assert_eq!(f.emit(&sink, "message_edit").await, Delivery::Dropped);
    assert!(sink.messages.lock().is_empty());

    // 2. Unconfigured report returns Unconfigured; expired admission drops and counts failure.
    let f = Fixture::from_core(&core, 1);
    let sink = Sink::default();
    assert_eq!(
        f.emit(&sink, "message_delete").await,
        Delivery::Unconfigured
    );
    let permit = f.app.log_delivery_slots.acquire().await.unwrap();
    tokio::time::pause();
    assert_eq!(f.emit(&sink, "message_delete").await, Delivery::Dropped);
    tokio::time::resume();
    drop(permit);
    assert!(sink.messages.lock().is_empty());
    assert_eq!(f.app.log_delivery_failures.load(Ordering::Relaxed), 1);

    // 3. Full wait queue (128 waiters) drops immediately and counts failure.
    f.set_log_channel("message_delete", 456).await;
    f.app.invalidate_configs();
    let held_slot = reserve_log_delivery(&f.app).unwrap();
    let waiters: Vec<_> = (0..128)
        .map(|_| {
            let reservation = reserve_log_delivery(&f.app).expect("128 reports may wait");
            assert!(matches!(
                reservation,
                LogDeliveryReservation::Waiting { .. }
            ));
            reservation
        })
        .collect();
    let mut report = Box::pin(f.emit(&sink, "message_delete"));
    let delivery = match poll_once(&mut report).await {
        Poll::Ready(delivery) => delivery,
        Poll::Pending => panic!("a full queue must drop immediately"),
    };
    assert_eq!(delivery, Delivery::Dropped);
    assert!(sink.messages.lock().is_empty());
    assert_eq!(f.app.log_delivery_failures.load(Ordering::Relaxed), 2);
    drop((held_slot, waiters));

    // 4. Slow delivery expires and releases capacity without retry.
    f.app.configs.get(&f.app.db, 789).await.unwrap();
    tokio::time::pause();
    assert_eq!(
        f.emit(&StalledSink, "message_delete").await,
        Delivery::Failed
    );
    tokio::time::resume();
    assert_eq!(f.app.log_delivery_slots.available_permits(), 1);
    assert_eq!(f.emit(&sink, "message_delete").await, Delivery::Sent);
    assert_eq!(sink.messages.lock().len(), 1);

    // 5. Routine report retries slot admission and expires within its deadline.
    let (f, _) = system_fixture(&core).await;
    let sink = Sink::default();
    for release in [true, false] {
        let permit = f.app.log_delivery_slots.acquire().await.unwrap();
        let mut report = Box::pin(f.emit(&sink, "system"));
        assert!(
            poll_once(&mut report).await.is_pending(),
            "a busy slot should queue a routine report"
        );
        if release {
            drop(permit);
            assert_eq!(report.await, Delivery::Sent);
        } else {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(f.app.cfg.log.discord_timeout_secs + 1)).await;
            assert_eq!(report.await, Delivery::Dropped);
            tokio::time::resume();
        }
    }
    assert_eq!(sink.messages.lock().len(), 1);
}

#[test]
fn invalid_delivery_budgets_fail_before_building_runtime_state() {
    let f = Fixture::new();
    for (concurrency, timeout) in [(0, 1), (1, 0), (1, u64::MAX)] {
        let db = Db::open(&f.path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.log.discord_concurrency = concurrency;
        cfg.log.discord_timeout_secs = timeout;
        assert!(BotState::new(cfg, db).is_err());
    }
}

/// Fixed observation and audit entry time for member audit fixtures.
const AUDIT_FIXTURE_MS: i64 = 1_790_086_832_000;

fn audit_time(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap()
}

fn join_timestamp(seconds: i64) -> serenity::model::Timestamp {
    serenity::model::Timestamp::from_unix_timestamp(seconds).unwrap()
}

fn audit_fixture(action: Action, target: u64, observed_ms: i64, reason: Option<&str>) -> AuditLogs {
    let id = (((observed_ms as u64 - 1_420_070_400_000) << 22) | action.num() as u64).to_string();
    serde_json::from_value(serde_json::json!({
        "audit_log_entries": [{"id":id,"target_id":target.to_string(),
            "user_id":"777", "action_type":action.num(), "reason":reason}],
        "users":[{"id":"777","username":"moderator","discriminator":"0","avatar":null}],
        "application_commands":[], "auto_moderation_rules":[], "guild_scheduled_events":[],
        "integrations":[], "threads":[], "webhooks":[]
    }))
    .unwrap()
}

type AuditRequest = (hyper::Uri, tokio::sync::oneshot::Sender<AuditLogs>);

async fn held_audit_proxy() -> (
    serenity::http::Http,
    tokio::sync::mpsc::UnboundedReceiver<AuditRequest>,
    tokio::task::JoinHandle<Result<(), hyper::Error>>,
) {
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Method, Response, Server, StatusCode};
    use std::convert::Infallible;
    use tokio::sync::{mpsc, oneshot};

    let (requests, received) = mpsc::unbounded_channel();
    let server = Server::bind(&"127.0.0.1:0".parse().unwrap());
    let address = server.local_addr();
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let requests = requests.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |request: hyper::Request<Body>| {
                let (reply, page) = oneshot::channel();
                assert_eq!(request.method(), Method::GET);
                let _ = requests.send((request.uri().clone(), reply));
                async move {
                    let response = match page.await {
                        Ok(page) => Response::builder()
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&page).unwrap()))
                            .unwrap(),
                        Err(_) => Response::builder()
                            .status(StatusCode::SERVICE_UNAVAILABLE)
                            .body(Body::empty())
                            .unwrap(),
                    };
                    Ok::<_, Infallible>(response)
                }
            }))
        }
    })));
    (proxy_http(address, true), received, server)
}

fn assert_audit_request(uri: &hyper::Uri, guild: GuildId, action: Action) {
    assert!(
        uri.path().ends_with(&format!("/guilds/{guild}/audit-logs")),
        "{uri}"
    );
    let query = uri.query().unwrap();
    assert!(query.split('&').any(|part| part == "limit=100"), "{uri}");
    assert!(
        query
            .split('&')
            .any(|part| part == format!("action_type={}", action.num())),
        "{uri}"
    );
}

async fn recv_audit_req<F: std::future::Future + Unpin>(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<AuditRequest>,
    first: &mut F,
    guild: GuildId,
    action: Action,
) -> tokio::sync::oneshot::Sender<AuditLogs> {
    let (uri, reply) = tokio::select! {
        request = requests.recv() => request.unwrap(),
        _ = first => panic!("first lookup ended before the HTTP request"),
    };
    assert_audit_request(&uri, guild, action);
    reply
}

async fn overlap_audit_requests(f: &Fixture, guild: GuildId, late: bool) {
    let (http, mut requests, server) = held_audit_proxy().await;
    let claims = &f.app.member_audits;
    let action = member_audit_action("member_ban").unwrap();
    let observed = AUDIT_FIXTURE_MS;
    let one = claims.observe(guild.get(), action, 123, observed);
    let two = claims.observe(guild.get(), action, 124, observed);
    let mut one = Box::pin(lookup_member_audit(&f.app, &http, guild, &one));
    let reply = recv_audit_req(&mut requests, &mut one, guild, action).await;
    let mut two = Box::pin(lookup_member_audit(&f.app, &http, guild, &two));
    assert!(poll_once(&mut two).await.is_pending());

    let second_page = || audit_fixture(action, 124, observed + 1, Some("second target"));
    let mut first_page = audit_fixture(action, 123, observed, Some("first target"));
    if !late {
        first_page.entries.extend(second_page().entries);
    }
    reply.send(first_page).unwrap();

    let mut lookups = std::pin::pin!(async { tokio::join!(one, two) });
    let mut additional_reads = 0;
    let (one, two) = loop {
        tokio::select! {
            result = &mut lookups => break result,
            request = requests.recv() => {
                let (uri, reply) = request.unwrap();
                assert_audit_request(&uri, guild, action);
                additional_reads += 1;
                reply.send(second_page()).unwrap();
            }
        }
    };
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert_eq!(one.unwrap()["reason"], "first target");
    assert_eq!(two.unwrap()["reason"], "second target");
    assert_eq!(additional_reads, usize::from(late), "extra GET requests");
}

#[tokio::test]
async fn member_audit_inflight_sharing_freshness_and_cancellation() {
    let f = Fixture::with_timeout(6);
    for (guild, late) in [(789, false), (791, true)] {
        overlap_audit_requests(&f, GuildId::new(guild), late).await;
    }

    // Do not claim from a page started before the observation.
    let (http, mut requests, server) = held_audit_proxy().await;
    let claims = &f.app.member_audits;
    let guild = GuildId::new(792);
    let action = member_audit_action("member_ban").unwrap();
    let observed = AUDIT_FIXTURE_MS;
    let first = claims.observe(guild.get(), action, 123, observed);
    let mut first = Box::pin(lookup_member_audit(&f.app, &http, guild, &first));
    let reply = recv_audit_req(&mut requests, &mut first, guild, action).await;
    let later = claims.observe(guild.get(), action, 124, observed + 10);
    let mut later = Box::pin(lookup_member_audit(&f.app, &http, guild, &later));
    assert!(poll_once(&mut later).await.is_pending());
    let older_entry = || audit_fixture(action, 124, observed + 1, Some("previous action"));
    let mut first_page = audit_fixture(action, 123, observed, Some("first target"));
    first_page.entries.extend(older_entry().entries);
    reply.send(first_page).unwrap();

    let mut lookups = std::pin::pin!(async { tokio::join!(first, later) });
    let mut fresh_reads = 0;
    let (first, later) = loop {
        tokio::select! {
            result = &mut lookups => break result,
            request = requests.recv() => {
                let (uri, reply) = request.unwrap();
                assert_audit_request(&uri, guild, action);
                fresh_reads += 1;
                let mut fresh = audit_fixture(action, 124, observed + 10, Some("current action"));
                fresh.entries.extend(older_entry().entries);
                reply.send(fresh).unwrap();
            }
        }
    };
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert_eq!(first.unwrap()["reason"], "first target");
    assert!(later.is_none(), "fresh audit page is ambiguous: {later:?}");
    assert_eq!(fresh_reads, 3);

    // Cancelled waiter and separate guild/action keys leave the held page in flight.
    let (http, mut requests, server) = held_audit_proxy().await;
    let guild = GuildId::new(793);
    let other_guild = GuildId::new(790);
    let ban = member_audit_action("member_ban").unwrap();
    let unban = member_audit_action("member_unban").unwrap();
    let first = claims.observe(guild.get(), ban, 123, observed);
    let cancelled = claims.observe(guild.get(), ban, 124, observed);
    let elsewhere = claims.observe(other_guild.get(), ban, 123, observed);
    let other_action = claims.observe(guild.get(), unban, 123, observed);
    let mut first = Box::pin(lookup_member_audit(&f.app, &http, guild, &first));
    let held = recv_audit_req(&mut requests, &mut first, guild, ban).await;
    let mut cancelled = Box::pin(lookup_member_audit(&f.app, &http, guild, &cancelled));
    assert!(poll_once(&mut cancelled).await.is_pending());
    drop(cancelled);

    let (elsewhere, other_action, ()) = tokio::join!(
        lookup_member_audit(&f.app, &http, other_guild, &elsewhere),
        lookup_member_audit(&f.app, &http, guild, &other_action),
        async {
            let mut distinct = HashSet::new();
            tokio::time::timeout(Duration::from_secs(3), async {
                for _ in 0..2 {
                    let (uri, reply) = requests.recv().await.unwrap();
                    let (guild, action, reason) = if uri.path().contains("/guilds/790/") {
                        (other_guild, ban, "other guild")
                    } else {
                        (guild, unban, "other action")
                    };
                    assert_audit_request(&uri, guild, action);
                    assert!(distinct.insert((guild, action.num())));
                    reply
                        .send(audit_fixture(action, 123, observed, Some(reason)))
                        .unwrap();
                }
            })
            .await
            .expect("separate keys must make their own requests while the first is held");
        },
    );
    assert_eq!(elsewhere.unwrap()["reason"], "other guild");
    assert_eq!(other_action.unwrap()["reason"], "other action");
    held.send(audit_fixture(ban, 123, observed, Some("held page")))
        .unwrap();
    assert_eq!(first.await.unwrap()["reason"], "held page");
    assert!(requests.try_recv().is_err(), "cancelled waiter sent a GET");
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

struct HeldAuditSink {
    observed: i64,
    calls: std::sync::atomic::AtomicUsize,
    miss_first: bool,
    page_delay: Duration,
}

#[serenity::async_trait]
impl LogDelivery for HeldAuditSink {
    async fn send(&self, _: ChannelId, _: CreateMessage) -> anyhow::Result<()> {
        unreachable!()
    }

    async fn member_audit(&self, _: GuildId, action: Action) -> anyhow::Result<AuditLogs> {
        let mut page = audit_fixture(action, 123, self.observed, Some("fresh retry"));
        let call = self
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match (self.miss_first, call) {
            (true, 0) => page.entries.clear(),
            (true, 1) | (false, 0) => std::future::pending().await,
            _ if !self.page_delay.is_zero() => tokio::time::sleep(self.page_delay).await,
            _ => {}
        }
        Ok(page)
    }
}

#[tokio::test(start_paused = true)]
async fn member_audit_waiter_and_retry_deadlines_on_stalled_or_missed_owner() {
    use std::sync::atomic::Ordering;

    let f = Fixture::with_timeout(6);
    let claims = &f.app.member_audits;
    let action = member_audit_action("member_ban").unwrap();
    let observed = AUDIT_FIXTURE_MS;

    // 1. Retry uses a page started after its wait even if another target starts a held read.
    let g1 = GuildId::new(789);
    let target = claims.observe(g1.get(), action, 123, observed);
    let other = claims.observe(g1.get(), action, 124, observed);
    let sink = HeldAuditSink {
        observed,
        calls: Default::default(),
        miss_first: true,
        page_delay: Duration::ZERO,
    };
    let mut target = Box::pin(lookup_member_audit(&f.app, &sink, g1, &target));
    assert!(poll_once(&mut target).await.is_pending());
    tokio::time::advance(Duration::from_millis(250)).await;
    let mut other = Box::pin(lookup_member_audit(&f.app, &sink, g1, &other));
    assert!(poll_once(&mut other).await.is_pending());
    assert_eq!(sink.calls.load(Ordering::Relaxed), 2);
    assert_eq!(target.await.unwrap()["reason"], "fresh retry");
    assert_eq!(sink.calls.load(Ordering::Relaxed), 3);

    // 2. Waiter keeps its own deadline after the owner expires on a held GET.
    let g2 = GuildId::new(790);
    let owner = claims.observe(g2.get(), action, 124, observed);
    let waiter = claims.observe(g2.get(), action, 123, observed);
    let sink = HeldAuditSink {
        observed,
        calls: Default::default(),
        miss_first: false,
        page_delay: Duration::ZERO,
    };
    let mut owner = Box::pin(lookup_member_audit(&f.app, &sink, g2, &owner));
    assert!(poll_once(&mut owner).await.is_pending());
    tokio::time::advance(Duration::from_millis(100)).await;
    let mut waiter = Box::pin(lookup_member_audit(&f.app, &sink, g2, &waiter));
    assert!(poll_once(&mut waiter).await.is_pending());
    assert_eq!(
        sink.calls.load(Ordering::Relaxed),
        1,
        "waiter shares the held GET"
    );
    assert!(owner.await.is_none());
    assert_eq!(waiter.await.unwrap()["reason"], "fresh retry");
    assert_eq!(sink.calls.load(Ordering::Relaxed), 2);

    // 3. Waiter still has time for a fresh request when the owner stalls.
    let g3 = GuildId::new(791);
    let owner = claims.observe(g3.get(), action, 124, observed);
    let waiter = claims.observe(g3.get(), action, 123, observed);
    let sink = HeldAuditSink {
        observed,
        calls: Default::default(),
        miss_first: false,
        page_delay: Duration::from_millis(300),
    };
    let owner_finished = std::cell::Cell::new(false);
    let (owner, (waiter, finished_before_owner)) = tokio::join!(
        async {
            let result = lookup_member_audit(&f.app, &sink, g3, &owner).await;
            owner_finished.set(true);
            result
        },
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let result = lookup_member_audit(&f.app, &sink, g3, &waiter).await;
            (result, !owner_finished.get())
        },
    );
    assert!(owner.is_none());
    assert_eq!(
        waiter.expect("the waiter has time to receive its own page")["reason"],
        "fresh retry"
    );
    assert!(finished_before_owner, "the held request is still in flight");
    assert_eq!(sink.calls.load(Ordering::Relaxed), 2);
}

#[test]
fn member_audit_matching_window_uniqueness_and_fallback_identity() {
    let observed = AUDIT_FIXTURE_MS;
    for event in ["member_ban", "member_unban"] {
        let action = member_audit_action(event).unwrap();
        let mut logs = audit_fixture(
            action,
            123,
            observed,
            Some("[jmg:0123456789abcdef0123] actual reason"),
        );
        let vars = unclaimed_audit_vars(&logs, action, 123, observed).unwrap();
        assert_eq!(vars["actor"], "moderator (<@777>)");
        assert_eq!(vars["actor_id"], "777");
        assert_eq!(vars["reason"], "actual reason");
        assert!(unclaimed_audit_vars(&logs, action, 999, observed).is_none());
        assert!(
            unclaimed_audit_vars(&logs, Action::Member(MemberAction::Kick), 123, observed)
                .is_none()
        );
        assert!(unclaimed_audit_vars(&logs, action, 123, observed + 10_001).is_none());
        assert!(unclaimed_audit_vars(&logs, action, 123, observed - 3_001).is_none());
        logs.entries.push(logs.entries[0].clone());
        assert!(unclaimed_audit_vars(&logs, action, 123, observed).is_none());
    }
    let action = member_audit_action("member_ban").unwrap();
    let mut logs = audit_fixture(action, 123, observed, None);
    logs.users.clear();
    let vars = unclaimed_audit_vars(&logs, action, 123, observed).unwrap();
    assert_eq!(vars["actor"], "<@777>");
    assert_eq!(vars["reason"], "No reason provided");
}

struct AuditSink {
    sink: Sink,
    calls: std::sync::atomic::AtomicUsize,
    expected_guild: u64,
    missing_first: bool,
    always_empty: bool,
    stalled: bool,
    /// Audit entry time; `None` matches reports that take the current time.
    audit_ms: Option<i64>,
}
impl AuditSink {
    fn new(
        expected_guild: u64,
        missing_first: bool,
        always_empty: bool,
        stalled: bool,
        audit_ms: Option<i64>,
    ) -> Self {
        Self {
            sink: Sink::default(),
            calls: Default::default(),
            expected_guild,
            missing_first,
            always_empty,
            stalled,
            audit_ms,
        }
    }
}
#[serenity::async_trait]
impl LogDelivery for AuditSink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.sink.send(channel, message).await
    }
    async fn member_audit(&self, guild: GuildId, action: Action) -> anyhow::Result<AuditLogs> {
        assert_eq!(guild.get(), self.expected_guild);
        let call = self
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.stalled {
            std::future::pending::<()>().await;
        }
        let audit_ms = self
            .audit_ms
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
        let mut logs = audit_fixture(action, 123, audit_ms, Some("spam"));
        // Distinct calls in this fixture represent distinct mocked actions.
        // Repeated audit responses are modeled explicitly by RepeatedAuditSink.
        logs.entries[0].id = serenity::model::id::AuditLogEntryId::new(
            logs.entries[0].id.get() + ((call as u64 + 1) << 8),
        );
        if self.always_empty || (self.missing_first && call == 0) {
            logs.entries.clear();
        }
        Ok(logs)
    }
}

#[tokio::test(start_paused = true)]
async fn member_audit_eligibility_and_retry_recheck() {
    use std::sync::atomic::Ordering;

    let f = Fixture::with_timeout(4);
    let claims = &f.app.member_audits;
    let guild = GuildId::new(789);
    let action = member_audit_action("member_ban").unwrap();
    let observed = AUDIT_FIXTURE_MS;

    let superseded = claims.observe(guild.get(), action, 123, observed);
    let current = claims.observe(guild.get(), action, 123, observed + 6_000);
    let logs = audit_fixture(action, 123, observed + 6_000, Some("spam"));
    assert!(claims.claim(&current, &logs).is_some());
    let untracked = MemberAuditObservation {
        guild: guild.get(),
        target: 456,
        action,
        observed_ms: observed,
        observed_at: superseded.observed_at,
        generation: None,
    };
    let sink = AuditSink::new(789, false, false, false, None);
    for (label, observation) in [
        ("superseded", superseded),
        ("claimed", current),
        ("untracked", untracked),
    ] {
        assert!(
            lookup_member_audit(&f.app, &sink, guild, &observation)
                .await
                .is_none()
        );
        assert_eq!(sink.calls.load(Ordering::Relaxed), 0, "{label}");
    }

    let original = claims.observe(guild.get(), action, 789, observed);
    let retry_sink = AuditSink::new(789, true, false, false, None);
    let mut lookup = Box::pin(lookup_member_audit(&f.app, &retry_sink, guild, &original));
    assert!(poll_once(&mut lookup).await.is_pending());
    assert_eq!(retry_sink.calls.load(Ordering::Relaxed), 1);
    claims.observe(guild.get(), action, 789, observed + 6_000);
    assert!(lookup.await.is_none());
    assert_eq!(retry_sink.calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn member_audit_delivery_context_filters_reuses_and_fallbacks() {
    use std::sync::atomic::Ordering;

    let f = Fixture::with_timeout(10);
    let user_vars = || templates::user_vars(123, "username", "Display");

    // 1. Reports render audit context and apply actor filters.
    let g1 = GuildId::new(789);
    for event in ["member_ban", "member_unban"] {
        f.set_guild_log_channel(789, event, 456).await;
    }
    let sink = AuditSink::new(789, false, false, false, None);
    for event in ["member_ban", "member_unban"] {
        assert_eq!(
            emit_to(&f.app, &sink, g1, event, user_vars()).await,
            Delivery::Sent
        );
    }
    for (_, message) in sink.sink.messages.lock().iter() {
        let text = log_text(message);
        assert!(text.contains("moderator (<@777>)") && text.contains("**Reason:** spam"));
        assert!(!text.contains("{actor}"));
    }
    f.set_guild_filter(789, "member_ban", r#"{"users":["777"],"channels":[]}"#)
        .await;
    f.app.invalidate_configs();
    assert_eq!(
        emit_to(&f.app, &sink, g1, "member_ban", user_vars()).await,
        Delivery::Unconfigured
    );
    assert_eq!(sink.sink.messages.lock().len(), 2);

    // 2. Gateway ban reuses already-claimed audit for report (1 call total).
    let g2 = GuildId::new(790);
    f.set_guild_log_channel(790, "member_ban", 456).await;
    let sink = AuditSink::new(790, false, false, false, Some(AUDIT_FIXTURE_MS));
    let observation = f
        .app
        .member_audits
        .observe_event(790, 123, "member_ban", AUDIT_FIXTURE_MS)
        .unwrap();
    let context = lookup_member_audit(&f.app, &sink, g2, &observation)
        .await
        .unwrap();
    assert_eq!(
        (
            context["actor_id"].as_str(),
            context["actor_name"].as_str(),
            context["reason"].as_str()
        ),
        ("777", "moderator", "spam")
    );
    let mut vars = user_vars();
    vars.extend(context);
    assert_eq!(
        emit_to_observed(
            &f.app,
            &sink,
            g2,
            "member_ban",
            vars,
            Some(observation),
            Admission::Immediate
        )
        .await,
        Delivery::Sent
    );
    assert_eq!(sink.calls.load(Ordering::Relaxed), 1);
    assert!(log_text(&sink.sink.messages.lock()[0].1).contains("moderator (<@777>)"));

    // 3. Ban report returns late audit for its stored row.
    let g3 = GuildId::new(791);
    f.set_guild_log_channel(791, "member_ban", 456).await;
    let sink = AuditSink::new(791, false, false, false, Some(AUDIT_FIXTURE_MS));
    let observation = f
        .app
        .member_audits
        .observe_event(791, 123, "member_ban", AUDIT_FIXTURE_MS)
        .unwrap();
    let (delivery, audit) = emit_to_observed_with_audit(
        &f.app,
        &sink,
        g3,
        "member_ban",
        user_vars(),
        || true,
        AuditEmitOptions {
            observation: Some(observation),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(delivery, Delivery::Sent);
    let audit = audit.unwrap();
    assert_eq!(
        (audit["actor_id"].as_str(), audit["reason"].as_str()),
        ("777", "spam")
    );

    // 4. Inaccessible audit renders explicit fallback for both events.
    let g4 = GuildId::new(792);
    let plain_sink = Sink::default();
    for event in ["member_ban", "member_unban"] {
        f.set_guild_log_channel(792, event, 456).await;
        f.app.invalidate_configs();
        assert_eq!(
            emit_to(&f.app, &plain_sink, g4, event, user_vars()).await,
            Delivery::Sent
        );
    }
    for (_, message) in plain_sink.messages.lock().iter() {
        let text = log_text(message);
        assert!(
            text.contains("**Moderator:** unavailable") && text.contains("**Reason:** unavailable")
        );
        assert!(!text.contains("{actor}"));
    }

    // 5. Stalled audit still delivers fallback within report budget.
    let g5 = GuildId::new(793);
    f.set_guild_log_channel(793, "member_ban", 456).await;
    f.app.configs.get(&f.app.db, 793).await.unwrap();
    let stalled = AuditSink::new(793, false, false, true, None);
    tokio::time::pause();
    assert_eq!(
        emit_to(&f.app, &stalled, g5, "member_ban", user_vars()).await,
        Delivery::Sent
    );
    tokio::time::resume();
    assert_eq!(stalled.calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.app.log_delivery_slots.available_permits(), 1);

    // 6. Late audit is retried once configured, while disabled reports do not lookup.
    let g6 = GuildId::new(794);
    let late = AuditSink::new(794, true, false, false, Some(AUDIT_FIXTURE_MS));
    let now = audit_time(AUDIT_FIXTURE_MS);
    let mut vars = user_vars();
    vars.insert(
        "time".into(),
        (now - chrono::Duration::seconds(6)).to_rfc3339(),
    );
    assert_eq!(
        emit_to(&f.app, &late, g6, "member_ban", vars.clone()).await,
        Delivery::Unconfigured
    );
    assert_eq!(late.calls.load(Ordering::Relaxed), 0);
    f.set_guild_log_channel(794, "member_ban", 456).await;
    f.app.invalidate_configs();
    f.app.configs.get(&f.app.db, 794).await.unwrap();
    vars.insert("time".into(), now.to_rfc3339());
    tokio::time::pause();
    assert_eq!(
        emit_to(&f.app, &late, g6, "member_ban", vars).await,
        Delivery::Sent
    );
    tokio::time::resume();
    assert_eq!(late.calls.load(Ordering::Relaxed), 2);
    assert!(log_text(&late.sink.messages.lock()[0].1).contains("**Reason:** spam"));

    // 7. Empty audit lookup stops after three reads and sends fallback for both events.
    for (idx, event) in ["member_ban", "member_unban"].into_iter().enumerate() {
        let gid = 795 + idx as u64;
        let empty = AuditSink::new(gid, false, true, false, Some(1_700_000_000_000));
        f.set_guild_log_channel(gid as i64, event, 456).await;
        f.app.configs.get(&f.app.db, gid).await.unwrap();
        tokio::time::pause();
        let delivery = emit_to(
            &f.app,
            &empty,
            GuildId::new(gid),
            event,
            templates::user_vars(123, "user", "User"),
        )
        .await;
        tokio::time::resume();
        assert_eq!(delivery, Delivery::Sent, "{event}");
        assert_eq!(empty.calls.load(Ordering::Relaxed), 3, "{event}");
        let sent = empty.sink.messages.lock();
        assert_eq!(sent.len(), 1, "{event}");
        let report = log_text(&sent[0].1);
        assert!(
            report.contains("**Moderator:** unavailable")
                && report.contains("**Reason:** unavailable"),
            "{event}: {report}"
        );
    }
}

#[tokio::test]
async fn gateway_ban_persists_ownership_before_first_audit_request() {
    use serenity::client::EventHandler;

    let f = Fixture::with_timeout(6);
    f.app.activation.note_discord_connected();
    let enrollment = f.enroll(789, 100).await;
    let guild = GuildId::new(789);
    let user = test_user(123, "member");
    let (http, mut requests, server) = held_audit_proxy().await;
    let ctx = crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
        Arc::new(http),
        Arc::new(serenity::cache::Cache::new()),
    )
    .await;
    let handler = crate::handlers::Handler {
        app: Arc::clone(&f.app),
    };
    let mut ban = std::pin::pin!(handler.guild_ban_addition(ctx, guild, user));
    let (uri, reply) = tokio::select! {
        request = tokio::time::timeout(Duration::from_secs(10), requests.recv()) => {
            request.expect("gateway ban must reach audit lookup").unwrap()
        }
        _ = &mut ban => panic!("gateway ban finished before requesting audit context"),
    };
    let action = member_audit_action("member_ban").unwrap();
    assert_audit_request(&uri, guild, action);
    let observed_ms = f
        .app
        .db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT observed_at_ms FROM gateway_ban_deliveries
                 WHERE guild_id = 789 AND user_id = 123 AND kind = 'ban' AND applied = 1",
                (),
                |row| Ok(row.get(0)?),
            )
        })
        .await
        .expect("the first audit request must follow the durable ban write");
    let rows = f.list_bans(enrollment.clone()).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].moderator_id, None);
    reply
        .send(audit_fixture(action, 123, observed_ms, Some("spam")))
        .unwrap();

    ban.await;
    server.abort();
    let rows = f.list_bans(enrollment).await;
    assert_eq!(rows[0].moderator_id, Some(777));
    assert_eq!(rows[0].reason.as_deref(), Some("spam"));
}

#[derive(Clone, Copy)]
enum UnclaimableBanAudit {
    Fenced,
    Saturated,
    FullReceipts,
}

#[tokio::test]
async fn gateway_ban_handler_skips_unclaimable_audit_lookups() {
    use serenity::client::EventHandler;

    let core = CoreTemplate::new();
    for condition in [
        UnclaimableBanAudit::Fenced,
        UnclaimableBanAudit::Saturated,
        UnclaimableBanAudit::FullReceipts,
    ] {
        let f = Fixture::from_core(&core, 6);
        f.app.activation.note_discord_connected();
        let guild = GuildId::new(789);
        let enrollment = f.enroll(789, 100).await;
        let user = test_user(123, "member");
        let action = member_audit_action("member_ban").unwrap();
        let claims = &f.app.member_audits;
        claims.observe(guild.get(), action, user.id.get(), AUDIT_FIXTURE_MS);
        {
            let mut state = claims.inner.lock();
            let subject = state
                .subjects
                .get_mut(&(guild.get(), user.id.get(), action.num()))
                .unwrap();
            let observed_at = subject.at;
            match condition {
                UnclaimableBanAudit::Fenced => subject.uncertain_through = Some(i64::MAX),
                UnclaimableBanAudit::Saturated => {
                    state.saturated_until = Some(observed_at + MEMBER_AUDIT_KEEP);
                }
                UnclaimableBanAudit::FullReceipts => {
                    state.claimed.extend(
                        (1..=MEMBER_AUDIT_LIMIT as u64).map(|id| ((guild.get(), id), observed_at)),
                    );
                }
            }
        }

        let (http, mut requests, server) = held_audit_proxy().await;
        let ctx = crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
            Arc::new(http),
            Arc::new(serenity::cache::Cache::new()),
        )
        .await;
        let handler = crate::handlers::Handler {
            app: Arc::clone(&f.app),
        };
        let request = tokio::select! {
            biased;
            request = requests.recv() => Some(request.expect("audit proxy stopped")),
            () = handler.guild_ban_addition(ctx, guild, user) => requests.try_recv().ok(),
        };
        server.abort();
        let _ = server.await;
        assert!(
            request.is_none(),
            "unclaimable gateway ban fetched audit logs: {:?}",
            request.map(|(uri, _)| uri)
        );
        let rows = f.list_bans(enrollment).await;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].active);
        assert_eq!(rows[0].moderator_id, None);
    }
}

#[tokio::test]
async fn gateway_ban_audit_sequences_respect_ambiguity_and_retry_windows() {
    let f = Fixture::with_timeout(4);
    for (idx, (reports, owned_by_bot, first_match)) in [
        (false, false, 0),
        (true, false, 0),
        (false, false, 3),
        (false, true, 3),
        (true, false, 3),
        (true, true, 6),
    ]
    .into_iter()
    .enumerate()
    {
        check_gateway_ban_audit_sequence(&f, 789 + idx as i64, reports, owned_by_bot, first_match)
            .await;
    }
}

async fn check_gateway_ban_audit_sequence(
    f: &Fixture,
    guild_id: i64,
    reports: bool,
    owned_by_bot: bool,
    first_match: usize,
) {
    use crate::handlers::{finish_gateway_ban, gateway_ban_audit_permit};
    use serenity::model::id::UserId;

    let fully_fenced = first_match == 0;
    let guild = GuildId::new(guild_id as u64);
    let user = test_user(123, "member");
    let enrollment = f.enroll(guild_id, 100).await;
    if reports {
        f.set_guild_log_channel(guild_id, "member_ban", 456).await;
    }
    f.app.configs.get(&f.app.db, guild.get()).await.unwrap();
    let observed_ms = AUDIT_FIXTURE_MS;
    let finish = async |sink: &RepeatedAuditSink, ms, observation, write| {
        let mut extra = if let Some(_permit) = gateway_ban_audit_permit(&f.app, &observation) {
            lookup_member_audit(&f.app, sink, guild, &observation)
                .await
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        extra.insert("time".into(), audit_time(ms).to_rfc3339());
        finish_gateway_ban(
            &f.app,
            sink,
            guild,
            &user,
            extra,
            Some(observation),
            Some((enrollment.clone(), write)),
        )
        .await;
    };
    let action = member_audit_action("member_ban").unwrap();
    let claims = &f.app.member_audits;
    let record = |ms, bot, already_banned| {
        let enrollment = enrollment.clone();
        let db = &f.app.db;
        async move {
            db::record_gateway_ban(
                db,
                Some(enrollment),
                db::GatewayBanInput {
                    user_id: 123,
                    user_name: Some("member"),
                    user_display_name: None,
                    occurred_at: Some(&audit_time(ms).to_rfc3339()),
                    owned_by_bot: bot,
                    operation_id: None,
                    member_was_banned: already_banned,
                },
            )
            .await
        }
    };
    if !owned_by_bot {
        assert!(matches!(
            record(observed_ms, false, false).await.unwrap(),
            db::GatewayBanWrite::Recorded { .. }
        ));
    }
    if fully_fenced {
        claims.observe(guild.get(), action, 123, observed_ms);
    }
    let first = claims.observe(guild.get(), action, 123, observed_ms);
    let first_write = record(observed_ms, owned_by_bot, true).await.unwrap();
    assert!(matches!(
        (owned_by_bot, first_write),
        (true, db::GatewayBanWrite::OwnedByBot { .. })
            | (false, db::GatewayBanWrite::Existing { .. })
    ));
    let old_ms = if fully_fenced {
        observed_ms + 3_000
    } else {
        observed_ms
    };
    let old_page = || audit_fixture(action, 123, old_ms, Some("earlier ban"));
    let first_pages = if fully_fenced {
        (0..6).map(|_| old_page()).collect()
    } else {
        let mut pages = std::collections::VecDeque::new();
        for _ in 1..first_match {
            let mut empty = old_page();
            empty.entries.clear();
            pages.push_back(empty);
        }
        pages.push_back(old_page());
        pages
    };
    let first_sink = RepeatedAuditSink::new(first_pages, false);
    tokio::time::pause();
    finish(&first_sink, observed_ms, first, first_write).await;
    tokio::time::resume();
    assert_eq!(
        first_sink.reads.load(std::sync::atomic::Ordering::Relaxed),
        if fully_fenced {
            3 * usize::from(reports)
        } else {
            first_match
        }
    );
    let (actor, reason) = if fully_fenced {
        ("unavailable", "unavailable")
    } else {
        ("moderator (<@777>)", "earlier ban")
    };
    assert_ban_reports(&first_sink, reports, actor, reason);

    let before = f.list_bans(enrollment.clone()).await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].moderator_id, None);
    db::mark_enrolled_unbanned(&f.app.db, Some(enrollment.clone()), 123)
        .await
        .unwrap();
    claims.observe_event(guild.get(), 123, "member_unban", observed_ms);
    let rebanned_ms = observed_ms + 1;
    let rebanned = claims.observe(guild.get(), action, 123, rebanned_ms);
    let reban_write = record(rebanned_ms, false, false).await.unwrap();
    assert!(matches!(reban_write, db::GatewayBanWrite::Recorded { .. }));

    let new_ms = if fully_fenced {
        old_ms + 1
    } else {
        rebanned_ms
    };
    let mut new = audit_fixture(action, 123, new_ms, Some("new ban"));
    new.entries[0].user_id = UserId::new(888);
    new.entries.extend(old_page().entries);
    let reban_match = if first_match == 6 { 6 } else { 2 };
    let reban_sink = RepeatedAuditSink::new(
        (1..reban_match)
            .map(|_| old_page())
            .chain(std::iter::once(new)),
        false,
    );
    tokio::time::pause();
    finish(&reban_sink, rebanned_ms, rebanned, reban_write).await;
    tokio::time::resume();
    assert_eq!(
        reban_sink.reads.load(std::sync::atomic::Ordering::Relaxed),
        reban_match
    );
    assert_ban_reports(&reban_sink, reports, "<@888>", "new ban");

    let rows = f.list_bans(enrollment).await;
    assert_eq!(rows.len(), 2);
    let active = rows.iter().find(|row| row.active).unwrap();
    assert_eq!(
        (active.moderator_id, active.reason.as_deref()),
        (Some(888), Some("new ban"))
    );
    let inactive = rows.iter().find(|row| !row.active).unwrap();
    assert_eq!(
        (inactive.id, inactive.moderator_id, &inactive.reason),
        (before[0].id, before[0].moderator_id, &before[0].reason)
    );
}

fn assert_ban_reports(sink: &RepeatedAuditSink, reports: bool, actor: &str, reason: &str) {
    let messages = sink.sink.messages.lock();
    assert_eq!(messages.len(), usize::from(reports));
    if let Some((_, message)) = messages.first() {
        let text = log_text(message);
        assert!(text.contains(&format!("**Moderator:** {actor}")), "{text}");
        assert!(text.contains(&format!("**Reason:** {reason}")), "{text}");
    }
}

#[test]
fn member_leave_and_deferred_departure_vars() {
    let observed = audit_time(AUDIT_FIXTURE_MS);
    let joined = join_timestamp(observed.timestamp() - 90_060);
    let vars = member_join_vars(Some(joined), observed);
    assert_eq!(vars["duration"], "1d 1h 1m");
    assert_eq!(vars["joined"], joined.to_string());
    let text = templates::render(default_template("member_leave"), &vars);
    assert!(text.contains("**Time in server:** `1d 1h 1m`"));
    assert_eq!(member_join_vars(None, observed)["duration"], "Unavailable");
    assert_eq!(member_join_vars(None, observed)["joined"], "Unavailable");

    let joined_at_ms = 1_790_000_000_000;
    let departed_at_ms = joined_at_ms + 3_600_000;
    let departure = db::guild_data::MemberDeparture {
        user_id: 9007199254740993,
        joined_at_ms: Some(joined_at_ms),
        departed_at_ms,
        completed_stay_ms: Some(3_600_000),
    };
    let profile = db::guild_data::MemberProfile {
        user_id: departure.user_id.to_string(),
        display_name: "Saved nickname".into(),
        username: Some("saved_user".into()),
        global_name: None,
        nickname: Some("Saved nickname".into()),
        is_current: false,
        is_banned: false,
        ever_banned: false,
        current_ban_reason: None,
        joined_at_ms: Some(joined_at_ms),
        departed_at_ms: Some(departed_at_ms),
        observed_at_ms: departed_at_ms,
        revision: 2,
    };
    let vars = verified_member_departure_vars(&departure, Some(&profile)).unwrap();
    assert_eq!(vars["user"], "Saved nickname");
    assert_eq!(vars["username"], "saved_user");
    assert_eq!(vars["duration"], "1h");
    assert_eq!(vars["joined"], "2026-09-21T14:13:20+00:00");
    assert_eq!(vars["time"], "2026-09-21T15:13:20+00:00");
    let fallback = verified_member_departure_vars(&departure, None).unwrap();
    assert_eq!(fallback["user"], departure.user_id.to_string());
    assert_eq!(fallback["duration"], "1h");
}

#[test]
fn member_join_context_scoping_expiry_refresh_and_eviction() {
    let cache = MemberJoinContext::default();
    let joined = join_timestamp(1_760_000_000);
    cache.remember(1, 2, Some(joined));
    let seen = cache.inner.lock().by_member[&(1, 2)].1;
    cache.remember(1, 2, None);
    assert_eq!(cache.inner.lock().by_member[&(1, 2)].1, seen);
    assert_eq!(cache.take(2, 2), None);
    assert_eq!(cache.take(1, 2), Some(joined));
    assert_eq!(cache.take(1, 2), None);
    {
        let mut entries = cache.inner.lock();
        let expired = seen - MEMBER_JOINS_KEEP;
        entries.remember((1, 2), joined, expired);
        entries.remember((1, 3), joined, expired);
    }
    assert_eq!(cache.take(1, 2), None);
    cache.remember(2, 2, Some(joined));
    {
        let entries = cache.inner.lock();
        assert_eq!((entries.by_member.len(), entries.by_age.len()), (1, 1));
        assert!(!entries.by_member.contains_key(&(1, 3)));
    }

    let cache = MemberJoinContext::default();
    let refreshed = join_timestamp(1_759_999_940);
    let per_guild = MEMBER_JOINS_LIMIT / 2;
    cache.remember(1, 0, Some(joined));
    {
        let mut entries = cache.inner.lock();
        let start = entries.by_member[&(1, 0)].1 - Duration::from_secs(1);
        for user in 0..MEMBER_JOINS_LIMIT {
            let guild = if user < per_guild { 1 } else { 2 };
            let seen = start + Duration::from_micros(user as u64);
            entries.remember((guild, user as u64), joined, seen);
        }
    }
    for _ in 0..MEMBER_JOINS_LIMIT {
        cache.remember(1, 0, Some(refreshed));
    }
    cache.remember(1, MEMBER_JOINS_LIMIT as u64, Some(joined));
    {
        let entries = cache.inner.lock();
        assert_eq!(
            (entries.by_member.len(), entries.by_age.len()),
            (MEMBER_JOINS_LIMIT, MEMBER_JOINS_LIMIT)
        );
    }
    assert_eq!(cache.take(1, 1), None);
    assert_eq!(cache.take(1, 0), Some(refreshed));
    cache.clear_guild(1);
    assert_eq!(cache.take(1, 2), None);
    assert_eq!(cache.take(2, per_guild as u64), Some(joined));
    let entries = cache.inner.lock();
    assert_eq!(
        (entries.by_member.len(), entries.by_age.len()),
        (per_guild - 1, per_guild - 1)
    );
}

fn unclaimed_audit_vars(
    logs: &AuditLogs,
    action: Action,
    target: u64,
    observed_ms: i64,
) -> Option<BTreeMap<String, String>> {
    super::member_audit_vars(logs, action, target, observed_ms, |_| false).map(|(_, vars)| vars)
}

struct RepeatedAuditSink {
    reads: std::sync::atomic::AtomicUsize,
    sink: Sink,
    responses: Mutex<std::collections::VecDeque<AuditLogs>>,
    fail_first_send: bool,
    sends: std::sync::atomic::AtomicUsize,
}
impl RepeatedAuditSink {
    fn new(responses: impl IntoIterator<Item = AuditLogs>, fail_first_send: bool) -> Self {
        Self {
            reads: Default::default(),
            sink: Sink::default(),
            responses: Mutex::new(responses.into_iter().collect()),
            fail_first_send,
            sends: Default::default(),
        }
    }
}
#[serenity::async_trait]
impl LogDelivery for RepeatedAuditSink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        if self
            .sends
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            == 0
            && self.fail_first_send
        {
            anyhow::bail!("fixture delivery failed");
        }
        self.sink.send(channel, message).await
    }
    async fn member_audit(&self, _: GuildId, _: Action) -> anyhow::Result<AuditLogs> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.responses
            .lock()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no response"))
    }
}

fn current_audit_with_old(action: Action, old: &AuditLogs, now_ms: i64) -> AuditLogs {
    let mut current = audit_fixture(action, 123, now_ms, Some("current action"));
    current.entries[0].user_id = serenity::model::id::UserId::new(888);
    current.entries.push(old.entries[0].clone());
    current
}

fn assert_current_audit_message(sink: &RepeatedAuditSink, context: &str) {
    let messages = sink.sink.messages.lock();
    let last = log_text(&messages.last().unwrap().1);
    assert!(
        last.contains("**Moderator:** <@888>") && last.contains("**Reason:** current action"),
        "{context}: {last}"
    );
    assert!(!last.contains("previous action"), "{context}: {last}");
    assert!(sink.responses.lock().is_empty(), "{context}");
}

#[tokio::test]
async fn repeated_actions_never_reuse_audit_after_sent_filtered_or_failed_report() {
    let f = Fixture::with_timeout(4);
    let mut gid = 789u64;
    for event in ["member_ban", "member_unban"] {
        let action = member_audit_action(event).unwrap();
        for previous in [Delivery::Sent, Delivery::Unconfigured, Delivery::Failed] {
            let guild = GuildId::new(gid);
            gid += 1;
            f.set_guild_log_channel(guild.get() as i64, event, 456)
                .await;
            if previous == Delivery::Unconfigured {
                f.set_guild_filter(
                    guild.get() as i64,
                    event,
                    r#"{"users":["777"],"channels":[]}"#,
                )
                .await;
            }
            let now = AUDIT_FIXTURE_MS;
            let old = || audit_fixture(action, 123, now - 4_000, Some("previous action"));
            let current = current_audit_with_old(action, &old(), now);
            let sink =
                RepeatedAuditSink::new([old(), old(), current], previous == Delivery::Failed);
            let mut vars = templates::user_vars(123, "username", "Display");
            vars.insert("time".into(), audit_time(now).to_rfc3339());
            f.app.configs.get(&f.app.db, guild.get()).await.unwrap();
            tokio::time::pause();
            let first = emit_to(&f.app, &sink, guild, event, vars.clone()).await;
            let second = emit_to(&f.app, &sink, guild, event, vars).await;
            tokio::time::resume();
            assert_eq!((first, second), (previous, Delivery::Sent));
            assert_current_audit_message(&sink, event);
        }
    }
}

struct UnavailableAuditSink {
    mode: &'static str,
    observed: i64,
}
#[serenity::async_trait]
impl LogDelivery for UnavailableAuditSink {
    async fn send(&self, _: ChannelId, _: CreateMessage) -> anyhow::Result<()> {
        Ok(())
    }
    async fn member_audit(&self, _: GuildId, action: Action) -> anyhow::Result<AuditLogs> {
        match self.mode {
            "error" => anyhow::bail!("audit unavailable"),
            "stalled" => std::future::pending::<()>().await,
            "disabled" | "filtered" | "dropped" => panic!("skipped report queried audit"),
            _ => {}
        }
        let mut logs = audit_fixture(action, 123, self.observed, Some("previous action"));
        if self.mode == "ambiguous" {
            logs.entries.push(logs.entries[0].clone());
        } else {
            logs.entries.clear();
        }
        Ok(logs)
    }
}

#[tokio::test]
async fn delayed_audit_after_unknown_or_skipped_report_cannot_explain_repeat_action() {
    async fn emit_paused(
        f: &Fixture,
        guild: GuildId,
        sink: &impl LogDelivery,
        event: &str,
        vars: BTreeMap<String, String>,
    ) -> Delivery {
        f.app.configs.get(&f.app.db, guild.get()).await.unwrap();
        tokio::time::pause();
        let delivery = emit_to(&f.app, sink, guild, event, vars).await;
        tokio::time::resume();
        delivery
    }

    let f = Fixture::with_timeout(4);
    let mut gid = 789u64;
    for event in ["member_ban", "member_unban"] {
        let action = member_audit_action(event).unwrap();
        for mode in [
            "empty",
            "error",
            "stalled",
            "ambiguous",
            "disabled",
            "filtered",
            "dropped",
        ] {
            let guild = GuildId::new(gid);
            gid += 1;
            if mode != "disabled" {
                f.set_guild_log_channel(guild.get() as i64, event, 456)
                    .await;
            }
            if mode == "filtered" {
                f.set_guild_filter(
                    guild.get() as i64,
                    event,
                    r#"{"users":["123"],"channels":[]}"#,
                )
                .await;
            }
            let now = audit_time(AUDIT_FIXTURE_MS);
            let prior = now - chrono::Duration::seconds(6);
            let mut vars = templates::user_vars(123, "username", "Display");
            vars.insert("time".into(), prior.to_rfc3339());
            let permit = if mode == "dropped" {
                Some(f.app.log_delivery_slots.acquire().await.unwrap())
            } else {
                None
            };
            let delivery = emit_paused(
                &f,
                guild,
                &UnavailableAuditSink {
                    mode,
                    observed: prior.timestamp_millis(),
                },
                event,
                vars.clone(),
            )
            .await;
            drop(permit);
            assert_eq!(
                delivery,
                match mode {
                    "disabled" | "filtered" => Delivery::Unconfigured,
                    "dropped" => Delivery::Dropped,
                    _ => Delivery::Sent,
                },
                "{event}/{mode}"
            );
            f.set_guild_log_channel(guild.get() as i64, event, 456)
                .await;
            f.exec_sql("DELETE FROM log_filters;").await;
            f.app.invalidate_configs();
            let old = audit_fixture(
                action,
                123,
                prior.timestamp_millis(),
                Some("previous action"),
            );
            let current = current_audit_with_old(action, &old, now.timestamp_millis());
            let sink = RepeatedAuditSink::new([old, current], false);
            vars.insert("time".into(), now.to_rfc3339());
            assert_eq!(
                emit_paused(&f, guild, &sink, event, vars).await,
                Delivery::Sent
            );
            assert_current_audit_message(&sink, &format!("{event}/{mode}"));
        }
    }
}

#[test]
fn member_audit_claims_capacity_pruning_saturation_and_overlap_fencing() {
    let action = member_audit_action("member_ban").unwrap();
    let now = AUDIT_FIXTURE_MS;

    // 1. Scoped, atomic, bounded without live eviction.
    let claims = MemberAuditClaims::default();
    let logs = audit_fixture(action, 123, now, None);
    let first = claims.observe(1, action, 123, now);
    assert!(claims.claim(&first, &logs).is_some());
    assert!(claims.claim(&first, &logs).is_none());
    let other_guild = claims.observe(2, action, 123, now);
    assert!(claims.claim(&other_guild, &logs).is_some());
    {
        let mut state = claims.inner.lock();
        let live = *state.claimed.back().unwrap().1;
        for id in 0..MEMBER_AUDIT_LIMIT as u64 - 2 {
            state.claimed.insert((3, id), live);
        }
        assert_eq!(state.claimed.len(), MEMBER_AUDIT_LIMIT);
    }
    let full = claims.observe(4, action, 123, now);
    assert!(!claims.can_claim(&full));
    assert!(claims.claim(&full, &logs).is_none());
    assert!(claims.claim(&first, &logs).is_none());
    *claims.inner.lock().claimed.values_mut().next().unwrap() -= MEMBER_AUDIT_KEEP;
    assert!(claims.can_claim(&full));
    assert!(claims.claim(&full, &logs).is_some());
    assert_eq!(claims.inner.lock().claimed.len(), MEMBER_AUDIT_LIMIT);

    // 2. Prune preserves a refreshed observation while removing expired ones.
    let claims = MemberAuditClaims::default();
    let first = claims.observe(1, action, 10, now);
    let other = claims.observe(1, action, 20, now);
    let refreshed = claims.observe(1, action, 10, now + 1);
    claims
        .inner
        .lock()
        .subjects
        .get_mut(&(1, 20, action.num()))
        .unwrap()
        .at -= MEMBER_AUDIT_KEEP;
    claims.prune();
    assert!(!claims.can_claim(&first) && !claims.can_claim(&other));
    assert!(claims.can_claim(&refreshed));
    assert_eq!(claims.inner.lock().subjects.len(), 1);

    // 3. Untracked overflow saturates attribution without evicting uncertainty.
    let claims = MemberAuditClaims::default();
    let first = claims.observe(1, action, 1, now);
    for target in 2..=MEMBER_AUDIT_LIMIT as u64 {
        claims.observe(1, action, target, now);
    }
    let overflow = claims.observe(1, action, MEMBER_AUDIT_LIMIT as u64 + 1, now);
    assert!(overflow.generation.is_none());
    let logs = audit_fixture(action, 1, now, None);
    assert!(claims.claim(&first, &logs).is_none());
    assert_eq!(claims.inner.lock().subjects.len(), MEMBER_AUDIT_LIMIT);
    {
        let mut state = claims.inner.lock();
        for subject in state.subjects.values_mut() {
            subject.at -= MEMBER_AUDIT_KEEP;
        }
        let saturated_until = state
            .saturated_until
            .expect("the untracked observation saturates attribution");
        state.saturated_until = Some(saturated_until - MEMBER_AUDIT_KEEP - Duration::from_secs(1));
    }
    assert!(claims.claim(&first, &logs).is_none());
    let fresh = claims.observe(1, action, 1, now);
    assert!(claims.claim(&fresh, &logs).is_some());
    assert_eq!(claims.inner.lock().subjects.len(), 1);

    // 4. Unresolved observations fence old handlers and overlapping audit windows.
    for event in ["member_ban", "member_unban"] {
        let claims = MemberAuditClaims::default();
        let action = member_audit_action(event).unwrap();
        let previous = claims.observe(1, action, 123, now - 6_000);
        let current = claims.observe(1, action, 123, now);
        let old_logs = audit_fixture(action, 123, now - 6_000, None);
        assert!(claims.claim(&previous, &old_logs).is_none());
        assert!(claims.claim(&current, &old_logs).is_none());
        let overlap = audit_fixture(action, 123, now - 3_000, None);
        assert!(claims.claim(&current, &overlap).is_none());
        assert!(
            claims
                .claim(&current, &audit_fixture(action, 123, now, None))
                .is_some()
        );
        let next = claims.observe(1, action, 123, now + 1_000);
        assert!(claims.claim(&next, &overlap).is_none());
        let other_target = claims.observe(1, action, 456, now);
        assert!(
            claims
                .claim(
                    &other_target,
                    &audit_fixture(action, 456, now - 3_000, None)
                )
                .is_some()
        );
        let other_guild = claims.observe(2, action, 123, now);
        assert!(claims.claim(&other_guild, &overlap).is_some());
        let other_action = member_audit_action(if event == "member_ban" {
            "member_unban"
        } else {
            "member_ban"
        })
        .unwrap();
        let other = claims.observe(1, other_action, 123, now);
        assert!(
            claims
                .claim(&other, &audit_fixture(other_action, 123, now - 3_000, None))
                .is_some()
        );
    }
}

#[tokio::test]
async fn readable_leave_preview_and_supplied_edit_timestamp_reach_discord() {
    let f = Fixture::new();
    for event in ["member_leave", "message_edit"] {
        f.set_log_channel(event, 456).await;
    }
    let sink = Sink::default();
    let observed = chrono::DateTime::parse_from_rfc3339("2026-09-22T18:02:22.758612736+00:00")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let mut vars = templates::user_vars(553144871846805504, "elgringo1092", "elgringo1092");
    vars.extend(member_join_vars(None, observed));
    assert_eq!(
        emit_to(&f.app, &sink, GuildId::new(789), "member_leave", vars).await,
        Delivery::Sent
    );
    let event = edited_at(
        serde_json::json!({"content":"updated text"}),
        "2026-09-22T18:02:22.758Z",
    );
    let report = edit_report(&event, None).unwrap();
    assert_eq!(
        emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await,
        Delivery::Sent
    );
    let cfg = f.app.configs.get(&f.app.db, 789).await.unwrap();
    let messages = sink.messages.lock();
    assert_eq!(
        log_text(&messages[0].1),
        "Member left\n\n**User:** elgringo1092 · <@553144871846805504> (`553144871846805504`)\n**User ID:** `553144871846805504`\n**Time in server:** `Unavailable`\n**Joined at:** `Unavailable`\n**Left at:** `Sep 22, 2026 • 18:02:22 UTC`"
    );
    assert!(log_text(&messages[1].1).contains("**Time:** `Sep 22, 2026 • 18:02:22 UTC`"));
    assert_eq!(cfg.find_command("status").unwrap().name, "stats");
    assert!(std::ptr::eq(
        cfg.find_command("stats").unwrap(),
        cfg.find_command("STATUS").unwrap()
    ));
}

fn proving_digests(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{n:064x}")).collect()
}

/// Independent of `bound_proving_hash_list`: same phrase, measured in UTF-16 units.
fn whole_hash_notice(digests: &[String], budget: usize) -> String {
    let total = digests.len();
    for shown in (0..total).rev() {
        let omitted = total - shown;
        let text = if shown == 0 {
            format!("and {omitted} more")
        } else {
            format!("sha256 {} and {omitted} more", digests[..shown].join(","))
        };
        if text.encode_utf16().count() <= budget {
            return text;
        }
    }
    String::new()
}

fn assert_whole_digests(text: &str) {
    let Some(rest) = text.strip_prefix("sha256 ") else {
        return;
    };
    let hash_section = rest
        .split(" and ")
        .next()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .trim();
    if hash_section.is_empty() {
        return;
    }
    for token in hash_section.split(',') {
        assert_eq!(token.len(), 64, "partial digest in {text}");
        assert!(
            token.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "partial digest in {text}"
        );
    }
}

#[test]
fn automod_templates_and_embed_preserve_whole_proving_hashes_within_budget() {
    use crate::image_spam::image_notice_evidence;

    // 1. Default template preserves proving hash from image_notice_evidence under 2000 UTF-16.
    let snowflake = |n: u64| 1_000_000_000_000_000_000u64 + n;
    let messages: Vec<_> = (0..16)
        .map(|i| (snowflake(i * 2), snowflake(i * 2 + 1)))
        .collect();
    let proving = vec![[0xcd_u8; 32]];
    let hash_hex = "cd".repeat(32);
    let evidence = image_notice_evidence(&messages, &proving);
    let delete_notes = messages
        .iter()
        .map(|(channel, message)| format!("{channel}/{message} Succeeded"))
        .collect::<Vec<_>>()
        .join("; ");
    let mut vars = vars_map(&[
        ("rule", "Exact image spam"),
        ("mention", &format!("<@{}>", snowflake(99))),
        ("user_id", &snowflake(99).to_string()),
        ("source_channel_id", &snowflake(0).to_string()),
        ("channel", &format!("<#{}>", snowflake(0))),
        ("action", "delete matched messages; ban Succeeded"),
        (
            "reason",
            "Verified identical image bytes: at least 2 common distinct images across 3 channels in 1m",
        ),
        ("content", &format!("{evidence}; {delete_notes}")),
        ("time", "2026-10-09T00:00:00+00:00"),
    ]);
    let rendered = render_log_template("automod", default_template("automod"), &mut vars);
    assert!(rendered.contains(&hash_hex) && rendered.encode_utf16().count() <= 2000);

    // 2. Oversized hash set (with and without tail) renders whole hashes + omitted count.
    let digests = proving_digests(40);
    let expected = format!("sha256 {} and 10 more", digests[..30].join(","));
    assert_eq!(expected.encode_utf16().count(), 1968);
    assert!(
        format!("sha256 {} and 9 more", digests[..31].join(","))
            .encode_utf16()
            .count()
            > 2000
    );
    assert_eq!(whole_hash_notice(&digests, 2000), expected);
    for content in [
        format!("sha256 {}", digests.join(",")),
        format!("sha256 {}; channel 9, message 8", digests.join(",")),
    ] {
        let mut vars = vars_map(&[("content", &content)]);
        let rendered = render_log_template("automod", "{content}", &mut vars);
        assert_eq!(rendered, expected);
        assert!(rendered.encode_utf16().count() <= 2000 && !rendered.contains('…'));
        assert!(!rendered.contains("channel"));
        assert_whole_digests(&rendered);
    }

    // 3. Custom template keeps large match hashes within its remaining substitution budget.
    let custom_tpl = "**Rule:** {rule}\n**Evidence:** {content}\n**Action:** {action}";
    assert_ne!(custom_tpl, default_template("automod"));
    let locations = (0..16)
        .map(|i| format!("channel {i}, message {}", i + 100))
        .collect::<Vec<_>>()
        .join("; ");
    let mut vars = vars_map(&[
        ("rule", "Exact image spam"),
        ("action", "log only"),
        (
            "content",
            &format!("sha256 {}; {locations}", digests.join(",")),
        ),
    ]);
    let budget = templates::substitution_budget(custom_tpl, &vars, "content", 2000);
    let expected_content = whole_hash_notice(&digests, budget);
    assert!(
        expected_content.starts_with("sha256 ")
            && expected_content.contains(" and ")
            && !expected_content.contains("channel")
    );
    let mut expected_vars = vars.clone();
    expected_vars.insert("content".into(), expected_content);
    let rendered = render_log_template("automod", custom_tpl, &mut vars);
    assert_eq!(rendered, templates::render(custom_tpl, &expected_vars));
    assert!(rendered.encode_utf16().count() <= 2000 && !rendered.contains('…'));
    assert!(
        rendered.contains("**Action:** log only")
            && rendered.contains(&format!("{:064x}", 0))
            && !rendered.contains("channel 0")
    );

    // 4. Repeated `{content}` token splits budget and keeps each hash copy whole.
    let rep_tpl = "{content}\n{content}";
    let mut vars = vars_map(&[("content", &format!("sha256 {}", digests.join(",")))]);
    let budget = templates::substitution_budget(rep_tpl, &vars, "content", 2000) / 2;
    let expected_copy = whole_hash_notice(&digests, budget);
    let rendered = render_log_template("automod", rep_tpl, &mut vars);
    assert_eq!(rendered, format!("{expected_copy}\n{expected_copy}"));
    assert!(rendered.encode_utf16().count() <= 2000 && !rendered.contains('…'));

    // 5. Repeated `{content}` with zero tail budget still keeps whole digests without clipping hashes.
    let four = proving_digests(4);
    let hashes = format!("sha256 {}", four.join(","));
    let per_copy = hashes.encode_utf16().count() + 2 + 7;
    assert_eq!(per_copy, 275);
    let tpl = format!(
        "{}{{content}}\n{{content}}",
        "x".repeat(2000 - per_copy * 2 - 1)
    );
    let mut vars = vars_map(&[("content", &format!("{hashes}; channel 9, message 8"))]);
    assert_eq!(
        templates::substitution_budget(&tpl, &vars, "content", 2000) / 2,
        per_copy
    );
    let rendered = render_log_template("automod", &tpl, &mut vars);
    assert!(
        rendered.encode_utf16().count() <= 2000
            && vars["content"].encode_utf16().count() <= per_copy
    );
    assert_eq!(rendered.matches(four[3].as_str()).count(), 2, "{rendered}");
    assert_whole_digests(&vars["content"]);
    assert!(!rendered.contains('…'));

    // 6. Shipped automod embed keeps whole proving hashes inside the 1024-unit field limit.
    let mut vars = vars_map(&[("content", &format!("sha256 {}", digests.join(",")))]);
    let tpl = default_template("automod");
    let _ = render_log_template("automod", tpl, &mut vars);
    let payload = serde_json::to_value(log_message("automod", tpl, &vars)).unwrap();
    let content = payload["embeds"][0]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "🧾 Evidence")
        .unwrap()["value"]
        .as_str()
        .unwrap();
    assert!(content.encode_utf16().count() <= 1024);
    assert_whole_digests(content);
    assert_eq!(content, whole_hash_notice(&digests, 1024));
    assert!(content.ends_with("and 25 more") && !content.contains('…'));
}

#[test]
fn automod_content_bound_stays_within_budget_across_sizes() {
    for budget in [
        0, 1, 8, 18, 19, 70, 265, 266, 268, 274, 275, 286, 287, 400, 2000,
    ] {
        for count in [0, 1, 2, 4, 8] {
            for tail_len in [0, 1, 8, 40] {
                let content = if count == 0 {
                    "y".repeat(tail_len.max(1))
                } else {
                    let hashes = format!("sha256 {}", proving_digests(count).join(","));
                    if tail_len == 0 {
                        hashes
                    } else {
                        format!("{hashes}; {}", "y".repeat(tail_len))
                    }
                };
                let mut vars = vars_map(&[("content", &content)]);
                bound_automod_content_var("{content}", &mut vars, budget);
                let bounded = &vars["content"];
                assert!(
                    bounded.encode_utf16().count() <= budget,
                    "budget {budget} hashes {count} tail {tail_len} got {}",
                    bounded.encode_utf16().count()
                );
                assert_whole_digests(bounded);
            }
        }
    }
}

async fn discord_status_proxy(
    status: u16,
    code: isize,
) -> (
    serenity::http::Http,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let server = tokio::spawn(async move {
        let body = format!(r#"{{"code":{code},"message":"fixture"}}"#);
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_proxied_request(&mut stream).await.is_none() {
                continue;
            }
            counter.fetch_add(1, Ordering::SeqCst);
            write_proxy_reply(&mut stream, status, "Error", &body).await;
        }
    });
    (proxy_http(address, true), calls, server)
}

struct ProxyLogSink {
    http: serenity::http::Http,
}

#[serenity::async_trait]
impl LogDelivery for ProxyLogSink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        channel.send_message(&self.http, message).await?;
        Ok(())
    }
}

#[tokio::test]
async fn log_channel_permanent_and_transient_http_failures() {
    use std::sync::atomic::Ordering;
    let f = Fixture::new();
    f.set_log_channel("message_delete", 456).await;

    // Permanent 404/10003 blocks second delivery until config invalidation.
    let (http, calls, server) = discord_status_proxy(404, 10003).await;
    let sink = ProxyLogSink { http };
    assert_eq!(f.emit(&sink, "message_delete").await, Delivery::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.emit(&sink, "message_delete").await, Delivery::Blocked);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    f.app.invalidate_configs();
    assert_eq!(f.emit(&sink, "message_delete").await, Delivery::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    server.abort();

    // Transient 503 is retried on the next event.
    f.app.remembered_discord_targets.clear_guild(789);
    let (http, calls, server) = discord_status_proxy(503, 0).await;
    let sink = ProxyLogSink { http };
    for _ in 0..2 {
        assert_eq!(f.emit(&sink, "message_delete").await, Delivery::Failed);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    server.abort();
}

pub(crate) async fn fixture_discord_http_error(status: u16, code: isize) -> serenity::Error {
    let (http, _, server) = discord_status_proxy(status, code).await;
    let err = ChannelId::new(1)
        .send_message(&http, serenity::builder::CreateMessage::new().content("x"))
        .await
        .unwrap_err();
    server.abort();
    err
}

#[tokio::test]
async fn bulk_channel_delivery_failure_counting_remembering_and_unblocking() {
    use std::sync::atomic::Ordering;
    let f = Fixture::new();
    let error = fixture_discord_http_error(403, 50013).await;
    tokio::time::pause();
    let now = tokio::time::Instant::now().into_std();

    // 1. Incomplete fallback without REST error counts as a delivery failure.
    let t1 = crate::discord::DiscordRestTarget::GuildChannel {
        guild: 1,
        channel: 2,
    };
    let rec = f.app.remembered_discord_targets.capture_recovery_epoch(t1);
    assert_eq!(f.app.log_delivery_failures.load(Ordering::Relaxed), 0);
    settle_bulk_channel_delivery(&f.app, rec, t1, false, None);
    assert_eq!(f.app.log_delivery_failures.load(Ordering::Relaxed), 1);

    // 2. Successful fallback forgets previously remembered permanent failure.
    f.app
        .remembered_discord_targets
        .remember_permanent_for_test(t1, now);
    assert!(f.app.remembered_discord_targets.blocked(t1, now));
    let rec = f.app.remembered_discord_targets.capture_recovery_epoch(t1);
    settle_bulk_channel_delivery(&f.app, rec, t1, true, None);
    assert!(!f.app.remembered_discord_targets.blocked(t1, now));

    // 3. Terminal 403/50013 fallback failure is remembered and unblocked by clear_guild.
    let t2 = crate::discord::DiscordRestTarget::GuildChannel {
        guild: 7,
        channel: 8,
    };
    let rec = f.app.remembered_discord_targets.capture_recovery_epoch(t2);
    settle_bulk_channel_delivery(&f.app, rec, t2, false, Some(&error));
    assert!(f.app.remembered_discord_targets.blocked(t2, now));
    f.app.remembered_discord_targets.clear_guild(7);
    assert!(!f.app.remembered_discord_targets.blocked(t2, now));
}

const CREATED_MESSAGE_JSON: &str = r#"{"id":"1","channel_id":"456","author":{"id":"1","username":"fixture","discriminator":"0"},"content":"","timestamp":"2016-01-01T00:00:00.000000+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"mention_channels":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#;

#[tokio::test]
async fn bulk_text_fallback_delivers_every_part_after_attachment_forbidden() {
    let f = Fixture::with_timeout(30);
    let mut transcript = BulkTranscript::new(200);
    for id in 1..=200 {
        transcript.push(MessageId::new(id), None);
    }
    let display = vars_map(&[("channel", "<#456>"), ("details", "transcript attached")]);
    let parts = fallback_bulk_parts("{details}", &display, &transcript);
    assert!(parts.len() > 1);
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let destination = ChannelId::new(456);
    let rest_target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: 789,
        channel: 456,
    };
    let recovery = f
        .app
        .remembered_discord_targets
        .capture_recovery_epoch(rest_target);
    let fallback = deliver_bulk_text_fallback_parts(
        &f.app,
        &http,
        &BulkDeliveryRequest {
            destination,
            rest_target,
            template: "{details}",
            display: &display,
            transcript: &transcript,
            deadline: Duration::from_secs(30),
            started: f.app.start,
        },
        recovery,
        None,
    )
    .await;
    assert!(
        fallback.terminal_error.is_none(),
        "unexpected discord error: {:?}",
        fallback.terminal_error
    );
    assert_eq!(fallback.outcome, BulkDeliveryOutcome::Delivered);
    assert_eq!(
        requests.lock().len(),
        parts.len(),
        "every text fallback part must reach Discord"
    );
    server.abort();
}

#[derive(Clone, Copy)]
pub(super) enum ReplayAttachmentProxy {
    /// 403 when the body names the transcript file; 200 for plain text.
    Forbidden,
    /// Read each request, then leave the connection open.
    Hang,
    /// Definite non-permission failure. No plain-text retry.
    ServerError,
}

/// Returns `None` when the client closes before its whole request arrives.
pub(crate) async fn read_proxied_request(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut request = Vec::new();
    let header_end = loop {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        request.extend_from_slice(&buf[..n]);
        if let Some(pos) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        if request.len() > 64 * 1024 {
            return None;
        }
    };
    let header = String::from_utf8_lossy(&request[..header_end]);
    let length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("content-length") {
                return None;
            }
            value.trim().parse::<usize>().ok()
        })
        .unwrap_or(0);
    while request.len() < header_end + length && request.len() < 2 * 1024 * 1024 {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        request.extend_from_slice(&buf[..n]);
    }
    Some(request)
}

async fn write_proxy_reply(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) {
    use tokio::io::AsyncWriteExt;
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

pub(super) fn request_log_payload(request: &str) -> serde_json::Value {
    let body = request.split_once("\r\n\r\n").unwrap().1;
    if let Some((_, json_part)) = body.split_once("name=\"payload_json\"") {
        let json = json_part
            .split_once("\r\n\r\n")
            .unwrap()
            .1
            .split("\r\n--")
            .next()
            .unwrap();
        serde_json::from_str(json).unwrap()
    } else {
        serde_json::from_str(body).unwrap()
    }
}

fn request_names_transcript(request: &[u8]) -> bool {
    request
        .windows("deleted-messages.txt".len())
        .any(|window| window == b"deleted-messages.txt")
}

pub(super) async fn replay_attachment_proxy(
    mode: ReplayAttachmentProxy,
) -> (
    serenity::http::Http,
    Arc<Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    let (http, requests, server, _) = replay_attachment_proxy_signalling(mode).await;
    (http, requests, server)
}

/// Also returns a signal that stores a permit for each received request.
async fn replay_attachment_proxy_signalling(
    mode: ReplayAttachmentProxy,
) -> (
    serenity::http::Http,
    Arc<Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
    Arc<tokio::sync::Notify>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::clone(&requests);
    let received = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&received);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let saved = Arc::clone(&saved);
            let signal = Arc::clone(&signal);
            tokio::spawn(async move {
                let Some(request) = read_proxied_request(&mut stream).await else {
                    return;
                };
                let attachment = request_names_transcript(&request);
                saved.lock().push(request);
                signal.notify_one();
                match mode {
                    ReplayAttachmentProxy::Hang => std::future::pending::<()>().await,
                    ReplayAttachmentProxy::ServerError => {
                        write_proxy_reply(
                            &mut stream,
                            500,
                            "Error",
                            r#"{"code":0,"message":"fixture"}"#,
                        )
                        .await;
                    }
                    ReplayAttachmentProxy::Forbidden if attachment => {
                        write_proxy_reply(
                            &mut stream,
                            403,
                            "Forbidden",
                            r#"{"code":50013,"message":"fixture"}"#,
                        )
                        .await;
                    }
                    ReplayAttachmentProxy::Forbidden => {
                        write_proxy_reply(&mut stream, 200, "OK", CREATED_MESSAGE_JSON).await;
                    }
                }
            });
        }
    });
    (proxy_http(address, true), requests, server, received)
}

pub(super) fn replay_snapshot(content: &str) -> MessageSnapshot {
    let mut row = snapshot_row(Some(content), Some(42));
    row.last_observed_at_ms = 1;
    row.expires_at_ms = chrono::Utc::now().timestamp_millis() + 86_400_000;
    row.content_supplied = true;
    row
}

async fn prepare_replayed_automod_bulk(f: &Fixture, filter: Option<&str>) {
    f.set_log_channel("automod_delete", 901).await;
    f.set_log_channel("message_bulk_delete", 903).await;
    if let Some(data) = filter {
        f.set_filter("message_bulk_delete", data).await;
    }
    f.app.invalidate_configs();
}

async fn replay_failed_automod_bulk(f: &Fixture, sink: &impl LogDelivery, msg_id: u64) {
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, msg_id, "badword", "Bad words", "")
        .attempt;
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(msg_id),
            Some(&retained),
        )
        .is_none()
    );
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, msg_id, attempt);
    assert_eq!(
        removal.action,
        crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    replay_unconfirmed_plain_delete(
        &f.app,
        sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(msg_id),
        &removal,
    )
    .await;
}

fn request_text(requests: &[Vec<u8>]) -> Vec<String> {
    requests
        .iter()
        .map(|request| String::from_utf8_lossy(request).into_owned())
        .collect()
}

#[tokio::test]
async fn replayed_bulk_attachment_fallback_filter_and_non_retry_modes() {
    use std::sync::atomic::Ordering;
    let core = CoreTemplate::new();
    let f = Fixture::from_core(&core, 30);

    // 1. 403 on attachment delivers plain-text fallback with exact embed structure.
    prepare_replayed_automod_bulk(&f, None).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    replay_failed_automod_bulk(&f, &http, 123).await;
    let seen = request_text(&requests.lock());
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(request_names_transcript(seen[0].as_bytes()) && seen[0].contains("/channels/903/"));
    assert!(!request_names_transcript(seen[1].as_bytes()) && seen[1].contains("/channels/903/"));
    assert!(
        seen[1].contains("Discord rejected the transcript attachment (HTTP 403)")
            && seen[1].contains("bulk fallback body")
    );
    assert_eq!(f.app.log_delivery_failures.load(Ordering::Relaxed), before);
    for (index, request) in seen.iter().enumerate() {
        let payload = request_log_payload(request);
        let embed = &payload["embeds"][0];
        assert_eq!(embed["color"], jmodguard::log_embeds::RED);
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
        assert!(payload.get("content").is_none() && payload.get("flags").is_none());
        if index == 0 {
            assert_eq!(embed["title"], "🗑️ Messages deleted");
            assert_eq!(embed["fields"][0]["name"], "📍 Channel");
            assert_eq!(embed["fields"][0]["value"], "<#456>");
            assert!(
                embed["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["name"] == "ℹ️ Details"
                        && f["value"].as_str().unwrap() == "last observed: bulk fallback body")
            );
        } else {
            assert_eq!(embed["title"], "Messages deleted");
            let desc = embed["description"].as_str().unwrap();
            assert!(desc.contains("bulk fallback body") && desc.encode_utf16().count() <= 4096);
        }
    }
    server.abort();

    // 2. Filtered bulk fallback omits retained text.
    prepare_replayed_automod_bulk(&f, Some(r#"{"users":["42"],"channels":[]}"#)).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    replay_failed_automod_bulk(&f, &http, 124).await;
    let seen = request_text(&requests.lock());
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|r| !r.contains("bulk fallback body")));
    assert!(
        seen[1].contains("excluded by user filter")
            || seen[1].contains("Discord rejected the transcript attachment (HTTP 403)")
    );
    server.abort();

    // 3. Server error does not resend plain text.
    f.exec_sql("DELETE FROM log_filters;").await;
    f.app.invalidate_configs();
    let (http, requests, server) =
        replay_attachment_proxy(ReplayAttachmentProxy::ServerError).await;
    replay_failed_automod_bulk(&f, &http, 125).await;
    assert_eq!(requests.lock().len(), 1);
    server.abort();

    // 4. Cancellation does not resend plain text.
    let (http, requests, server, received) =
        replay_attachment_proxy_signalling(ReplayAttachmentProxy::Hang).await;
    let app = Arc::clone(&f.app);
    let watcher = tokio::spawn(async move {
        received.notified().await;
        app.activation.cut_off();
    });
    replay_failed_automod_bulk(&f, &http, 126).await;
    watcher.abort();
    assert_eq!(requests.lock().len(), 1);
    server.abort();

    // 5. Timeout does not resend plain text and increments delivery failures.
    let f = Fixture::from_core(&core, 1);
    prepare_replayed_automod_bulk(&f, None).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Hang).await;
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    replay_failed_automod_bulk(&f, &http, 127).await;
    assert_eq!(requests.lock().len(), 1);
    assert!(request_names_transcript(&requests.lock()[0]));
    assert!(f.app.log_delivery_failures.load(Ordering::Relaxed) > before);
    server.abort();
}

#[derive(Clone, Copy)]
enum SequencedProxyReply {
    Status {
        status: u16,
        body: &'static str,
    },
    /// HTTP 200 with a declared length the body does not satisfy.
    TruncatedSuccess,
}

async fn sequenced_bulk_proxy(
    replies: Vec<SequencedProxyReply>,
) -> (
    serenity::http::Http,
    Arc<Mutex<Vec<Vec<u8>>>>,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::clone(&requests);
    let replies = Arc::new(Mutex::new(replies));
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (replies, counter, saved) = (
                Arc::clone(&replies),
                Arc::clone(&counter),
                Arc::clone(&saved),
            );
            tokio::spawn(async move {
                let Some(request) = read_proxied_request(&mut stream).await else {
                    return;
                };
                saved.lock().push(request);
                counter.fetch_add(1, Ordering::SeqCst);
                let reply = {
                    let mut pending = replies.lock();
                    if pending.is_empty() {
                        SequencedProxyReply::Status {
                            status: 500,
                            body: r#"{"code":0,"message":"unexpected"}"#,
                        }
                    } else {
                        pending.remove(0)
                    }
                };
                match reply {
                    SequencedProxyReply::Status { status, body } => {
                        write_proxy_reply(&mut stream, status, "Fixture", body).await;
                    }
                    SequencedProxyReply::TruncatedSuccess => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n{")
                            .await;
                    }
                }
            });
        }
    });
    (proxy_http(address, true), requests, calls, server)
}

async fn defer_inflight_bulk_only(f: &Fixture, msg_id: u64) -> Sink {
    f.set_log_channel("message_bulk_delete", 903).await;
    f.app.invalidate_configs();
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, msg_id, "badword", "Bad words", "")
        .attempt;
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    let placement = place_bulk_delete(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(msg_id),
        Some(&retained),
        true,
    );
    assert!(placement.reserved_pending);
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, msg_id, attempt);
    assert!(removal.bulk_inflight);
    let sink = Sink::default();
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(msg_id),
        &removal,
    )
    .await;
    assert!(sink.messages.lock().is_empty());
    sink
}

fn pending_bulk_transcript(msg_id: u64, messages: u64) -> BulkTranscript {
    let mut transcript = BulkTranscript::new(messages as usize);
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    transcript.keep_pending_automod(MessageId::new(msg_id));
    transcript.push(MessageId::new(msg_id), Some(&retained));
    for id in 2..=messages {
        transcript.push(MessageId::new(1000 + id), None);
    }
    transcript
}

async fn settle_pending_bulk(f: &Fixture, sink: &Sink, msg_id: u64, outcome: BulkDeliveryOutcome) {
    settle_bulk_delivery(
        &f.app,
        sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(msg_id)],
        outcome,
    )
    .await;
}

#[tokio::test]
async fn ambiguous_truncated_and_partial_bulk_settlement_rules() {
    let rejection = anyhow::Error::from(serenity::Error::Json(
        serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
    ));
    assert!(!bulk_send_definitely_rejected(&rejection));
    assert!(!bulk_send_definitely_rejected(&anyhow::anyhow!(
        "transport"
    )));
    assert!(bulk_send_definitely_rejected(&anyhow::Error::from(
        fixture_discord_http_error(500, 0).await
    )));
    let parts = fallback_bulk_parts(
        "{details}",
        &vars_map(&[("channel", "<#456>"), ("details", "transcript attached")]),
        &pending_bulk_transcript(123, 200),
    );
    assert!(parts.len() > 1, "the fixture must have a second text part");

    let core = CoreTemplate::new();
    const FORBIDDEN: SequencedProxyReply = SequencedProxyReply::Status {
        status: 403,
        body: r#"{"code":50013,"message":"fixture"}"#,
    };
    const SERVER_ERR: SequencedProxyReply = SequencedProxyReply::Status {
        status: 500,
        body: r#"{"code":0,"message":"fixture"}"#,
    };
    const OK_MSG: SequencedProxyReply = SequencedProxyReply::Status {
        status: 200,
        body: CREATED_MESSAGE_JSON,
    };
    const TRUNC: SequencedProxyReply = SequencedProxyReply::TruncatedSuccess;

    let assert_replayed = |sink: &Sink, expect: bool, label: &str| {
        let messages = sink.messages.lock();
        assert_eq!(messages.len(), usize::from(expect), "{label}");
        if expect {
            assert!(
                format!("{} {}", messages[0].0, messages[0].1)
                    .contains("last observed: bulk fallback body"),
                "{label}"
            );
        }
    };

    // 1. Timeout hang stays Ambiguous (no deferred replay).
    let f_hang = Fixture::from_core(&core, 1);
    let sink = defer_inflight_bulk_only(&f_hang, 123).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Hang).await;
    let outcome = emit_retained_bulk_to(
        &f_hang.app,
        &http,
        GuildId::new(789),
        ChannelId::new(456),
        pending_bulk_transcript(123, 1),
    )
    .await;
    assert_eq!(outcome, BulkDeliveryOutcome::Ambiguous);
    assert_eq!(requests.lock().len(), 1);
    settle_pending_bulk(&f_hang, &sink, 123, outcome).await;
    assert_replayed(&sink, false, "hang");
    server.abort();

    // 2. Definite 500 and all sequenced truncated/partial cases share one 30s Fixture.
    let cases = [
        (
            "server_error",
            None,
            1u64,
            &[SERVER_ERR][..],
            BulkDeliveryOutcome::Failed,
            true,
            true,
        ),
        (
            "truncated_attachment",
            None,
            1,
            &[TRUNC][..],
            BulkDeliveryOutcome::Ambiguous,
            true,
            false,
        ),
        (
            "truncated_fallback",
            None,
            200,
            &[FORBIDDEN, TRUNC][..],
            BulkDeliveryOutcome::Ambiguous,
            true,
            false,
        ),
        (
            "filtered_truncated_count",
            Some(r#"{"users":["42"],"channels":[]}"#),
            1,
            &[TRUNC][..],
            BulkDeliveryOutcome::Ambiguous,
            false,
            false,
        ),
        (
            "fallback_500_definite",
            None,
            200,
            &[FORBIDDEN, SERVER_ERR][..],
            BulkDeliveryOutcome::Failed,
            true,
            true,
        ),
        (
            "partly_sent_fallback",
            None,
            200,
            &[FORBIDDEN, OK_MSG, SERVER_ERR][..],
            BulkDeliveryOutcome::Ambiguous,
            true,
            false,
        ),
    ];
    let f = Fixture::from_core(&core, 30);
    for (idx, &(label, filter, messages, replies, expected, first_attachment, expect_replay)) in
        cases.iter().enumerate()
    {
        let msg_id = 200 + idx as u64;
        f.exec_sql("DELETE FROM log_filters;").await;
        f.app.remembered_discord_targets.clear_guild(789);
        if let Some(data) = filter {
            f.set_filter("message_bulk_delete", data).await;
        }
        let sink = defer_inflight_bulk_only(&f, msg_id).await;
        let (http, requests, calls, server) = sequenced_bulk_proxy(replies.to_vec()).await;
        let outcome = emit_retained_bulk_to(
            &f.app,
            &http,
            GuildId::new(789),
            ChannelId::new(456),
            pending_bulk_transcript(msg_id, messages),
        )
        .await;
        assert_eq!(outcome, expected, "{label}");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            replies.len(),
            "{label}"
        );
        {
            let seen = requests.lock();
            assert_eq!(
                request_names_transcript(&seen[0]),
                first_attachment,
                "{label}"
            );
            if label == "partly_sent_fallback" {
                assert!(seen[1..].iter().all(|r| !request_names_transcript(r)));
            }
        }
        settle_pending_bulk(&f, &sink, msg_id, outcome).await;
        assert_replayed(&sink, expect_replay, label);
        server.abort();
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScriptedHttpReply {
    pub(super) status: u16,
    pub(super) headers: &'static str,
    pub(super) body: &'static str,
}

impl ScriptedHttpReply {
    const OK: Self = Self {
        status: 200,
        headers: "",
        body: "{}",
    };
    const GLOBAL_RETRY_NOW: Self =
        Self::rate_limited("x-ratelimit-global: true\r\nretry-after: 0\r\n");

    const fn rate_limited(headers: &'static str) -> Self {
        Self {
            status: 429,
            headers,
            body: "{}",
        }
    }

    fn unclassified_error(status: u16) -> Self {
        Self {
            status,
            headers: "",
            body: r#"{"code":0,"message":"fixture"}"#,
        }
    }
}

pub(super) async fn scripted_discord_proxy(
    replies: Vec<ScriptedHttpReply>,
) -> (
    serenity::http::Http,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let replies = Arc::new(Mutex::new(replies));
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_proxied_request(&mut stream).await.is_none() {
                break;
            }
            counter.fetch_add(1, Ordering::SeqCst);
            let reply = {
                let mut pending = replies.lock();
                if pending.is_empty() {
                    ScriptedHttpReply {
                        status: 500,
                        headers: "",
                        body: "unexpected",
                    }
                } else {
                    pending.remove(0)
                }
            };
            let response = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n{headers}\r\n{body}",
                status = reply.status,
                len = reply.body.len(),
                headers = reply.headers,
                body = reply.body,
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (proxy_http(address, false), calls, server)
}

#[tokio::test]
async fn discord_rest_counts_logical_requests_across_delivery_paths() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Use the process subscriber and exact counter deltas without parallel test traffic.
    const CHILD: &str = "JMODGUARD_TEST_REST_COUNTS";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::discord_rest_counts_logical_requests_across_delivery_paths",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    jmodguard::init_tracing(
        &jmodguard::LogConfig {
            directory: Default::default(),
            ..Default::default()
        },
        "bot",
    );
    let limited = ScriptedHttpReply::rate_limited("retry-after: 0\r\n");
    let ok = ScriptedHttpReply::OK;
    let (mut http, calls, server) = scripted_discord_proxy(vec![limited, ok, limited, ok]).await;
    let channel = ChannelId::new(456);
    let send = |current| {
        crate::discord::send_discord_log_after_rate_limit(
            &http,
            channel,
            CreateMessage::new().content("fixture"),
            None,
            current,
            &crate::discord::ignore_global_rate_limit,
            None,
        )
    };
    let counter = || jmodguard::resources::peek_counter("discord_rest");
    assert!(send(&|| true).await.unwrap());
    assert_eq!((calls.load(Ordering::SeqCst), counter()), (2, 1));

    let current = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&current);
    let hook = Arc::new(move || flag.store(false, Ordering::SeqCst));
    let still_current = || current.load(Ordering::SeqCst);
    assert!(
        !crate::discord::with_rate_limit_wait_hook(hook, send(&still_current))
            .await
            .unwrap()
    );
    assert_eq!((calls.load(Ordering::SeqCst), counter()), (3, 2));

    // A normal Serenity request is counted by its span.
    http.ratelimiter = None;
    http.request(serenity::http::Request::new(
        serenity::http::Route::Channel {
            channel_id: channel,
        },
        serenity::http::LightMethod::Get,
    ))
    .await
    .unwrap();
    assert_eq!((calls.load(Ordering::SeqCst), counter()), (4, 3));
    server.abort();
}

async fn send_notice_superseded_during_wait(
    http: &serenity::http::Http,
    superseded: &Arc<std::sync::atomic::AtomicBool>,
) -> (anyhow::Result<bool>, Duration) {
    use std::sync::atomic::Ordering;
    let hook_flag = Arc::clone(superseded);
    let commit_flag = Arc::clone(superseded);
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let hook: Arc<dyn Fn() + Send + Sync> =
        Arc::new(move || hook_flag.store(true, Ordering::SeqCst));
    let sent = crate::discord::with_rate_limit_wait_hook(hook, async {
        crate::discord::send_discord_log_after_rate_limit(
            http,
            ChannelId::new(456),
            CreateMessage::new().content("stale"),
            None,
            &move || !commit_flag.load(Ordering::SeqCst),
            &crate::discord::ignore_global_rate_limit,
            None,
        )
        .await
    })
    .await;
    (sent, started.elapsed())
}

#[tokio::test]
async fn stale_incomplete_notice_is_dropped_after_rate_limit_waits() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = Fixture::with_timeout(5);
    f.set_log_channel("automod", 456).await;

    // 1. Preemptive rate-limit wait (30s reset-after).
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply {
            status: 200,
            headers: "x-ratelimit-limit: 1\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset-after: 30\r\n",
            body: "{}",
        },
        ScriptedHttpReply {
            status: 200,
            headers: "x-ratelimit-limit: 1\r\nx-ratelimit-remaining: 1\r\nx-ratelimit-reset-after: 30\r\n",
            body: "{}",
        },
    ])
    .await;
    assert!(
        crate::discord::send_discord_log_after_rate_limit(
            &http,
            ChannelId::new(456),
            CreateMessage::new().content("seed"),
            None,
            &|| true,
            &crate::discord::ignore_global_rate_limit,
            None,
        )
        .await
        .unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let superseded = Arc::new(AtomicBool::new(false));
    let (sent, elapsed) = send_notice_superseded_during_wait(&http, &superseded).await;
    tokio::time::resume();
    assert!(matches!(sent, Ok(false)) && superseded.load(Ordering::SeqCst));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(elapsed >= Duration::from_secs(25), "{elapsed:?}");
    assert_eq!(
        f.app.member_sync_rate_limit_until_ms.load(Ordering::SeqCst),
        0
    );
    server.abort();

    // 2. HTTP 429 retry-after wait (2s).
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::rate_limited("retry-after: 2\r\n"),
        ScriptedHttpReply::OK,
    ])
    .await;
    let superseded = Arc::new(AtomicBool::new(false));
    let (sent, elapsed) = send_notice_superseded_during_wait(&http, &superseded).await;
    assert!(matches!(sent, Ok(false)) && superseded.load(Ordering::SeqCst));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
    assert_eq!(
        f.app.member_sync_rate_limit_until_ms.load(Ordering::SeqCst),
        0
    );
    server.abort();
}

#[tokio::test]
async fn conditional_delivery_remembers_only_permanent_destination_errors() {
    use std::sync::atomic::Ordering;
    let f = Fixture::new();
    let probe = f.app.start;
    f.set_log_channel("automod", 456).await;
    let target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: 789,
        channel: 456,
    };
    for (label, status, body, next_delivery, expected_calls, remembered) in [
        (
            "403/50013",
            403,
            Some(r#"{"code":50013,"message":"fixture"}"#),
            Delivery::Blocked,
            1usize,
            true,
        ),
        (
            "404/10003",
            404,
            Some(r#"{"code":10003,"message":"Unknown Channel"}"#),
            Delivery::Blocked,
            1,
            true,
        ),
        ("403/unclassified", 403, None, Delivery::Failed, 2, false),
        ("503/transient", 503, None, Delivery::Failed, 2, false),
        ("429/transient", 429, None, Delivery::Failed, 2, false),
    ] {
        f.app.remembered_discord_targets.clear_guild(789);
        let (first, second) = match body {
            Some(body) => (
                ScriptedHttpReply {
                    status,
                    headers: "",
                    body,
                },
                ScriptedHttpReply::OK,
            ),
            None => (
                ScriptedHttpReply::unclassified_error(status),
                ScriptedHttpReply::unclassified_error(status),
            ),
        };
        let (http, calls, server) = scripted_discord_proxy(vec![first, second]).await;
        assert_eq!(
            f.emit_automod_if(&http, || true).await,
            Delivery::Failed,
            "{label}"
        );
        assert_eq!(
            f.app.remembered_discord_targets.blocked(target, probe),
            remembered,
            "{label}"
        );
        assert_eq!(
            f.emit_automod_if(&http, || true).await,
            next_delivery,
            "{label}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls, "{label}");
        server.abort();
    }
}

/// Wall clock for member-sync deadlines armed by a global 429.
const MEMBER_SYNC_FIXTURE_MS: i64 = 1_790_086_832_000;

async fn wait_member_sync_rate_limit_persisted(app: &BotState, timeout: Duration) {
    use std::sync::atomic::Ordering;
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if app.member_sync_rate_limit_epoch.load(Ordering::Acquire)
            == app
                .member_sync_rate_limit_persisted_epoch
                .load(Ordering::Acquire)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("member-sync pacing epoch did not persist within {timeout:?}");
}

fn hold_sqlite_writer_lock(
    path: &std::path::Path,
) -> (
    std::thread::JoinHandle<()>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let release = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let db_path = path.to_path_buf();
    let release_flag = Arc::clone(&release);
    let ready_flag = Arc::clone(&ready);
    let handle = std::thread::spawn(move || {
        let db = Db::open(&db_path, 2).expect("open pacing lock database");
        db.with_conn_sync(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            ready_flag.store(true, Ordering::SeqCst);
            while !release_flag.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            conn.execute_batch("COMMIT")?;
            Ok(())
        })
        .expect("hold pacing writer lock");
    });
    let wait_until = std::time::Instant::now() + Duration::from_secs(5);
    while !ready.load(Ordering::SeqCst) {
        if std::time::Instant::now() > wait_until {
            panic!("writer lock thread did not acquire BEGIN IMMEDIATE");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    (handle, release)
}

async fn member_sync_pacing_deadline(app: &BotState, bot_id: i64) -> Option<i64> {
    app.db
        .with_conn(move |conn| {
            let present: i64 = conn.query_row(
                "SELECT COUNT(*) FROM member_sync_pacing WHERE bot_id=?1",
                [bot_id],
                |row| Ok(row.get(0)?),
            )?;
            if present == 0 {
                return Ok(None);
            }
            conn.query_row(
                "SELECT request_after_ms FROM member_sync_pacing WHERE bot_id=?1",
                [bot_id],
                |row| Ok(row.get(0)?),
            )
            .map(Some)
        })
        .await
        .unwrap()
}

fn rate_limit_wait_log_lines(text: &str) -> usize {
    text.lines()
        .filter(|line| line.contains("rate-limit wait"))
        .count()
}

fn pacing_dirty(app: &BotState) -> bool {
    use std::sync::atomic::Ordering;
    app.member_sync_rate_limit_epoch.load(Ordering::Acquire)
        > app
            .member_sync_rate_limit_persisted_epoch
            .load(Ordering::Acquire)
}

fn rate_limit_until(app: &BotState) -> i64 {
    app.member_sync_rate_limit_until_ms
        .load(std::sync::atomic::Ordering::Relaxed)
}

fn persist_running(app: &BotState) -> bool {
    app.member_sync_rate_limit_persist_running
        .load(std::sync::atomic::Ordering::SeqCst)
}

async fn unlock_and_assert_persists(
    lock_thread: std::thread::JoinHandle<()>,
    release: Arc<std::sync::atomic::AtomicBool>,
    app: &BotState,
    expected: i64,
) {
    release.store(true, std::sync::atomic::Ordering::SeqCst);
    lock_thread.join().expect("writer lock thread");
    assert_pacing_persists(app, expected).await;
}

async fn assert_pacing_persists(app: &BotState, expected: i64) {
    wait_member_sync_rate_limit_persisted(app, Duration::from_secs(5)).await;
    assert_eq!(member_sync_pacing_deadline(app, 42).await, Some(expected));
}

async fn claim_sync(app: &BotState, at_ms: i64) -> bool {
    crate::db::claim_member_sync_request(&app.db, 42, "fixture".into(), at_ms, 15_000, 90_000)
        .await
        .unwrap()
        .is_some()
}

async fn emit_automod_superseded(
    f: &Fixture,
    http: &serenity::http::Http,
    fixture_now: Option<i64>,
) -> (Delivery, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let superseded = Arc::new(AtomicBool::new(false));
    let (hook_flag, commit_flag) = (Arc::clone(&superseded), Arc::clone(&superseded));
    let hook: Arc<dyn Fn() + Send + Sync> =
        Arc::new(move || hook_flag.store(true, Ordering::SeqCst));
    let delivery = crate::discord::with_rate_limit_wait_hook(hook, async {
        let send = f.emit_automod_if(http, move || !commit_flag.load(Ordering::SeqCst));
        if let Some(now) = fixture_now {
            crate::handlers::with_member_sync_fixture_now(now, send).await
        } else {
            send.await
        }
    })
    .await;
    (delivery, superseded.load(Ordering::SeqCst))
}

#[tokio::test]
async fn global_429_member_sync_notification_staleness_malformed_and_route_scoping() {
    use crate::logging::persistence_log_tests::CapturedLog;
    use std::sync::atomic::Ordering;
    use tracing::instrument::WithSubscriber;

    let core = CoreTemplate::new();
    let automod_fixture = async || {
        let f = Fixture::from_core(&core, 1);
        f.configure_automod_with_member_sync().await;
        f
    };

    // 1. Current notice notifies member sync, persists pacing, logs wait, and retries.
    let f = automod_fixture().await;
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::GLOBAL_RETRY_NOW,
        ScriptedHttpReply::OK,
    ])
    .await;
    let log = CapturedLog::default();
    let delivery = crate::handlers::with_member_sync_fixture_now(
        MEMBER_SYNC_FIXTURE_MS,
        f.emit_automod_if(&http, || true),
    )
    .with_subscriber(log.dispatch())
    .await;
    assert_eq!(
        (delivery, calls.load(Ordering::SeqCst)),
        (Delivery::Sent, 2)
    );
    assert_eq!(rate_limit_until(&f.app), MEMBER_SYNC_FIXTURE_MS);
    assert_pacing_persists(&f.app, MEMBER_SYNC_FIXTURE_MS).await;
    let text = log.text();
    assert_eq!(rate_limit_wait_log_lines(&text), 1);
    assert!(
        text.contains("Post")
            && text.contains("/channels/456/messages")
            && text.contains("global=true")
            && !text.contains("127.0.0.1")
    );
    server.abort();

    // 2. Stale notice still notifies member sync and persists pacing, then drops retry.
    let f = automod_fixture().await;
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::GLOBAL_RETRY_NOW,
        ScriptedHttpReply::OK,
    ])
    .await;
    let (delivery, superseded) =
        emit_automod_superseded(&f, &http, Some(MEMBER_SYNC_FIXTURE_MS)).await;
    assert_eq!(
        (delivery, superseded, calls.load(Ordering::SeqCst)),
        (Delivery::Dropped, true, 1)
    );
    assert_eq!(rate_limit_until(&f.app), MEMBER_SYNC_FIXTURE_MS);
    assert_pacing_persists(&f.app, MEMBER_SYNC_FIXTURE_MS).await;
    server.abort();

    // 3. Malformed global Retry-After and route-scoped 429 do not arm member sync.
    let f = automod_fixture().await;
    for (headers, replies, expected_delivery, expected_calls) in [
        (
            "x-ratelimit-global: true\r\n",
            vec![ScriptedHttpReply::rate_limited(
                "x-ratelimit-global: true\r\n",
            )],
            Delivery::Failed,
            1usize,
        ),
        (
            "x-ratelimit-global: true\r\nretry-after: nope\r\n",
            vec![ScriptedHttpReply::rate_limited(
                "x-ratelimit-global: true\r\nretry-after: nope\r\n",
            )],
            Delivery::Failed,
            1,
        ),
        (
            "route_429",
            vec![
                ScriptedHttpReply::rate_limited("retry-after: 0\r\n"),
                ScriptedHttpReply::OK,
            ],
            Delivery::Sent,
            2,
        ),
    ] {
        let (http, calls, server) = scripted_discord_proxy(replies).await;
        let log = CapturedLog::default();
        assert_eq!(
            f.emit_automod_if(&http, || true)
                .with_subscriber(log.dispatch())
                .await,
            expected_delivery,
            "{headers}"
        );
        assert_eq!(
            (calls.load(Ordering::SeqCst), rate_limit_until(&f.app)),
            (expected_calls, 0)
        );
        assert!(member_sync_pacing_deadline(&f.app, 42).await.is_none());
        if expected_delivery == Delivery::Failed {
            assert_eq!(rate_limit_wait_log_lines(&log.text()), 0);
        }
        server.abort();
    }

    // 4. Global 429 without published bot ID still retries and persist task finishes idle.
    let f = Fixture::from_core(&core, 1);
    f.set_log_channel("automod", 456).await;
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::GLOBAL_RETRY_NOW,
        ScriptedHttpReply::OK,
    ])
    .await;
    assert_eq!(
        (
            f.emit_automod_if(&http, || true).await,
            calls.load(Ordering::SeqCst)
        ),
        (Delivery::Sent, 2)
    );
    assert!(
        rate_limit_until(&f.app) > 0 && member_sync_pacing_deadline(&f.app, 42).await.is_none()
    );
    tokio::time::pause();
    for _ in 0..50 {
        if !persist_running(&f.app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::resume();
    assert!(!persist_running(&f.app));
    server.abort();

    // 5. Virtual wait across multiple global 429s blocks earlier member-sync claim.
    let f = automod_fixture().await;
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::rate_limited("x-ratelimit-global: true\r\nretry-after: 10\r\n"),
        ScriptedHttpReply::rate_limited("x-ratelimit-global: true\r\nretry-after: 30\r\n"),
        ScriptedHttpReply::OK,
    ])
    .await;
    tokio::time::pause();
    let member_sync_hook = crate::discord::member_sync_global_rate_limit_hook(Arc::clone(&f.app));
    let started = tokio::time::Instant::now();
    assert!(
        crate::handlers::with_member_sync_fixture_now(
            MEMBER_SYNC_FIXTURE_MS,
            crate::discord::send_discord_log_after_rate_limit(
                &http,
                ChannelId::new(456),
                CreateMessage::new().content("notice"),
                None,
                &|| true,
                &member_sync_hook,
                None,
            ),
        )
        .await
        .unwrap()
    );
    let elapsed = started.elapsed();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        elapsed >= Duration::from_secs(40) && elapsed < Duration::from_secs(41),
        "virtual wait unexpected: {elapsed:?}"
    );
    let deadline = rate_limit_until(&f.app);
    assert_eq!(deadline, MEMBER_SYNC_FIXTURE_MS + 30_000);
    assert_pacing_persists(&f.app, deadline).await;
    assert!(!claim_sync(&f.app, deadline - 1).await && claim_sync(&f.app, deadline).await);
    server.abort();
}

#[tokio::test]
async fn global_429_writer_lock_preserves_log_deadline_and_persists_pacing() {
    use std::sync::atomic::Ordering;
    let core = CoreTemplate::new();

    // 1. Slow pacing write does not spend the 1s log deadline; commits once unlocked.
    let f = Fixture::from_core(&core, 1);
    f.configure_automod_with_member_sync().await;
    let (lock_thread, release) = hold_sqlite_writer_lock(&f.path);
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::GLOBAL_RETRY_NOW,
        ScriptedHttpReply::OK,
    ])
    .await;
    assert_eq!(
        (
            f.emit_automod_if(&http, || true).await,
            calls.load(Ordering::SeqCst)
        ),
        (Delivery::Sent, 2)
    );
    assert!(pacing_dirty(&f.app) && persist_running(&f.app));
    let stored = rate_limit_until(&f.app);
    assert!(stored > 0);
    unlock_and_assert_persists(lock_thread, release, &f.app, stored).await;
    server.abort();

    // 2. Global 429 past the log deadline still persists pacing once the lock clears.
    let f = Fixture::from_core(&core, 1);
    f.configure_automod_with_member_sync().await;
    f.app.configs.get(&f.app.db, 789).await.unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let set_short_busy = || {
        let (db, barrier) = (f.app.db.clone(), Arc::clone(&barrier));
        async move {
            db.with_conn(move |conn| {
                conn.execute_batch("PRAGMA busy_timeout=10")?;
                barrier.wait();
                Ok(())
            })
            .await
            .unwrap();
        }
    };
    tokio::join!(set_short_busy(), set_short_busy());
    let (lock_thread, release) = hold_sqlite_writer_lock(&f.path);
    let (http, calls, server) = scripted_discord_proxy(vec![ScriptedHttpReply::rate_limited(
        "x-ratelimit-global: true\r\nretry-after: 60\r\n",
    )])
    .await;
    tokio::time::pause();
    assert_eq!(
        (
            f.emit_automod_if(&http, || true).await,
            calls.load(Ordering::SeqCst)
        ),
        (Delivery::Failed, 1)
    );
    let stored = rate_limit_until(&f.app);
    assert!(stored > 0 && pacing_dirty(&f.app));
    tokio::time::resume();
    unlock_and_assert_persists(lock_thread, release, &f.app, stored).await;
    server.abort();

    // 3. Cutoff during retry sleep still persists pacing once unlocked.
    let f = Fixture::from_core(&core, 1);
    f.configure_automod_with_member_sync().await;
    let (lock_thread, release) = hold_sqlite_writer_lock(&f.path);
    let (http, calls, server) = scripted_discord_proxy(vec![
        ScriptedHttpReply::GLOBAL_RETRY_NOW,
        ScriptedHttpReply::OK,
    ])
    .await;
    let app = Arc::clone(&f.app);
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || app.activation.cut_off());
    let delivery = crate::discord::with_rate_limit_wait_hook(hook, async {
        f.emit_automod_if(&http, || true).await
    })
    .await;
    assert_ne!(delivery, Delivery::Sent);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let stored = rate_limit_until(&f.app);
    assert!(stored > 0 && member_sync_pacing_deadline(&f.app, 42).await.is_none());
    unlock_and_assert_persists(lock_thread, release, &f.app, stored).await;
    server.abort();
}

#[tokio::test]
async fn global_429_failed_pacing_write_retries_until_recovered_or_deadline() {
    use std::sync::atomic::Ordering;
    let core = CoreTemplate::new();

    // 1. Stale notice + transient update failure commits once the failure clears.
    let f = Fixture::from_core(&core, 60);
    f.configure_automod_with_member_sync().await;
    f.app.publish_member_sync_bot_id(42).await;
    crate::handlers::apply_rate_limit_wait(
        &f.app,
        crate::handlers::RateLimitWait {
            timeout: Duration::from_secs(5),
            method: serenity::http::LightMethod::Get,
            path: "/guilds/1/members".to_string(),
            global: false,
        },
    )
    .await;
    let kept = member_sync_pacing_deadline(&f.app, 42).await.unwrap();
    f.exec_sql(
        "CREATE TRIGGER reject_pacing_extend
BEFORE UPDATE ON member_sync_pacing
BEGIN SELECT RAISE(ABORT, 'fixture pacing failure'); END;",
    )
    .await;
    let (http, calls, server) = scripted_discord_proxy(vec![ScriptedHttpReply::rate_limited(
        "x-ratelimit-global: true\r\nretry-after: 30\r\n",
    )])
    .await;
    tokio::time::pause();
    let (delivery, _) = emit_automod_superseded(&f, &http, None).await;
    assert_eq!(
        (delivery, calls.load(Ordering::SeqCst)),
        (Delivery::Dropped, 1)
    );
    assert!(rate_limit_until(&f.app) > kept);
    assert_eq!(member_sync_pacing_deadline(&f.app, 42).await, Some(kept));
    for _ in 0..50 {
        if pacing_dirty(&f.app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(pacing_dirty(&f.app));
    let stored = rate_limit_until(&f.app);
    f.exec_sql("DROP TRIGGER reject_pacing_extend;").await;
    assert_pacing_persists(&f.app, stored).await;
    assert!(!claim_sync(&f.app, stored - 1).await && claim_sync(&f.app, stored).await);
    tokio::time::resume();
    server.abort();

    // 2. Persistent insert/update failures stop retrying after the deadline expires.
    let f = Fixture::from_core(&core, 1);
    f.configure_automod_with_member_sync().await;
    f.app.publish_member_sync_bot_id(42).await;
    let kept = member_sync_pacing_deadline(&f.app, 42).await;
    f.exec_sql(
        "CREATE TRIGGER reject_pacing_insert
BEFORE INSERT ON member_sync_pacing
BEGIN SELECT RAISE(ABORT, 'fixture pacing failure'); END;
CREATE TRIGGER reject_pacing_extend
BEFORE UPDATE ON member_sync_pacing
BEGIN SELECT RAISE(ABORT, 'fixture pacing failure'); END;",
    )
    .await;
    let (http, calls, server) =
        scripted_discord_proxy(vec![ScriptedHttpReply::GLOBAL_RETRY_NOW]).await;
    assert_eq!(f.emit_automod_if(&http, || true).await, Delivery::Failed);
    assert!(calls.load(Ordering::SeqCst) >= 1);
    tokio::time::pause();
    for _ in 0..50 {
        if pacing_dirty(&f.app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(pacing_dirty(&f.app));
    for _ in 0..50 {
        if !persist_running(&f.app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!persist_running(&f.app));
    assert_eq!(member_sync_pacing_deadline(&f.app, 42).await, kept);
    f.exec_sql("DROP TRIGGER reject_pacing_insert; DROP TRIGGER reject_pacing_extend;")
        .await;
    server.abort();
}

#[test]
fn rejoin_note_delivery_lifecycle_expiry_and_isolation() {
    let deliveries = RejoinNoteDeliveries::default();
    let guard = deliveries.begin_in_flight(9, 8, "stay-7").unwrap();
    drop(guard);
    assert!(deliveries.begin_attempt(9, 8, "stay-7"));

    let deliveries = RejoinNoteDeliveries::default();
    deliveries
        .begin_in_flight(9, 8, "stay-7")
        .unwrap()
        .complete(true);
    assert!(!deliveries.begin_attempt(9, 8, "stay-7"));

    let deliveries = RejoinNoteDeliveries::default();
    deliveries
        .begin_in_flight(9, 8, "stay-7")
        .unwrap()
        .complete(false);
    assert!(deliveries.begin_attempt(9, 8, "stay-7"));

    let deliveries = RejoinNoteDeliveries::default();
    deliveries.finish_attempt(9, 8, "stay-expire", false);
    assert!(deliveries.pending_redelivery(9, 8, "stay-expire"));
    deliveries.test_age_undelivered(
        9,
        8,
        "stay-expire",
        MEMBER_JOINS_KEEP + Duration::from_secs(1),
    );
    assert!(!deliveries.pending_redelivery(9, 8, "stay-expire"));

    let deliveries = RejoinNoteDeliveries::default();
    let guard = deliveries.begin_in_flight(10, 77, "stay-a").unwrap();
    deliveries.retain_current_stay(10, 88, "stay-b");
    assert!(!deliveries.begin_attempt(10, 77, "stay-a"));
    drop(guard);

    deliveries.finish_attempt(9, 8, "stay-leave", false);
    deliveries.clear_member(9, 8);
    assert!(!deliveries.pending_redelivery(9, 8, "stay-leave"));
    assert!(deliveries.begin_attempt(9, 8, "stay-leave"));
}

#[test]
fn rejoin_note_delivery_caps_churn_and_stay_replacement() {
    let overflow = REJOIN_NOTE_DELIVERY_LIMIT + 256;

    let deliveries = RejoinNoteDeliveries::default();
    for index in 0..overflow {
        deliveries.finish_attempt(1, index as u64, &format!("stay-{index}"), true);
    }
    assert!(deliveries.test_settled_entry_count() <= REJOIN_NOTE_DELIVERY_LIMIT);
    deliveries.finish_attempt(1, 9_999, "stay-retry", false);
    assert!(deliveries.pending_redelivery(1, 9_999, "stay-retry"));

    let deliveries = RejoinNoteDeliveries::default();
    for index in 0..overflow {
        deliveries.finish_attempt(1, index as u64, &format!("stay-{index}"), false);
    }
    assert!(deliveries.test_settled_entry_count() <= REJOIN_NOTE_DELIVERY_LIMIT);
    for _ in 0..512 {
        deliveries.finish_attempt(1, 99_999, "stay-hot", false);
    }
    assert!(deliveries.test_settled_entry_count() <= REJOIN_NOTE_DELIVERY_LIMIT);
    assert!(deliveries.test_undelivered_queue_len() <= REJOIN_NOTE_DELIVERY_LIMIT);
    assert!(deliveries.test_delivered_queue_len() <= REJOIN_NOTE_DELIVERY_LIMIT);
    assert!(deliveries.pending_redelivery(1, 99_999, "stay-hot"));

    let deliveries = RejoinNoteDeliveries::default();
    deliveries.finish_attempt(1, 1, "anchor", false);
    for index in 0..overflow {
        let user = 10_000 + index as u64;
        deliveries.finish_attempt(2, user, &format!("stay-{index}"), false);
        deliveries.clear_member(2, user);
    }
    assert_eq!(deliveries.test_settled_entry_count(), 1);
    assert!(deliveries.test_undelivered_queue_len() <= 1);
    assert!(deliveries.pending_redelivery(1, 1, "anchor"));
    assert_eq!(deliveries.test_delivered_queue_len(), 0);
    for index in 0..overflow {
        let user = 30_000 + index as u64;
        deliveries.finish_attempt(3, user, &format!("sent-{index}"), true);
        deliveries.clear_member(3, user);
    }
    assert_eq!(
        (
            deliveries.test_delivered_queue_len(),
            deliveries.test_undelivered_queue_len()
        ),
        (0, 1)
    );

    let deliveries = RejoinNoteDeliveries::default();
    for index in 0..overflow {
        deliveries.finish_attempt(7, 7, &format!("failed-{index}"), false);
        deliveries.retain_current_stay(7, 7, "current-failed");
        deliveries.finish_attempt(8, 8, &format!("sent-{index}"), true);
        deliveries.retain_current_stay(8, 8, "current-sent");
    }
    deliveries.finish_attempt(7, 7, "current-failed", false);
    deliveries.finish_attempt(8, 8, "current-sent", true);
    deliveries.retain_current_stay(7, 7, "current-failed");
    deliveries.retain_current_stay(8, 8, "current-sent");
    assert_eq!(
        (
            deliveries.test_settled_entry_count(),
            deliveries.test_undelivered_queue_len(),
            deliveries.test_delivered_queue_len()
        ),
        (2, 1, 1)
    );
    assert!(deliveries.pending_redelivery(7, 7, "current-failed"));
    assert!(!deliveries.begin_attempt(8, 8, "current-sent"));
}

#[tokio::test]
async fn queued_bulk_transcript_expires_before_attachment_and_text_fallback() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let f = Fixture::with_timeout(30);
    f.set_log_channel("message_bulk_delete", 903).await;
    f.app.invalidate_configs();
    let fixture_time = 1_700_000_000_000;
    let expiry_clock = AtomicI64::new(fixture_time);
    let mut expired = replay_snapshot("expired-bulk-secret");
    expired.expires_at_ms = fixture_time + 1;
    let mut valid = replay_snapshot("still-valid-bulk-text");
    valid.expires_at_ms = fixture_time + 2;
    let mut transcript = BulkTranscript::new(2);
    transcript.push(MessageId::new(123), Some(&expired));
    transcript.push(MessageId::new(124), Some(&valid));
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let held = f.app.log_delivery_slots.acquire().await.unwrap();
    let mut send = Box::pin(emit_retained_bulk_with_journal(
        &f.app,
        &http,
        GuildId::new(789),
        ChannelId::new(456),
        transcript,
        None,
        || chrono::DateTime::from_timestamp_millis(expiry_clock.load(Ordering::SeqCst)).unwrap(),
    ));
    assert!(poll_once(&mut send).await.is_pending());
    assert_eq!(f.app.log_delivery_waiters.available_permits(), 127);
    expiry_clock.store(expired.expires_at_ms, Ordering::SeqCst);
    drop(held);
    let outcome = send.await;
    let seen = request_text(&requests.lock());
    server.abort();
    let _ = server.await;
    assert_eq!(outcome, BulkDeliveryOutcome::Delivered);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(request_names_transcript(seen[0].as_bytes()));
    for request in seen {
        assert!(
            request.contains("Message 123")
                && request.contains("snapshot expired")
                && request.contains("still-valid-bulk-text")
                && !request.contains("expired-bulk-secret"),
            "{request}"
        );
    }
}

#[tokio::test]
async fn delivery_renders_custom_template_as_description_with_event_accent_and_components() {
    let f = Fixture::new();
    f.set_log_channel("message_delete", 456).await;
    f.set_template("message_delete", "My custom log: {mention} | {content}")
        .await;
    let sink = Sink::default();
    assert_eq!(
        emit_to(
            &f.app,
            &sink,
            GuildId::new(789),
            "message_delete",
            vars_map(&[("mention", "<@42>"), ("content", "kept wording")])
        )
        .await,
        Delivery::Sent
    );
    let messages = sink.messages.lock();
    let payload = &messages[0].1;
    assert_eq!(payload["embeds"][0]["title"], "Message deleted");
    assert_eq!(
        payload["embeds"][0]["description"],
        "My custom log: <@42> | kept wording"
    );
    assert!(payload["embeds"][0].get("fields").is_none());
    assert_eq!(payload["embeds"][0]["color"], jmodguard::log_embeds::RED);
    assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
    assert!(payload.get("content").is_none());
}

const EDIT_SOURCE_CHANNEL_JSON: &str = r#"{"id":"456","guild_id":"789","type":0,"name":"general","position":0,"permission_overwrites":[]}"#;

#[tokio::test]
async fn message_edit_source_channel_lookup_rules() {
    let f = Fixture::new();
    f.set_log_channel("message_edit", 901).await;
    let uncached = || message_vars(GuildId::new(789), ChannelId::new(456), MessageId::new(123));
    let source_gets = |requests: &[String]| {
        requests
            .iter()
            .filter(|r| r.starts_with("GET /api/v10/channels/456 "))
            .count()
    };
    const SRC_OK: SequencedProxyReply = SequencedProxyReply::Status {
        status: 200,
        body: EDIT_SOURCE_CHANNEL_JSON,
    };
    const MSG_OK: SequencedProxyReply = SequencedProxyReply::Status {
        status: 200,
        body: CREATED_MESSAGE_JSON,
    };

    // 1. Custom template without {channel} skips source lookup.
    f.set_template("message_edit", "Edited: {message_url}")
        .await;
    let (http, requests, _, server) = sequenced_bulk_proxy(vec![MSG_OK]).await;
    assert_eq!(
        f.emit_vars(&http, "message_edit", uncached()).await,
        Delivery::Sent
    );
    server.abort();
    let seen = request_text(&requests.lock());
    assert_eq!((source_gets(&seen), seen.len()), (0, 1));
    assert!(seen[0].starts_with("POST /api/v10/channels/901/messages "));
    assert_eq!(
        request_log_payload(&seen[0])["embeds"][0]["description"],
        "Edited: https://discord.com/channels/789/456/123"
    );

    // 2. Shipped template with {channel} resolves the source channel name.
    f.exec_sql("DELETE FROM templates;").await;
    f.app.invalidate_configs();
    let (http, requests, _, server) = sequenced_bulk_proxy(vec![SRC_OK, MSG_OK]).await;
    assert_eq!(
        f.emit_vars(&http, "message_edit", uncached()).await,
        Delivery::Sent
    );
    server.abort();
    let seen = request_text(&requests.lock());
    assert_eq!((seen.len(), source_gets(&seen[..1])), (2, 1));
    assert!(seen[1].starts_with("POST /api/v10/channels/901/messages "));
    assert!(
        log_text(&request_log_payload(&seen[1]))
            .starts_with("Message edited\n\n**Channel:** #general\n")
    );

    // 3. Blocked destination skips source lookup, even if destination recovers before send.
    let (http, requests, _, server) = sequenced_bulk_proxy(vec![
        SRC_OK,
        SequencedProxyReply::Status {
            status: 403,
            body: r#"{"code":50013,"message":"fixture"}"#,
        },
        MSG_OK,
    ])
    .await;
    assert_eq!(
        f.emit_vars(&http, "message_edit", uncached()).await,
        Delivery::Failed
    );
    let first = request_text(&requests.lock());
    assert_eq!((source_gets(&first), first.len()), (1, 2));
    assert_eq!(
        f.emit_vars(&http, "message_edit", uncached()).await,
        Delivery::Blocked
    );
    assert_eq!(requests.lock().len(), first.len());
    let app = Arc::clone(&f.app);
    let delivery = BEFORE_EDIT_DESTINATION_RECHECK
        .scope(
            Box::new(move || app.remembered_discord_targets.clear_guild(789)),
            f.emit_vars(&http, "message_edit", uncached()),
        )
        .await;
    server.abort();
    let seen = request_text(&requests.lock());
    let after_recovery = &seen[first.len()..];
    assert_eq!((source_gets(after_recovery), after_recovery.len()), (0, 1));
    assert_eq!(delivery, Delivery::Sent);
    assert!(after_recovery[0].starts_with("POST /api/v10/channels/901/messages "));
    assert!(
        log_text(&request_log_payload(&after_recovery[0]))
            .starts_with("Message edited\n\n**Channel:** #456\n")
    );
}

#[tokio::test]
async fn embed_delivery_skips_the_discarded_flat_render() {
    let flat_renders = flat_log_renders();
    let f = Fixture::new();
    for event in ["message_edit", "message_delete", "automod"] {
        f.set_log_channel(event, 456).await;
    }
    let sink = Sink::default();
    let long = "é🦀".repeat(600);
    let base = vars_map(&[
        ("time", "2026-01-01T00:00:00+00:00"),
        ("user", "member"),
        ("user_id", "42"),
        ("mention", "<@42>"),
        ("channel", "general"),
        ("channel_id", "456"),
    ]);
    let with = |pairs: &[(&str, &str)]| {
        let mut vars = base.clone();
        vars.extend(vars_map(pairs));
        vars
    };
    let digests = format!("sha256 {}", proving_digests(40).join(","));
    for (event, vars) in [
        (
            "message_edit",
            with(&[("before", &long), ("after", &long), ("attachments", &long)]),
        ),
        (
            "message_delete",
            with(&[("content", &long), ("attachments", &long)]),
        ),
        (
            "automod",
            with(&[
                ("rule", "links"),
                ("action", "delete"),
                ("content", &digests),
            ]),
        ),
    ] {
        assert_eq!(f.emit_vars(&sink, event, vars).await, Delivery::Sent);
    }
    f.set_template("automod", "Hit: {content} by {mention}")
        .await;
    assert_eq!(
        f.emit_vars(
            &sink,
            "automod",
            with(&[("content", &format!("{digests}; {long}{long}"))])
        )
        .await,
        Delivery::Sent
    );
    let embeds: Vec<_> = sink
        .messages
        .lock()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(flat_log_renders(), flat_renders);
    let field = |embed: &serde_json::Value, name: &str| -> String {
        embed["embeds"][0]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|field| field["name"] == name)
            .unwrap_or_else(|| panic!("{name}"))["value"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for (embed, name, units) in [
        (&embeds[0], "⏪ Before (last observed)", 600),
        (&embeds[0], "⏩ After", 600),
        (&embeds[0], "📎 Attachments", 240),
        (&embeds[1], "💬 Last observed text", 900),
        (&embeds[1], "📎 Attachments", 400),
    ] {
        let value = field(embed, name);
        assert!(value.ends_with("… [display clipped]"), "{name}: {value}");
        assert!(
            value.contains('🦀'),
            "{name} must exercise a two-unit character"
        );
        assert!(value.encode_utf16().count() <= units, "{name}");
    }
    assert_eq!(
        field(&embeds[2], "🧾 Evidence"),
        whole_hash_notice(&proving_digests(40), 1024)
    );
    let custom = embeds[3]["embeds"][0]["description"].as_str().unwrap();
    assert!(custom.encode_utf16().count() <= 2000);
    let evidence = custom.strip_prefix("Hit: ").unwrap();
    assert!(evidence.ends_with(" and 10 more by <@42>"), "{custom}");
    assert_whole_digests(evidence);
}

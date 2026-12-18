//! Stream a Signal Desktop backup export (`signal-export-*/main.jsonl`) into conversation records.
//!
//! The export is the Signal backup frame stream written as JSON lines. The first
//! line is the header (`version`, `backupTimeMs`). Then come one `account` frame,
//! `recipient` frames, `chat` frames, and `chatItem` frames, plus a few
//! others (sticker packs, chat folders, call links). Recipient and chat frames
//! come before the chat items that use them.
//!
//! One conversation per chat (direct, group, or Note to Self). Each chat item is
//! one response with sender, timestamp, and body. Attachments are metadata
//! only: the item keeps the attachment pointers, and the searchable body gets
//! one `[attachment: name (type)]` line per attachment. Attachment bytes are not
//! read.
//!
//! Recipient and chat ids in the file are local to one export. They are
//! rewritten to stable keys (ACI, PNI, phone number, group title, `self`) so the
//! same chat in two exports merges into one conversation.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::Error;
use crate::schema::{
    Conversation, ConversationItem, ExtraMap, JsonAtom, Response, ResponseItem, Timestamp,
};
use crate::signal_attachments::AttachmentIndex;
use crate::timefmt;

/// File name Signal Desktop's exporter writes in each `signal-export-*` folder.
pub(crate) const SIGNAL_MAIN_FILE_NAME: &str = "main.jsonl";

/// Conversation id prefix for Signal chats.
const ID_PREFIX: &str = "signal:";

/// `main.jsonl` whose first line is a Signal backup header.
pub(crate) fn is_signal_main_jsonl(path: &Path) -> bool {
    if path.file_name().and_then(|name| name.to_str()) != Some(SIGNAL_MAIN_FILE_NAME) {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut first = String::new();
    if BufReader::new(file).read_line(&mut first).is_err() {
        return false;
    }
    is_header_line(&first)
}

fn is_header_line(line: &str) -> bool {
    match serde_json::from_str::<ExtraMap>(line.trim()) {
        Ok(map) => map.contains_key("backupTimeMs") && map.contains_key("version"),
        Err(_) => false,
    }
}

/// `dir/main.jsonl` when `dir` is a Signal export folder.
pub(crate) fn signal_main_in_dir(dir: &Path) -> Option<std::path::PathBuf> {
    let main = dir.join(SIGNAL_MAIN_FILE_NAME);
    is_signal_main_jsonl(&main).then_some(main)
}

/// Account file stem from the export's `account.username`, without Signal's
/// numeric discriminator (`synthuser.21` is `synthuser`). `None` when
/// the export has no username.
pub(crate) fn signal_account_stem(path: &Path) -> Result<Option<String>, Error> {
    let reader = BufReader::new(File::open(path)?);
    for (index, line) in reader.lines().enumerate() {
        let line = line?;
        if index > 16 {
            break;
        }
        let Ok(map) = serde_json::from_str::<ExtraMap>(line.trim()) else {
            continue;
        };
        if let Some(JsonAtom::Object(account)) = map.get("account") {
            return Ok(text(account.get("username")).map(|name| strip_discriminator(&name)));
        }
    }
    Ok(None)
}

pub(crate) fn strip_discriminator(username: &str) -> String {
    match username.rsplit_once('.') {
        Some((stem, digits))
            if !stem.is_empty()
                && !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            stem.to_owned()
        }
        _ => username.to_owned(),
    }
}

struct Recipient {
    key: String,
    name: Option<String>,
    kind: &'static str,
    raw: JsonAtom,
}

struct Chat {
    recipient_id: String,
    raw: JsonAtom,
}

#[derive(Default)]
struct State {
    backup_time: String,
    self_name: Option<String>,
    recipients: HashMap<String, Recipient>,
    chats: HashMap<String, Chat>,
    chat_order: Vec<String>,
    items: HashMap<String, Vec<(i64, ResponseItem)>>,
    header: ExtraMap,
    account: Option<JsonAtom>,
    other_frames: Vec<JsonAtom>,
    attachments: AttachmentIndex,
}

/// Stream every chat in a Signal `main.jsonl` into `on_item`.
///
/// Returns export-level leftovers for the manifest: the header, the account
/// frame, every recipient frame, and frames that are not chats or chat items.
pub(crate) fn for_each_signal_conversation(
    path: &Path,
    mut on_item: impl FnMut(ConversationItem) -> Result<(), Error>,
) -> Result<ExtraMap, Error> {
    let reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    let mut state = State {
        attachments: AttachmentIndex::for_export(path),
        ..State::default()
    };
    for (index, line) in reader.lines().enumerate() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: ExtraMap = serde_json::from_str(trimmed).map_err(|error| {
            Error::ingest(format!(
                "failed to parse {} line {}: {error}",
                path.display(),
                index + 1
            ))
        })?;
        if index == 0 {
            if !(frame.contains_key("backupTimeMs") && frame.contains_key("version")) {
                return Err(Error::ingest(format!(
                    "{} is not a Signal export (first line has no backupTimeMs)",
                    path.display()
                )));
            }
            state.backup_time = text(frame.get("backupTimeMs")).unwrap_or_default();
            state.header = frame;
            continue;
        }
        state.add_frame(frame);
    }
    if state.header.is_empty() {
        return Err(Error::ingest(format!("{} is empty", path.display())));
    }
    let State {
        recipients,
        chats,
        chat_order,
        mut items,
        header,
        account,
        other_frames,
        attachments,
        ..
    } = state;
    let attachment_files = attachments.file_count();
    let maps = IdMaps {
        recipients: &recipients,
        chats: &chats,
    };
    for chat_id in &chat_order {
        let Some(chat) = chats.get(chat_id) else {
            continue;
        };
        let mut responses = items.remove(chat_id).unwrap_or_default();
        responses.sort_by_key(|(sent, _)| *sent);
        on_item(chat_item(chat, &maps, responses))?;
    }
    // Items whose chat frame is missing still keep their messages.
    let mut orphans: Vec<_> = items.into_iter().collect();
    orphans.sort_by(|left, right| left.0.cmp(&right.0));
    for (chat_id, mut responses) in orphans {
        responses.sort_by_key(|(sent, _)| *sent);
        let chat = Chat {
            recipient_id: String::new(),
            raw: JsonAtom::Object(ExtraMap::from([(
                "id".to_owned(),
                JsonAtom::String(chat_id.clone()),
            )])),
        };
        on_item(chat_item(&chat, &maps, responses))?;
    }
    let mut extra = ExtraMap::new();
    extra.insert(
        "signal_attachment_files".to_owned(),
        JsonAtom::I64(i64::try_from(attachment_files).unwrap_or(i64::MAX)),
    );
    extra.insert("signal_header".to_owned(), JsonAtom::Object(header));
    if let Some(account) = account {
        extra.insert("signal_account".to_owned(), account);
    }
    let mut recipient_frames: Vec<(&String, &Recipient)> = recipients.iter().collect();
    recipient_frames.sort_by(|left, right| left.0.cmp(right.0));
    extra.insert(
        "signal_recipients".to_owned(),
        JsonAtom::Array(
            recipient_frames
                .into_iter()
                .map(|(_, recipient)| {
                    let mut raw = recipient.raw.clone();
                    if let JsonAtom::Object(map) = &mut raw {
                        map.insert("key".to_owned(), JsonAtom::String(recipient.key.clone()));
                    }
                    raw
                })
                .collect(),
        ),
    );
    if !other_frames.is_empty() {
        extra.insert("signal_frames".to_owned(), JsonAtom::Array(other_frames));
    }
    Ok(extra)
}

impl State {
    fn add_frame(&mut self, mut frame: ExtraMap) {
        if let Some(JsonAtom::Object(account)) = frame.get("account") {
            self.self_name = join_names(account.get("givenName"), account.get("familyName"));
            self.account = frame.remove("account");
            return;
        }
        if let Some(JsonAtom::Object(recipient)) = frame.get("recipient") {
            let id = text(recipient.get("id")).unwrap_or_default();
            let (key, name, kind) = recipient_identity(recipient, &id, &self.backup_time);
            let raw = frame.remove("recipient").unwrap_or(JsonAtom::Null);
            self.recipients.insert(
                id,
                Recipient {
                    key,
                    name,
                    kind,
                    raw,
                },
            );
            return;
        }
        if let Some(JsonAtom::Object(chat)) = frame.get("chat") {
            let id = text(chat.get("id")).unwrap_or_default();
            let recipient_id = text(chat.get("recipientId")).unwrap_or_default();
            let raw = frame.remove("chat").unwrap_or(JsonAtom::Null);
            if !self.chats.contains_key(&id) {
                self.chat_order.push(id.clone());
            }
            self.chats.insert(id, Chat { recipient_id, raw });
            return;
        }
        if let Some(JsonAtom::Object(_)) = frame.get("chatItem") {
            if let Some(JsonAtom::Object(item)) = frame.remove("chatItem") {
                let chat_id = text(item.get("chatId")).unwrap_or_default();
                let response = self.response(item);
                self.items.entry(chat_id).or_default().push(response);
            }
            return;
        }
        self.other_frames.push(JsonAtom::Object(frame));
    }

    fn response(&mut self, item: ExtraMap) -> (i64, ResponseItem) {
        let (body, files) = message_body(&item, &mut self.attachments);
        let author_id = text(item.get("authorId")).unwrap_or_default();
        let sent_text = text(item.get("dateSent")).unwrap_or_default();
        let sent = sent_text.parse::<i64>().unwrap_or(0);
        let maps = IdMaps {
            recipients: &self.recipients,
            chats: &HashMap::new(),
        };
        let (author_key, sender) = match self.recipients.get(&author_id) {
            Some(recipient) if recipient.kind == "self" => (
                recipient.key.clone(),
                self.self_name.clone().or_else(|| Some("me".to_owned())),
            ),
            Some(recipient) => (recipient.key.clone(), recipient.name.clone()),
            None => (format!("recipient:{author_id}"), None),
        };
        let kind = message_kind(&item);
        let mut extra = item;
        // Chat ids are rewritten when the conversation is assembled.
        let mut atom = JsonAtom::Object(std::mem::take(&mut extra));
        rewrite_ids(&mut atom, &maps, false);
        let mut extra = match atom {
            JsonAtom::Object(map) => map,
            _ => ExtraMap::new(),
        };
        if let Some(kind) = kind {
            extra.insert("kind".to_owned(), JsonAtom::String(kind.to_owned()));
        }
        extra.insert(
            crate::ingest::RENDER_VERSION_KEY.to_owned(),
            JsonAtom::I64(SIGNAL_RENDER_VERSION),
        );
        if !files.is_empty() {
            extra.insert("attachment_files".to_owned(), JsonAtom::Array(files));
        }
        let create_time =
            (sent > 0).then(|| Timestamp::Iso(timefmt::rfc3339_utc_from_millis(sent)));
        let response = ResponseItem {
            response: Response {
                _id: Some(format!("{sent_text}:{author_key}")),
                conversation_id: None,
                create_time,
                message: body.map(JsonAtom::String),
                sender,
                extra,
                ..Default::default()
            },
            share_link: None,
            extra: ExtraMap::new(),
        };
        (sent, response)
    }
}

/// Body renderer generation. 2 added attachment sizes and extracted text;
/// on merge it replaces responses rendered by older versions.
const SIGNAL_RENDER_VERSION: i64 = 2;

struct IdMaps<'a> {
    recipients: &'a HashMap<String, Recipient>,
    chats: &'a HashMap<String, Chat>,
}

impl IdMaps<'_> {
    fn recipient_key(&self, id: &str) -> Option<&str> {
        self.recipients
            .get(id)
            .map(|recipient| recipient.key.as_str())
    }

    fn chat_key(&self, id: &str) -> Option<&str> {
        let chat = self.chats.get(id)?;
        self.recipient_key(&chat.recipient_id)
    }
}

/// Replace export-local recipient ids (and chat ids when `chats`) with stable keys.
fn rewrite_ids(atom: &mut JsonAtom, maps: &IdMaps<'_>, chats: bool) {
    match atom {
        JsonAtom::Object(map) => {
            for (key, value) in map.iter_mut() {
                if let JsonAtom::String(id) = value {
                    let replacement = match key.as_str() {
                        "authorId" | "recipientId" | "voterId" | "adminId" => {
                            maps.recipient_key(id)
                        }
                        "chatId" if chats => maps.chat_key(id),
                        _ => None,
                    };
                    if let Some(replacement) = replacement {
                        *id = replacement.to_owned();
                    }
                } else {
                    rewrite_ids(value, maps, chats);
                }
            }
        }
        JsonAtom::Array(values) => {
            for value in values {
                rewrite_ids(value, maps, chats);
            }
        }
        JsonAtom::Null
        | JsonAtom::Bool(_)
        | JsonAtom::I64(_)
        | JsonAtom::U64(_)
        | JsonAtom::F64(_)
        | JsonAtom::String(_) => {}
    }
}

fn chat_item(
    chat: &Chat,
    maps: &IdMaps<'_>,
    responses: Vec<(i64, ResponseItem)>,
) -> ConversationItem {
    let recipient = maps.recipients.get(&chat.recipient_id);
    let local_id = match &chat.raw {
        JsonAtom::Object(map) => text(map.get("id")).unwrap_or_default(),
        _ => String::new(),
    };
    let key = recipient
        .map(|recipient| recipient.key.clone())
        .unwrap_or_else(|| format!("chat:{local_id}"));
    let conversation_id = format!("{ID_PREFIX}{key}");
    let title = recipient.and_then(|recipient| match recipient.kind {
        "self" => Some("Note to Self".to_owned()),
        "releaseNotes" => Some("Signal Release Notes".to_owned()),
        _ => recipient.name.clone(),
    });
    let first = responses
        .first()
        .map(|(sent, _)| *sent)
        .filter(|sent| *sent > 0);
    let last = responses
        .last()
        .map(|(sent, _)| *sent)
        .filter(|sent| *sent > 0);
    let mut extra = ExtraMap::new();
    let mut raw_chat = chat.raw.clone();
    rewrite_ids(&mut raw_chat, maps, true);
    extra.insert("signal_chat".to_owned(), raw_chat);
    if let Some(recipient) = recipient {
        extra.insert(
            "signal_recipient".to_owned(),
            JsonAtom::String(recipient.key.clone()),
        );
        extra.insert(
            "chat_type".to_owned(),
            JsonAtom::String(recipient.kind.to_owned()),
        );
    }
    let responses = responses
        .into_iter()
        .map(|(_, mut item)| {
            item.response.conversation_id = Some(conversation_id.clone());
            if let Some(chat_id) = item.response.extra.get_mut("chatId") {
                *chat_id = JsonAtom::String(key.clone());
            }
            if let Some(JsonAtom::Array(revisions)) = item.response.extra.get_mut("revisions") {
                for revision in revisions {
                    if let JsonAtom::Object(map) = revision
                        && map.contains_key("chatId")
                    {
                        map.insert("chatId".to_owned(), JsonAtom::String(key.clone()));
                    }
                }
            }
            item
        })
        .collect();
    ConversationItem {
        conversation: Conversation {
            id: Some(conversation_id),
            title,
            create_time: first.map(|ms| Timestamp::Iso(timefmt::rfc3339_utc_from_millis(ms))),
            modify_time: last.map(|ms| Timestamp::Iso(timefmt::rfc3339_utc_from_millis(ms))),
            extra,
            ..Default::default()
        },
        responses,
        extra: ExtraMap::new(),
    }
}

/// Stable key, display name, and kind for one recipient frame.
fn recipient_identity(
    recipient: &ExtraMap,
    id: &str,
    backup_time: &str,
) -> (String, Option<String>, &'static str) {
    let fallback = || format!("recipient:{backup_time}:{id}");
    if let Some(JsonAtom::Object(contact)) = recipient.get("contact") {
        let key = text(contact.get("aci"))
            .map(|aci| format!("aci:{aci}"))
            .or_else(|| text(contact.get("pni")).map(|pni| format!("pni:{pni}")))
            .or_else(|| text(contact.get("e164")).map(|e164| format!("e164:+{e164}")))
            .or_else(|| text(contact.get("username")).map(|name| format!("username:{name}")))
            .unwrap_or_else(fallback);
        return (key, contact_name(contact), "contact");
    }
    if let Some(JsonAtom::Object(group)) = recipient.get("group") {
        let title = match group.get("snapshot") {
            Some(JsonAtom::Object(snapshot)) => match snapshot.get("title") {
                Some(JsonAtom::Object(title)) => text(title.get("title")),
                other => text(other),
            },
            _ => None,
        };
        let key = text(group.get("masterKey"))
            .map(|master| {
                let hex = crate::hash::hash_bytes(master.as_bytes()).to_hex();
                format!("group:{}", &hex[..hex.len().min(16)])
            })
            .or_else(|| title.as_ref().map(|title| format!("group:{title}")))
            .unwrap_or_else(fallback);
        return (key, title, "group");
    }
    if recipient.contains_key("self") {
        return ("self".to_owned(), None, "self");
    }
    if recipient.contains_key("releaseNotes") {
        return ("release-notes".to_owned(), None, "releaseNotes");
    }
    if let Some(JsonAtom::Object(list)) = recipient.get("distributionList") {
        let name = match list.get("distributionList") {
            Some(JsonAtom::Object(inner)) => text(inner.get("name")),
            _ => None,
        };
        let key = text(list.get("distributionId"))
            .map(|id| format!("distribution-list:{id}"))
            .unwrap_or_else(fallback);
        return (key, name, "distributionList");
    }
    if recipient.contains_key("callLink") {
        return (fallback(), Some("Call link".to_owned()), "callLink");
    }
    (fallback(), None, "other")
}

fn contact_name(contact: &ExtraMap) -> Option<String> {
    if let Some(JsonAtom::Object(nickname)) = contact.get("nickname")
        && let Some(name) = join_names(nickname.get("given"), nickname.get("family"))
    {
        return Some(name);
    }
    join_names(
        contact.get("systemGivenName"),
        contact.get("systemFamilyName"),
    )
    .or_else(|| text(contact.get("systemNickname")))
    .or_else(|| {
        join_names(
            contact.get("profileGivenName"),
            contact.get("profileFamilyName"),
        )
    })
    .or_else(|| text(contact.get("username")))
    .or_else(|| text(contact.get("e164")).map(|e164| format!("+{e164}")))
}

fn join_names(given: Option<&JsonAtom>, family: Option<&JsonAtom>) -> Option<String> {
    match (text(given), text(family)) {
        (Some(given), Some(family)) => Some(format!("{given} {family}")),
        (Some(given), None) => Some(given),
        (None, Some(family)) => Some(family),
        (None, None) => None,
    }
}

fn text(atom: Option<&JsonAtom>) -> Option<String> {
    match atom? {
        JsonAtom::String(value) if !value.trim().is_empty() => Some(value.clone()),
        JsonAtom::I64(value) => Some(value.to_string()),
        JsonAtom::U64(value) => Some(value.to_string()),
        _ => None,
    }
}

fn message_kind(item: &ExtraMap) -> Option<&'static str> {
    const KINDS: [&str; 12] = [
        "standardMessage",
        "updateMessage",
        "remoteDeletedMessage",
        "adminDeletedMessage",
        "stickerMessage",
        "viewOnceMessage",
        "contactMessage",
        "poll",
        "giftBadge",
        "paymentNotification",
        "directStoryReplyMessage",
        "groupCall",
    ];
    KINDS.into_iter().find(|kind| item.contains_key(*kind))
}

/// Searchable body: message text, then one line per attachment, poll, shared
/// contact, or sticker. `None` for items with nothing to read (group updates,
/// deleted messages).
///
/// Attachments add a line with name, type and size, then any cheap text of the
/// file (see [`crate::signal_attachments]). The second value is one metadata
/// object per attachment for the response extra.
fn message_body(
    item: &ExtraMap,
    attachments: &mut AttachmentIndex,
) -> (Option<String>, Vec<JsonAtom>) {
    let mut out = String::new();
    let mut files = Vec::new();
    if let Some(JsonAtom::Object(standard)) = item.get("standardMessage") {
        if let Some(JsonAtom::Object(body)) = standard.get("text")
            && let Some(body) = text(body.get("body"))
        {
            out.push_str(&body);
        }
        if let Some(JsonAtom::Array(list)) = standard.get("attachments") {
            for attachment in list {
                let described = attachments.describe(attachment);
                push_line(&mut out, &described.line);
                if let Some(text) = &described.text {
                    push_line(&mut out, text);
                }
                files.push(described.meta);
            }
        }
    }
    if let Some(JsonAtom::Object(poll)) = item.get("poll") {
        if let Some(question) = text(poll.get("question")) {
            push_line(&mut out, &format!("Poll: {question}"));
        }
        if let Some(JsonAtom::Array(options)) = poll.get("options") {
            for option in options {
                if let JsonAtom::Object(option) = option
                    && let Some(label) = text(option.get("option"))
                {
                    push_line(&mut out, &format!("- {label}"));
                }
            }
        }
    }
    if let Some(JsonAtom::Object(shared)) = item.get("contactMessage")
        && let Some(JsonAtom::Object(contact)) = shared.get("contact")
    {
        let name = match contact.get("name") {
            Some(JsonAtom::Object(name)) => {
                join_names(name.get("givenName"), name.get("familyName"))
            }
            _ => None,
        };
        let organization = text(contact.get("organization"));
        let label = match (name, organization) {
            (Some(name), Some(org)) => format!("{name}, {org}"),
            (Some(name), None) => name,
            (None, Some(org)) => org,
            (None, None) => "unnamed".to_owned(),
        };
        push_line(&mut out, &format!("[contact: {label}]"));
    }
    if let Some(JsonAtom::Object(sticker)) = item.get("stickerMessage") {
        let emoji = match sticker.get("sticker") {
            Some(JsonAtom::Object(inner)) => text(inner.get("emoji")),
            _ => None,
        };
        push_line(
            &mut out,
            &format!("[sticker {}]", emoji.unwrap_or_default()),
        );
    }
    let body = if out.trim().is_empty() {
        None
    } else {
        Some(out)
    };
    (body, files)
}

fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_numeric_discriminator_only() {
        assert_eq!(strip_discriminator("synthuser.21"), "synthuser");
        assert_eq!(strip_discriminator("name.with.dots"), "name.with.dots");
        assert_eq!(strip_discriminator("plain"), "plain");
        assert_eq!(strip_discriminator(".21"), ".21");
    }

    #[test]
    fn header_line_detection() {
        assert!(is_header_line(
            r#"{"version":"1","backupTimeMs":"1797358280029","currentAppVersion":"Desktop 8.38.0"}"#
        ));
        assert!(!is_header_line(r#"{"role":"user","content":"hi"}"#));
        assert!(!is_header_line("not json"));
    }

    #[test]
    fn attachment_lines_name_and_type() {
        let attachment: JsonAtom = serde_json::from_str(
            r#"{"pointer":{"contentType":"image/png","fileName":"shot.png"}}"#,
        )
        .unwrap();
        let mut index = AttachmentIndex::default();
        assert_eq!(
            index.describe(&attachment).line,
            "[attachment: shot.png (image/png)]"
        );
        let bare: JsonAtom = serde_json::from_str(r#"{"pointer":{}}"#).unwrap();
        assert_eq!(index.describe(&bare).line, "[attachment]");
        let sized: JsonAtom = serde_json::from_str(
            r#"{"pointer":{"contentType":"image/png","fileName":"s.png","locatorInfo":{"size":226141}}}"#,
        )
        .unwrap();
        assert_eq!(
            index.describe(&sized).line,
            "[attachment: s.png (image/png, 226.1 KB)]"
        );
    }
}

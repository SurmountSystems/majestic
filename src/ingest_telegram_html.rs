//! Telegram Desktop HTML exports (`ChatExport_*/messages.html`, `messages2.html`, ...).
//!
//! Telegram Desktop can export one chat as HTML instead of JSON. The pages
//! have a fixed shape: the chat name in `div.page_header div.text.bold`, then
//! one `div.message` per message with an `id="messageNNN"`, a date in
//! `div.date[title="DD.MM.YYYY HH:MM:SS UTC-07:00"]`, `div.from_name`, and
//! `div.text`. A `joined` message has no sender line and belongs to the previous
//! sender. Media blocks are kept as metadata lines. Pages are read in order.
//!
//! This is a small scanner for that generated markup, not a general HTML
//! parser. The conversation id is `telegram-html:<chat name>` because HTML exports
//! do not carry the numeric chat id; two HTML exports of one chat merge by
//! message id.

use std::fs;
use std::path::{Path, PathBuf};

use crate::Error;
use crate::schema::{
    Conversation, ConversationItem, ExtraMap, JsonAtom, Response, ResponseItem, Timestamp,
};

const FIRST_PAGE: &str = "messages.html";
const ID_PREFIX: &str = "telegram-html:";

/// `ChatExport_*` folder with `messages.html` and no `result.json`.
pub(crate) fn is_telegram_html_dir(dir: &Path) -> bool {
    let named = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(crate::ingest_telegram::is_chatexport_dir_name);
    named
        && dir.join(FIRST_PAGE).is_file()
        && !dir.join(crate::ingest_telegram::RESULT_FILE_NAME).is_file()
}

/// `messages.html` inside a Telegram HTML export folder: that folder.
pub(crate) fn telegram_html_dir_of_file(path: &Path) -> Option<PathBuf> {
    if path.file_name().and_then(|name| name.to_str()) != Some(FIRST_PAGE) {
        return None;
    }
    let parent = path.parent()?;
    is_telegram_html_dir(parent).then(|| parent.to_path_buf())
}

/// `messages.html`, `messages2.html`, ... in page order.
pub(crate) fn html_pages(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut pages: Vec<(u32, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(middle) = name
            .strip_prefix("messages")
            .and_then(|rest| rest.strip_suffix(".html"))
        else {
            continue;
        };
        let number = if middle.is_empty() {
            1
        } else if let Ok(number) = middle.parse::<u32>() {
            number
        } else {
            continue;
        };
        pages.push((number, entry.path()));
    }
    pages.sort();
    Ok(pages.into_iter().map(|(_, path)| path).collect())
}

/// Read every page of one HTML export into one conversation.
pub(crate) fn read_telegram_html(dir: &Path) -> Result<(ConversationItem, ExtraMap), Error> {
    let pages = html_pages(dir)?;
    if pages.is_empty() {
        return Err(Error::ingest(format!(
            "no messages.html under {}",
            dir.display()
        )));
    }
    let mut title: Option<String> = None;
    let mut responses = Vec::new();
    let mut last_sender: Option<String> = None;
    for page in &pages {
        let bytes = fs::read(page)?;
        let html = String::from_utf8_lossy(&bytes);
        if title.is_none() {
            title = page_title(&html);
        }
        for block in message_blocks(&html) {
            if let Some(response) = parse_message(block, &mut last_sender) {
                responses.push(response);
            }
        }
    }
    let name = title.unwrap_or_else(|| {
        dir.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let conversation_id = format!("{ID_PREFIX}{name}");
    for response in &mut responses {
        response.response.conversation_id = Some(conversation_id.clone());
    }
    let create_time = responses
        .iter()
        .find_map(|item| item.response.create_time.clone());
    let modify_time = responses
        .iter()
        .rev()
        .find_map(|item| item.response.create_time.clone());
    let mut extra = ExtraMap::new();
    extra.insert("name".to_owned(), JsonAtom::String(name.clone()));
    extra.insert("format".to_owned(), JsonAtom::String("html".to_owned()));
    extra.insert(
        "pages".to_owned(),
        JsonAtom::I64(i64::try_from(pages.len()).unwrap_or(i64::MAX)),
    );
    let item = ConversationItem {
        conversation: Conversation {
            id: Some(conversation_id),
            title: Some(name),
            create_time,
            modify_time,
            extra: extra.clone(),
            ..Default::default()
        },
        responses,
        extra: ExtraMap::new(),
    };
    let mut export_extra = ExtraMap::new();
    export_extra.insert(
        "telegram_html_pages".to_owned(),
        JsonAtom::Array(
            pages
                .iter()
                .map(|page| {
                    JsonAtom::String(
                        page.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )
                })
                .collect(),
        ),
    );
    Ok((item, export_extra))
}

fn page_title(html: &str) -> Option<String> {
    let header = html.find("class=\"page_header\"")?;
    let rest = &html[header..];
    let start = rest.find("<div class=\"text bold\">")?;
    let inner = div_inner(&rest[start..])?;
    let text = html_to_text(inner);
    (!text.is_empty()).then_some(text)
}

/// Each top-level `<div class="message ...">` block, including its closing tag.
fn message_blocks(html: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<div class=\"message ") {
        let candidate = &rest[start..];
        match div_extent(candidate) {
            Some(len) => {
                out.push(&candidate[..len]);
                rest = &candidate[len..];
            }
            None => break,
        }
    }
    out
}

/// Byte length of the `<div ...>` element that starts `text`, through its
/// matching `</div>`.
fn div_extent(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < text.len() {
        let rest = &text[index..];
        if rest.starts_with("<div") {
            depth += 1;
            index += 4;
        } else if rest.starts_with("</div>") {
            depth = depth.checked_sub(1)?;
            index += 6;
            if depth == 0 {
                return Some(index);
            }
        } else {
            index += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    None
}

/// Inner HTML of the `<div ...>` element that starts `text`.
fn div_inner(text: &str) -> Option<&str> {
    let open_end = text.find('>')? + 1;
    let len = div_extent(text)?;
    text.get(open_end..len.checked_sub(6)?)
}

/// Inner HTML of the first `<div class="CLASS...">` in `block`.
fn find_div<'a>(block: &'a str, class_prefix: &str) -> Option<&'a str> {
    let needle = format!("<div class=\"{class_prefix}");
    let start = block.find(&needle)?;
    div_inner(&block[start..])
}

fn attribute<'a>(tag_area: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let start = tag_area.find(&needle)? + needle.len();
    let end = tag_area[start..].find('"')? + start;
    Some(&tag_area[start..end])
}

fn parse_message(block: &str, last_sender: &mut Option<String>) -> Option<ResponseItem> {
    let open_end = block.find('>')?;
    let open = &block[..open_end];
    let id = attribute(open, "id")?.strip_prefix("message")?.to_owned();
    let class = attribute(open, "class").unwrap_or("");
    let service = class.contains("service");
    let joined = class.contains("joined");
    if service {
        // Date separators have negative ids and carry no message.
        if id.starts_with('-') {
            return None;
        }
        let body = find_div(block, "body details").map(html_to_text)?;
        if body.is_empty() {
            return None;
        }
        let mut extra = ExtraMap::new();
        extra.insert("type".to_owned(), JsonAtom::String("service".to_owned()));
        return Some(response(id, None, None, Some(body), extra));
    }
    let date = block
        .find("<div class=\"pull_right date details\"")
        .and_then(|start| attribute(&block[start..], "title"))
        .and_then(telegram_html_date);
    let forwarded_at = block.find("<div class=\"forwarded body\"");
    let own = &block[..forwarded_at.unwrap_or(block.len())];
    let sender = if joined {
        last_sender.clone()
    } else {
        let sender = find_div(own, "from_name")
            .map(html_to_text)
            .filter(|name| !name.is_empty());
        if sender.is_some() {
            last_sender.clone_from(&sender);
        }
        sender
    };
    let mut extra = ExtraMap::new();
    if let Some(at) = forwarded_at
        && let Some(from) = find_div(&block[at..], "from_name").map(html_to_text)
    {
        extra.insert("forwarded_from".to_owned(), JsonAtom::String(from));
    }
    if let Some(reply) = block.find("<div class=\"reply_to details\"")
        && let Some(target) =
            attribute(&block[reply..], "href").and_then(|href| href.rsplit("go_to_message").next())
    {
        extra.insert(
            "reply_to_message_id".to_owned(),
            JsonAtom::String(target.to_owned()),
        );
    }
    let mut body = find_div(block, "text")
        .map(html_to_text)
        .unwrap_or_default();
    let mut media = Vec::new();
    let mut search = block;
    while let Some(start) = search.find("<div class=\"media_wrap") {
        let rest = &search[start..];
        let Some(len) = div_extent(rest) else {
            break;
        };
        let wrap = &rest[..len];
        let title = find_div(wrap, "title bold").map(html_to_text);
        let description = find_div(wrap, "description").map(html_to_text);
        let href = attribute(wrap, "href").filter(|href| !href.starts_with('#'));
        let mut parts = Vec::new();
        if let Some(title) = title.filter(|text| !text.is_empty()) {
            parts.push(title);
        }
        if let Some(description) = description.filter(|text| !text.is_empty()) {
            parts.push(description);
        }
        if let Some(href) = href {
            parts.push(decode_entities(href));
        }
        let line = if parts.is_empty() {
            "[media]".to_owned()
        } else {
            format!("[media: {}]", parts.join(" | "))
        };
        media.push(JsonAtom::String(line.clone()));
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&line);
        search = &rest[len..];
    }
    if !media.is_empty() {
        extra.insert("media".to_owned(), JsonAtom::Array(media));
    }
    if let Some(date) = block
        .find("<div class=\"pull_right date details\"")
        .and_then(|start| attribute(&block[start..], "title"))
    {
        extra.insert("date_title".to_owned(), JsonAtom::String(date.to_owned()));
    }
    let body = (!body.is_empty()).then_some(body);
    Some(response(id, sender, date, body, extra))
}

fn response(
    id: String,
    sender: Option<String>,
    date: Option<String>,
    body: Option<String>,
    extra: ExtraMap,
) -> ResponseItem {
    ResponseItem {
        response: Response {
            _id: Some(id),
            sender,
            create_time: date.map(Timestamp::Iso),
            message: body.map(JsonAtom::String),
            extra,
            ..Default::default()
        },
        share_link: None,
        extra: ExtraMap::new(),
    }
}

/// `14.01.2026 08:51:24 UTC-07:00` is `2026-01-14T08:51:24-07:00`.
pub(crate) fn telegram_html_date(title: &str) -> Option<String> {
    let mut parts = title.split_whitespace();
    let date = parts.next()?;
    let time = parts.next()?;
    let zone = parts.next().and_then(|zone| zone.strip_prefix("UTC"));
    let mut fields = date.split('.');
    let day = fields.next()?;
    let month = fields.next()?;
    let year = fields.next()?;
    if day.len() != 2 || month.len() != 2 || year.len() != 4 || time.len() != 8 {
        return None;
    }
    let mut out = format!("{year}-{month}-{day}T{time}");
    if let Some(zone) = zone.filter(|zone| zone.len() == 6) {
        out.push_str(zone);
    }
    Some(out)
}

/// Visible text: `<br>` is a newline, other tags are dropped, entities decoded,
/// and the export's indentation is trimmed.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = &rest[start + 1..start + end];
        let name = tag
            .trim_start_matches('/')
            .split(|ch: char| ch.is_whitespace() || ch == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "br" {
            out.push('\n');
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    let decoded = decode_entities(&out);
    decoded
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_keep_the_export_offset() {
        assert_eq!(
            telegram_html_date("14.01.2026 08:51:24 UTC-07:00").as_deref(),
            Some("2026-01-14T08:51:24-07:00")
        );
        assert_eq!(
            telegram_html_date("01.02.2020 00:00:01").as_deref(),
            Some("2020-02-01T00:00:01")
        );
        assert_eq!(telegram_html_date("nope"), None);
    }

    #[test]
    fn text_breaks_tags_and_entities() {
        assert_eq!(
            html_to_text("\nHi, it&apos;s <b>great</b><br>to &amp; fro &#128049;\n"),
            "Hi, it's great\nto & fro \u{1f431}"
        );
        assert_eq!(
            html_to_text("AT&T and &unknown; ok"),
            "AT&T and &unknown; ok"
        );
    }

    #[test]
    fn nested_divs_are_matched() {
        let html = "<div class=\"a\"><div>x</div>y</div><div>z</div>";
        assert_eq!(div_extent(html), Some(html.find("<div>z").unwrap()));
        assert_eq!(div_inner(html), Some("<div>x</div>y"));
    }
}

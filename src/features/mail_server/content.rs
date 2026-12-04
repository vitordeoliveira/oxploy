//! What a message holds, as the Inbox shows it: its text, or its HTML made safe to show,
//! the files it carries, and a line of it for the list.
//!
//! The HTML of a message comes from anyone, and the panel administers the whole server,
//! so nothing a message says may run in it. [`body`] keeps the tags and styles that lay
//! a message out, and drops scripts, forms, frames and event handlers. The page shows the
//! result in a frame of its own, served with a policy that lets nothing run, and lets no
//! image load from elsewhere. Such an image tells whoever sent it that the message was
//! opened, when and from where, so it loads only once the reader asks.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mail_parser::{MessageParser, MessagePart};

/// A file a message carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Its place among the message's parts, which names it in the URL that downloads it.
    pub part: usize,
    /// Its name, as the message gives it, or `attachment`.
    pub name: String,
    /// Its type, in lowercase, such as `application/pdf`.
    pub kind: String,
    /// Its size once decoded, in bytes.
    pub size: usize,
}

/// What a message says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Its text, for a message without HTML.
    Text(String),
    /// Its HTML made safe, as a document of its own.
    Html {
        document: String,
        /// Whether it points to images elsewhere that were left out, which the reader may
        /// ask for.
        blocked_images: bool,
    },
}

/// The image types a message may show inside its HTML. An SVG is a document that can run
/// scripts, so it is only ever downloaded.
const RASTER: [&str; 5] = ["image/png", "image/jpeg", "image/gif", "image/webp", "image/bmp"];

/// Whether a part of type `kind` may show inside a message, as an image: one of
/// [`RASTER`].
pub fn shows_inline(kind: &str) -> bool {
    RASTER.contains(&kind)
}

/// The type of `part`, in lowercase, such as `application/pdf`.
fn kind_of(part: &MessagePart<'_>) -> String {
    part.content_type()
        .map(|kind| match kind.subtype() {
            Some(subtype) => format!("{}/{}", kind.ctype(), subtype),
            None => kind.ctype().to_owned(),
        })
        .unwrap_or_else(|| "application/octet-stream".to_owned())
        .to_ascii_lowercase()
}

/// The files `message` carries, in their order. An image its HTML shows, by its
/// Content-ID, is not one.
pub fn attachments(message: &[u8]) -> Vec<Attachment> {
    let Some(parsed) = MessageParser::default().parse(message) else {
        return Vec::new();
    };
    parsed
        .parts()
        .enumerate()
        .filter(|(_, part)| part.is_attachment() && !(part.is_inline() && part.content_id().is_some()))
        .map(|(index, part)| Attachment {
            part: index,
            name: file_name(part.attachment_name().unwrap_or("attachment")),
            kind: kind_of(&part),
            size: part.decoded_len(),
        })
        .collect()
}

/// The part of `message` at `part`, as [`attachments`] numbers them, decoded, if it is a
/// file or an image the message shows.
pub fn attachment(message: &[u8], part: usize) -> Option<(Attachment, Vec<u8>)> {
    let parsed = MessageParser::default().parse(message)?;
    let found = parsed.parts().nth(part)?;
    if !found.is_attachment() && found.content_id().is_none() {
        return None;
    }
    let attachment = Attachment {
        part,
        name: file_name(found.attachment_name().unwrap_or("attachment")),
        kind: kind_of(&found),
        size: found.decoded_len(),
    };
    Some((attachment, found.decoded().into_owned()))
}

/// `name` as a file name to download under: without folders, quotes, control characters
/// or a dot in front, and not too long.
pub fn file_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | '/' | ':' | '*' | '?' | '<' | '>' | '|'))
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let cleaned: String = cleaned.chars().take(150).collect();
    if cleaned.is_empty() { "attachment".to_owned() } else { cleaned }
}

/// What `message` says: its HTML made safe when it has some, with the images it points
/// to elsewhere only when `images`, and the images it carries at `inline(part)`;
/// otherwise its text.
pub fn body(message: &[u8], images: bool, inline: impl Fn(usize) -> String) -> Body {
    let Some(parsed) = MessageParser::default().parse(message) else {
        return Body::Text(String::new());
    };
    let has_html = parsed.html_body().any(|part| part.is_content_type("text", "html"));
    if !has_html {
        let text: Vec<String> = parsed.text_bodies().map(|text| text.into_owned()).collect();
        return Body::Text(text.join("\n"));
    }
    let html: Vec<String> = parsed.html_bodies().map(|html| html.into_owned()).collect();
    // The images it carries, by Content-ID, which its HTML points to as `cid:<id>`.
    let images_here: HashMap<String, String> = parsed
        .parts()
        .enumerate()
        .filter_map(|(index, part)| {
            let id = part.content_id()?.trim().trim_matches(['<', '>']).to_ascii_lowercase();
            shows_inline(&kind_of(&part)).then(|| (id, inline(index)))
        })
        .collect();
    let (html, blocked_images) = safe_html(&html.join("\n"), images, images_here);
    Body::Html {
        document: document(&html),
        blocked_images,
    }
}

/// `html` with only the tags, attributes and styles that lay a message out, links that
/// open apart from the panel, the images of `images_here` by Content-ID, and the images
/// elsewhere only when `images`. Returns too whether it left some of those out.
fn safe_html(html: &str, images: bool, images_here: HashMap<String, String>) -> (String, bool) {
    let blocked = Arc::new(AtomicBool::new(false));
    let seen = blocked.clone();
    let mut builder = ammonia::Builder::default();
    builder
        // Messages lay themselves out with styles, which their frame keeps to itself.
        .rm_clean_content_tags(["style"])
        .add_tags(["style", "center", "font", "big", "small", "u"])
        .add_generic_attributes([
            "style", "class", "align", "valign", "bgcolor", "background", "width", "height", "border",
            "cellpadding", "cellspacing", "color", "dir",
        ])
        .add_tag_attributes("font", ["face", "size"])
        .add_url_schemes(["cid", "data"])
        .link_rel(Some("noopener noreferrer nofollow"))
        .strip_comments(true)
        .attribute_filter(move |element, attribute, value| {
            let lower = value.trim().to_ascii_lowercase();
            let image = matches!((element, attribute), ("img", "src") | (_, "background"));
            if !image {
                // Only an image may be data: a link to data: would open whatever it holds.
                if lower.starts_with("data:") && attribute != "style" {
                    return None;
                }
                return Some(value.into());
            }
            if let Some(id) = lower.strip_prefix("cid:") {
                return images_here.get(id.trim().trim_matches(['<', '>'])).map(|url| url.clone().into());
            }
            if lower.starts_with("data:image/") && !lower.starts_with("data:image/svg") {
                return Some(value.into());
            }
            if images && (lower.starts_with("https://") || lower.starts_with("http://")) {
                return Some(value.into());
            }
            seen.store(true, Ordering::Relaxed);
            None
        });
    let cleaned = builder.clean(html).to_string();
    // Styles may point to images elsewhere too, which the frame's policy keeps out.
    let styled = !images && {
        let lower = cleaned.to_ascii_lowercase();
        lower.contains("url(http") || lower.contains("url('http") || lower.contains("url(\"http")
    };
    (cleaned, blocked.load(Ordering::Relaxed) || styled)
}

/// `html` as a document of its own, white as a message is written for, with its links
/// opening in a tab apart.
fn document(html: &str) -> String {
    format!(
        concat!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><base target=\"_blank\">",
            "<style>html{{color-scheme:light}}",
            "body{{margin:0;padding:20px;background:#fff;color:#1f1f1f;overflow-wrap:anywhere;",
            "font:14px/1.6 -apple-system,BlinkMacSystemFont,\"Segoe UI\",Roboto,Helvetica,Arial,sans-serif}}",
            "img{{max-width:100%;height:auto}}a{{color:#0b57d0}}",
            "blockquote{{margin:0 0 0 .8ex;padding-left:1ex;border-left:1px solid #ccc}}",
            "</style></head><body>{}</body></html>",
        ),
        html
    )
}

/// The start of `text` on one line, for the list: at most `max` characters, the
/// whitespace between words made a single space.
pub fn snippet(text: &str, max: usize) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if line.chars().count() >= max {
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if line.chars().count() > max {
        let cut: String = line.chars().take(max).collect();
        format!("{}…", cut.trim_end())
    } else {
        line
    }
}

/// `bytes` as a size people read, such as `2.4 MB`.
pub fn size(bytes: usize) -> String {
    match bytes {
        ..1_000 => format!("{bytes} B"),
        ..1_000_000 => format!("{:.0} KB", bytes as f64 / 1_000.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message with HTML, an image it shows by Content-ID, an image elsewhere and a PDF.
    const RICH: &str = concat!(
        "From: Ana <ana@cliente.example>\r\n",
        "Subject: Roteiro\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"outer\"\r\n",
        "\r\n",
        "--outer\r\n",
        "Content-Type: multipart/related; boundary=\"inner\"\r\n",
        "\r\n",
        "--inner\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "\r\n",
        "<html><head><script>alert(1)</script><style>p{color:red}</style></head>",
        "<body><p onclick=\"steal()\">Ol\u{e1}!</p><img src=\"cid:logo@cliente\"><img src=\"https://track.example/p.gif\">",
        "<a href=\"javascript:steal()\">x</a><a href=\"https://cliente.example\">site</a>",
        "<form action=\"https://evil.example\"><input name=\"password\"></form><iframe src=\"https://evil.example\"></iframe></body></html>\r\n",
        "--inner\r\n",
        "Content-Type: image/png\r\n",
        "Content-ID: <logo@cliente>\r\n",
        "Content-Disposition: inline\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "iVBORw0KGgo=\r\n",
        "--inner--\r\n",
        "--outer\r\n",
        "Content-Type: application/pdf; name=\"../../roteiro \\\"final\\\".pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"../../roteiro \\\"final\\\".pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "JVBERi0xLjQ=\r\n",
        "--outer--\r\n",
    );

    #[test]
    fn html_keeps_its_layout_but_nothing_that_runs_or_tracks() {
        let inline = |part: usize| format!("/inline/{part}");
        let Body::Html { document, blocked_images } = body(RICH.as_bytes(), false, inline) else {
            panic!("an HTML body");
        };
        assert!(blocked_images, "the image elsewhere waits for the reader");
        assert!(!document.contains("<script") && !document.contains("alert(1)"), "{document}");
        assert!(!document.contains("onclick") && !document.contains("javascript:"), "{document}");
        assert!(!document.contains("<form") && !document.contains("<input") && !document.contains("<iframe"), "{document}");
        assert!(!document.contains("track.example"), "{document}");
        assert!(document.contains("<style>p{color:red}</style>"), "its styles stay: {document}");
        assert!(document.contains("Olá!"));
        assert!(document.contains("href=\"https://cliente.example\""));
        assert!(document.contains("rel=\"noopener noreferrer nofollow\""));
        let logo = attachments(RICH.as_bytes());
        assert_eq!(logo.len(), 1, "the logo shows in the text, and is no file: {logo:?}");
        assert!(document.contains("src=\"/inline/"), "the image it carries shows: {document}");

        let Body::Html { document, blocked_images } = body(RICH.as_bytes(), true, inline) else {
            panic!("an HTML body");
        };
        assert!(!blocked_images);
        assert!(document.contains("src=\"https://track.example/p.gif\""), "once the reader asks");
    }

    #[test]
    fn a_file_is_listed_and_downloaded_under_a_safe_name() {
        let files = attachments(RICH.as_bytes());
        let pdf = &files[0];
        assert_eq!((pdf.name.as_str(), pdf.kind.as_str()), ("roteiro final.pdf", "application/pdf"));
        let (found, bytes) = attachment(RICH.as_bytes(), pdf.part).unwrap();
        assert_eq!(found, *pdf);
        assert_eq!(bytes, b"%PDF-1.4");
        assert_eq!(bytes.len(), pdf.size);
        assert!(attachment(RICH.as_bytes(), 0).is_none(), "the message itself is no file");

        assert_eq!(file_name("..\\..\\.secret\r\n.txt"), "secret.txt");
        assert_eq!(file_name("\"\""), "attachment");
        assert!(shows_inline("image/png") && !shows_inline("image/svg+xml") && !shows_inline("text/html"));
    }

    #[test]
    fn a_message_without_html_is_its_text() {
        let plain = "Subject: Oi\r\n\r\nLinha um\r\n\r\nLinha dois\r\n";
        assert_eq!(body(plain.as_bytes(), false, |_| String::new()), Body::Text("Linha um\r\n\r\nLinha dois\r\n".to_owned()));
        assert!(attachments(plain.as_bytes()).is_empty());
    }

    #[test]
    fn the_list_shows_a_line_of_each() {
        assert_eq!(snippet("  Olá,\r\n\r\n  tudo   bem? ", 50), "Olá, tudo bem?");
        assert_eq!(snippet("uma frase bem longa demais", 10), "uma frase…");
        assert_eq!(size(512), "512 B");
        assert_eq!(size(2_400), "2 KB");
        assert_eq!(size(2_400_000), "2.4 MB");
    }
}

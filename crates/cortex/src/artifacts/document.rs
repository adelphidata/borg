//! An artifact as one HTML file that stands alone: what a share link
//! serves, and what an export saves.
//!
//! The file carries the viewer (the apps' own components, built as one
//! script and one style sheet) and the artifact beside it as data. It loads
//! nothing: a view is drawn from the data in the file, and a page is shown
//! in the same frame the apps show it in.
//!
//! The policy is in the file itself, so a copy opened from a disk is held to
//! it too. A server sends the same policy as a header.

use base64::Engine as _;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{page, Kind};

/// The viewer: one script and one style sheet, as the web build made them.
#[derive(Debug, Clone, Copy)]
pub struct Viewer<'a> {
    pub script: &'a str,
    pub style: &'a str,
}

/// An artifact as a file, and the policy it is held to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub html: String,
    /// The content security policy. It is in `html` already; a server sends
    /// it as a header as well.
    pub policy: String,
}

/// The id of the element that holds the artifact as JSON.
pub const DATA_ELEMENT: &str = "borg-artifact";

/// `text` as it may stand inside a `<script>` element: nothing in it closes
/// the element or opens a comment.
///
/// Only the `<` of `</script` and of `<!--` is rewritten, as `\x3c`. A
/// script holds those only inside a string, a pattern or a template, where
/// `\x3c` reads as `<`. Any other `<` stays: a pattern such as `/</g` ends
/// at its own `/`, and an escape put before that `/` would break it.
fn in_script(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let after = &from[1..];
        let closes = after
            .get(..7)
            .is_some_and(|next| next.eq_ignore_ascii_case("/script"));
        out.push_str(if closes || after.starts_with("!--") {
            "\\x3c"
        } else {
            "<"
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `text` as it may stand inside a `<style>` element.
fn in_style(text: &str) -> String {
    text.replace("</", "<\\/")
}

/// `text` as the text of an element or the value of a quoted attribute.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The file for one version of an artifact.
///
/// `hosts` are the sites a page may use (`artifacts.page_allowed_hosts`); a
/// view uses none.
pub fn document(
    viewer: Viewer<'_>,
    kind: Kind,
    title: &str,
    content: &str,
    hosts: &[String],
) -> Document {
    made(viewer, kind, title, content, hosts, None)
}

/// The file for a view behind a link that takes requests
/// (`artifacts::requests`).
///
/// It differs from [`document`] in two things. Its policy lets the viewer
/// send to the address the file came from, and to no other. And it carries
/// `ticket`, which the viewer sends back with a request: proof that the
/// request comes from a file this Borg served.
pub fn view_that_takes_requests(
    viewer: Viewer<'_>,
    title: &str,
    content: &str,
    ticket: &str,
) -> Document {
    made(viewer, Kind::View, title, content, &[], Some(ticket))
}

fn made(
    viewer: Viewer<'_>,
    kind: Kind,
    title: &str,
    content: &str,
    hosts: &[String],
    ticket: Option<&str>,
) -> Document {
    let script = in_script(viewer.script);
    let frame_policy = match kind {
        Kind::View => String::new(),
        Kind::Page => page::policy(hosts),
    };
    let policy = match kind {
        // The viewer is the one script that runs, named by its hash. The
        // data beside it is not script and is not run.
        Kind::View => format!(
            "default-src 'none'; script-src 'sha256-{}'; style-src 'unsafe-inline'; \
             img-src data:; font-src data:; {}base-uri 'none'; form-action 'none'",
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script.as_bytes())),
            // The viewer is our own code and the one script that runs. With
            // a ticket it may ask the address it came from, and no other.
            if ticket.is_some() {
                "connect-src 'self'; "
            } else {
                ""
            },
        ),
        // A frame with no address of its own is held to the policy of the
        // file that holds it, so the file takes the page's policy: the page
        // then has no more than the apps give it, and with no source for
        // frames in that policy the frame cannot go to an address. The one
        // thing more is the file's own base address, below.
        Kind::Page => page::holder_policy(hosts),
    };
    // A page reads the base address of the file around its frame. Behind a
    // link that address is the link, so the file names another.
    let base = match kind {
        Kind::View => String::new(),
        Kind::Page => format!("<base href=\"{}\">\n", page::HOLDER_BASE),
    };
    // `<` never stands in the data as itself, so nothing in it can close
    // the element; a JSON reader gives it back.
    let mut data = json!({
        "kind": kind.as_str(),
        "title": title,
        "content": content,
        "policy": frame_policy,
    });
    if let Some(ticket) = ticket {
        data["requests"] = json!({ "ticket": ticket });
    }
    let data = data.to_string().replace('<', "\\u003c");
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{policy}\">\n{base}\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <meta name=\"robots\" content=\"noindex\">\n\
         <title>{title}</title>\n<style>{style}</style>\n</head>\n<body>\n\
         <div id=\"root\"></div>\n\
         <script type=\"application/json\" id=\"{DATA_ELEMENT}\">{data}</script>\n\
         <script>{script}</script>\n</body>\n</html>\n",
        policy = escaped(&policy),
        title = escaped(title),
        style = in_style(viewer.style),
    );
    Document { html, policy }
}

/// A name for the file of an artifact called `title`: its letters and
/// digits, so it is a file name on any system.
pub fn file_name(title: &str) -> String {
    let mut name = String::new();
    for c in title.chars() {
        if c.is_alphanumeric() {
            name.extend(c.to_lowercase());
        } else if !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
        if name.chars().count() >= 60 {
            break;
        }
    }
    let name = name.trim_end_matches('-');
    if name.is_empty() {
        "view.html".to_owned()
    } else {
        format!("{name}.html")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWER: Viewer<'static> = Viewer {
        script: "document.title='</script><script>alert(1)</script>';var re=/<!--/;",
        style: "body{margin:0}",
    };

    /// The text of the first `<tag …>` element of `html`, by a plain scan:
    /// what a browser would take for that element's content.
    fn element<'a>(html: &'a str, open: &str, close: &str) -> &'a str {
        let start = html.find(open).expect(open) + open.len();
        let end = html[start..].find(close).expect(close);
        &html[start..start + end]
    }

    /// How many times `html` closes a script element, in any letter case.
    fn closers(html: &str) -> usize {
        html.to_ascii_lowercase().matches("</script").count()
    }

    fn data_of(html: &str) -> serde_json::Value {
        let text = element(
            html,
            "<script type=\"application/json\" id=\"borg-artifact\">",
            "</script>",
        );
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn a_view_is_data_beside_the_one_script_the_policy_names() {
        let spec =
            r#"{"widgets":[{"type":"text","markdown":"</script><script>alert(2)</script>"}]}"#;
        let made = document(VIEWER, Kind::View, "Sales <b> & \"co\"", spec, &[]);

        // The data reads back as it was given, and nothing in it ends its
        // element early.
        let data = data_of(&made.html);
        assert_eq!(data["kind"], "view");
        assert_eq!(data["title"], "Sales <b> & \"co\"");
        assert_eq!(data["content"], spec);
        assert_eq!(data["policy"], "");

        // The file has two script elements, and each ends where the file
        // ends it: the title, the data and the viewer's own text close none
        // early. (Only a closing tag ends a script element.)
        assert_eq!(closers(&made.html), 2, "{}", made.html);
        assert!(made
            .html
            .contains("<title>Sales &lt;b&gt; &amp; &quot;co&quot;</title>"));

        // The policy names the viewer by the hash of the text that is in
        // the file, and lets no other script run.
        let viewer = element(&made.html, "</script>\n<script>", "</script>");
        let hash =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(viewer.as_bytes()));
        assert!(
            made.policy
                .contains(&format!("script-src 'sha256-{hash}';")),
            "{}",
            made.policy
        );
        assert!(!made.policy.contains("script-src 'unsafe-inline'"));
        assert!(made.policy.starts_with("default-src 'none';"));
        // A file opened from a disk has no header: the policy is in it.
        assert!(made.html.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">",
            made.policy.replace('"', "&quot;")
        )));
        // The policy stands before anything that could run.
        assert!(made.html.find("Content-Security-Policy") < made.html.find("<script"));
        // A view has no frame, so nothing reads its base: it sets none.
        assert!(!made.html.contains("<base"));
        assert!(made.policy.contains("base-uri 'none'"));
    }

    /// The viewer is a real script: a pattern in it that matches `<` must
    /// still be that pattern in the file, or the script does not run at all.
    #[test]
    fn the_viewer_script_runs_as_written_and_cannot_end_its_own_element() {
        for (written, in_file) in [
            // A `<` that ends nothing is left alone, also before a `/`.
            (r#"s.replace(/</g,"&lt;")"#, r#"s.replace(/</g,"&lt;")"#),
            ("a</b/.test(c)", "a</b/.test(c)"),
            ("if(a<b&&c<!d)", "if(a<b&&c<!d)"),
            // What would end the element or open a comment reads the same
            // to the script and is no markup to the file.
            (r#"x="</script>""#, r#"x="\x3c/script>""#),
            (r#"x="</SCRIPT >""#, r#"x="\x3c/SCRIPT >""#),
            (r#"x="<!--<script>""#, r#"x="\x3c!--<script>""#),
            ("é</script", "é\\x3c/script"),
            ("<", "<"),
            ("</scrip", "</scrip"),
        ] {
            assert_eq!(in_script(written), in_file, "{written}");
        }

        let viewer = Viewer {
            script: r#"var t=s.replace(/</g,"&lt;")+"</script><!--";run(t)"#,
            style: "",
        };
        let made = document(viewer, Kind::View, "Sales", "{}", &[]);
        let script = element(&made.html, "</script>\n<script>", "</script>");
        assert_eq!(
            script,
            r#"var t=s.replace(/</g,"&lt;")+"\x3c/script>\x3c!--";run(t)"#
        );
        assert_eq!(closers(&made.html), 2, "{}", made.html);
        assert!(!made.html.contains("<!--"));
    }

    #[test]
    fn a_page_is_held_to_the_policy_the_apps_hold_it_to() {
        let html = "<h1>Hi</h1><script>fetch('https://far.example')</script>";
        let made = document(VIEWER, Kind::Page, "Tool", html, &[]);
        let data = data_of(&made.html);
        assert_eq!(data["kind"], "page");
        assert_eq!(data["content"], html);
        // The frame gets the policy the apps give a page, whole.
        assert_eq!(data["policy"], page::policy(&[]));
        // The file has the same one but for its own base address: the page
        // reads the base of the file around it, which behind a link is the
        // link. The file names the frame's own name instead, and the page
        // itself may still set none.
        assert_eq!(
            made.policy,
            page::policy(&[]).replace("base-uri 'none'", "base-uri about:")
        );
        assert_ne!(made.policy, page::policy(&[]));
        let base = made
            .html
            .find("<base href=\"about:srcdoc\">")
            .expect("base");
        assert!(made.html.find("Content-Security-Policy").unwrap() < base);
        assert!(base < made.html.find("<script").unwrap());
        // The page's markup is data here: it ends no element of the file
        // and opens none.
        assert_eq!(closers(&made.html), 2, "{}", made.html);
        assert!(!made.html.contains("<h1>"));

        // A site the owner allowed is in the policy, for the file and the
        // frame alike.
        let with_host = document(
            VIEWER,
            Kind::Page,
            "Tool",
            html,
            &["cdn.example.com".to_owned()],
        );
        assert!(with_host.policy.contains("https://cdn.example.com"));
        assert_eq!(
            data_of(&with_host.html)["policy"],
            page::policy(&["cdn.example.com".to_owned()])
        );
    }

    #[test]
    fn a_file_is_named_for_its_title() {
        for (title, name) in [
            ("Q1 Sales: by region!", "q1-sales-by-region.html"),
            ("  ../../etc/passwd ", "etc-passwd.html"),
            ("Übersicht 2026", "übersicht-2026.html"),
            ("///", "view.html"),
            ("", "view.html"),
        ] {
            assert_eq!(file_name(title), name, "{title:?}");
        }
        assert!(file_name(&"long ".repeat(100)).chars().count() <= 66);
    }

    #[test]
    fn only_a_view_made_to_take_requests_may_send_anywhere_and_only_home() {
        let plain = document(VIEWER, Kind::View, "Sales", "{}", &[]);
        assert!(!plain.policy.contains("connect-src"), "{}", plain.policy);
        assert!(data_of(&plain.html).get("requests").is_none());

        let asks = view_that_takes_requests(VIEWER, "Sales", "{}", "9.abc</script>");
        // Everything else is as it was: the one script, and nothing loaded.
        assert_eq!(
            asks.policy.replace("connect-src 'self'; ", ""),
            plain.policy
        );
        assert!(
            asks.policy.contains("; connect-src 'self'; "),
            "{}",
            asks.policy
        );
        assert!(asks.html.contains(&escaped(&asks.policy)));
        // The ticket reads back as given and ends no element.
        assert_eq!(data_of(&asks.html)["requests"]["ticket"], "9.abc</script>");
        assert_eq!(closers(&asks.html), 2, "{}", asks.html);
    }
}

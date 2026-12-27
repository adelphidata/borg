//! A page: one HTML file the model wrote, for what the widget catalog cannot
//! say (a small tool, a game, a diagram that moves).
//!
//! A page is code nobody has read, so it is shown as untrusted content. The
//! surface that shows it puts it in a frame with no origin, and in front of
//! the page goes the policy made here: nothing loads from the network and
//! nothing is sent to it, but for the hosts the owner allowed. The frame's
//! own surroundings stop it from going to another address.
//!
//! This module owns what is decided once for every surface: the size a page
//! may have, which hosts may be allowed and how the policy names them, and
//! how an edit changes a page.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::spec::Faults;

/// What one version of a page may weigh.
pub const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// How many edits one call may carry.
pub const MAX_EDITS: usize = 50;
/// How many hosts the owner may allow.
pub const MAX_HOSTS: usize = 20;
/// How many hosts a reply names when a page asks for what it cannot load.
const NAMED_HOSTS: usize = 5;

/// Whether `host` is a host name as the policy may name it: letters, digits
/// and hyphens in at least two labels, a leading `*.` for every host under a
/// name, and a port. Nothing else passes, so a host can never carry a
/// directive of its own into the policy.
fn is_host(host: &str) -> bool {
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if let Some(port) = port {
        if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    let name = name.strip_prefix("*.").unwrap_or(name);
    let labels: Vec<&str> = name.split('.').collect();
    labels.len() >= 2
        && name.len() <= 253
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// The hosts a person wrote, apart by commas or spaces. An address is taken
/// for its host (`https://cdn.example.com/` is `cdn.example.com`).
pub fn parse_hosts(raw: &str) -> Result<Vec<String>, String> {
    let mut hosts: Vec<String> = Vec::new();
    for word in raw
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|word| !word.is_empty())
    {
        let lower = word.to_ascii_lowercase();
        if lower.starts_with("http://") {
            return Err(format!(
                "{word} is not secure; a page can load from https hosts only"
            ));
        }
        let host = lower
            .strip_prefix("https://")
            .unwrap_or(&lower)
            .trim_end_matches('/');
        if !is_host(host) {
            return Err(format!(
                "{word} is not a host name; write one like cdn.example.com"
            ));
        }
        if !hosts.iter().any(|known| known == host) {
            hosts.push(host.to_owned());
        }
    }
    if hosts.len() > MAX_HOSTS {
        return Err(format!("up to {MAX_HOSTS} hosts can be allowed"));
    }
    Ok(hosts)
}

/// Whether the allowed `hosts` cover `host`.
fn allows(hosts: &[String], host: &str) -> bool {
    hosts
        .iter()
        .any(|allowed| match allowed.strip_prefix("*.") {
            Some(parent) => host
                .strip_suffix(parent)
                .is_some_and(|rest| rest.ends_with('.')),
            None => allowed == host,
        })
}

/// The content security policy a page is shown under.
///
/// With no host allowed the page has no network at all: it runs its own
/// inline code and shows what it carries in itself.
pub fn policy(hosts: &[String]) -> String {
    policy_with_base(hosts, "'none'")
}

/// The base address of a file that holds a page's frame outside the apps.
///
/// A frame with no address of its own takes the base address of the
/// document around it, and a page can read that. Behind a share link the
/// address is the link, which is the whole credential. So the file gives
/// itself this base, the frame's own name for itself, and the page reads
/// that and no more. A base set inside the frame would not do: the page
/// could take it away.
pub const HOLDER_BASE: &str = "about:srcdoc";

/// The policy of a file that holds a page's frame outside the apps: the
/// page's policy, which the frame is also held to, with [`HOLDER_BASE`] let
/// through as the file's base address. The frame keeps [`policy`] as well,
/// so the page itself still sets no base.
pub fn holder_policy(hosts: &[String]) -> String {
    policy_with_base(hosts, "about:")
}

fn policy_with_base(hosts: &[String], base: &str) -> String {
    let allowed: String = hosts
        .iter()
        .filter(|host| is_host(host))
        .map(|host| format!(" https://{host}"))
        .collect();
    let connect = if allowed.is_empty() {
        " 'none'"
    } else {
        allowed.as_str()
    };
    format!(
        "default-src 'none'; \
         script-src 'unsafe-inline' 'unsafe-eval'{allowed}; \
         style-src 'unsafe-inline'{allowed}; \
         img-src data: blob:{allowed}; \
         font-src data:{allowed}; \
         media-src data: blob:{allowed}; \
         connect-src{connect}; \
         worker-src blob:; \
         form-action 'none'; \
         base-uri {base}; \
         webrtc 'block'"
    )
}

/// A page as the model sent it, checked: it must hold something and fit.
pub fn check(html: &str, faults: &mut Faults) {
    if html.trim().is_empty() {
        faults.note("html", "a page needs its HTML");
    } else if html.len() > MAX_PAGE_BYTES {
        faults.note(
            "html",
            format!(
                "the page is {} KB and one may hold {} KB; make it smaller",
                html.len() / 1024,
                MAX_PAGE_BYTES / 1024
            ),
        );
    }
}

/// `html` after `edits`, each `{"old": …, "new": …}`, applied in order. Each
/// `old` must be in the page once as the page stands when its turn comes;
/// otherwise the fault says which edit and why, and nothing is changed.
pub fn apply_edits(html: &str, edits: &Value, faults: &mut Faults) -> Option<String> {
    let Some(list) = edits.as_array().filter(|list| !list.is_empty()) else {
        faults.note(
            "edits",
            "give a list of {\"old\": text in the page, \"new\": text in its place}",
        );
        return None;
    };
    if list.len() > MAX_EDITS {
        faults.note(
            "edits",
            format!("up to {MAX_EDITS} edits in one call; send `html` for a larger change"),
        );
        return None;
    }
    let mut page = html.to_owned();
    let mut sound = true;
    for (i, edit) in list.iter().enumerate() {
        let at = format!("edits[{i}]");
        let (Some(old), Some(new)) = (
            edit.get("old").and_then(Value::as_str),
            edit.get("new").and_then(Value::as_str),
        ) else {
            faults.note(&at, "needs `old` and `new` as text");
            sound = false;
            continue;
        };
        if old.is_empty() {
            faults.note(&format!("{at}.old"), "must not be empty");
            sound = false;
            continue;
        }
        // After a fault the page is no longer what the later edits expect.
        if !sound {
            continue;
        }
        match page.matches(old).count() {
            1 => page = page.replacen(old, new, 1),
            0 => {
                faults.note(
                    &format!("{at}.old"),
                    "is not in the page; copy the text as the page has it",
                );
                sound = false;
            }
            n => {
                faults.note(
                    &format!("{at}.old"),
                    format!(
                        "is in the page {n} times; add the text around it until it is there once"
                    ),
                );
                sound = false;
            }
        }
    }
    sound.then_some(page)
}

/// A host in an address, after the scheme.
const HOST: &str = r"(?:https?:)?//([a-z0-9.-]+(?::\d+)?)";

/// The places a page loads something from: `src`, a `<link>`, a style
/// sheet's `url()` and `@import`, a `fetch` and a module `import`. A plain
/// link to another site is not a load.
#[allow(clippy::expect_used)]
static LOADS: LazyLock<Regex> = LazyLock::new(|| {
    let quote = r#"["'`]?\s*"#;
    Regex::new(&format!(
        r#"(?i)(?:\bsrc\s*=\s*{quote}|<link\b[^>]*\bhref\s*=\s*{quote}|\burl\(\s*{quote}|@import\s+{quote}|\bfetch\(\s*{quote}|\bimport\s*\(?\s*{quote}|\bfrom\s+{quote}){HOST}"#
    ))
    .expect("the pattern is a constant")
});

/// The hosts `html` loads from that the policy for `hosts` forbids, each
/// once and in the order they appear. A page that names one will not work as
/// its writer meant, so the writer is told.
pub fn blocked_loads(html: &str, hosts: &[String]) -> Vec<String> {
    let (_, mut blocked) = loads(html, hosts);
    blocked.truncate(NAMED_HOSTS);
    blocked
}

/// Every host a page names in what it loads, each once and in the order it
/// appears, in two lists: the hosts `hosts` lets the page reach, and the
/// hosts the policy stops. Neither list is cut short, so no host a page
/// reaches can hide behind others it names first.
pub fn loads(html: &str, hosts: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut reached, mut blocked): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for found in LOADS.captures_iter(html) {
        let host = found[1].to_ascii_lowercase();
        let into = if allows(hosts, &host) {
            &mut reached
        } else {
            &mut blocked
        };
        if !into.contains(&host) {
            into.push(host);
        }
    }
    (reached, blocked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hosts(raw: &str) -> Vec<String> {
        parse_hosts(raw).unwrap()
    }

    #[test]
    fn hosts_are_read_from_commas_spaces_and_addresses_each_once() {
        assert_eq!(
            hosts(
                "cdn.example.com, https://Fonts.Example.com/  *.example.org:8443\ncdn.example.com"
            ),
            ["cdn.example.com", "fonts.example.com", "*.example.org:8443"]
        );
        assert!(hosts("  ").is_empty());
    }

    #[test]
    fn what_is_not_a_secure_host_name_is_refused() {
        for (raw, why) in [
            ("http://cdn.example.com", "not secure"),
            ("'unsafe-inline'", "not a host name"),
            ("cdn.example.com;script-src", "not a host name"),
            ("cdn.example.com/lib.js", "not a host name"),
            ("example", "not a host name"),
            ("*", "not a host name"),
            ("*.com", "not a host name"),
            ("a..com", "not a host name"),
            ("-a.com", "not a host name"),
            ("a.com:port", "not a host name"),
        ] {
            let said = parse_hosts(raw).expect_err(raw);
            assert!(said.contains(why), "{raw}: {said}");
        }
        let many: Vec<String> = (0..=MAX_HOSTS)
            .map(|n| format!("h{n}.example.com"))
            .collect();
        assert!(parse_hosts(&many.join(","))
            .unwrap_err()
            .contains("up to 20"));
    }

    /// The sources one directive of a policy names.
    fn directive<'a>(policy: &'a str, name: &str) -> Vec<&'a str> {
        policy
            .split(';')
            .map(str::trim)
            .find_map(|d| d.strip_prefix(name)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("no {name} in {policy}"))
            .split(' ')
            .collect()
    }

    #[test]
    fn a_page_has_no_network_until_a_host_is_allowed() {
        let closed = policy(&[]);
        assert_eq!(directive(&closed, "default-src"), ["'none'"]);
        assert_eq!(directive(&closed, "connect-src"), ["'none'"]);
        assert_eq!(directive(&closed, "form-action"), ["'none'"]);
        assert_eq!(directive(&closed, "img-src"), ["data:", "blob:"]);
        assert!(!closed.contains("http"), "{closed}");

        let open = policy(&hosts("cdn.example.com *.example.org"));
        for name in [
            "script-src",
            "style-src",
            "img-src",
            "font-src",
            "media-src",
            "connect-src",
        ] {
            let sources = directive(&open, name);
            assert!(
                sources.ends_with(&["https://cdn.example.com", "https://*.example.org"]),
                "{name}: {sources:?}"
            );
        }
        // Allowing a host opens nothing else.
        assert_eq!(directive(&open, "default-src"), ["'none'"]);
        assert_eq!(directive(&open, "form-action"), ["'none'"]);
    }

    #[test]
    fn a_stored_host_that_is_no_host_never_reaches_the_policy() {
        let stored = vec![
            "cdn.example.com".to_owned(),
            "x.com; script-src *".to_owned(),
            "*".to_owned(),
        ];
        let made = policy(&stored);
        assert_eq!(
            directive(&made, "script-src"),
            [
                "'unsafe-inline'",
                "'unsafe-eval'",
                "https://cdn.example.com"
            ]
        );
        assert_eq!(made.matches("script-src").count(), 1);
    }

    #[test]
    fn edits_apply_in_order_and_each_sees_the_one_before() {
        let mut faults = Faults::default();
        let page = apply_edits(
            "<h1>Old</h1><p>one</p>",
            &json!([{"old": "Old", "new": "New"}, {"old": "<h1>New</h1>", "new": "<h2>New</h2>"}]),
            &mut faults,
        );
        assert_eq!(page.as_deref(), Some("<h2>New</h2><p>one</p>"));
        assert!(faults.is_empty());
    }

    #[test]
    fn an_edit_that_does_not_name_one_place_changes_nothing_and_says_why() {
        for (edits, said) in [
            (
                json!([{"old": "missing", "new": "x"}]),
                "edits[0].old: is not in the page",
            ),
            (
                json!([{"old": "<p>", "new": "x"}]),
                "edits[0].old: is in the page 2 times",
            ),
            (
                json!([{"old": "", "new": "x"}]),
                "edits[0].old: must not be empty",
            ),
            (json!([{"old": "a"}]), "edits[0]: needs `old` and `new`"),
            (json!([]), "edits: give a list"),
            (json!("a → b"), "edits: give a list"),
            (
                json!([{"old": "<p>a</p>", "new": "x"}, {"old": "nowhere", "new": "y"}]),
                "edits[1].old: is not in the page",
            ),
        ] {
            let mut faults = Faults::default();
            let page = apply_edits("<p>a</p><p>b</p>", &edits, &mut faults);
            assert_eq!(page, None, "{edits}");
            let lines = faults.into_lines();
            assert!(
                lines.iter().any(|l| l.starts_with(said)),
                "{edits}: {lines:?}"
            );
        }
        let mut faults = Faults::default();
        let many: Vec<Value> = (0..=MAX_EDITS)
            .map(|_| json!({"old": "a", "new": "b"}))
            .collect();
        assert_eq!(apply_edits("a", &json!(many), &mut faults), None);
        assert!(faults.into_lines()[0].contains("up to 50 edits"));
    }

    #[test]
    fn a_page_must_hold_something_and_fit() {
        let said = |html: &str| {
            let mut faults = Faults::default();
            check(html, &mut faults);
            faults.into_lines()
        };
        assert!(said("<p>hi</p>").is_empty());
        assert!(said(" \n ")[0].contains("needs its HTML"));
        assert!(said(&"x".repeat(MAX_PAGE_BYTES + 1))[0].contains("2048 KB"));
    }

    #[test]
    fn the_hosts_a_page_cannot_load_from_are_named_once_each() {
        let html = r#"
            <script src="https://cdn.example.com/chart.js"></script>
            <script src='//CDN.example.com/other.js'></script>
            <link rel="stylesheet" href="https://fonts.example.net/css">
            <style>@import "https://styles.example.org/a.css"; body { background: url(https://img.example.io/bg.png) }</style>
            <img src=https://pics.example.com/a.png>
            <script type="module">import x from "https://esm.example.dev/x"; fetch('https://api.example.com/v1')</script>
            <a href="https://www.example.com/read-more">a link is not a load</a>
            <img src="data:image/png;base64,AAAA">
        "#;
        assert_eq!(
            blocked_loads(html, &hosts("pics.example.com *.example.org")),
            [
                "cdn.example.com",
                "fonts.example.net",
                "img.example.io",
                "esm.example.dev",
                "api.example.com"
            ]
        );
        assert!(blocked_loads("<p>all inline</p><script>let src = 1</script>", &[]).is_empty());
        // A wildcard covers the hosts under a name, not the name itself.
        assert_eq!(
            blocked_loads(
                r#"<img src="https://example.org/a.png">"#,
                &hosts("*.example.org")
            ),
            ["example.org"]
        );
    }
}

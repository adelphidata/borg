use crossterm::terminal;
use ratatui::style::Color;
use std::io::Write;
use std::sync::OnceLock;

/// One color as the terminal reports it: red, green, blue.
type Rgb = (u8, u8, u8);

/// Cached terminal background RGB, queried once via OSC 11.
static TERMINAL_BG: OnceLock<Option<(u8, u8, u8)>> = OnceLock::new();
/// Cached terminal foreground RGB, queried once via OSC 10.
static TERMINAL_FG: OnceLock<Option<(u8, u8, u8)>> = OnceLock::new();

/// RAII guard that restores cooked mode on drop.
struct RawModeGuard;

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // Drop can't propagate; a stuck raw mode is corrected by the TUI's own restore path.
        let _ = terminal::disable_raw_mode();
    }
}

/// Query the terminal's actual foreground and background colors via OSC 10 / 11.
/// Must be called **before** entering the alternate screen, as some terminals
/// don't respond to OSC queries inside the alt buffer.
pub(super) fn query_terminal_bg() {
    if TERMINAL_BG.get().is_some() && TERMINAL_FG.get().is_some() {
        return;
    }
    let (bg, fg) = probe_default_colors();
    TERMINAL_BG.get_or_init(|| bg.or_else(colorfgbg_background));
    TERMINAL_FG.get_or_init(|| fg);
}

/// The background the `COLORFGBG` variable implies (rxvt-family terminals),
/// for a terminal that did not answer OSC 11.
fn colorfgbg_background() -> Option<(u8, u8, u8)> {
    let val = std::env::var("COLORFGBG").ok()?;
    let bg_idx = val.rsplit(';').next()?.trim().parse::<u8>().ok()?;
    let is_light = bg_idx == 7 || bg_idx >= 9;
    Some(if is_light {
        (240, 240, 240)
    } else {
        (30, 30, 30)
    })
}

/// OSC 11 (background), OSC 10 (foreground), then DA1 (`CSI c`).
const DEFAULT_COLORS_QUERY: &[u8] = b"\x1b]11;?\x07\x1b]10;?\x07\x1b[c";

/// Ask for both default colors in one round trip. Returns (background,
/// foreground).
///
/// The two queries used to go out one after the other, each with its own
/// deadline. A terminal that answers neither cost two full deadlines at
/// every start, and a reply that came after its deadline was read by the
/// input loop as typed text (`]11;rgb:…` in the composer). Every terminal
/// answers DA1, and answers in the order asked, so the DA1 reply marks the
/// end: what came before it is all there will be. A terminal with no
/// OSC 10/11 costs one round trip, and one that is slow is waited for up to
/// the two deadlines the serial probes had between them.
fn probe_default_colors() -> (Option<Rgb>, Option<Rgb>) {
    let deadline = super::constants::TERMINAL_COLOR_PROBE_TIMEOUT * 2;
    let Some(reply) = query_terminal(
        DEFAULT_COLORS_QUERY,
        deadline,
        super::tui_lifecycle::da1_reply_complete,
    ) else {
        return (None, None);
    };
    (
        parse_osc_color_reply(&reply, 11),
        parse_osc_color_reply(&reply, 10),
    )
}

/// Cached terminal background color (None if not detected).
pub(super) fn default_bg() -> Option<(u8, u8, u8)> {
    TERMINAL_BG.get().copied().flatten()
}

/// Cached terminal foreground color (None if not detected).
pub(super) fn default_fg() -> Option<(u8, u8, u8)> {
    TERMINAL_FG.get().copied().flatten()
}

/// True when the detected terminal background is light. Returns `false`
/// when the background is unknown (dark is our default styling target).
pub(super) fn is_light_terminal() -> bool {
    match default_bg() {
        Some((r, g, b)) => luminance(r, g, b) > 128.0,
        None => false,
    }
}

/// Write `query` to the terminal and read its reply from stdin.
///
/// Briefly enters raw mode, sends the query, reads raw bytes using `poll(2)`
/// until `timeout` has passed — stopping as soon as `is_complete` says the
/// reply is whole — then restores terminal state.
/// Returns `None` when nothing arrived before the deadline. Every byte read
/// is consumed here and never reaches the input loop, so a probe must run
/// before the TUI starts reading events.
#[cfg(unix)]
pub(super) fn query_terminal(
    query: &[u8],
    timeout: std::time::Duration,
    is_complete: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    let was_raw = terminal::is_raw_mode_enabled().unwrap_or(false);
    let _guard = if !was_raw {
        terminal::enable_raw_mode().ok()?;
        Some(RawModeGuard)
    } else {
        None
    };

    let mut stdout = std::io::stdout();
    // If the OSC query can't be written the read below just times out and we fall
    // back to the default palette — nothing actionable to report here.
    let _ = stdout.write_all(query);
    let _ = stdout.flush();

    // Two color replies and a DA1 reply with a long attribute list.
    let mut buf = [0u8; 256];
    let mut total = 0usize;
    let deadline = std::time::Instant::now() + timeout;

    let stdin = std::io::stdin();
    let fd = stdin.as_raw_fd();
    let mut stdin_lock = stdin.lock();

    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };

    loop {
        let remaining = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as i32;
        if remaining <= 0 || total >= buf.len() {
            break;
        }
        // SAFETY: `poll_fd` is a valid stack-allocated `pollfd` with fd=stdin;
        // we pass a count of 1 matching the single-entry array.
        let ret = unsafe { libc::poll(&mut poll_fd, 1, remaining) };
        if ret <= 0 {
            break;
        }
        let n = stdin_lock.read(&mut buf[total..]).unwrap_or(0);
        if n == 0 {
            break;
        }
        total += n;
        if is_complete(&buf[..total]) {
            break;
        }
    }

    drop(stdin_lock);
    // _guard drops here, restoring raw mode if we changed it

    if total == 0 {
        return None;
    }

    Some(buf[..total].to_vec())
}

#[cfg(not(unix))]
pub(super) fn query_terminal(
    _query: &[u8],
    _timeout: std::time::Duration,
    _is_complete: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    None
}

/// Find and parse the reply to OSC `number` (10 = foreground, 11 =
/// background) in `data`, like `\x1b]11;rgb:1c1c/1c1c/1c1c\x07`.
///
/// The reply is matched by its number: `data` holds the replies to several
/// queries, and a reply to one must never be read as the answer to another.
/// Bytes around it (the other replies, a key pressed during the probe) are
/// skipped.
fn parse_osc_color_reply(data: &[u8], number: u8) -> Option<(u8, u8, u8)> {
    let lead = format!("\x1b]{number};rgb:");
    let start = data
        .windows(lead.len())
        .position(|w| w == lead.as_bytes())?
        + lead.len();
    let rgb_part = std::str::from_utf8(&data[start..])
        .or_else(|e| std::str::from_utf8(&data[start..start + e.valid_up_to()]))
        .ok()?;
    // Isolate the color value before any terminator
    let rgb_end = rgb_part.find(['\x07', '\x1b'])?;
    let rgb_value = &rgb_part[..rgb_end];
    let parts: Vec<&str> = rgb_value.split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    let r = parse_color_component(parts[0])?;
    let g = parse_color_component(parts[1])?;
    let b = parse_color_component(parts[2])?;
    Some((r, g, b))
}

/// Parse a hex color component of 1-4 digits, scaling to 8-bit.
fn parse_color_component(s: &str) -> Option<u8> {
    let val = u16::from_str_radix(s, 16).ok()?;
    match s.len() {
        1 => Some((val * 17) as u8), // 0xF -> 0xFF
        2 => Some(val as u8),        // 0xFF -> 0xFF
        3 => Some((val >> 4) as u8), // 0xFFF -> 0xFF
        4 => Some((val >> 8) as u8), // 0xFFFF -> 0xFF
        _ => None,
    }
}

/// Relative luminance (ITU-R BT.601).
fn luminance(r: u8, g: u8, b: u8) -> f64 {
    0.299 * (r as f64) + 0.587 * (g as f64) + 0.114 * (b as f64)
}

/// Alpha-blend a foreground value onto a background value.
pub(super) fn blend_channel(fg: u8, bg: u8, alpha: f64) -> u8 {
    let v = fg as f64 * alpha + bg as f64 * (1.0 - alpha);
    v.round().clamp(0.0, 255.0) as u8
}

/// Map an RGB color to the best representation for the current terminal.
fn best_color(r: u8, g: u8, b: u8) -> Option<Color> {
    if supports_truecolor() {
        return Some(Color::Rgb(r, g, b));
    }
    if supports_256color() {
        return Some(Color::Indexed(nearest_xterm256(r, g, b)));
    }
    None
}

pub(super) fn supports_truecolor() -> bool {
    if let Ok(ct) = std::env::var("COLORTERM") {
        matches!(ct.as_str(), "truecolor" | "24bit")
    } else {
        false
    }
}

fn supports_256color() -> bool {
    if supports_truecolor() {
        return true;
    }
    if let Ok(term) = std::env::var("TERM") {
        term.contains("256color")
    } else {
        false
    }
}

/// Find the nearest color in the xterm-256 color cube (16-231)
/// plus the grayscale ramp (232-255).
fn nearest_xterm256(r: u8, g: u8, b: u8) -> u8 {
    let cube_vals: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest_cube_idx = |v: u8| -> usize {
        cube_vals
            .iter()
            .enumerate()
            .min_by_key(|(_, &cv)| (v as i16 - cv as i16).unsigned_abs())
            .map(|(i, _)| i)
            .unwrap_or(0)
    };
    let ri = nearest_cube_idx(r);
    let gi = nearest_cube_idx(g);
    let bi = nearest_cube_idx(b);
    let cube_index = (16 + 36 * ri + 6 * gi + bi) as u8;
    let cube_dist = color_dist(r, g, b, cube_vals[ri], cube_vals[gi], cube_vals[bi]);

    let gray_avg = ((r as u16 + g as u16 + b as u16) / 3) as u8;
    let gray_idx = if gray_avg < 4 {
        0u8
    } else {
        (((gray_avg as u16 - 8) / 10).min(23)) as u8
    };
    let gray_val = 8 + 10 * gray_idx;
    let gray_index = 232 + gray_idx;
    let gray_dist = color_dist(r, g, b, gray_val, gray_val, gray_val);

    if gray_dist < cube_dist {
        gray_index
    } else {
        cube_index
    }
}

fn color_dist(r1: u8, g1: u8, b1: u8, r2: u8, g2: u8, b2: u8) -> u32 {
    let dr = (r1 as i32 - r2 as i32).unsigned_abs();
    let dg = (g1 as i32 - g2 as i32).unsigned_abs();
    let db = (b1 as i32 - b2 as i32).unsigned_abs();
    dr * dr + dg * dg + db * db
}

/// The user-message tint for a terminal background: a subtle blend toward
/// black on a light background, toward white on a dark one.
fn tint_rgb((bg_r, bg_g, bg_b): (u8, u8, u8)) -> (u8, u8, u8) {
    let is_light = luminance(bg_r, bg_g, bg_b) > 128.0;
    let (fg, alpha) = if is_light { (0u8, 0.04) } else { (255u8, 0.12) };
    (
        blend_channel(fg, bg_r, alpha),
        blend_channel(fg, bg_g, alpha),
        blend_channel(fg, bg_b, alpha),
    )
}

/// Compute the user message background color.
/// Blends a subtle tint onto the detected terminal background.
pub(super) fn user_message_bg() -> Option<Color> {
    let (r, g, b) = tint_rgb(*TERMINAL_BG.get()?.as_ref()?);
    best_color(r, g, b)
}

/// The least luminance gap, on the 0-255 scale, at which text on the tint
/// still reads. Below it the detected foreground is not used.
const MIN_TINT_CONTRAST: f64 = 96.0;

/// The text color to draw on `tint`: the terminal's own foreground when it
/// reads on the tint, else black or white, whichever is further from it.
fn readable_on(tint: (u8, u8, u8), fg: (u8, u8, u8)) -> (u8, u8, u8) {
    let tint_lum = luminance(tint.0, tint.1, tint.2);
    if (luminance(fg.0, fg.1, fg.2) - tint_lum).abs() >= MIN_TINT_CONTRAST {
        fg
    } else if tint_lum > 128.0 {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    }
}

/// The text color that goes with [`user_message_bg`].
///
/// The tint is computed once, from the colors the terminal reported at
/// start. A cell with only a background set takes whatever the terminal's
/// default foreground is when it is drawn, so a terminal that changes its
/// theme afterwards (the system switches to light or dark) puts its new
/// foreground on the old tint: dark text on a dark fill. A tinted cell
/// therefore names its foreground too, the one that was detected with the
/// background. `None` when either color is unknown, as the tint is.
pub(super) fn user_message_fg() -> Option<Color> {
    let tint = tint_rgb(*TERMINAL_BG.get()?.as_ref()?);
    let fg = default_fg()?;
    let (r, g, b) = readable_on(tint, fg);
    best_color(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec: text on the tint must read. The terminal's own foreground is
    /// kept when it does; one that is too close to the tint (a palette that
    /// was reported wrong, or half changed) gives way to black or white.
    #[test]
    fn the_color_paired_with_a_tint_reads_on_it() {
        let dark = tint_rgb((30, 30, 30));
        let light = tint_rgb((250, 250, 250));
        assert!(luminance(dark.0, dark.1, dark.2) < 128.0);
        assert!(luminance(light.0, light.1, light.2) > 128.0);

        // An ordinary pair is kept as the terminal reported it.
        assert_eq!(readable_on(dark, (204, 204, 204)), (204, 204, 204));
        assert_eq!(readable_on(light, (40, 40, 40)), (40, 40, 40));
        // Too close to the fill: the far end of the scale is used.
        assert_eq!(readable_on(dark, (60, 60, 60)), (255, 255, 255));
        assert_eq!(readable_on(light, (230, 230, 230)), (0, 0, 0));
    }

    #[test]
    fn parse_osc11_handles_all_digit_widths_and_both_terminators() {
        // 1-/2-/3-/4-digit components must each scale to 8-bit per the
        // OSC 10/11 spec, and both BEL (\x07) and ST (\x1b\\) terminators
        // must be accepted (xterm, kitty, vte all vary).
        type Case = (&'static [u8], (u8, u8, u8));
        let cases: &[Case] = &[
            (b"\x1b]11;rgb:f/0/8\x07", (0xff, 0x00, 0x88)),
            (b"\x1b]11;rgb:ff/00/80\x07", (0xff, 0x00, 0x80)),
            (b"\x1b]11;rgb:fff/000/888\x07", (0xff, 0x00, 0x88)),
            (b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07", (0x1c, 0x1c, 0x1c)),
            (b"\x1b]11;rgb:ffff/0000/0000\x1b\\", (0xff, 0x00, 0x00)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                parse_osc_color_reply(input, 11),
                Some(*expected),
                "input: {:?}",
                std::str::from_utf8(input).unwrap_or("<bytes>")
            );
        }
    }

    #[test]
    fn parse_osc11_malformed_returns_none() {
        // Garbage, truncated (missing third component), and empty inputs must
        // not be silently coerced to a color.
        assert_eq!(parse_osc_color_reply(b"garbage", 11), None);
        assert_eq!(parse_osc_color_reply(b"\x1b]11;rgb:ff/00\x07", 11), None);
        assert_eq!(parse_osc_color_reply(b"", 11), None);
    }

    /// Spec: one read holds the replies to both queries and the DA1 reply
    /// that ends them. Each color is taken from the reply with its own
    /// number, in whatever order and with whatever else arrived.
    #[test]
    fn each_color_is_read_from_the_reply_with_its_own_number() {
        let both = b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07\x1b]10;rgb:c0c0/c0c0/c0c0\x1b\\\x1b[?62;22c";
        assert_eq!(parse_osc_color_reply(both, 11), Some((0x1c, 0x1c, 0x1c)));
        assert_eq!(parse_osc_color_reply(both, 10), Some((0xc0, 0xc0, 0xc0)));

        // Only the background came: it is not the foreground too.
        let bg_only = b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?1;2c";
        assert_eq!(parse_osc_color_reply(bg_only, 11), Some((0xff, 0xff, 0xff)));
        assert_eq!(parse_osc_color_reply(bg_only, 10), None);

        // A terminal with no color replies answers DA1 alone.
        assert_eq!(parse_osc_color_reply(b"\x1b[?1;2c", 11), None);
        // A key pressed during the probe, bytes that are not UTF-8.
        let noisy = b"q\xff\x1b]10;rgb:0/0/0\x07\xfe\x1b[?6c";
        assert_eq!(parse_osc_color_reply(noisy, 10), Some((0, 0, 0)));
    }

    /// Spec: the probe ends at the DA1 reply, so a terminal that has no
    /// color replies does not cost the deadline, and it does not end before
    /// it, so a color reply is never left for the input loop to read as
    /// typed text.
    #[test]
    fn the_color_probe_reads_up_to_the_da1_reply() {
        use super::super::tui_lifecycle::da1_reply_complete;
        assert!(
            DEFAULT_COLORS_QUERY.ends_with(b"\x1b[c"),
            "DA1 is asked last"
        );
        assert!(da1_reply_complete(b"\x1b[?1;2c"), "no color replies at all");
        assert!(!da1_reply_complete(b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07"));
        assert!(!da1_reply_complete(
            b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07\x1b]10;rgb:c0c0/c0c0/c0c0\x07"
        ));
        assert!(da1_reply_complete(
            b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07\x1b]10;rgb:c0c0/c0c0/c0c0\x07\x1b[?62;22c"
        ));
    }

    #[test]
    fn parse_color_component_scales_widths_and_rejects_invalid() {
        assert_eq!(parse_color_component("f"), Some(0xff));
        assert_eq!(parse_color_component("1c"), Some(0x1c));
        assert_eq!(parse_color_component("fff"), Some(0xff));
        assert_eq!(parse_color_component("1c1c"), Some(0x1c));
        assert_eq!(parse_color_component(""), None);
        assert_eq!(parse_color_component("zzz"), None);
    }
}

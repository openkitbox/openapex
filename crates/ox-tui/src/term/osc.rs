//! OSC sequences: Program Status (7501), Program Resume (7577), progress
//! (9;4, gated), OSC 0 title and OSC 8 links. All bytes are built here and
//! nowhere else; reason words are validated before emission.
//!
//! The wire shapes and limits follow the Program Status / Program Resume
//! protocol specs in `.ox/reference/rex-docs.md` (OSC 7501 around line
//! 3786, OSC 7577 around line 4107); fx's `program_status.zig` is the
//! reference encoder. Whole reports that break a limit are refused, never
//! truncated.

use std::fmt;

use base64::Engine as _;
use sha2::Digest as _;

const OSC7501_PREFIX: &[u8] = b"\x1b]7501;";
const OSC7577_PREFIX: &[u8] = b"\x1b]7577;";
const ST: &[u8] = b"\x1b\\";

/// Whole-sequence cap (OSC opener through ST) for OSC 7501.
const MAX_REPORT_BYTES: usize = 4096;
/// Decoded `msg` cap.
const MAX_MSG_BYTES: usize = 2048;
/// Decoded `title` cap.
const MAX_TITLE_BYTES: usize = 192;
/// `app` / id-segment cap (bytes).
const MAX_NAME_BYTES: usize = 32;
/// `id` total byte cap; at most 8 slash-separated levels.
const MAX_ID_BYTES: usize = 128;
const MAX_ID_DEPTH: usize = 8;
/// OSC 7577: terminals must accept at least this total length and this
/// many argv elements; reports stay inside both.
const MAX_RESUME_BYTES: usize = 2048;
const MAX_RESUME_ARGV: usize = 64;

/// One Program Status record (`idle/working/done/blocked/error/clear`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramStatus {
    /// State word.
    pub state: &'static str,
    /// Optional record id path (absent = root record).
    pub id: Option<String>,
    /// Blocked reason: `permission` | `question` | `auth`.
    pub kind: Option<&'static str>,
    /// 0..=100 progress for working/blocked.
    pub progress: Option<u8>,
    /// Owning program name, e.g. `ox`.
    pub app: &'static str,
    /// Short human-readable label (base64-encoded on the wire).
    pub title: Option<String>,
    /// Free-text single-line message (base64-encoded on the wire).
    pub msg: Option<String>,
}

impl ProgramStatus {
    /// `ESC]7501;…ESC\` bytes, or an error if the report violates the
    /// protocol limits (the whole report is discarded, never truncated).
    ///
    /// Pair order on the wire: `state,id,kind,progress,app,title,msg`.
    /// `state=clear` is refused here — only [`ProgramStatus::clear`]
    /// produces it, so a clear report can never carry stray fields.
    /// `kind` is emitted only with `blocked`, `progress` only with
    /// `working`/`blocked` (the terminal ignores them elsewhere, and
    /// emitting them elsewhere would mislead it).
    pub fn to_bytes(&self) -> Result<Vec<u8>, StatusError> {
        if !matches!(
            self.state,
            "idle" | "working" | "done" | "blocked" | "error"
        ) {
            return Err(StatusError::TooLarge);
        }
        if self.id.as_deref().is_some_and(|id| !valid_record_id(id)) {
            return Err(StatusError::TooLarge);
        }
        if !valid_name(self.app) {
            return Err(StatusError::TooLarge);
        }
        if let Some(kind) = self.kind
            && !matches!(kind, "permission" | "question" | "auth")
        {
            return Err(StatusError::TooLarge);
        }
        if self.progress.is_some_and(|progress| progress > 100) {
            return Err(StatusError::TooLarge);
        }
        let title_b64 = self
            .title
            .as_deref()
            .map(|t| encode_free_text(t, MAX_TITLE_BYTES))
            .transpose()?;
        let msg_b64 = self
            .msg
            .as_deref()
            .map(|t| encode_free_text(t, MAX_MSG_BYTES))
            .transpose()?;

        let mut out: Vec<u8> = Vec::with_capacity(256);
        out.extend_from_slice(OSC7501_PREFIX);
        push_pair(&mut out, "state", self.state, true);
        if let Some(id) = &self.id {
            push_pair(&mut out, "id", id, false);
        }
        if self.state == "blocked"
            && let Some(kind) = self.kind
        {
            push_pair(&mut out, "kind", kind, false);
        }
        if matches!(self.state, "working" | "blocked")
            && let Some(progress) = self.progress
        {
            push_pair(&mut out, "progress", &progress.to_string(), false);
        }
        push_pair(&mut out, "app", self.app, false);
        if let Some(title) = &title_b64 {
            push_pair(&mut out, "title", title, false);
        }
        if let Some(msg) = &msg_b64 {
            push_pair(&mut out, "msg", msg, false);
        }
        out.extend_from_slice(ST);
        if out.len() > MAX_REPORT_BYTES {
            return Err(StatusError::TooLarge);
        }
        Ok(out)
    }

    /// The `state=clear` report removing one record (or all when root).
    #[must_use]
    pub fn clear(id: Option<&str>) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(64);
        out.extend_from_slice(OSC7501_PREFIX);
        out.extend_from_slice(b"state=clear");
        // An invalid id must not inject control bytes or raw OSC into the
        // sequence. Fail closed to a root clear instead of emitting it.
        if let Some(id) = id
            && valid_record_id(id)
        {
            out.extend_from_slice(b":id=");
            out.extend_from_slice(id.as_bytes());
        }
        out.extend_from_slice(ST);
        out
    }
}

/// Why building a status report failed (limit / invalid values).
#[derive(Debug, Clone, PartialEq)]
pub enum StatusError {
    /// Decoded message contains a control character.
    ControlCharacter,
    /// Report exceeds a hard limit (whole sequence > 4096 bytes, etc.) or
    /// carries an invalid state/kind/app/id value.
    TooLarge,
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for StatusError {}

/// One Program Resume record: how to restart this process after a terminal
/// restart. The `mac` is SHA-256 over everything before it plus the token.
#[derive(Debug, Clone)]
pub struct ResumeReport {
    /// Owning pid.
    pub pid: u32,
    /// Session id to resume (`--session <id>`), when applicable.
    pub session_id: Option<String>,
    /// Full argv used to restart (bare name or absolute path only).
    pub argv: Vec<String>,
    /// Absolute cwd at report time.
    pub cwd: Option<String>,
}

impl ResumeReport {
    /// Build the `OSC 7577` bytes for `token` at unix time `now_s`.
    ///
    /// Body: `pid=..:time=..:argv=..[,cwd=..]:mac=..` with
    /// `mac = hex(SHA-256(body + ":" + token))` last. The first argv
    /// element must be a bare name (no `/`, not starting with `-`, `.` or
    /// `..`) or an absolute path; relative paths are refused. Every
    /// element must be control-free UTF-8 text. `session_id` is folded
    /// into argv by the caller as `--session <id>`; this record carries
    /// it only as provenance and never encodes it directly.
    pub fn to_bytes(&self, token: &str, now_s: u64) -> Result<Vec<u8>, StatusError> {
        if self.argv.is_empty() || self.argv.len() > MAX_RESUME_ARGV {
            return Err(StatusError::TooLarge);
        }
        let first = &self.argv[0];
        if !valid_resume_program(first) {
            return Err(StatusError::TooLarge);
        }
        for element in &self.argv {
            reject_control(element)?;
        }
        if let Some(cwd) = &self.cwd {
            if !cwd.starts_with('/') {
                return Err(StatusError::TooLarge);
            }
            reject_control(cwd)?;
        }

        let mut elements: Vec<String> = Vec::with_capacity(self.argv.len());
        for element in &self.argv {
            elements.push(b64(element.as_bytes()));
        }
        let mut body = format!(
            "pid={}:time={}:argv={}",
            self.pid,
            now_s,
            elements.join(",")
        );
        if let Some(cwd) = &self.cwd {
            body.push_str(":cwd=");
            body.push_str(&b64(cwd.as_bytes()));
        }
        let mac = mac_hex(&body, token);
        body.push_str(":mac=");
        body.push_str(&mac);

        let mut out: Vec<u8> = Vec::with_capacity(body.len() + 16);
        out.extend_from_slice(OSC7577_PREFIX);
        out.extend_from_slice(body.as_bytes());
        out.extend_from_slice(ST);
        if out.len() > MAX_RESUME_BYTES {
            return Err(StatusError::TooLarge);
        }
        Ok(out)
    }

    /// The `clear=1` report removing this resume record.
    #[must_use]
    pub fn clear(pid: u32, token: &str, now_s: u64) -> Vec<u8> {
        let mut body = format!("pid={pid}:time={now_s}:clear=1");
        let mac = mac_hex(&body, token);
        body.push_str(":mac=");
        body.push_str(&mac);
        let mut out: Vec<u8> = Vec::with_capacity(body.len() + 16);
        out.extend_from_slice(OSC7577_PREFIX);
        out.extend_from_slice(body.as_bytes());
        out.extend_from_slice(ST);
        out
    }
}

/// Feature-detection query emitted opportunistically (`OSC 7501 ; ? ST`).
#[must_use]
pub fn status_probe() -> Vec<u8> {
    b"\x1b]7501;?\x1b\\".to_vec()
}

/// OSC 11 background query with the primary device attributes fence after
/// it (fx `theme_background_query_with_fence`): every terminal answers the
/// fence, so a terminal that ignores OSC 11 costs one round trip instead
/// of the whole timeout.
#[must_use]
pub fn theme_probe_query() -> Vec<u8> {
    b"\x1b]11;?\x1b\\\x1b[c".to_vec()
}

/// One terminal background colour: normalised 16-bit channels plus the
/// 8-bit values the themes shade with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    /// Red channel, 0..=255.
    pub r: u8,
    /// Green channel, 0..=255.
    pub g: u8,
    /// Blue channel, 0..=255.
    pub b: u8,
}

/// Terminal background parsed from an OSC 11 reply (fx `Background`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Background {
    /// Luminance above the mid point counts as a light terminal.
    pub light: bool,
    /// The background colour itself.
    pub rgb: Rgb,
}

/// Parse an OSC 11 reply body (`11;rgb:RR/GG/BB`, each component 1-4 hex
/// digits) into a [`Background`]; the terminator is already stripped by
/// the decoder. Verbatim port of fx `parseOsc11Response` minus the
/// terminator handling: components are normalised to 16 bits by scaling
/// `value * 0xffff / max`, luminance is `299/587/114` weighted and
/// `light` is luminance above `32768`.
#[must_use]
pub fn parse_osc11(body: &str) -> Option<Background> {
    let rgb = body.strip_prefix("11;rgb:")?;
    let mut components = [0u32; 3];
    let mut parts = rgb.split('/');
    for component in &mut components {
        let part = parts.next()?;
        let (value, bits) = normalize_osc11_component(part)?;
        let maximum = (1u32 << bits) - 1;
        *component = value * 0xffff / maximum;
    }
    if parts.next().is_some() {
        return None;
    }
    let luminance = (components[0] * 299 + components[1] * 587 + components[2] * 114) / 1000;
    Some(Background {
        light: luminance > 32768,
        rgb: Rgb {
            r: (components[0] >> 8) as u8,
            g: (components[1] >> 8) as u8,
            b: (components[2] >> 8) as u8,
        },
    })
}

fn normalize_osc11_component(part: &str) -> Option<(u32, u32)> {
    if part.is_empty() || part.len() > 4 {
        return None;
    }
    let value = u32::from_str_radix(part, 16).ok()?;
    Some((value, (part.len() * 4) as u32))
}

/// Whether the terminal supports truecolor for the given environment
/// values (fx `truecolorSupportedForValues`): `COLORTERM` mentioning
/// truecolor/24bit wins; inside Apple Terminal without it, colours are
/// quantised and truecolor is refused.
#[must_use]
pub fn truecolor_supported(colorterm: Option<&str>, term_program: Option<&str>) -> bool {
    if let Some(value) = colorterm
        && (value.contains("truecolor") || value.contains("24bit"))
    {
        return true;
    }
    term_program != Some("Apple_Terminal")
}

/// The terminal mode `COLORFGBG` ("fg;bg", palette numbers) names:
/// light when the background palette number is >= 8, dark below it,
/// `None` when the value names no background. Verbatim port of fx
/// `colorFgBgLight` (`src/core/shared/terminal_env.zig`).
#[must_use]
pub fn colorfgbg_light(value: &str) -> Option<bool> {
    if !value.contains(';') {
        return None;
    }
    let background = value.rsplit(';').next()?;
    if background.is_empty() || !background.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let background: u32 = background.parse().ok()?;
    if background > 255 {
        return None;
    }
    Some(background >= 8)
}

/// Whether the environment pins a light/dark theme (`OX_THEME` /
/// `FX_THEME` style override names are read by the caller); `Some(true)`
/// is light, `Some(false)` is dark.
#[must_use]
pub fn theme_override(value: Option<&str>) -> Option<bool> {
    match value {
        Some("light") => Some(true),
        Some("dark") => Some(false),
        _ => None,
    }
}

/// OSC 52 clipboard write (`ESC]52;c;<base64>ST`): copies `text` to the
/// terminal clipboard selection `c`. Returns `None` for empty text —
/// writing an empty clipboard is left to shutdown, which restores the
/// terminal's own colours the same way.
#[must_use]
pub fn clipboard_write(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() * 4 / 3 + 16);
    out.extend_from_slice(b"\x1b]52;c;");
    out.extend_from_slice(b64(text.as_bytes()).as_bytes());
    out.extend_from_slice(ST);
    Some(out)
}

fn push_pair(out: &mut Vec<u8>, key: &str, value: &str, first: bool) {
    if !first {
        out.push(b':');
    }
    out.extend_from_slice(key.as_bytes());
    out.push(b'=');
    out.extend_from_slice(value.as_bytes());
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Reject control characters (U+0000..=U+001F, U+007F..=U+009F) in free
/// text the protocol sends base64-wrapped; the decoder side refuses them,
/// so emitting them would only produce a dead report.
fn reject_control(text: &str) -> Result<(), StatusError> {
    if text
        .chars()
        .any(|c| ('\u{0}'..='\u{1f}').contains(&c) || ('\u{7f}'..='\u{9f}').contains(&c))
    {
        return Err(StatusError::ControlCharacter);
    }
    Ok(())
}

fn encode_free_text(text: &str, max_bytes: usize) -> Result<String, StatusError> {
    reject_control(text)?;
    if text.len() > max_bytes {
        return Err(StatusError::TooLarge);
    }
    Ok(b64(text.as_bytes()))
}

/// `app` value: `[A-Za-z0-9_.+-]{1,32}`.
fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_NAME_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

/// `id` path: 1..=8 segments of `[A-Za-z0-9_.+-]{1,32}`, total <= 128 bytes.
fn valid_record_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_BYTES {
        return false;
    }
    let mut depth = 0usize;
    for segment in id.split('/') {
        depth += 1;
        if depth > MAX_ID_DEPTH || segment.is_empty() || segment.len() > MAX_NAME_BYTES {
            return false;
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
        {
            return false;
        }
    }
    true
}

/// First argv element: a bare command name (no `/`, no leading `-`, `.` or
/// `..`) or an absolute path. Relative paths (`./x`, `../x`, `bin/x`) are
/// refused.
fn valid_resume_program(first: &str) -> bool {
    if first.is_empty() || first.starts_with('-') {
        return false;
    }
    if first.starts_with('/') {
        return true;
    }
    if first.contains('/') || first.starts_with('.') {
        return false;
    }
    true
}

/// `hex(SHA-256(body_before_mac + ":" + token))` — the token comes last so
/// knowing one mac cannot extend to a longer body.
fn mac_hex(body_before_mac: &str, token: &str) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(body_before_mac.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

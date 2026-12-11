//! Byte-level input decoder: ESC (30 ms quiet flush), CSI/SS3 sequences
//! (arrows + modifiers), bracketed paste (ESC not interpreted while active),
//! and terminal replies consumed without leaking into the composer.
//!
//! Critical rule (fx `app_input_runtime`): when the decoder is due but the
//! tty still holds unread bytes, do **not** flush — otherwise an arrow key's
//! tail bytes become a false Esc + text.
//!
//! Time is injected by the caller (`feed_at` / `flush_due`); this module
//! never reads a clock. `feed` (no timestamp) still works: the first
//! `flush_due` call after a staged bare ESC establishes the quiet baseline,
//! and a later call at least 30 ms after it flushes. Prefer `feed_at` so a
//! single due poll can flush.
//!
//! Delivery epochs: every finished action is tagged with the decoder's
//! current `epoch`. `settle_epoch()` closes the current batch and opens the
//! next; replies (CPR/DA/OSC/mode) queued before the boundary keep the old
//! tag and stay `Action::Reply` — they never surface as `Text`/`Key`.
//! `drain_tagged` exposes the tags; `drain_replies` extracts only replies
//! for the resize probe without losing the remaining queued actions.
//!
//! `flush_due` returns `[]` unless a staged bare ESC flushes, in which case
//! it returns the whole drained queue (the ESC action last, in order). The
//! normal `feed` path leaves finished actions in the queue for `drain`.

/// Quiet period after a staged bare ESC before it counts as a lone Esc.
const ESC_QUIET_MS: u64 = 30;
/// Bracketed-paste end marker; matched even inside paste content.
const PASTE_END: &[u8] = b"\x1b[201~";
/// Runaway escape sequences longer than this are discarded, not held forever.
const MAX_SEQUENCE_LEN: usize = 64;

/// One semantic key/edit action.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Literal text to insert into the composer.
    Text(String),
    /// A single key press by name (`enter`, `up`, `ctrl+x`, ...).
    Key(&'static str),
    /// Modifier-arrow movement (word/paragraph/draft/visual).
    Move {
        direction: &'static str,
        extend: bool,
    },
    /// Bracketed-paste payload (ESC bytes inside are literal).
    Paste(String),
    /// A consumed terminal capability reply.
    Reply(ReplyKind),
}

/// Which terminal reply was consumed.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplyKind {
    /// Cursor position report (`ESC[{row};{col}R`).
    Cpr { row: u16, col: u16 },
    /// Private cursor position report (`ESC[?{row};{col}R`): the dialect
    /// fx requests outside tmux for its resize probe.
    PrivateCpr { row: u16, col: u16 },
    /// Device attributes (`ESC[?{...}c`).
    Da,
    /// OSC 10/11 colour query answer, body after `ESC]` without the
    /// terminator (e.g. `11;rgb:0000/0000/0000`).
    Color(String),
    /// Kitty keyboard / mode response.
    Mode,
    /// Kitty paste-event packet (`OSC 5522;...`) or its `?5522;y` mode
    /// report: consumed, never typed into the composer.
    PasteEvent,
}

/// A finished action plus the delivery epoch it was completed in.
#[derive(Debug, Clone, PartialEq)]
struct QueuedAction {
    epoch: u64,
    action: Action,
}

/// Incremental byte decoder. Feed raw tty bytes; drain due actions.
#[derive(Debug, Default)]
pub struct Decoder {
    pending: Vec<u8>,
    paste_active: bool,
    paste_buf: Vec<u8>,
    queued: Vec<QueuedAction>,
    epoch: u64,
    /// Arrival/activity time of the staged bytes in `pending`, when known.
    esc_since_ms: Option<u64>,
    /// Bytes still unparsed at the last poll boundary.
    pub unread_pending: bool,
}

impl Decoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current delivery epoch (starts at 0; `settle_epoch` advances it).
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Whether bracketed paste is currently active.
    #[must_use]
    pub fn paste_active(&self) -> bool {
        self.paste_active
    }

    /// Begin a delivery batch in the current epoch. The epoch only advances
    /// at `settle_epoch`, so bytes fed after a settle belong to the new epoch
    /// and replies queued before it keep the old tag.
    #[must_use]
    pub fn begin_epoch(&self) -> u64 {
        self.epoch
    }

    /// Settle the current batch: advance the epoch so later replies are
    /// fenced off from replies queued before the boundary. Returns the new
    /// epoch.
    #[must_use]
    pub fn settle_epoch(&mut self) -> u64 {
        self.epoch = self.epoch.saturating_add(1);
        self.epoch
    }

    /// Feed one read from the tty (no timestamp; see module docs).
    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_inner(bytes, None);
    }

    /// Feed one read from the tty with its arrival time in ms.
    pub fn feed_at(&mut self, bytes: &[u8], now_ms: u64) {
        self.feed_inner(bytes, Some(now_ms));
    }

    fn feed_inner(&mut self, bytes: &[u8], now_ms: Option<u64>) {
        if bytes.is_empty() {
            return;
        }
        self.pending.extend_from_slice(bytes);
        self.parse_pending();
        if self.pending.is_empty() {
            self.esc_since_ms = None;
        } else if let Some(now_ms) = now_ms {
            self.esc_since_ms = Some(now_ms);
        }
        self.unread_pending = !self.pending.is_empty();
    }

    /// Flush actions that are due (>= 30 ms quiet). Must respect the
    /// unread-bytes guard above: with `unread == true` a staged bare ESC is
    /// never flushed, and an incomplete CSI/SS3 sequence never flushes as
    /// Esc at all. Returns `[]` unless a bare ESC flushed, in which case the
    /// whole queue is drained (ESC last, in order).
    pub fn flush_due(&mut self, now_ms: u64, unread: bool) -> Vec<Action> {
        if self.paste_active || self.pending != [0x1b] {
            self.unread_pending = !self.pending.is_empty();
            return Vec::new();
        }
        let since_ms = match self.esc_since_ms {
            Some(since_ms) => since_ms,
            None => {
                self.esc_since_ms = Some(now_ms);
                now_ms
            }
        };
        if unread || now_ms.saturating_sub(since_ms) < ESC_QUIET_MS {
            return Vec::new();
        }
        self.pending.clear();
        self.esc_since_ms = None;
        self.unread_pending = false;
        self.push_action(Action::Key("escape"));
        self.drain()
    }

    /// Drain finished actions (epoch tags stripped).
    #[must_use]
    pub fn drain(&mut self) -> Vec<Action> {
        self.queued_drain()
            .into_iter()
            .map(|queued| queued.action)
            .collect::<Vec<Action>>()
    }

    /// Drain finished actions with their delivery-epoch tags.
    #[must_use]
    pub fn drain_tagged(&mut self) -> Vec<(u64, Action)> {
        self.queued_drain()
            .into_iter()
            .map(|queued| (queued.epoch, queued.action))
            .collect::<Vec<(u64, Action)>>()
    }

    /// Extract only the queued terminal replies (with epoch tags), leaving
    /// composer actions queued in order.
    #[must_use]
    pub fn drain_replies(&mut self) -> Vec<(u64, ReplyKind)> {
        let queued = self.queued_drain();
        let mut replies: Vec<(u64, ReplyKind)> = Vec::new();
        let mut rest: Vec<QueuedAction> = Vec::new();
        for item in queued {
            match item.action {
                Action::Reply(kind) => replies.push((item.epoch, kind)),
                action => rest.push(QueuedAction {
                    epoch: item.epoch,
                    action,
                }),
            }
        }
        self.queued = rest;
        replies
    }

    fn queued_drain(&mut self) -> Vec<QueuedAction> {
        std::mem::take(&mut self.queued)
    }

    fn push_action(&mut self, action: Action) {
        let epoch = self.epoch;
        self.queued.push(QueuedAction { epoch, action });
    }

    fn parse_pending(&mut self) {
        let mut text_run = String::new();
        loop {
            if self.pending.is_empty() {
                break;
            }
            if self.paste_active {
                match find_subslice(&self.pending, PASTE_END) {
                    Some(idx) => {
                        self.paste_buf.extend_from_slice(&self.pending[..idx]);
                        self.pending.drain(..idx + PASTE_END.len());
                        self.paste_active = false;
                        let payload = String::from_utf8_lossy(&std::mem::take(&mut self.paste_buf))
                            .into_owned();
                        if !text_run.is_empty() {
                            self.push_action(Action::Text(std::mem::take(&mut text_run)));
                        }
                        self.push_action(Action::Paste(payload));
                    }
                    None => {
                        // Hold back a suffix that may be the start of the
                        // end marker split across reads; the rest is literal
                        // paste content even when it contains ESC bytes.
                        let hold = suffix_prefix_len(&self.pending, PASTE_END);
                        let consume = self.pending.len() - hold;
                        self.paste_buf.extend_from_slice(&self.pending[..consume]);
                        self.pending.drain(..consume);
                        break;
                    }
                }
                continue;
            }
            let byte = self.pending[0];
            if byte == 0x1b {
                if self.pending.len() == 1 {
                    break;
                }
                match self.pending[1] {
                    b'[' => match find_csi_final(&self.pending) {
                        Some(end) => {
                            let params: Vec<u8> = self.pending[2..end].to_vec();
                            let final_byte = self.pending[end];
                            self.pending.drain(..=end);
                            if let Some(action) = self.handle_csi(&params, final_byte) {
                                if !text_run.is_empty() {
                                    self.push_action(Action::Text(std::mem::take(&mut text_run)));
                                }
                                self.push_action(action);
                            }
                        }
                        None => {
                            if self.pending.len() >= MAX_SEQUENCE_LEN {
                                self.pending.clear();
                            }
                            break;
                        }
                    },
                    b'O' => {
                        if self.pending.len() == 2 {
                            break;
                        }
                        let final_byte = self.pending[2];
                        self.pending.drain(..3);
                        if let Some(action) = ss3_action(final_byte) {
                            if !text_run.is_empty() {
                                self.push_action(Action::Text(std::mem::take(&mut text_run)));
                            }
                            self.push_action(action);
                        }
                    }
                    b']' => match find_osc_end(&self.pending) {
                        Some(end) => {
                            // `end` is just past the terminator (BEL, or the
                            // two-byte ST); the body excludes it.
                            let body_end = if self.pending[end - 1] == 0x07 {
                                end - 1
                            } else {
                                end - 2
                            };
                            let body: Vec<u8> = self.pending[2..body_end].to_vec();
                            self.pending.drain(..end);
                            if let Some(action) = osc_reply_action(&body) {
                                if !text_run.is_empty() {
                                    self.push_action(Action::Text(std::mem::take(&mut text_run)));
                                }
                                self.push_action(action);
                            }
                        }
                        None => {
                            if self.pending.len() >= MAX_SEQUENCE_LEN {
                                self.pending.clear();
                            }
                            break;
                        }
                    },
                    b'P' | b'X' | b'^' | b'_' => match find_osc_end(&self.pending) {
                        Some(end) => {
                            self.pending.drain(..end);
                        }
                        None => {
                            if self.pending.len() >= MAX_SEQUENCE_LEN {
                                self.pending.clear();
                            }
                            break;
                        }
                    },
                    0x1b => {
                        self.pending.drain(..1);
                        if !text_run.is_empty() {
                            self.push_action(Action::Text(std::mem::take(&mut text_run)));
                        }
                        self.push_action(Action::Key("escape"));
                    }
                    _ => {
                        // ESC followed by a plain byte: a bare Esc, then the
                        // byte is reprocessed on the next iteration.
                        self.pending.drain(..1);
                        if !text_run.is_empty() {
                            self.push_action(Action::Text(std::mem::take(&mut text_run)));
                        }
                        self.push_action(Action::Key("escape"));
                    }
                }
                continue;
            }
            if byte < 0x20 || byte == 0x7f {
                self.pending.drain(..1);
                if let Some(name) = control_key(byte) {
                    if !text_run.is_empty() {
                        self.push_action(Action::Text(std::mem::take(&mut text_run)));
                    }
                    self.push_action(Action::Key(name));
                }
                continue;
            }
            let len = utf8_len(byte);
            if len == 0 {
                self.pending.drain(..1);
                continue;
            }
            if self.pending.len() < len {
                break;
            }
            let decoded: Option<char> = {
                match std::str::from_utf8(&self.pending[..len]) {
                    Ok(text) => text.chars().next().filter(|ch| !ch.is_control()),
                    Err(_) => None,
                }
            };
            match decoded {
                Some(ch) => {
                    text_run.push(ch);
                    self.pending.drain(..len);
                }
                None => {
                    self.pending.drain(..1);
                }
            }
        }
        if !text_run.is_empty() {
            self.push_action(Action::Text(text_run));
        }
    }

    fn handle_csi(&mut self, params: &[u8], final_byte: u8) -> Option<Action> {
        let text = std::str::from_utf8(params).ok()?;
        let prefix = params.first().copied();
        let body = text.trim_start_matches(['?', '<', '=', '>', '!']);
        let mut nums: Vec<u64> = body
            .split(';')
            .map(|part| {
                part.split(':')
                    .next()
                    .unwrap_or("")
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect::<Vec<u64>>();
        if nums.is_empty() {
            nums.push(0);
        }
        let modifier = nums.get(1).copied().unwrap_or(1);
        let bits = modifier.saturating_sub(1);
        let shift = bits & 1 != 0;
        let first = nums[0];
        match final_byte {
            b'A' | b'B' | b'C' | b'D' => {
                let direction = arrow_name(final_byte)?;
                if modifier <= 1 {
                    Some(Action::Key(direction))
                } else {
                    Some(Action::Move {
                        direction,
                        extend: shift,
                    })
                }
            }
            b'H' | b'F' => {
                let direction: &'static str = if final_byte == b'H' { "home" } else { "end" };
                if modifier <= 1 {
                    Some(Action::Key(direction))
                } else {
                    Some(Action::Move {
                        direction,
                        extend: shift,
                    })
                }
            }
            b'Z' => Some(Action::Key("shift+tab")),
            b'R' if nums.len() >= 2
                && first >= 1
                && nums[1] >= 1
                && (prefix == Some(b'?') || first > 1) =>
            {
                let reply = if prefix == Some(b'?') {
                    ReplyKind::PrivateCpr {
                        row: clamp_u16(first),
                        col: clamp_u16(nums[1]),
                    }
                } else {
                    ReplyKind::Cpr {
                        row: clamp_u16(first),
                        col: clamp_u16(nums[1]),
                    }
                };
                Some(Action::Reply(reply))
            }
            // F3 (`ESC[R` and `ESC[1;{mod}R`) has no `;row;col` pair, so it
            // falls through to the F-key arm below; a CPR must have both
            // row and col and takes precedence when present.
            b'P' | b'Q' | b'R' | b'S' if first <= 1 => {
                let name: &'static str = match final_byte {
                    b'P' => "f1",
                    b'Q' => "f2",
                    b'R' => "f3",
                    _ => "f4",
                };
                Some(Action::Key(name))
            }
            b'c' => Some(Action::Reply(ReplyKind::Da)),
            b'y' if prefix == Some(b'?') && first == 5522 => {
                Some(Action::Reply(ReplyKind::PasteEvent))
            }
            b'u' => {
                if prefix == Some(b'>') {
                    return Some(Action::Reply(ReplyKind::Mode));
                }
                let alt = bits & 2 != 0;
                let ctrl = bits & 4 != 0;
                let name: Option<&'static str> = match (first, shift, alt, ctrl) {
                    (13, false, false, false) => Some("enter"),
                    (13, true, false, false) => Some("shift+enter"),
                    (13, false, true, false) => Some("alt+enter"),
                    (13, false, false, true) => Some("ctrl+enter"),
                    (13, true, true, false) => Some("alt+shift+enter"),
                    (13, true, false, true) => Some("ctrl+shift+enter"),
                    (13, false, true, true) => Some("alt+ctrl+enter"),
                    (13, true, true, true) => Some("ctrl+alt+shift+enter"),
                    (9, false, false, false) => Some("tab"),
                    (27, false, false, false) => Some("escape"),
                    (127, false, false, false) => Some("backspace"),
                    _ => None,
                };
                name.map(Action::Key)
            }
            b'~' => match first {
                200 => {
                    self.paste_active = true;
                    self.paste_buf.clear();
                    None
                }
                201 => None,
                1 | 7 => home_end_modified("home", modifier, shift),
                2 => Some(Action::Key("insert")),
                3 => Some(Action::Key("delete")),
                4 | 8 => home_end_modified("end", modifier, shift),
                5 => Some(Action::Key("pageup")),
                6 => Some(Action::Key("pagedown")),
                11 => Some(Action::Key("f1")),
                12 => Some(Action::Key("f2")),
                13 => Some(Action::Key("f3")),
                14 => Some(Action::Key("f4")),
                15 => Some(Action::Key("f5")),
                17 => Some(Action::Key("f6")),
                18 => Some(Action::Key("f7")),
                19 => Some(Action::Key("f8")),
                20 => Some(Action::Key("f9")),
                21 => Some(Action::Key("f10")),
                23 => Some(Action::Key("f11")),
                24 => Some(Action::Key("f12")),
                _ => None,
            },
            _ => None,
        }
    }
}

fn home_end_modified(direction: &'static str, modifier: u64, shift: bool) -> Option<Action> {
    if modifier <= 1 {
        Some(Action::Key(direction))
    } else {
        Some(Action::Move {
            direction,
            extend: shift,
        })
    }
}

fn arrow_name(final_byte: u8) -> Option<&'static str> {
    match final_byte {
        b'A' => Some("up"),
        b'B' => Some("down"),
        b'C' => Some("right"),
        b'D' => Some("left"),
        _ => None,
    }
}

fn ss3_action(final_byte: u8) -> Option<Action> {
    let name: &'static str = match final_byte {
        b'A' => "up",
        b'B' => "down",
        b'C' => "right",
        b'D' => "left",
        b'H' => "home",
        b'F' => "end",
        b'P' => "f1",
        b'Q' => "f2",
        b'R' => "f3",
        b'S' => "f4",
        _ => return None,
    };
    Some(Action::Key(name))
}

fn osc_reply_action(body: &[u8]) -> Option<Action> {
    // OSC 10/11 colour answers look like `10;rgb:...`; everything else is
    // consumed silently (no composer leakage either way). The theme probe
    // needs the body itself, so it rides on the reply.
    let text = std::str::from_utf8(body).ok()?;
    let code = text
        .split([';', ':'])
        .next()
        .unwrap_or("")
        .parse::<u64>()
        .ok()?;
    if text.starts_with("5522;") {
        return Some(Action::Reply(ReplyKind::PasteEvent));
    }
    if code == 10 || code == 11 {
        Some(Action::Reply(ReplyKind::Color(text.to_owned())))
    } else {
        None
    }
}

fn control_key(byte: u8) -> Option<&'static str> {
    const CTRL_LETTERS: [&str; 26] = [
        "ctrl+a", "ctrl+b", "ctrl+c", "ctrl+d", "ctrl+e", "ctrl+f", "ctrl+g", "ctrl+h", "ctrl+i",
        "ctrl+j", "ctrl+k", "ctrl+l", "ctrl+m", "ctrl+n", "ctrl+o", "ctrl+p", "ctrl+q", "ctrl+r",
        "ctrl+s", "ctrl+t", "ctrl+u", "ctrl+v", "ctrl+w", "ctrl+x", "ctrl+y", "ctrl+z",
    ];
    match byte {
        b'\r' => Some("enter"),
        b'\n' => Some("ctrl+j"),
        b'\t' => Some("tab"),
        0x08 | 0x7f => Some("backspace"),
        0x00 => Some("ctrl+space"),
        0x01..=0x1a => CTRL_LETTERS.get((byte - 1) as usize).copied(),
        0x1c => Some("ctrl+\\"),
        0x1d => Some("ctrl+]"),
        0x1e => Some("ctrl+^"),
        0x1f => Some("ctrl+_"),
        _ => None,
    }
}

fn utf8_len(byte: u8) -> usize {
    match byte {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

fn clamp_u16(value: u64) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn suffix_prefix_len(bytes: &[u8], marker: &[u8]) -> usize {
    let max = bytes.len().min(marker.len() - 1);
    let mut len = max;
    while len > 0 {
        if bytes[bytes.len() - len..] == marker[..len] {
            return len;
        }
        len -= 1;
    }
    0
}

fn find_csi_final(bytes: &[u8]) -> Option<usize> {
    // bytes[0] is ESC and bytes[1] is '['; the final byte sits in 0x40..=0x7e.
    bytes
        .iter()
        .enumerate()
        .skip(2)
        .find(|(_, byte)| (0x40..=0x7e).contains(*byte))
        .map(|(idx, _)| idx)
}

fn find_osc_end(bytes: &[u8]) -> Option<usize> {
    // Terminator is BEL, or ST (`ESC \`); returns the exclusive end index.
    let mut idx = 2;
    while idx < bytes.len() {
        match bytes[idx] {
            0x07 => return Some(idx + 1),
            0x1b if bytes.get(idx + 1) == Some(&b'\\') => return Some(idx + 2),
            _ => idx += 1,
        }
    }
    None
}

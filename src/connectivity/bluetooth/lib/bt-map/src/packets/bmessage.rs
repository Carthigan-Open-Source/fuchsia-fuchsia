// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use log::warn;
use nom::branch::alt;
use nom::bytes::complete::{tag, tag_no_case, take, take_until, take_while, take_while1};
use nom::character::complete::{char, line_ending, not_line_ending};
use nom::combinator::{
    all_consuming, consumed, cut, eof, map, map_res, not, opt, peek, recognize, rest, value,
};
use nom::error::{ErrorKind, FromExternalError, ParseError};
use nom::multi::{many_till, many0, many0_count, many1};
use nom::sequence::{delimited, preceded, separated_pair, terminated};
use nom::{IResult, Parser as NomParser};
use objects::{Builder, ObexObjectError as Error, Parser};
use std::fmt;
use std::str::FromStr;

use crate::MessageType;

pub const MAX_ENVELOPE_DEPTH: usize = 3;

/// Character set of a bMessage body (MAP v1.4.2 Section 3.1.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageCharset {
    Utf8,
}

impl fmt::Display for MessageCharset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Utf8 => write!(f, "UTF-8"),
        }
    }
}

impl FromStr for MessageCharset {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "UTF-8" => Ok(Self::Utf8),
            _ => Err(Error::invalid_data(s)),
        }
    }
}

/// Transfer encoding of a bMessage body (MAP v1.4.2 Section 3.1.3.1).
///
/// Only `8BIT` is modeled here; native GSM/CDMA SMS encodings are deferred until native SMS
/// payload support is added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageEncoding {
    EightBit,
}

impl fmt::Display for MessageEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EightBit => write!(f, "8BIT"),
        }
    }
}

impl FromStr for MessageEncoding {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "8BIT" => Ok(Self::EightBit),
            _ => Err(Error::invalid_data(s)),
        }
    }
}

/// Parsed MAP v1.4.2 Section 3.1.3.1 bMessage v1.0 object (`x-bt/message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BMessage {
    pub read: bool,
    pub message_type: MessageType,
    pub folder: Option<String>,
    pub originator: Option<VCard>,
    /// Recipient vCards collected across nested `BENV` envelopes (outermost to innermost).
    pub recipients: Vec<VCard>,
    pub encoding: Option<MessageEncoding>,
    pub charset: Option<MessageCharset>,
    /// Unescaped payload bytes concatenated across all `BEGIN:MSG` .. `END:MSG` blocks.
    pub body: Vec<u8>,
}

impl BMessage {
    /// Parses a MAP v1.4.2 Section 3.1.3.1 bMessage v1.0 object from raw bytes.
    pub fn parse_bytes(input: &[u8]) -> Result<Self, Error> {
        finish(parse_bmessage(input))
    }

    /// Serializes this bMessage v1.0 object into MAP v1.4.2 Section 3.1.3.1 wire bytes.
    ///
    /// Per MAP v1.4.2 Section 3.1.3.1, vCard 2.1 omits `FN:` (emitting only `VERSION`, `N`, `TEL`,
    /// and `EMAIL`), whereas vCard 3.0 always emits both `N:` and `FN:`.
    pub fn build_bytes(&self) -> Result<Vec<u8>, Error> {
        if self.message_type == MessageType::Im {
            return Err(Error::invalid_data("TYPE:IM requires bMessage version 1.1"));
        }

        let folder = self.folder.as_deref().unwrap_or("");
        validate_header_value(folder)?;
        if folder.len() > 512 {
            return Err(Error::invalid_data("bMessage FOLDER exceeds 512 bytes"));
        }

        // Minimum fixed framing tags for an empty v1.0 bMessage (BEGIN/END tags, VERSION, STATUS,
        // TYPE, FOLDER, LENGTH, and empty MSG block).
        const MIN_BMESSAGE_BYTES: usize = 146;
        let mut out = Vec::with_capacity(MIN_BMESSAGE_BYTES + folder.len() + self.body.len());
        out.extend_from_slice(b"BEGIN:BMSG\r\nVERSION:1.0\r\n");
        let status = if self.read { "READ" } else { "UNREAD" };
        out.extend_from_slice(format!("STATUS:{status}\r\n").as_bytes());
        out.extend_from_slice(format!("TYPE:{}\r\n", self.message_type).as_bytes());
        out.extend_from_slice(format!("FOLDER:{folder}\r\n").as_bytes());

        if let Some(originator) = &self.originator {
            write_vcard(originator, &mut out)?;
        }

        out.extend_from_slice(b"BEGIN:BENV\r\n");
        for recipient in &self.recipients {
            write_vcard(recipient, &mut out)?;
        }

        out.extend_from_slice(b"BEGIN:BBODY\r\n");
        if let Some(encoding) = self.encoding {
            out.extend_from_slice(format!("ENCODING:{encoding}\r\n").as_bytes());
        }
        if let Some(charset) = self.charset {
            out.extend_from_slice(format!("CHARSET:{charset}\r\n").as_bytes());
        }

        let mut body_block = Vec::with_capacity(self.body.len() + 22);
        body_block.extend_from_slice(b"BEGIN:MSG\r\n");
        escape_end_msg(&self.body, &mut body_block);
        body_block.extend_from_slice(b"\r\nEND:MSG\r\n");
        out.extend_from_slice(format!("LENGTH:{}\r\n", body_block.len()).as_bytes());
        out.extend_from_slice(&body_block);
        out.extend_from_slice(b"END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n");

        Ok(out)
    }
}

impl Builder for BMessage {
    type Error = Error;

    fn mime_type(&self) -> String {
        "x-bt/message".to_string()
    }

    fn build<W: std::io::Write>(&self, mut buf: W) -> Result<(), Self::Error> {
        let bytes = self.build_bytes()?;
        buf.write_all(&bytes).map_err(Error::invalid_data)
    }
}

impl Parser for BMessage {
    type Error = Error;

    fn parse<R: std::io::prelude::Read>(mut buf: R) -> Result<Self, Self::Error> {
        let mut bytes = Vec::new();
        let _ = buf.read_to_end(&mut bytes).map_err(Error::invalid_data)?;
        Self::parse_bytes(&bytes)
    }
}

/// Version of an embedded MAP vCard object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VCardVersion {
    V2_1,
    V3_0,
}

impl fmt::Display for VCardVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V2_1 => write!(f, "2.1"),
            Self::V3_0 => write!(f, "3.0"),
        }
    }
}

impl FromStr for VCardVersion {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "2.1" => Ok(Self::V2_1),
            "3.0" => Ok(Self::V3_0),
            _ => Err(Error::UnsupportedVersion),
        }
    }
}

// TODO(https://fxbug.dev/596128261): Replace with the shared bt-vcard library once available.
/// Minimal subset of vCard 2.1/3.0 fields used by MAP bMessage originators and recipients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VCard {
    pub version: VCardVersion,
    pub name: Option<String>,
    pub formatted_name: Option<String>,
    pub phone_numbers: Vec<String>,
    pub emails: Vec<String>,
}

impl VCard {
    /// Parses a minimal MAP-subset vCard 2.1 or 3.0 object from raw bytes.
    pub fn parse_bytes(input: &[u8]) -> Result<Self, Error> {
        finish(terminated(parse_vcard, trailing_eols_eof).parse(input))
    }
}

struct ParseErr(Error);
type PResult<'a, T> = IResult<&'a [u8], T, ParseErr>;

impl ParseError<&[u8]> for ParseErr {
    fn from_error_kind(_: &[u8], kind: ErrorKind) -> Self {
        Self(Error::invalid_data(format!("parse error: {kind:?}")))
    }

    fn append(_: &[u8], _: ErrorKind, other: Self) -> Self {
        other
    }
}

impl FromExternalError<&[u8], Error> for ParseErr {
    fn from_external_error(_: &[u8], _: ErrorKind, e: Error) -> Self {
        Self(e)
    }
}

fn fail(err: Error) -> nom::Err<ParseErr> {
    nom::Err::Failure(ParseErr(err))
}

fn finish<T>(res: PResult<'_, T>) -> Result<T, Error> {
    match res {
        Ok((_, val)) => Ok(val),
        Err(nom::Err::Error(ParseErr(e)) | nom::Err::Failure(ParseErr(e))) => Err(e),
        Err(nom::Err::Incomplete(_)) => Err(Error::invalid_data("unexpected EOF")),
    }
}

fn utf8_line(input: &[u8]) -> PResult<'_, &str> {
    map_res(terminated(not_line_ending, line_ending), |b| {
        std::str::from_utf8(b).map_err(|_| Error::invalid_data("invalid UTF-8 line"))
    })
    .parse(input)
}

fn tag_line<'a>(expected: &'static str) -> impl FnMut(&'a [u8]) -> PResult<'a, ()> {
    move |input| value((), (tag(expected), line_ending)).parse(input)
}

fn tag_line_no_case<'a>(expected: &'static str) -> impl FnMut(&'a [u8]) -> PResult<'a, ()> {
    move |input| value((), (tag_no_case(expected), line_ending)).parse(input)
}

fn trailing_eols_eof(input: &[u8]) -> PResult<'_, ()> {
    value((), (many0_count(line_ending), eof)).parse(input)
}

/// Splits a vCard property line on the first `:` outside double-quoted parameter values.
fn split_vcard_property_line(line: &str) -> Result<(&str, &str), Error> {
    let header = recognize(many0(alt((
        delimited(char('"'), take_while(|c| c != '"'), cut(char('"'))),
        take_while1(|c| c != '"' && c != ':'),
    ))));
    let (_, (left, value)) = separated_pair(header, char(':'), rest)
        .parse(line)
        .map_err(|_: nom::Err<nom::error::Error<&str>>| Error::invalid_data(line))?;
    Ok((left, value))
}

fn vcard_property_name(left: &str) -> &str {
    let head = left.split_once(';').map_or(left, |(h, _)| h).trim();
    head.rsplit_once('.').map_or(head, |(_, name)| name)
}

fn unfold_vcard_group(group: &[&str], version: VCardVersion) -> String {
    let mut out = String::from(group[0]);
    for cont in &group[1..] {
        out.push_str(match version {
            // vCard 2.1 preserves folding LWSP; vCard 3.0 strips one LWSP character.
            VCardVersion::V3_0 => &cont[1..],
            VCardVersion::V2_1 => cont,
        });
    }
    out
}

fn build_vcard_from_lines(raw_lines: Vec<&str>) -> Result<VCard, Error> {
    let mut grouped: Vec<Vec<&str>> = Vec::new();
    let mut accepting_continuation = false;
    for line in raw_lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            if !accepting_continuation {
                return Err(Error::invalid_data("unexpected leading continuation line"));
            }
            grouped.last_mut().expect("active property group").push(line);
        } else if line.is_empty() {
            accepting_continuation = false;
        } else {
            grouped.push(vec![line]);
            accepting_continuation = true;
        }
    }

    // Determine VERSION across the entire card first so properties folded before VERSION:3.0
    // unfold with v3.0 semantics (RFC 2426 §2.6) rather than preserving LWSP.
    let mut version = None;
    for group in &grouped {
        let candidate = group.concat();
        if let Ok((left, value)) = split_vcard_property_line(&candidate)
            && vcard_property_name(left).eq_ignore_ascii_case("VERSION")
        {
            if version.is_some() {
                return Err(Error::DuplicateData("VCARD VERSION".to_string()));
            }
            version = Some(value.trim().parse::<VCardVersion>()?);
        }
    }
    let version = version.ok_or_else(|| Error::missing_data("VCARD VERSION"))?;

    let mut vcard = VCard {
        version,
        name: None,
        formatted_name: None,
        phone_numbers: Vec::new(),
        emails: Vec::new(),
    };
    for group in &grouped {
        let unfolded = unfold_vcard_group(group, version);
        let (left, value) = split_vcard_property_line(&unfolded)?;
        let prop_name = vcard_property_name(left);
        if prop_name.is_empty()
            || prop_name.eq_ignore_ascii_case("BEGIN")
            || prop_name.eq_ignore_ascii_case("END")
        {
            return Err(Error::invalid_data(unfolded));
        }

        // Intentionally tolerate omitted `N`/`FN` and unknown properties for peer MSE interop.
        if !prop_name.eq_ignore_ascii_case("VERSION") && !value.is_empty() {
            if prop_name.eq_ignore_ascii_case("N") {
                vcard.name = Some(value.to_string());
            } else if prop_name.eq_ignore_ascii_case("FN") {
                vcard.formatted_name = Some(value.to_string());
            } else if prop_name.eq_ignore_ascii_case("TEL") {
                vcard.phone_numbers.push(value.to_string());
            } else if prop_name.eq_ignore_ascii_case("EMAIL") {
                vcard.emails.push(value.to_string());
            }
        }
    }
    Ok(vcard)
}

fn parse_vcard(input: &[u8]) -> PResult<'_, VCard> {
    let (rem, (raw_lines, ())) = preceded(
        tag_line_no_case("BEGIN:VCARD"),
        cut(many_till(utf8_line, tag_line_no_case("END:VCARD"))),
    )
    .parse(input)?;
    let vcard = build_vcard_from_lines(raw_lines).map_err(fail)?;
    Ok((rem, vcard))
}

fn set_once<T>(
    slot: &mut Option<T>,
    name: &str,
    parse: impl FnOnce() -> Result<T, Error>,
) -> Result<(), Error> {
    if slot.is_some() {
        return Err(Error::DuplicateData(name.to_string()));
    }
    *slot = Some(parse()?);
    Ok(())
}

struct ParsedBMsgHeaders {
    read: bool,
    message_type: MessageType,
    folder: Option<String>,
}

fn parse_bmessage(input: &[u8]) -> PResult<'_, BMessage> {
    let (rem, _) = tag_line("BEGIN:BMSG").parse(input)?;
    let (rem, (headers, originator)) = cut((parse_bmsg_headers, opt(parse_vcard))).parse(rem)?;

    if peek(tag_line_no_case("BEGIN:VCARD")).parse(rem).is_ok() {
        return Err(fail(Error::DuplicateData("BMSG originator VCARD".to_string())));
    }
    if peek(tag_line("END:BMSG")).parse(rem).is_ok() {
        return Err(fail(Error::missing_data("BEGIN:BENV")));
    }

    let (rem, (recipients, body)) = cut(|i| parse_benv(i, 1)).parse(rem)?;
    if peek(tag_line("BEGIN:BENV")).parse(rem).is_ok() {
        return Err(fail(Error::DuplicateData("BENV".to_string())));
    }

    let (rem, _) = cut((tag_line("END:BMSG"), trailing_eols_eof)).parse(rem)?;
    Ok((
        rem,
        BMessage {
            read: headers.read,
            message_type: headers.message_type,
            folder: headers.folder,
            originator,
            recipients,
            encoding: body.encoding,
            charset: body.charset,
            body: body.bytes,
        },
    ))
}

fn parse_bmsg_headers(input: &[u8]) -> PResult<'_, ParsedBMsgHeaders> {
    let (rem, lines) = many0(preceded(
        not(alt((
            value((), eof),
            tag_line_no_case("BEGIN:VCARD"),
            tag_line("BEGIN:BENV"),
            tag_line("END:BMSG"),
        ))),
        cut(utf8_line),
    ))
    .parse(input)?;

    let headers = build_bmsg_headers(lines).map_err(fail)?;
    Ok((rem, headers))
}

fn build_bmsg_headers(lines: Vec<&str>) -> Result<ParsedBMsgHeaders, Error> {
    let mut version = None;
    let mut read = None;
    let mut message_type = None;
    let mut folder: Option<Option<String>> = None;

    for line in lines {
        let (key, val) = line.split_once(':').ok_or_else(|| Error::invalid_data(line))?;
        let trimmed = val.trim();
        match key {
            "VERSION" => set_once(&mut version, "BMSG VERSION", || {
                if trimmed == "1.0" { Ok(()) } else { Err(Error::UnsupportedVersion) }
            })?,
            "STATUS" => set_once(&mut read, "BMSG STATUS", || match trimmed {
                "READ" => Ok(true),
                "UNREAD" => Ok(false),
                _ => Err(Error::invalid_data(line)),
            })?,
            "TYPE" => set_once(&mut message_type, "BMSG TYPE", || {
                let msg_type = trimmed.parse::<MessageType>()?;
                if msg_type == MessageType::Im {
                    return Err(Error::invalid_data("TYPE:IM requires bMessage version 1.1"));
                }
                Ok(msg_type)
            })?,
            "FOLDER" => set_once(&mut folder, "BMSG FOLDER", || {
                Ok((!val.is_empty()).then(|| val.to_string()))
            })?,
            "BEGIN" | "END" => return Err(Error::invalid_data(line)),
            other => {
                warn!("ignoring unknown bMessage BMSG property: {other}");
            }
        }
    }

    let _ = version.ok_or_else(|| Error::missing_data("BMSG VERSION"))?;
    // MAP v1.4.2 §3.1.3.1 includes FOLDER in BMSG, but tolerate omission for peer interop.
    Ok(ParsedBMsgHeaders {
        read: read.ok_or_else(|| Error::missing_data("BMSG STATUS"))?,
        message_type: message_type.ok_or_else(|| Error::missing_data("BMSG TYPE"))?,
        folder: folder.flatten(),
    })
}

struct ParsedBBody {
    encoding: Option<MessageEncoding>,
    charset: Option<MessageCharset>,
    bytes: Vec<u8>,
}

fn mark_seen(seen: &mut bool, name: &str) -> Result<(), Error> {
    if *seen {
        return Err(Error::DuplicateData(name.to_string()));
    }
    *seen = true;
    Ok(())
}

fn parse_optional_once<T: FromStr>(
    seen: &mut bool,
    slot: &mut Option<T>,
    name: &str,
    val: &str,
) -> Result<(), Error> {
    mark_seen(seen, name)?;
    match val.parse() {
        Ok(parsed) => *slot = Some(parsed),
        Err(_) => warn!("ignoring unsupported bMessage {name}"),
    }
    Ok(())
}

fn parse_benv(input: &[u8], depth: usize) -> PResult<'_, (Vec<VCard>, ParsedBBody)> {
    let (rem, _) = tag_line("BEGIN:BENV").parse(input)?;
    if depth > MAX_ENVELOPE_DEPTH {
        return Err(fail(Error::invalid_data("BENV encapsulation exceeds max depth of 3")));
    }

    let (rem, mut recipients) = many0(parse_vcard).parse(rem)?;
    if peek(tag_line("END:BENV")).parse(rem).is_ok() {
        return Err(fail(Error::missing_data("BEGIN:BBODY")));
    }

    let (rem, (inner_recipients, body)) = cut(terminated(
        alt((|i| parse_benv(i, depth + 1), map(parse_bbody, |b| (Vec::new(), b)))),
        tag_line("END:BENV"),
    ))
    .parse(rem)?;

    recipients.extend(inner_recipients);
    Ok((rem, (recipients, body)))
}

struct BBodyHeaderMeta {
    encoding: Option<MessageEncoding>,
    charset: Option<MessageCharset>,
    length: usize,
}

fn build_bbody_headers(lines: Vec<&str>) -> Result<BBodyHeaderMeta, Error> {
    let mut seen_partid = false;
    let mut seen_language = false;
    let mut seen_encoding = false;
    let mut encoding = None;
    let mut seen_charset = false;
    let mut charset = None;
    let mut length = None;

    for line in lines {
        let (key, val) = line.split_once(':').ok_or_else(|| Error::invalid_data(line))?;
        let trimmed = val.trim();
        match key {
            "PARTID" => mark_seen(&mut seen_partid, "BBODY PARTID")?,
            "LANGUAGE" => mark_seen(&mut seen_language, "BBODY LANGUAGE")?,
            "ENCODING" => {
                parse_optional_once(&mut seen_encoding, &mut encoding, "BBODY ENCODING", trimmed)?
            }
            "CHARSET" => {
                parse_optional_once(&mut seen_charset, &mut charset, "BBODY CHARSET", trimmed)?
            }
            "LENGTH" => set_once(&mut length, "BBODY LENGTH", || {
                trimmed.parse::<usize>().map_err(|_| Error::invalid_data(line))
            })?,
            "BEGIN" | "END" => return Err(Error::invalid_data(line)),
            other => {
                warn!("ignoring unknown bMessage BBODY property: {other}");
            }
        }
    }

    Ok(BBodyHeaderMeta {
        encoding,
        charset,
        length: length.ok_or_else(|| Error::missing_data("BBODY LENGTH"))?,
    })
}

fn parse_bbody(input: &[u8]) -> PResult<'_, ParsedBBody> {
    let (rem, _) = tag_line("BEGIN:BBODY").parse(input)?;
    let (rem, header_lines) = cut(many0(preceded(
        not(alt((
            value((), eof),
            value((), tag(b"BEGIN:MSG\r\n".as_slice())),
            tag_line("END:BBODY"),
        ))),
        cut(utf8_line),
    )))
    .parse(rem)?;
    let meta = build_bbody_headers(header_lines).map_err(fail)?;

    let (rem, bytes) = resolve_body_bytes(rem, meta.length, meta.charset.is_none())?;
    let (rem, _) = cut((many0_count(line_ending), tag_line("END:BBODY"))).parse(rem)?;

    Ok((rem, ParsedBBody { encoding: meta.encoding, charset: meta.charset, bytes }))
}

fn resolve_body_bytes(
    input: &[u8],
    declared_len: usize,
    allow_binary_fallback: bool,
) -> PResult<'_, Vec<u8>> {
    if declared_len == 0 {
        if peek((many0_count(line_ending), tag_line("END:BBODY"))).parse(input).is_ok() {
            return Ok((input, Vec::new()));
        }
        if peek(trailing_eols_eof).parse(input).is_ok() {
            return Err(fail(Error::invalid_data("missing END:BBODY")));
        }
    }

    if let Ok((after_exact, exact)) = terminated(
        take::<_, _, ParseErr>(declared_len),
        peek((many0_count(line_ending), tag_line("END:BBODY"))),
    )
    .parse(input)
    {
        if let Ok((_, body)) = all_consuming(parse_msg_blocks).parse(exact) {
            return Ok((after_exact, body));
        }
        // Single MSG block without CHARSET bounded by LENGTH may contain unescaped binary END:MSG.
        if allow_binary_fallback
            && let Some(after_begin) = exact.strip_prefix(b"BEGIN:MSG\r\n")
            && let Some(before_end) = after_begin.strip_suffix(b"END:MSG\r\n")
            && !before_end
                .windows(b"\r\nEND:MSG\r\nBEGIN:MSG\r\n".len())
                .any(|w| w == b"\r\nEND:MSG\r\nBEGIN:MSG\r\n")
            && let Some(payload) = if before_end.is_empty() {
                Some(b"".as_slice())
            } else {
                before_end.strip_suffix(b"\r\n")
            }
        {
            return Ok((after_exact, unescape_end_msg(payload)));
        }
    }

    let (after_blocks, (consumed_bytes, body)) = consumed(parse_msg_blocks).parse(input)?;
    let consumed_len = consumed_bytes.len();

    // Some peer implementations misreport BBODY LENGTH as UTF-8 characters or UTF-16 code units.
    if declared_len != consumed_len
        && let Ok(text) = std::str::from_utf8(consumed_bytes)
        && (declared_len == text.chars().count() || declared_len == text.encode_utf16().count())
    {
        warn!(
            "bMessage BBODY LENGTH {} differs from UTF-8 byte length {}; matched character/UTF-16 count",
            declared_len, consumed_len
        );
        return Ok((after_blocks, body));
    }

    Err(fail(Error::invalid_data(format!(
        "BBODY LENGTH {} does not match parsed body byte length {}",
        declared_len, consumed_len
    ))))
}

fn parse_msg_block(input: &[u8]) -> PResult<'_, Vec<u8>> {
    let (rem, raw_chunk) = preceded(
        tag(b"BEGIN:MSG\r\n".as_slice()),
        cut(alt((
            value(b"".as_slice(), tag(b"END:MSG\r\n".as_slice())),
            terminated(
                take_until(b"\r\nEND:MSG\r\n".as_slice()),
                tag(b"\r\nEND:MSG\r\n".as_slice()),
            ),
        ))),
    )
    .parse(input)?;
    Ok((rem, unescape_end_msg(raw_chunk)))
}

fn parse_msg_blocks(input: &[u8]) -> PResult<'_, Vec<u8>> {
    let (rem, chunks) = many1(parse_msg_block).parse(input).map_err(|e| match e {
        nom::Err::Error(_) => fail(Error::missing_data("BEGIN:MSG")),
        other => other,
    })?;
    Ok((rem, chunks.concat()))
}

fn is_end_msg_line(slice: &[u8]) -> bool {
    slice
        .strip_prefix(b"END:MSG")
        .is_some_and(|after| after.is_empty() || after.starts_with(b"\r\n"))
}

fn is_escaped_end_msg(slice: &[u8]) -> bool {
    let slash_count = slice.iter().take_while(|&&b| b == b'/').count();
    slash_count > 0 && is_end_msg_line(&slice[slash_count..])
}

fn unescape_end_msg(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let at_crlf_line_start = pos == 0 || (pos >= 2 && &input[pos - 2..pos] == b"\r\n");
        if at_crlf_line_start && is_escaped_end_msg(&input[pos..]) {
            // Strip one escaping '/' from `<CRLF>/*END:MSG` per MAP v1.4.2 Section 3.1.3.1.
            pos += 1;
        }
        out.push(input[pos]);
        pos += 1;
    }
    out
}

fn validate_header_value(value: &str) -> Result<(), Error> {
    if value.contains(['\r', '\n']) {
        return Err(Error::invalid_data("bMessage header field contains line break"));
    }
    Ok(())
}

fn write_vcard(vcard: &VCard, out: &mut Vec<u8>) -> Result<(), Error> {
    out.extend_from_slice(b"BEGIN:VCARD\r\n");
    out.extend_from_slice(format!("VERSION:{}\r\n", vcard.version).as_bytes());

    let name = vcard.name.as_deref().unwrap_or("");
    validate_header_value(name)?;
    out.extend_from_slice(format!("N:{name}\r\n").as_bytes());

    if vcard.version == VCardVersion::V3_0 {
        let formatted_name = vcard.formatted_name.as_deref().unwrap_or("");
        validate_header_value(formatted_name)?;
        out.extend_from_slice(format!("FN:{formatted_name}\r\n").as_bytes());
    }

    for (tag, entries) in [("TEL", &vcard.phone_numbers), ("EMAIL", &vcard.emails)] {
        for entry in entries {
            if entry.is_empty() {
                return Err(Error::invalid_data(format!("empty {tag} in vCard")));
            }
            validate_header_value(entry)?;
            out.extend_from_slice(format!("{tag}:{entry}\r\n").as_bytes());
        }
    }

    out.extend_from_slice(b"END:VCARD\r\n");
    Ok(())
}

fn escape_end_msg(body: &[u8], out: &mut Vec<u8>) {
    out.reserve(body.len());
    let mut i = 0;
    let mut at_line_start = true;
    while i < body.len() {
        let rem = &body[i..];
        if at_line_start && (is_end_msg_line(rem) || is_escaped_end_msg(rem)) {
            out.push(b'/');
        }
        if rem.starts_with(b"\r\n") {
            out.extend_from_slice(b"\r\n");
            i += 2;
            at_line_start = true;
        } else {
            out.push(body[i]);
            i += 1;
            at_line_start = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn vcard_version_display_and_from_str_roundtrips() {
        assert_eq!(
            VCardVersion::V2_1.to_string().parse::<VCardVersion>().unwrap(),
            VCardVersion::V2_1
        );
        assert_eq!(
            VCardVersion::V3_0.to_string().parse::<VCardVersion>().unwrap(),
            VCardVersion::V3_0
        );
        assert!(matches!("4.0".parse::<VCardVersion>(), Err(Error::UnsupportedVersion)));
    }

    #[fuchsia::test]
    fn parse_vcard_2_1_and_3_0_properties_groups_and_lwsp_unfolding() {
        let vcard_2_1 = b"begin:vcard\r\n\
            version: 2.1\r\n\
            n:\r\n\
            FN:Folded\r\n\x20Originator\r\n\x20\r\n\
            item1.tel;WORK:+15550101\r\n\
            item2.email:\r\n\
            X-UNKNOWN:ignored\r\n\
            end:vcard\r\n";
        assert_eq!(
            VCard::parse_bytes(vcard_2_1).expect("vCard 2.1 should parse"),
            VCard {
                version: VCardVersion::V2_1,
                name: None,
                formatted_name: Some("Folded Originator ".to_string()),
                phone_numbers: vec!["+15550101".to_string()],
                emails: vec![],
            }
        );

        let vcard_3_0 = "BEGIN:VCARD\n\
            FN:José\n\
            \tCafé\n\
            \x20\n\
            VERSION:3.0\n\
            N:José;Recipient;;;\n\
            item1.TEL;X-CUSTOM=\"a:b\";TYPE=WORK:+15550202\n\
            EMAIL;TYPE=INTERNET,PREF;X-NOTE=\"x:y\":two@example.com\n\
            X-BT-UCI:im:two@chat.example\n\
            END:VCARD\n\n";
        assert_eq!(
            VCard::parse_bytes(vcard_3_0.as_bytes()).expect("vCard 3.0 should parse"),
            VCard {
                version: VCardVersion::V3_0,
                name: Some("José;Recipient;;;".to_string()),
                formatted_name: Some("JoséCafé".to_string()),
                phone_numbers: vec!["+15550202".to_string()],
                emails: vec!["two@example.com".to_string()],
            }
        );
    }

    #[fuchsia::test]
    fn parse_vcard_rejects_invalid_structures_and_versions() {
        for invalid in [
            // Missing BEGIN:VCARD, missing END:VCARD, missing trailing EOL on END:VCARD, trailing data.
            b"VERSION:2.1\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\n".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nEND:VCARD".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nEND:VCARD\r\njunk\r\n".as_slice(),
            // Bare '\r' line ending and invalid UTF-8 bytes.
            b"BEGIN:VCARD\rVERSION:2.1\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nFN:\xFF\xFE\r\nEND:VCARD\r\n".as_slice(),
            // Missing ':', empty prop name, leading/post-blank LWSP, nested BEGIN, or unclosed quote.
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nBADLINE\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nitem1.:val\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\n\x20FN:Leading\r\nVERSION:2.1\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nFN:Foo\r\n\r\n\x20Bar\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\nFN:Outer\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\nEND:VCARD\r\n"
                .as_slice(),
            b"BEGIN:VCARD\r\nVERSION:2.1\r\nBEGIN:VCARD\r\nEND:VCARD\r\n".as_slice(),
            b"BEGIN:VCARD\r\nVERSION:3.0\r\nTEL;X-CUSTOM=\"unclosed:+1555\r\nEND:VCARD\r\n"
                .as_slice(),
        ] {
            assert!(matches!(VCard::parse_bytes(invalid), Err(Error::InvalidData(_))));
        }

        // Missing, duplicate, or unsupported VERSION.
        assert!(matches!(
            VCard::parse_bytes(b"BEGIN:VCARD\r\nFN:NoVer\r\nEND:VCARD\r\n"),
            Err(Error::MissingData(_))
        ));
        assert!(matches!(
            VCard::parse_bytes(b"BEGIN:VCARD\r\nVERSION:2.1\r\nVERSION:3.0\r\nEND:VCARD\r\n"),
            Err(Error::DuplicateData(_))
        ));
        assert!(matches!(
            VCard::parse_bytes(b"BEGIN:VCARD\r\nVERSION:4.0\r\nFN:BadVer\r\nEND:VCARD\r\n"),
            Err(Error::UnsupportedVersion)
        ));
    }

    #[fuchsia::test]
    fn bmessage_enum_display_and_from_str_roundtrips() {
        assert_eq!(
            MessageCharset::Utf8.to_string().parse::<MessageCharset>().unwrap(),
            MessageCharset::Utf8
        );
        assert!(matches!("NATIVE".parse::<MessageCharset>(), Err(Error::InvalidData(_))));

        assert_eq!(
            MessageEncoding::EightBit.to_string().parse::<MessageEncoding>().unwrap(),
            MessageEncoding::EightBit
        );
        assert!(matches!("G-7BIT".parse::<MessageEncoding>(), Err(Error::InvalidData(_))));
    }

    #[fuchsia::test]
    fn parse_bmessage_sms_via_parser_trait() {
        let raw = "BEGIN:BMSG\r\n\
            VERSION:1.0\r\n\
            STATUS:UNREAD\r\n\
            TYPE:SMS_GSM\r\n\
            FOLDER:telecom/msg/inbox\r\n\
            BEGIN:VCARD\r\n\
            VERSION:2.1\r\n\
            N:Sender;Sam;;;\r\n\
            TEL:+15550101\r\n\
            END:VCARD\r\n\
            BEGIN:BENV\r\n\
            BEGIN:VCARD\r\n\
            VERSION:2.1\r\n\
            N:;;;;\r\n\
            TEL:+15550102\r\n\
            END:VCARD\r\n\
            BEGIN:BBODY\r\n\
            CHARSET:UTF-8\r\n\
            LENGTH:34\r\n\
            BEGIN:MSG\r\n\
            Hello José!\r\n\
            END:MSG\r\n\
            END:BBODY\r\n\
            END:BENV\r\n\
            END:BMSG\r\n"
            .as_bytes();

        let parsed = BMessage::parse(std::io::Cursor::new(raw)).expect("SMS should parse");
        assert_eq!(parsed, BMessage::parse_bytes(raw).unwrap());
        assert!(!parsed.read);
        assert_eq!(parsed.message_type, MessageType::SmsGsm);
        assert_eq!(parsed.folder.as_deref(), Some("telecom/msg/inbox"));
        assert_eq!(
            parsed.originator,
            Some(VCard {
                version: VCardVersion::V2_1,
                name: Some("Sender;Sam;;;".to_string()),
                formatted_name: None,
                phone_numbers: vec!["+15550101".to_string()],
                emails: vec![],
            })
        );
        assert_eq!(parsed.recipients.len(), 1);
        assert_eq!(parsed.recipients[0].phone_numbers, vec!["+15550102".to_string()]);
        assert_eq!(parsed.charset, Some(MessageCharset::Utf8));
        assert_eq!(parsed.encoding, None);
        assert_eq!(parsed.body, "Hello José!".as_bytes());
    }

    #[fuchsia::test]
    fn parse_bmessage_nested_envelopes_and_vcard30() {
        let raw = "BEGIN:BMSG\r\n\
            VERSION:1.0\r\n\
            STATUS:READ\r\n\
            TYPE:EMAIL\r\n\
            FOLDER:telecom/msg/sent\r\n\
            BEGIN:VCARD\r\n\
            VERSION:3.0\r\n\
            N:Doe;Jane;;;\r\n\
            FN:Jane\r\n\
            \t Doe\r\n\
            EMAIL:jane@example.com\r\n\
            END:VCARD\r\n\
            BEGIN:BENV\r\n\
            BEGIN:VCARD\r\n\
            VERSION:3.0\r\n\
            N:One;Bob;;;\r\n\
            FN:Bob One\r\n\
            EMAIL:bob@example.com\r\n\
            END:VCARD\r\n\
            BEGIN:BENV\r\n\
            BEGIN:BENV\r\n\
            BEGIN:VCARD\r\n\
            VERSION:3.0\r\n\
            N:Two;Carol;;;\r\n\
            FN:Carol Two\r\n\
            EMAIL:carol@example.com\r\n\
            END:VCARD\r\n\
            BEGIN:BBODY\r\n\
            ENCODING:8BIT\r\n\
            CHARSET:UTF-8\r\n\
            LENGTH:40\r\n\
            BEGIN:MSG\r\n\
            Forwarded message.\r\n\
            END:MSG\r\n\
            END:BBODY\r\n\
            END:BENV\r\n\
            END:BENV\r\n\
            END:BENV\r\n\
            END:BMSG\r\n"
            .as_bytes();

        let parsed = BMessage::parse_bytes(raw).expect("nested Email should parse");
        assert!(parsed.read);
        assert_eq!(parsed.message_type, MessageType::Email);
        assert_eq!(
            parsed.originator.as_ref().and_then(|v| v.formatted_name.as_deref()),
            Some("Jane Doe")
        );
        let emails: Vec<&str> =
            parsed.recipients.iter().flat_map(|v| v.emails.iter().map(String::as_str)).collect();
        assert_eq!(emails, vec!["bob@example.com", "carol@example.com"]);
        assert_eq!(parsed.encoding, Some(MessageEncoding::EightBit));
        assert_eq!(parsed.charset, Some(MessageCharset::Utf8));
        assert_eq!(parsed.body, b"Forwarded message.");
    }

    #[fuchsia::test]
    fn parse_bmessage_multipart_and_unescape_end_msg() {
        let block1 = b"BEGIN:MSG\r\n/END:MSG\r\nPart1\r\n/END:MSG\r\n//END:MSG\r\nEND:MSG\r\n";
        let block2 = b"BEGIN:MSG\r\nPart2\r\nEND:MSG\r\n";
        let total_len = block1.len() + block2.len();
        let raw = format!(
            "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:EMAIL\r\n\
            BEGIN:BENV\r\nBEGIN:BBODY\r\nPARTID:3\r\nENCODING:8BIT\r\nCHARSET:UTF-8\r\n\
            LANGUAGE:ENGLISH\r\nLENGTH:{total_len}\r\n{}{}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n",
            std::str::from_utf8(block1).unwrap(),
            std::str::from_utf8(block2).unwrap()
        );
        let parsed =
            BMessage::parse_bytes(raw.as_bytes()).expect("multipart bMessage should parse");
        assert_eq!(parsed.encoding, Some(MessageEncoding::EightBit));
        assert_eq!(parsed.charset, Some(MessageCharset::Utf8));
        assert_eq!(parsed.body, b"END:MSG\r\nPart1\r\nEND:MSG\r\n/END:MSGPart2");
    }

    const VALID_BMSG_HEADERS: &str = "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\n";
    const VALID_MSG_BODY: &str = "BEGIN:MSG\r\nhi\r\nEND:MSG\r\n";
    const VALID_BENV_BODY: &str = "BEGIN:BENV\r\nBEGIN:BBODY\r\nLENGTH:24\r\nBEGIN:MSG\r\nhi\r\nEND:MSG\r\nEND:BBODY\r\nEND:BENV\r\n";

    fn bmsg_with_headers(headers: &str) -> Vec<u8> {
        format!("BEGIN:BMSG\r\n{headers}{VALID_BENV_BODY}END:BMSG\r\n").into_bytes()
    }

    fn bmsg_with_bbody(inner: &str) -> Vec<u8> {
        format!(
            "{VALID_BMSG_HEADERS}BEGIN:BENV\r\nBEGIN:BBODY\r\n{inner}\
             END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
        )
        .into_bytes()
    }

    #[fuchsia::test]
    fn parse_bmessage_exact_length_binary_and_char_utf16_fallbacks() {
        let payload = b"\xFF\x00\r\nEND:MSG\r\nmore\xFE";
        let mut msg_block = Vec::new();
        msg_block.extend_from_slice(b"BEGIN:MSG\r\n");
        msg_block.extend_from_slice(payload);
        msg_block.extend_from_slice(b"\r\nEND:MSG\r\n");

        let mut raw_binary = format!(
            "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:UNREAD\r\nTYPE:MMS\r\n\
            BEGIN:BENV\r\nBEGIN:BBODY\r\nLENGTH:{}\r\n",
            msg_block.len()
        )
        .into_bytes();
        raw_binary.extend_from_slice(&msg_block);
        raw_binary.extend_from_slice(b"END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n");
        assert_eq!(BMessage::parse_bytes(&raw_binary).unwrap().body, payload);

        // Non-BMP emoji '😀' is 4 UTF-8 bytes, 1 char, and 2 UTF-16 code units.
        let block = "BEGIN:MSG\r\nHi 😀!\r\nEND:MSG\r\n";
        for declared_len in [block.chars().count(), block.encode_utf16().count()] {
            let raw =
                bmsg_with_bbody(&format!("CHARSET:UTF-8\r\nLENGTH:{declared_len}\r\n{block}"));
            assert_eq!(BMessage::parse_bytes(&raw).unwrap().body, "Hi 😀!".as_bytes());
        }

        // Empty MSG blocks (LENGTH:20 and LENGTH:22), LENGTH:0, empty FOLDER:, unknown props,
        // and unsupported optional BBODY ENCODING/CHARSET/LANGUAGE values.
        for empty_msg in [
            b"BEGIN:BMSG\r\nVERSION: 1.0 \r\nSTATUS: READ\r\nTYPE: SMS_CDMA\r\n\
              FOLDER:\r\nX-CUSTOM:ignored\r\nBEGIN:BENV\r\nBEGIN:BBODY\r\nX-BBODY:ignored\r\n\
              ENCODING:G-7BIT\r\nCHARSET:ISO-8859-1\r\nLANGUAGE:ENGLISH\r\n\
              LENGTH:20\r\nBEGIN:MSG\r\nEND:MSG\r\nEND:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
                .to_vec(),
            bmsg_with_bbody("LENGTH:22\r\nBEGIN:MSG\r\n\r\nEND:MSG\r\n"),
            bmsg_with_bbody("LENGTH:0\r\n"),
        ] {
            let parsed_empty = BMessage::parse_bytes(&empty_msg).unwrap();
            assert_eq!(parsed_empty.folder, None);
            assert_eq!(parsed_empty.encoding, None);
            assert_eq!(parsed_empty.charset, None);
            assert!(parsed_empty.body.is_empty());
        }
    }

    #[fuchsia::test]
    fn parse_bmessage_rejects_invalid_inputs() {
        let bad_ver = bmsg_with_headers("VERSION:2.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\n");
        assert!(matches!(BMessage::parse_bytes(&bad_ver), Err(Error::UnsupportedVersion)));

        // Unsupported VCARD VERSION inside opt(parse_vcard) / many0(parse_vcard) must not be swallowed.
        for bad_vcard_ver in [
            format!(
                "{VALID_BMSG_HEADERS}BEGIN:VCARD\r\nVERSION:4.0\r\nTEL:+1\r\nEND:VCARD\r\n\
                 {VALID_BENV_BODY}END:BMSG\r\n"
            ),
            format!(
                "{VALID_BMSG_HEADERS}BEGIN:BENV\r\n\
                 BEGIN:VCARD\r\nVERSION:4.0\r\nTEL:+1\r\nEND:VCARD\r\n\
                 BEGIN:BBODY\r\nLENGTH:24\r\n{VALID_MSG_BODY}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
            ),
        ] {
            assert!(matches!(
                BMessage::parse_bytes(bad_vcard_ver.as_bytes()),
                Err(Error::UnsupportedVersion)
            ));
        }

        for dup in [
            bmsg_with_headers("VERSION:1.0\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\n"),
            bmsg_with_headers(
                "VERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\nFOLDER:a\r\nFOLDER:b\r\n",
            ),
            format!(
                "{VALID_BMSG_HEADERS}\
                 BEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\nEND:VCARD\r\n\
                 BEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+2\r\nEND:VCARD\r\n\
                 {VALID_BENV_BODY}END:BMSG\r\n"
            )
            .into_bytes(),
            bmsg_with_bbody(&format!(
                "ENCODING:8BIT\r\nENCODING:G-7BIT\r\nLENGTH:24\r\n{VALID_MSG_BODY}"
            )),
            bmsg_with_bbody(&format!(
                "CHARSET:UTF-8\r\nCHARSET:ISO-8859-1\r\nLENGTH:24\r\n{VALID_MSG_BODY}"
            )),
            bmsg_with_bbody(&format!("PARTID:1\r\nPARTID:2\r\nLENGTH:24\r\n{VALID_MSG_BODY}")),
            bmsg_with_bbody(&format!(
                "LANGUAGE:ENGLISH\r\nLANGUAGE:SPANISH\r\nLENGTH:24\r\n{VALID_MSG_BODY}"
            )),
            bmsg_with_bbody(&format!("LENGTH:24\r\nLENGTH:24\r\n{VALID_MSG_BODY}")),
            format!("{VALID_BMSG_HEADERS}{VALID_BENV_BODY}{VALID_BENV_BODY}END:BMSG\r\n")
                .into_bytes(),
        ] {
            assert!(matches!(BMessage::parse_bytes(&dup), Err(Error::DuplicateData(_))));
        }

        for missing in [
            bmsg_with_headers("STATUS:READ\r\nTYPE:SMS_GSM\r\n"),
            bmsg_with_headers("VERSION:1.0\r\nTYPE:SMS_GSM\r\n"),
            bmsg_with_headers("VERSION:1.0\r\nSTATUS:READ\r\n"),
            format!("{VALID_BMSG_HEADERS}END:BMSG\r\n").into_bytes(),
            format!("{VALID_BMSG_HEADERS}BEGIN:BENV\r\nEND:BENV\r\nEND:BMSG\r\n").into_bytes(),
            bmsg_with_bbody(""),
            bmsg_with_headers(
                "VERSION:1.0\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\nEND:VCARD\r\n\
                 STATUS:READ\r\nTYPE:SMS_GSM\r\n",
            ),
        ] {
            assert!(matches!(BMessage::parse_bytes(&missing), Err(Error::MissingData(_))));
        }

        for invalid in [
            bmsg_with_headers("VERSION:1.0\r\nSTATUS:READ\r\nTYPE:IM\r\n"),
            bmsg_with_headers("VERSION:1.0\r\nSTATUS:UNKNOWN\r\nTYPE:SMS_GSM\r\n"),
            format!(
                "{VALID_BMSG_HEADERS}BEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\nEND:VCARD\r\n\
                 FOLDER:telecom/msg/inbox\r\n{VALID_BENV_BODY}END:BMSG\r\n"
            )
            .into_bytes(),
            format!(
                "{VALID_BMSG_HEADERS}{VALID_BENV_BODY}\
                 BEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\nEND:VCARD\r\nEND:BMSG\r\n"
            )
            .into_bytes(),
            format!("{VALID_BMSG_HEADERS}BEGIN:BENV\r\n{VALID_BENV_BODY}END:BMSG\r\n").into_bytes(),
            bmsg_with_bbody("LENGTH:23\r\nBEGIN:MSG\r\nfooEND:MSG\r\n"),
            bmsg_with_bbody(&format!("LENGTH:999\r\n{VALID_MSG_BODY}")),
            format!("{VALID_BMSG_HEADERS}{VALID_BENV_BODY}END:BMSG\r\nextra\r\n").into_bytes(),
            format!("{VALID_BMSG_HEADERS}{VALID_BENV_BODY}").into_bytes(),
            bmsg_with_bbody("LENGTH:24\r\nBEGIN:MSG\r\nhi\r\n"),
            format!(
                "{VALID_BMSG_HEADERS}BEGIN:BENV\r\nBEGIN:BENV\r\nBEGIN:BENV\r\n\
                 {VALID_BENV_BODY}END:BENV\r\nEND:BENV\r\nEND:BENV\r\nEND:BMSG\r\n"
            )
            .into_bytes(),
            // Extra END:BENV, malformed originator/recipient vCards without END:VCARD.
            format!("{VALID_BMSG_HEADERS}{VALID_BENV_BODY}END:BENV\r\nEND:BMSG\r\n").into_bytes(),
            format!(
                "{VALID_BMSG_HEADERS}BEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\n\
                 {VALID_BENV_BODY}END:BMSG\r\n"
            )
            .into_bytes(),
            format!(
                "{VALID_BMSG_HEADERS}BEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nTEL:+1\r\n\
                 BEGIN:BBODY\r\nLENGTH:24\r\n{VALID_MSG_BODY}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
            )
            .into_bytes(),
            // LENGTH:0 followed by non-empty BEGIN:MSG or truncated before END:BBODY.
            bmsg_with_bbody(&format!("LENGTH:0\r\n{VALID_MSG_BODY}")),
            format!("{VALID_BMSG_HEADERS}BEGIN:BENV\r\nBEGIN:BBODY\r\nLENGTH:0\r\n").into_bytes(),
            // Corrupt multi-block with CHARSET:UTF-8 must not use unescaped-END:MSG binary fallback.
            bmsg_with_bbody(
                "CHARSET:UTF-8\r\nLENGTH:45\r\nBEGIN:MSG\r\np1\r\nEND:MSG\r\nCORRUPT\r\nEND:MSG\r\n",
            ),
            // BEGIN:MSG with bare LF, bare CR in headers, and invalid UTF-8 in headers.
            bmsg_with_bbody("LENGTH:22\r\nBEGIN:MSG\nhi\r\nEND:MSG\r\n"),
            b"BEGIN:BMSG\rVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\n\
              BEGIN:BENV\r\nBEGIN:BBODY\r\nLENGTH:24\r\nBEGIN:MSG\r\nhi\r\nEND:MSG\r\n\
              END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
                .to_vec(),
            b"BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\nFOLDER:\xFF\r\n\
              BEGIN:BENV\r\nBEGIN:BBODY\r\nLENGTH:24\r\nBEGIN:MSG\r\nhi\r\nEND:MSG\r\n\
              END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
                .to_vec(),
        ] {
            assert!(matches!(BMessage::parse_bytes(&invalid), Err(Error::InvalidData(_))));
        }
    }

    fn empty_vcard(version: VCardVersion) -> VCard {
        VCard { version, name: None, formatted_name: None, phone_numbers: vec![], emails: vec![] }
    }

    fn minimal_bmessage(message_type: MessageType, body: Vec<u8>) -> BMessage {
        BMessage {
            read: false,
            message_type,
            folder: None,
            originator: None,
            recipients: vec![],
            encoding: None,
            charset: None,
            body,
        }
    }

    #[fuchsia::test]
    fn build_exact_wire_output_and_builder_trait() {
        let msg = BMessage {
            recipients: vec![VCard {
                formatted_name: Some("Ignored in 2.1".to_string()),
                phone_numbers: vec!["+15550100".to_string()],
                ..empty_vcard(VCardVersion::V2_1)
            }],
            charset: Some(MessageCharset::Utf8),
            ..minimal_bmessage(MessageType::SmsGsm, "Café 😀".as_bytes().to_vec())
        };

        let body_text = "Café 😀";
        let expected_body_len = b"BEGIN:MSG\r\n".len() + body_text.len() + b"\r\nEND:MSG\r\n".len();
        let expected = format!(
            "BEGIN:BMSG\r\n\
            VERSION:1.0\r\n\
            STATUS:UNREAD\r\n\
            TYPE:SMS_GSM\r\n\
            FOLDER:\r\n\
            BEGIN:BENV\r\n\
            BEGIN:VCARD\r\n\
            VERSION:2.1\r\n\
            N:\r\n\
            TEL:+15550100\r\n\
            END:VCARD\r\n\
            BEGIN:BBODY\r\n\
            CHARSET:UTF-8\r\n\
            LENGTH:{expected_body_len}\r\n\
            BEGIN:MSG\r\n\
            {body_text}\r\n\
            END:MSG\r\n\
            END:BBODY\r\n\
            END:BENV\r\n\
            END:BMSG\r\n"
        );

        let built = msg.build_bytes().expect("build should succeed");
        assert_eq!(built, expected.as_bytes());
        assert_eq!(msg.mime_type(), "x-bt/message");

        let mut trait_out = Vec::new();
        msg.build(&mut trait_out).expect("objects::Builder::build should succeed");
        assert_eq!(trait_out, built);

        let reparsed =
            BMessage::parse(std::io::Cursor::new(&trait_out)).expect("reparse should succeed");
        assert_eq!(reparsed.recipients[0].formatted_name, None);
        assert_eq!(reparsed.body, body_text.as_bytes());
    }

    #[fuchsia::test]
    fn build_and_parse_roundtrips() {
        let cases = [
            BMessage {
                read: true,
                message_type: MessageType::Email,
                folder: Some("telecom/msg/outbox".to_string()),
                originator: Some(VCard {
                    name: Some("Orig;Jane;;;".to_string()),
                    formatted_name: Some("Jane Orig".to_string()),
                    emails: vec!["orig@example.com".to_string()],
                    ..empty_vcard(VCardVersion::V3_0)
                }),
                recipients: vec![VCard {
                    name: Some("Recip;Two;;;".to_string()),
                    formatted_name: Some("Two Recip".to_string()),
                    emails: vec!["two@example.com".to_string()],
                    ..empty_vcard(VCardVersion::V3_0)
                }],
                encoding: Some(MessageEncoding::EightBit),
                charset: Some(MessageCharset::Utf8),
                body: b"Email body".to_vec(),
            },
            BMessage {
                recipients: vec![VCard {
                    phone_numbers: vec!["+15550199".to_string()],
                    ..empty_vcard(VCardVersion::V2_1)
                }],
                charset: Some(MessageCharset::Utf8),
                ..minimal_bmessage(MessageType::SmsCdma, "Hola 😀".as_bytes().to_vec())
            },
            minimal_bmessage(MessageType::SmsGsm, Vec::new()),
            BMessage {
                encoding: Some(MessageEncoding::EightBit),
                ..minimal_bmessage(MessageType::Mms, b"\x00\x80\xFF\r\nEND:MSG\r\n\xFE".to_vec())
            },
        ];

        for msg in cases {
            let built = msg.build_bytes().expect("bMessage should build");
            assert_eq!(BMessage::parse_bytes(&built).expect("built bMessage should reparse"), msg);
        }
    }

    #[fuchsia::test]
    fn build_escapes_end_msg_and_preserves_bare_lf() {
        for payload in [
            b"END:MSG".as_slice(),
            b"/END:MSG".as_slice(),
            b"\r\nEND:MSG".as_slice(),
            b"END:MSG\r\nEND:MSG".as_slice(),
            b"foo\r\nEND:MSG\r\nbar".as_slice(),
            b"foo\r\n/END:MSG".as_slice(),
            b"foo\r\n//END:MSG".as_slice(),
            b"END:MSGfoo".as_slice(),
            b"foo\nEND:MSG\r\nEND:MSG".as_slice(),
        ] {
            let msg = BMessage {
                encoding: Some(MessageEncoding::EightBit),
                charset: Some(MessageCharset::Utf8),
                ..minimal_bmessage(MessageType::Email, payload.to_vec())
            };
            let built = msg.build_bytes().expect("build should escape cleanly");
            assert_eq!(BMessage::parse_bytes(&built).expect("should reparse").body, payload);
        }
    }

    #[fuchsia::test]
    fn build_rejects_invalid_inputs() {
        assert!(matches!(
            minimal_bmessage(MessageType::Im, Vec::new()).build_bytes(),
            Err(Error::InvalidData(_))
        ));

        let valid_base = minimal_bmessage(MessageType::Email, Vec::new());
        assert!(
            BMessage { folder: Some("a".repeat(512)), ..valid_base.clone() }.build_bytes().is_ok()
        );
        assert!(matches!(
            BMessage { folder: Some("a".repeat(513)), ..valid_base.clone() }.build_bytes(),
            Err(Error::InvalidData(_))
        ));

        for bad_line in ["bad\r\ninject", "bad\ninject", "bad\rinject"] {
            assert!(matches!(
                BMessage { folder: Some(bad_line.to_string()), ..valid_base.clone() }.build_bytes(),
                Err(Error::InvalidData(_))
            ));
            assert!(matches!(
                BMessage {
                    originator: Some(VCard {
                        name: Some(bad_line.to_string()),
                        ..empty_vcard(VCardVersion::V2_1)
                    }),
                    ..valid_base.clone()
                }
                .build_bytes(),
                Err(Error::InvalidData(_))
            ));
            assert!(matches!(
                BMessage {
                    originator: Some(VCard {
                        formatted_name: Some(bad_line.to_string()),
                        ..empty_vcard(VCardVersion::V3_0)
                    }),
                    ..valid_base.clone()
                }
                .build_bytes(),
                Err(Error::InvalidData(_))
            ));
            assert!(matches!(
                BMessage {
                    recipients: vec![VCard {
                        phone_numbers: vec![bad_line.to_string()],
                        ..empty_vcard(VCardVersion::V2_1)
                    }],
                    ..valid_base.clone()
                }
                .build_bytes(),
                Err(Error::InvalidData(_))
            ));
            assert!(matches!(
                BMessage {
                    recipients: vec![VCard {
                        emails: vec![bad_line.to_string()],
                        ..empty_vcard(VCardVersion::V2_1)
                    }],
                    ..valid_base.clone()
                }
                .build_bytes(),
                Err(Error::InvalidData(_))
            ));
        }

        assert!(matches!(
            BMessage {
                recipients: vec![VCard {
                    phone_numbers: vec![String::new()],
                    ..empty_vcard(VCardVersion::V2_1)
                }],
                ..valid_base.clone()
            }
            .build_bytes(),
            Err(Error::InvalidData(_))
        ));
        assert!(matches!(
            BMessage {
                recipients: vec![VCard {
                    emails: vec![String::new()],
                    ..empty_vcard(VCardVersion::V2_1)
                }],
                ..valid_base
            }
            .build_bytes(),
            Err(Error::InvalidData(_))
        ));
    }
}

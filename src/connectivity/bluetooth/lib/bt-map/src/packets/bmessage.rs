// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use nom::branch::alt;
use nom::bytes::complete::{tag_no_case, take_while, take_while1};
use nom::character::complete::{char, line_ending, not_line_ending};
use nom::combinator::{cut, eof, map_res, recognize, rest, value};
use nom::error::{ErrorKind, FromExternalError, ParseError};
use nom::multi::{many_till, many0, many0_count};
use nom::sequence::{delimited, preceded, separated_pair, terminated};
use nom::{IResult, Parser as NomParser};
use objects::ObexObjectError as Error;
use std::fmt;
use std::str::FromStr;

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
}

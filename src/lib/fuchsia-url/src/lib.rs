// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub use fuchsia_hash::{HASH_SIZE, Hash};

pub mod boot;
pub mod builtin_url;
pub mod errors;
mod fuchsia_pkg_absolute_component_url;
mod fuchsia_pkg_absolute_package_url;
mod fuchsia_pkg_component_url;
mod fuchsia_pkg_package_url;
mod fuchsia_pkg_pinned_absolute_package_url;
mod fuchsia_pkg_unpinned_absolute_package_url;
pub(crate) mod generic;
mod host;
mod parse;
mod path;
mod relative_component_url;
mod relative_package_url;
mod repository_url;
mod resource;
pub mod test;

pub use crate::errors::ParseError;
pub use crate::fuchsia_pkg_absolute_component_url::FuchsiaPkgAbsoluteComponentUrl;
pub use crate::fuchsia_pkg_absolute_package_url::FuchsiaPkgAbsolutePackageUrl;
pub use crate::fuchsia_pkg_component_url::FuchsiaPkgComponentUrl;
pub use crate::fuchsia_pkg_package_url::FuchsiaPkgPackageUrl;
pub use crate::fuchsia_pkg_pinned_absolute_package_url::FuchsiaPkgPinnedAbsolutePackageUrl;
pub use crate::fuchsia_pkg_unpinned_absolute_package_url::FuchsiaPkgUnpinnedAbsolutePackageUrl;
pub mod fuchsia_pkg {
    pub use crate::{
        FuchsiaPkgAbsoluteComponentUrl as AbsoluteComponentUrl,
        FuchsiaPkgAbsolutePackageUrl as AbsolutePackageUrl, FuchsiaPkgComponentUrl as ComponentUrl,
        FuchsiaPkgPackageUrl as PackageUrl,
        FuchsiaPkgPinnedAbsolutePackageUrl as PinnedAbsolutePackageUrl,
        FuchsiaPkgUnpinnedAbsolutePackageUrl as UnpinnedAbsolutePackageUrl,
    };
}
pub use crate::generic::{NoneHash, NoneHost};
pub use crate::parse::{MAX_PACKAGE_PATH_SEGMENT_BYTES, PackageName, PackageVariant};
pub use crate::path::Path;
pub(crate) use crate::path::parse_path_to_name_and_variant;
pub use crate::relative_component_url::RelativeComponentUrl;
pub use crate::relative_package_url::RelativePackageUrl;
pub use crate::repository_url::RepositoryUrl;
pub use crate::resource::{Resource, ResourcePathError};

use crate::host::Host;
use percent_encoding::{AsciiSet, CONTROLS};

/// The [WHATWG fragment percent-encode set](<https://url.spec.whatwg.org/#fragment-percent-encode-set>)
/// plus `%` and `#` so that percent-decoded [`Resource`] paths round-trip losslessly.
const FRAGMENT: &AsciiSet =
    &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`').add(b'%').add(b'#');

/// The printable ASCII characters that URL parsing requires to be percent-encoded inside
/// `#<fragment>`, where a `%` only counts as encoded when it begins a valid `%HH` escape.
///
/// Together with control characters (which are also rejected when unencoded), these are exactly
/// the characters of [`FRAGMENT`]. Non-ASCII characters, which percent-encoding always encodes,
/// must also be percent-encoded.
const FRAGMENT_MUST_PERCENT_ENCODE: &[u8] = b" \"#%<>`";

/// A URL scheme: a canonical (lowercase) RFC 3986 scheme (`^[a-z][a-z0-9+.-]*$`) that is not a
/// WHATWG special scheme (`ftp`, `file`, `http`, `https`, `ws`, `wss`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Scheme(String);

impl std::fmt::Display for Scheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl AsRef<str> for Scheme {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Scheme {
    /// Validates that `scheme` complies with the canonical (lowercase) RFC 3986 scheme
    /// specification (`^[a-z][a-z0-9+.-]*$`) and is not a WHATWG special scheme (`ftp`, `file`,
    /// `http`, `https`, `ws`, `wss`).
    fn validate(scheme: &str) -> Result<(), ParseError> {
        let Some((&first, rest)) = scheme.as_bytes().split_first() else {
            return Err(ParseError::InvalidScheme);
        };
        if !first.is_ascii_lowercase()
            || !rest.iter().all(|&b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'+' || b == b'-' || b == b'.'
            })
            || matches!(scheme, "ftp" | "file" | "http" | "https" | "ws" | "wss")
        {
            return Err(ParseError::InvalidScheme);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct UrlParts<'a> {
    /// A scheme already validated by [`Scheme::validate`].
    scheme: Option<&'a str>,
    host: Option<Host>,
    path: Option<Path>,
    hash: Option<Hash>,
    resource: Option<Resource>,
    /// Whether the URL has no scheme or host and begins with `/`, which relative URLs do not
    /// support.
    is_relative_with_leading_slash: bool,
    /// Whether the URL has no scheme or host and its path, without any leading `/`s, is `.` or
    /// `..`, in which case `path` is `None`.
    relative_dot_segment: bool,
}

impl<'a> UrlParts<'a> {
    fn parse(input: &'a str) -> Result<Self, ParseError> {
        // Validate the raw `#<fragment>` and `?<query>` of `input` rather than the `url` crate's
        // view of them, since the `url` crate strips trailing C0 control and space characters and
        // ASCII tab and newline characters from them, and percent-encodes characters that must
        // already be percent-encoded. `url::Url::query_pairs` would also skip empty query
        // parameters and percent-decode their keys and values.
        let (before_fragment, fragment) = match input.split_once('#') {
            Some((before_fragment, fragment)) => (before_fragment, Some(fragment)),
            None => (input, None),
        };
        let (before_query, query) = match before_fragment.split_once('?') {
            Some((before_query, query)) => (before_query, Some(query)),
            None => (before_fragment, None),
        };
        // Likewise, parse and validate the raw scheme of `input`, since the `url` crate lowercases
        // schemes, strips leading C0 control and space characters and ASCII tab and newline
        // characters, and accepts `<scheme>:/<path>` and `<scheme>:<path>` as well as
        // `<scheme>://`.
        match split_scheme_prefix(before_query)? {
            Some((scheme, after_scheme)) => {
                // Likewise, parse and validate the raw authority, since the `url` crate strips
                // empty ports and userinfo and ASCII tab and newline characters from it, and
                // reports some invalid hosts and ports with its own errors.
                let (authority, path) = after_scheme.split_once('/').unwrap_or((after_scheme, ""));
                let host = parse_authority(authority)?;
                // Likewise, parse and validate the raw path, since the `url` crate strips trailing
                // C0 control and space characters and ASCII tab and newline characters from it,
                // percent-encodes some characters, and resolves `.` and `..` segments, including
                // percent-encoded ones. An empty path after a single `/` is no path.
                Ok(Self {
                    scheme: Some(scheme),
                    host,
                    path: if path.is_empty() { None } else { Some(path.parse()?) },
                    hash: query.map(parse_query).transpose()?,
                    resource: fragment.map(parse_fragment).transpose()?,
                    is_relative_with_leading_slash: false,
                    relative_dot_segment: false,
                })
            }
            None => Self::from_relative(before_query, query, fragment),
        }
    }
    /// Parses a URL without a scheme from the raw (not yet normalized) `before_query`, the part of
    /// the URL before any `?<query>` or `#<fragment>`, and its raw `query` and `fragment`.
    ///
    /// Unlike resolving the URL against a base URL with the `url` crate, this neither silently
    /// strips leading `/`s nor resolves `.` and `..` path segments. Instead, it records leading
    /// `/`s and standalone `.` and `..` segments so that relative URLs can reject them while
    /// absolute URL types still report `ParseError::MissingScheme`.
    fn from_relative(
        before_query: &str,
        query: Option<&str>,
        fragment: Option<&str>,
    ) -> Result<Self, ParseError> {
        // A `//<authority>` prefix makes `before_query` an RFC 3986 network-path reference.
        let network_path = before_query
            .strip_prefix("//")
            .map(|after_slashes| after_slashes.split_once('/').unwrap_or((after_slashes, "")))
            .filter(|(authority, _)| !authority.is_empty());
        let (host, path) = match network_path {
            Some((authority, path)) => (parse_authority(authority)?, path),
            None => (None, before_query.trim_start_matches('/')),
        };
        let is_relative_with_leading_slash = host.is_none() && before_query.starts_with('/');
        let relative_dot_segment = host.is_none() && (path == "." || path == "..");
        Ok(Self {
            scheme: None,
            host,
            path: if path.is_empty() || relative_dot_segment { None } else { Some(path.parse()?) },
            hash: query.map(parse_query).transpose()?,
            resource: fragment.map(parse_fragment).transpose()?,
            is_relative_with_leading_slash,
            relative_dot_segment,
        })
    }
}

/// Parses and validates the raw (not yet lowercased) scheme of a URL, given `before_query`, the
/// part of the URL before any `?<query>` or `#<fragment>`, and returns the validated scheme slice
/// and the rest of `before_query` after `<scheme>://`, or `None` if the URL has no scheme.
///
/// A URL has a scheme if a `:` comes before any `/`, in which case the scheme must be valid (see
/// [`Scheme::validate`]) and followed by `://`.
fn split_scheme_prefix(before_query: &str) -> Result<Option<(&str, &str)>, ParseError> {
    let Some((scheme, after_scheme)) = before_query.split_once(':') else {
        return Ok(None);
    };
    if scheme.contains('/') {
        return Ok(None);
    }
    let () = Scheme::validate(scheme)?;
    let after_slashes = after_scheme.strip_prefix("//").ok_or(ParseError::InvalidScheme)?;
    Ok(Some((scheme, after_slashes)))
}

/// Parses and validates the raw (not yet normalized) `authority` of a URL: it must contain neither
/// userinfo (including empty userinfo, such as in `//@host`) nor a port (including an empty port,
/// such as in `//host:`), and if non-empty, it must be a valid [`Host`].
fn parse_authority(authority: &str) -> Result<Option<Host>, ParseError> {
    if authority.is_empty() {
        return Ok(None);
    }
    // Per the WHATWG URL Standard (authority state), the last `@` in the authority separates
    // `userinfo` from `host[:port]` (RFC 3986 §3.2.1 only permits a single `@`, so this is a
    // superset of its behavior).
    if let Some((userinfo, _)) = authority.rsplit_once('@') {
        return Err(if userinfo.len() > 1 && userinfo.starts_with(':') {
            ParseError::CannotContainPassword
        } else {
            ParseError::CannotContainUsername
        });
    }
    if let Some((_, port)) = authority.split_once(':') {
        return Err(if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            ParseError::CannotContainPort
        } else {
            ParseError::InvalidHost
        });
    }
    Ok(Some(Host::parse_str(authority)?))
}

/// Returns the first character of the raw (not yet percent-decoded) `fragment` that must be
/// percent-encoded but is not: any control or other non-ASCII character or
/// [`FRAGMENT_MUST_PERCENT_ENCODE`] character, except for a `%` that begins a valid `%HH` escape.
///
/// Scanning bytes finds the same character as scanning characters: the scan stops at or before the
/// first non-ASCII byte, which begins a multi-byte UTF-8 sequence because every earlier byte is
/// ASCII.
fn find_unencoded_fragment_char(fragment: &str) -> Option<char> {
    let bytes = fragment.as_bytes();
    let index = bytes.iter().enumerate().position(|(index, &byte)| {
        let begins_escape = byte == b'%'
            && bytes
                .get(index + 1..index + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit));
        !byte.is_ascii()
            || byte.is_ascii_control()
            || (FRAGMENT_MUST_PERCENT_ENCODE.contains(&byte) && !begins_escape)
    })?;
    fragment[index..].chars().next()
}

/// Validates the raw (not yet percent-decoded) `#<fragment>` of a URL and percent-decodes it into
/// a [`Resource`].
///
/// Rejects the first character in `fragment` that must be percent-encoded: a C0
/// (`\u{0000}`..=`\u{001F}`) or DEL/C1 (`\u{007F}`..=`\u{009F}`) control character, another
/// non-ASCII character, or a `FRAGMENT_MUST_PERCENT_ENCODE` character (`' '`, `'"'`, `'#'`,
/// `'<'`, `'>'`, `` '`' ``, or a `'%'` that does not begin a valid `%HH` escape). This also
/// rejects ASCII whitespace anywhere in `fragment`, since `' '` must be percent-encoded and all
/// other ASCII whitespace characters are control characters. An unencoded NUL or newline is
/// rejected like its percent-encoded form, since encoding it would not make the resource path
/// valid. An empty `fragment` (a trailing `#`) is rejected as an empty resource path.
fn parse_fragment(fragment: &str) -> Result<Resource, ParseError> {
    if let Some(character) = find_unencoded_fragment_char(fragment) {
        return Err(ParseError::InvalidResourcePath(match character {
            '\0' => ResourcePathError::NameContainsNull,
            '\n' => ResourcePathError::NameContainsNewline,
            character => ResourcePathError::UrlCannotContainUnencodedCharacter { character },
        }));
    }
    let resource = percent_encoding::percent_decode(fragment.as_bytes())
        .decode_utf8()
        .map_err(ParseError::ResourcePathPercentDecode)?;
    Resource::try_from(resource.into_owned()).map_err(ParseError::InvalidResourcePath)
}

/// Validates the raw (not yet percent-decoded) `?<query>` of a URL and parses its package hash.
///
/// The query must consist of exactly one `hash=<hash>` parameter, where `<hash>` is 64 lowercase
/// hex digits. Empty queries (a bare `?`), empty parameters, and percent-encoded keys are rejected
/// as extra query parameters, and percent-encoded hashes are rejected as invalid hashes.
fn parse_query(query: &str) -> Result<Hash, ParseError> {
    let (first, rest) = match query.split_once('&') {
        Some((first, rest)) => (first, Some(rest)),
        None => (query, None),
    };
    let value = first.strip_prefix("hash=").ok_or(ParseError::ExtraQueryParameters)?;
    let hash = value.parse().map_err(ParseError::InvalidHash)?;
    // fuchsia-pkg URLs require lowercase hex characters, but fuchsia_hash::Hash::parse
    // accepts uppercase A-F.
    if !value.bytes().all(|b| (b >= b'0' && b <= b'9') || (b >= b'a' && b <= b'f')) {
        return Err(ParseError::UpperCaseHash);
    }
    if let Some(rest) = rest {
        return Err(if rest.starts_with("hash=") {
            ParseError::MultipleHashes
        } else {
            ParseError::ExtraQueryParameters
        });
    }
    Ok(hash)
}

/// A URL locating a Fuchsia component. Can be either absolute or relative.
/// See [`AbsoluteComponentUrl`] and [`RelativeComponentUrl`] for more details.
pub type ComponentUrl =
    generic::ComponentUrl<Scheme, generic::OptionHost, Option<Path>, Option<Hash>>;

/// A URL locating a Fuchsia component.
/// Has the form "<scheme>://[host][/<path>][?hash=<hash>]#<resource>" where:
///   * "scheme" is a [`Scheme`]
///   * "host" is an optional [`Host`]
///   * "path" is an optional [`Path`]
///   * "hash" is an optional package [`Hash`]
///   * "resource" is a [`Resource`]
pub type AbsoluteComponentUrl =
    generic::AbsoluteComponentUrl<Scheme, generic::OptionHost, Option<Path>, Option<Hash>>;

/// A URL locating a Fuchsia package. Can be either absolute or relative.
/// See [`AbsolutePackageUrl`] and [`RelativePackageUrl`] for more details.
pub type PackageUrl = generic::PackageUrl<Scheme, generic::OptionHost, Option<Path>, Option<Hash>>;

/// A URL locating a Fuchsia package.
/// Has the form "<scheme>://[host][/<path>][?hash=<hash>]" where:
///   * "scheme" is a [`Scheme`](crate::Scheme)
///   * "host" is an optional [`Host`](crate::Host)
///   * "path" is an optional [`Path`](crate::Path)
///   * "hash" is an optional package [`Hash`](fuchsia_hash::Hash)
pub type AbsolutePackageUrl =
    generic::AbsolutePackageUrl<Scheme, generic::OptionHost, Option<Path>, Option<Hash>>;

// Supertrait for sealing traits in this crate.
trait Sealer {}

#[cfg(test)]
mod test_url_parts {
    use super::*;
    use assert_matches::assert_matches;

    macro_rules! test_parse_err {
        (
            $(
                $test_name:ident => {
                    url = $url:expr,
                    err = $err:pat,
                }
            )+
        ) => {
            $(
                #[test]
                fn $test_name() {
                    assert_matches!(
                        UrlParts::parse($url),
                        Err($err)
                    );
                }
            )+
        }
    }

    test_parse_err! {
        err_uppercase_scheme => {
            url = "FUCHSIA-PKG://example.org",
            err = ParseError::InvalidScheme,
        }
        err_scheme_without_authority => {
            url = "fuchsia-pkg:/name",
            err = ParseError::InvalidScheme,
        }
        err_scheme_without_slashes => {
            url = "fuchsia-boot:name#resource",
            err = ParseError::InvalidScheme,
        }
        err_empty_scheme => {
            url = "://example.org",
            err = ParseError::InvalidScheme,
        }
        err_scheme_leading_space => {
            url = " fuchsia-pkg://example.org",
            err = ParseError::InvalidScheme,
        }
        err_scheme_tab => {
            url = "fuchsia-\tpkg://example.org",
            err = ParseError::InvalidScheme,
        }
        err_special_scheme => {
            url = "http://example.org",
            err = ParseError::InvalidScheme,
        }
        err_special_scheme_malformed_authority => {
            url = "http://[::1",
            err = ParseError::InvalidScheme,
        }
        err_port => {
            url = "fuchsia-pkg://example.org:1",
            err = ParseError::CannotContainPort,
        }
        err_out_of_range_port => {
            url = "fuchsia-pkg://example.org:99999",
            err = ParseError::CannotContainPort,
        }
        err_empty_port => {
            url = "fuchsia-pkg://example.org:",
            err = ParseError::InvalidHost,
        }
        err_non_numeric_port => {
            url = "fuchsia-pkg://example.org:port",
            err = ParseError::InvalidHost,
        }
        err_username => {
            url = "fuchsia-pkg://user@example.org",
            err = ParseError::CannotContainUsername,
        }
        err_username_and_password => {
            url = "fuchsia-pkg://user:password@example.org",
            err = ParseError::CannotContainUsername,
        }
        err_empty_username => {
            url = "fuchsia-pkg://@example.org",
            err = ParseError::CannotContainUsername,
        }
        err_empty_username_and_password => {
            url = "fuchsia-pkg://:@example.org",
            err = ParseError::CannotContainUsername,
        }
        err_password => {
            url = "fuchsia-pkg://:password@example.org",
            err = ParseError::CannotContainPassword,
        }
        err_invalid_host => {
            url = "fuchsia-pkg://exa$mple.org",
            err = ParseError::InvalidHost,
        }
        err_host_tab => {
            url = "fuchsia-pkg://exa\tmple.org",
            err = ParseError::InvalidHost,
        }
        err_host_trailing_space => {
            url = "fuchsia-pkg://example.org ",
            err = ParseError::InvalidHost,
        }
        // Path validation covered by test_validate_path, this just checks that the path is
        // validated at all.
        err_invalid_path => {
            url = "fuchsia-pkg://example.org//",
            err = ParseError::InvalidPathSegment(_),
        }
        err_dot_segment => {
            url = "fuchsia-pkg://example.org/./name",
            err = ParseError::InvalidPathSegment(errors::PackagePathSegmentError::DotSegment),
        }
        err_dot_dot_segment => {
            url = "fuchsia-pkg://example.org/name/..",
            err = ParseError::InvalidPathSegment(errors::PackagePathSegmentError::DotDotSegment),
        }
        err_percent_encoded_dot_segment => {
            url = "fuchsia-pkg://example.org/%2e/name",
            err = ParseError::InvalidPathSegment(
                errors::PackagePathSegmentError::InvalidCharacter { character: '%' }
            ),
        }
        err_path_tab => {
            url = "fuchsia-pkg://example.org/na\tme",
            err = ParseError::InvalidPathSegment(
                errors::PackagePathSegmentError::InvalidCharacter { character: '\t' }
            ),
        }
        err_path_trailing_space => {
            url = "fuchsia-pkg://example.org/name ",
            err = ParseError::InvalidPathSegment(
                errors::PackagePathSegmentError::InvalidCharacter { character: ' ' }
            ),
        }
        err_empty_hash => {
            url = "fuchsia-pkg://example.org/?hash=",
            err = ParseError::InvalidHash(_),
        }
        err_invalid_hash => {
            url = "fuchsia-pkg://example.org/?hash=INVALID_HASH",
            err = ParseError::InvalidHash(_),
        }
        err_uppercase_hash => {
            url = "fuchsia-pkg://example.org/?hash=A000000000000000000000000000000000000000000000000000000000000000",
            err = ParseError::UpperCaseHash,
        }
        err_hash_too_long => {
            url = "fuchsia-pkg://example.org/?hash=00000000000000000000000000000000000000000000000000000000000000001",
            err = ParseError::InvalidHash(_),
        }
        err_hash_too_short => {
            url = "fuchsia-pkg://example.org/?hash=000000000000000000000000000000000000000000000000000000000000000",
            err = ParseError::InvalidHash(_),
        }
        err_multiple_hashes => {
            url = "fuchsia-pkg://example.org/?hash=0000000000000000000000000000000000000000000000000000000000000000&\
            hash=0000000000000000000000000000000000000000000000000000000000000000",
            err = ParseError::MultipleHashes,
        }
        err_non_hash_query_parameter => {
            url = "fuchsia-pkg://example.org/?invalid-key=invalid-value",
            err = ParseError::ExtraQueryParameters,
        }
        err_empty_query => {
            url = "fuchsia-pkg://example.org/name?",
            err = ParseError::ExtraQueryParameters,
        }
        err_relative_empty_query => {
            url = "name?",
            err = ParseError::ExtraQueryParameters,
        }
        err_empty_query_parameter => {
            url = "fuchsia-pkg://example.org/name?hash=0000000000000000000000000000000000000000000000000000000000000000&",
            err = ParseError::ExtraQueryParameters,
        }
        err_percent_encoded_query_key => {
            url = "fuchsia-pkg://example.org/name?h%61sh=0000000000000000000000000000000000000000000000000000000000000000",
            err = ParseError::ExtraQueryParameters,
        }
        err_percent_encoded_hash => {
            url = "fuchsia-pkg://example.org/name?hash=%3000000000000000000000000000000000000000000000000000000000000000",
            err = ParseError::InvalidHash(_),
        }
        err_resource_slash => {
            url = "fuchsia-pkg://example.org/name#/",
            err = ParseError::InvalidResourcePath(ResourcePathError::PathStartsWithSlash),
        }
        err_resource_leading_slash => {
            url = "fuchsia-pkg://example.org/name#/resource",
            err = ParseError::InvalidResourcePath(ResourcePathError::PathStartsWithSlash),
        }
        err_resource_trailing_slash => {
            url = "fuchsia-pkg://example.org/name#resource/",
            err = ParseError::InvalidResourcePath(ResourcePathError::PathEndsWithSlash),
        }
        err_resource_empty_segment => {
            url = "fuchsia-pkg://example.org/name#resource//other",
            err = ParseError::InvalidResourcePath(ResourcePathError::NameEmpty),
        }
        err_resource_bad_segment => {
            url = "fuchsia-pkg://example.org/name#resource/./other",
            err = ParseError::InvalidResourcePath(ResourcePathError::NameIsDot),
        }
        err_resource_percent_encoded_null => {
            url = "fuchsia-pkg://example.org/name#resource%00",
            err = ParseError::InvalidResourcePath(ResourcePathError::NameContainsNull),
        }
        err_resource_unencoded_null => {
            url =  "fuchsia-pkg://example.org/name#reso\x00urce",
            err = ParseError::InvalidResourcePath(ResourcePathError::NameContainsNull),
        }
        err_resource_empty_fragment => {
            url = "fuchsia-pkg://example.org/name#",
            err = ParseError::InvalidResourcePath(ResourcePathError::PathIsEmpty),
        }
        err_relative_resource_empty_fragment => {
            url = "name#",
            err = ParseError::InvalidResourcePath(ResourcePathError::PathIsEmpty),
        }
        err_resource_unencoded_control_character => {
            url = "fuchsia-pkg://example.org/name#reso\turce",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\t' }
            ),
        }
        err_resource_unencoded_newline => {
            url = "fuchsia-pkg://example.org/name#reso\nurce",
            err = ParseError::InvalidResourcePath(ResourcePathError::NameContainsNewline),
        }
        err_resource_trailing_carriage_return => {
            url = "fuchsia-pkg://example.org/name#resource\r",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\r' }
            ),
        }
        err_resource_trailing_space => {
            url = "fuchsia-pkg://example.org/name#resource ",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' }
            ),
        }
        err_resource_unencoded_space => {
            url = "fuchsia-pkg://example.org/name#reso urce",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' }
            ),
        }
        err_resource_unencoded_number_sign => {
            url = "fuchsia-pkg://example.org/name#reso#urce",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '#' }
            ),
        }
        err_resource_invalid_percent_escape => {
            url = "fuchsia-pkg://example.org/name#reso%zzurce",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '%' }
            ),
        }
        err_resource_unencoded_non_ascii => {
            url = "fuchsia-pkg://example.org/name#reso☺urce",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '☺' }
            ),
        }
        err_relative_resource_unencoded_non_ascii => {
            url = "name#reso☺urce",
            err = ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '☺' }
            ),
        }
        err_resource_percent_encoded_invalid_utf8 => {
            url = "fuchsia-pkg://example.org/name#reso%FFurce",
            err = ParseError::ResourcePathPercentDecode(_),
        }
    }

    macro_rules! test_parse_ok {
        (
            $(
                $test_name:ident => {
                    url = $url:expr,
                    scheme = $scheme:expr,
                    host = $host:expr,
                    path = $path:expr,
                    hash = $hash:expr,
                    resource = $resource:expr,
                }
            )+
        ) => {
            $(
                #[test]
                fn $test_name() {
                    assert_eq!(
                        UrlParts::parse($url).unwrap(),
                        UrlParts {
                            scheme: $scheme,
                            host: $host,
                            path: $path.map(|s| s.parse::<Path>().unwrap()),
                            hash: $hash,
                            resource: $resource,
                            is_relative_with_leading_slash: false,
                            relative_dot_segment: false,
                        }
                    )
                }
            )+
        }
    }

    test_parse_ok! {
        ok_fuchsia_pkg_scheme => {
            url =  "fuchsia-pkg://",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = None,
        }
        ok_fuchsia_boot_scheme => {
            url =  "fuchsia-boot://",
            scheme = Some("fuchsia-boot"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = None,
        }
        ok_custom_scheme => {
            url =  "custom-scheme://example.org",
            scheme = Some("custom-scheme"),
            host = Some(Host::parse("example.org".into()).unwrap()),
            path = Option::<&str>::None,
            hash = None,
            resource = None,
        }
        ok_host => {
            url =  "fuchsia-pkg://example.org",
            scheme = Some("fuchsia-pkg"),
            host = Some(Host::parse("example.org".into()).unwrap()),
            path = Option::<&str>::None,
            hash = None,
            resource = None,
        }
        ok_path_single_segment => {
            url =  "fuchsia-pkg:///name",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Some("name"),
            hash = None,
            resource = None,
        }
        ok_path_multiple_segment => {
            url =  "fuchsia-pkg:///name/variant/other",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Some("name/variant/other"),
            hash = None,
            resource = None,
        }
        ok_hash => {
            url =  "fuchsia-pkg://?hash=0000000000000000000000000000000000000000000000000000000000000000",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = Some(
                "0000000000000000000000000000000000000000000000000000000000000000".parse().unwrap()
            ),
            resource = None,
        }
        ok_resource_single_segment => {
            url =  "fuchsia-pkg://#resource",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("resource".parse().unwrap()),
        }
        ok_resource_multiple_segment => {
            url =  "fuchsia-pkg://#resource/again/third",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("resource/again/third".parse().unwrap()),
        }
        ok_resource_encoded_control_character => {
            url =  "fuchsia-pkg://#reso%09urce",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("reso\turce".parse().unwrap()),
        }
        ok_resource_encoded_reserved_characters => {
            url =  "fuchsia-pkg://#reso%20%22%23%25%3C%3E%60urce",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("reso \"#%<>`urce".parse().unwrap()),
        }
        ok_resource_encoded_non_ascii => {
            url =  "fuchsia-pkg://#reso%E2%98%BAurce",
            scheme = Some("fuchsia-pkg"),
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("reso☺urce".parse().unwrap()),
        }
        ok_all_fields => {
            url =  "fuchsia-pkg://example.org/name\
            ?hash=0000000000000000000000000000000000000000000000000000000000000000\
            #resource",
            scheme = Some("fuchsia-pkg"),
            host = Some(Host::parse("example.org".into()).unwrap()),
            path = Some("name"),
            hash = Some(
                "0000000000000000000000000000000000000000000000000000000000000000".parse().unwrap()
            ),
            resource = Some("resource".parse().unwrap()),
        }
        ok_relative_path_single_segment => {
            url =  "name",
            scheme = None,
            host = None,
            path = Some("name"),
            hash = None,
            resource = None,
        }
        ok_relative_path_multiple_segment => {
            url =  "name/variant/other",
            scheme = None,
            host = None,
            path = Some("name/variant/other"),
            hash = None,
            resource = None,
        }
        ok_relative_hash => {
            url =  "?hash=0000000000000000000000000000000000000000000000000000000000000000",
            scheme = None,
            host = None,
            path = Option::<&str>::None,
            hash = Some(
                "0000000000000000000000000000000000000000000000000000000000000000".parse().unwrap()
            ),
            resource = None,
        }
        ok_relative_resource_single_segment => {
            url =  "#resource",
            scheme = None,
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("resource".parse().unwrap()),
        }
        ok_relative_resource_multiple_segment => {
            url =  "#resource/again/third",
            scheme = None,
            host = None,
            path = Option::<&str>::None,
            hash = None,
            resource = Some("resource/again/third".parse().unwrap()),
        }
        ok_relative_all_fields => {
            url =  "name\
            ?hash=0000000000000000000000000000000000000000000000000000000000000000\
            #resource",
            scheme = None,
            host = None,
            path = Some("name"),
            hash = Some(
                "0000000000000000000000000000000000000000000000000000000000000000".parse().unwrap()
            ),
            resource = Some("resource".parse().unwrap()),
        }
    }
}

#[cfg(test)]
mod test_scheme {
    use super::*;
    use assert_matches::assert_matches;

    #[test]
    fn validate() {
        for scheme in ["a1+-.b", "fuchsia-pkg", "fuchsia-boot", "fuchsia-builtin"] {
            assert_matches!(Scheme::validate(scheme), Ok(()), "scheme {scheme:?}");
        }
        for scheme in
            ["", "1abc", "Fuchsia-pkg", "foo_bar", "ftp", "file", "http", "https", "ws", "wss"]
        {
            assert_matches!(
                Scheme::validate(scheme),
                Err(ParseError::InvalidScheme),
                "scheme {scheme:?}"
            );
        }
    }

    #[test]
    fn split_prefix() {
        assert_matches!(
            split_scheme_prefix("fuchsia-pkg://example.org/name"),
            Ok(Some(("fuchsia-pkg", "example.org/name")))
        );
        assert_matches!(
            split_scheme_prefix("fuchsia-boot:///pkg"),
            Ok(Some(("fuchsia-boot", "/pkg")))
        );
        assert_matches!(
            split_scheme_prefix("fuchsia-builtin://"),
            Ok(Some(("fuchsia-builtin", "")))
        );
        assert_matches!(
            split_scheme_prefix("custom+scheme-1.0://"),
            Ok(Some(("custom+scheme-1.0", "")))
        );
        for scheme_less in ["", "name", "pkg/name:tag", "/name:tag", "//example.org:1"] {
            assert_matches!(split_scheme_prefix(scheme_less), Ok(None), "input: {scheme_less:?}");
        }
        for invalid in [
            "FUCHSIA-PKG://example.org",
            "fuchsia-pkg:/name",
            "fuchsia-pkg:name",
            "http://example.org",
            "name:tag",
        ] {
            assert_matches!(
                split_scheme_prefix(invalid),
                Err(ParseError::InvalidScheme),
                "input: {invalid:?}"
            );
        }
    }

    #[test]
    fn rejects_uppercase_and_non_canonical_schemes() {
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("FUCHSIA-PKG://example.org/name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            AbsolutePackageUrl::parse("FUCHSIA-PKG://example.org/name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("FUCHSIA-BOOT:///pkg#meta/a.cm"),
            Err(ParseError::InvalidScheme)
        );

        for bad_scheme in ["fuchsia-pkg:/name", "fuchsia-boot:/x#r", "fuchsia-builtin:#r"] {
            assert_matches!(
                UrlParts::parse(bad_scheme),
                Err(ParseError::InvalidScheme),
                "input: {bad_scheme:?}"
            );
        }
        for bad_boot_url in ["fuchsia-boot:/pkg#meta/a.cm", "fuchsia-boot:pkg#meta/a.cm"] {
            assert_matches!(
                boot::AbsoluteComponentUrl::parse(bad_boot_url),
                Err(ParseError::InvalidScheme),
                "input: {bad_boot_url:?}"
            );
        }
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse(" fuchsia-pkg://example.org/name"),
            Err(ParseError::InvalidScheme)
        );

        // Colon in a scheme-less input is rejected as an invalid scheme.
        assert_matches!(FuchsiaPkgPackageUrl::parse("name:tag"), Err(ParseError::InvalidScheme));
        assert_matches!(RelativePackageUrl::parse("name:tag"), Err(ParseError::InvalidScheme));
        assert_matches!(PackageUrl::parse("name:tag").map(|_| ()), Err(ParseError::InvalidScheme));
        assert_matches!(RelativePackageUrl::parse("1name:tag"), Err(ParseError::InvalidScheme));

        // A colon after a `/` or inside `?<query>` or `#<fragment>` is not parsed as a scheme.
        assert_matches!(
            FuchsiaPkgPackageUrl::parse("pkg/name:tag"),
            Err(ParseError::InvalidPathSegment(
                errors::PackagePathSegmentError::InvalidCharacter { character: ':' }
            ))
        );
        assert_matches!(
            RelativePackageUrl::parse("/name:tag"),
            Err(ParseError::InvalidPathSegment(
                errors::PackagePathSegmentError::InvalidCharacter { character: ':' }
            ))
        );
        assert_matches!(
            RelativePackageUrl::parse("//example.org:1"),
            Err(ParseError::CannotContainPort)
        );
        assert_eq!(
            RelativeComponentUrl::parse("name#meta:a.cm").unwrap().to_string(),
            "name#meta:a.cm"
        );
        assert_matches!(
            RelativePackageUrl::parse("name?foo:bar"),
            Err(ParseError::ExtraQueryParameters)
        );

        // WHATWG special schemes are rejected, and hosts for non-special schemes are validated as
        // opaque `[a-z0-9.-]+` strings without IDNA/punycode or IPv4 address parsing/normalization.
        for special_url in [
            "ftp://example.org/name",
            "file:///name",
            "http://example.org/name",
            "https://example.org/name",
            "ws://example.org/name",
            "wss://example.org/name",
        ] {
            assert_matches!(
                AbsolutePackageUrl::parse(special_url),
                Err(ParseError::InvalidScheme),
                "input: {special_url:?}"
            );
        }
        for opaque_host_url in [
            "fuchsia-pkg://1/name",
            "fuchsia-pkg://127.1/name",
            "fuchsia-pkg://256.0.0.1/name",
            "fuchsia-pkg://example.123/name",
            "fuchsia-pkg://xn--99999/name",
        ] {
            let parsed = FuchsiaPkgAbsolutePackageUrl::parse(opaque_host_url).unwrap();
            assert_eq!(parsed.to_string(), opaque_host_url, "input: {opaque_host_url:?}");
        }
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://xn--/name"),
            Err(ParseError::InvalidHost)
        );
    }

    #[test]
    fn generic_url_types_accept_any_valid_scheme() {
        for url in [
            "custom-scheme://example.org/name#meta/a.cm",
            "custom+scheme-1.0://example.org/pkg#meta/c.cm",
            "fuchsia-test://name#meta/a.cm",
            "fuchsia-boot:///my/path#meta/boot.cm",
        ] {
            assert_eq!(AbsoluteComponentUrl::parse(url).unwrap().to_string(), url);
            assert_eq!(ComponentUrl::parse(url).unwrap().to_string(), url);
        }
        let custom =
            AbsoluteComponentUrl::parse("custom+scheme-1.0://example.org/pkg#meta/c.cm").unwrap();
        assert_eq!(custom.path().as_ref().map(|path| path.as_ref()), Some("pkg"));
        assert_eq!(custom.resource().as_ref(), "meta/c.cm");
        for url in [
            "custom+scheme-1.0://example.org/pkg?hash=0000000000000000000000000000000000000000000000000000000000000000",
            "custom-scheme://",
        ] {
            assert_eq!(AbsolutePackageUrl::parse(url).unwrap().to_string(), url);
            assert_eq!(PackageUrl::parse(url).unwrap().to_string(), url);
        }

        // URL types that require a particular scheme still reject other schemes.
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("custom-scheme://example.org/name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            RepositoryUrl::parse("custom-scheme://example.org"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("custom-scheme:///name#meta/a.cm"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            builtin_url::BuiltinUrl::parse("custom-scheme://#elf_runner.cm"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            ComponentUrl::parse("http://example.org/name#resource").map(|_| ()),
            Err(ParseError::InvalidScheme)
        );
    }
}

#[cfg(test)]
mod test_authority {
    use super::*;
    use assert_matches::assert_matches;

    #[test]
    fn rejects_authority_ports_userinfo_and_non_ascii_host() {
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org:/name"),
            Err(ParseError::InvalidHost)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://@example.org/name"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://:@example.org/name"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://user:password@example.org/name"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://:@pa@ss/name"),
            Err(ParseError::CannotContainPassword)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://user@pa@ss/name"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("fuchsia-boot://:/pkg#meta/a.cm"),
            Err(ParseError::InvalidHost)
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("fuchsia-boot://@/pkg#meta/a.cm"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("fuchsia-boot://\t/pkg#meta/a.cm"),
            Err(ParseError::InvalidHost)
        );
        assert_matches!(
            builtin_url::BuiltinUrl::parse("fuchsia-builtin:// "),
            Err(ParseError::InvalidHost)
        );

        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://hö/name"),
            Err(ParseError::InvalidHost)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://exa\tmple.org/name"),
            Err(ParseError::InvalidHost)
        );
    }
}

#[cfg(test)]
mod test_path {
    use super::*;
    use crate::errors::PackagePathSegmentError;
    use assert_matches::assert_matches;

    #[test]
    fn rejects_dot_segment_normalization() {
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/name/../other"),
            Err(ParseError::InvalidPathSegment(PackagePathSegmentError::DotDotSegment))
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/./name"),
            Err(ParseError::InvalidPathSegment(PackagePathSegmentError::DotSegment))
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/%2e%2E/name"),
            Err(ParseError::InvalidPathSegment(PackagePathSegmentError::InvalidCharacter {
                character: '%'
            }))
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("fuchsia-boot:///pkg/../other#meta/a.cm"),
            Err(ParseError::InvalidPathSegment(PackagePathSegmentError::DotDotSegment))
        );
        assert_matches!(
            builtin_url::BuiltinUrl::parse("fuchsia-builtin:///.#elf_runner.cm"),
            Err(ParseError::InvalidPathSegment(PackagePathSegmentError::DotSegment))
        );
    }

    #[test]
    fn rejects_unencoded_whitespace_control_and_non_ascii_characters() {
        for (url, character) in [
            ("fuchsia-pkg://example.org/name\n", '\n'),
            ("fuchsia-pkg://example.org/na\tme", '\t'),
            ("fuchsia-pkg://example.org/name\r", '\r'),
            ("fuchsia-pkg://example.org/name ", ' '),
            ("fuchsia-pkg://example.org/näme", 'ä'),
        ] {
            assert_matches!(
                FuchsiaPkgAbsolutePackageUrl::parse(url),
                Err(ParseError::InvalidPathSegment(PackagePathSegmentError::InvalidCharacter {
                    character: c
                })) if c == character,
                "input: {url:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_relative {
    use super::*;
    use crate::errors::PackagePathSegmentError;
    use assert_matches::assert_matches;

    #[test]
    fn url_parts_for_network_paths_leading_slashes_and_dot_segments() {
        // Scheme-less `//<authority>` inputs are network-path references with a host.
        for (input, host, path) in [
            ("//a", "a", None),
            ("//example.org/", "example.org", None),
            ("//example.org/pkg/0", "example.org", Some("pkg/0")),
        ] {
            let parts = UrlParts::parse(input).unwrap();
            assert_eq!(parts.scheme, None, "input: {input:?}");
            assert_eq!(
                parts.host,
                Some(Host::parse(host.to_string()).unwrap()),
                "input: {input:?}"
            );
            assert_eq!(parts.path, path.map(|p| p.parse().unwrap()), "input: {input:?}");
            assert!(!parts.is_relative_with_leading_slash, "input: {input:?}");
            assert!(!parts.relative_dot_segment, "input: {input:?}");
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::HostMustBeEmpty),
                "input: {input:?}"
            );
        }

        // Leading slashes on relative paths are not part of the path.
        for (input, path) in [
            ("/pkg", "pkg"),
            ("///pkg", "pkg"),
            ("////pkg", "pkg"),
            ("///pkg/sub", "pkg/sub"),
            ("/name/variant/other", "name/variant/other"),
        ] {
            let parts = UrlParts::parse(input).unwrap();
            assert_eq!(parts.host, None, "input: {input:?}");
            assert_eq!(parts.path, Some(path.parse().unwrap()), "input: {input:?}");
            assert!(parts.is_relative_with_leading_slash, "input: {input:?}");
            assert!(!parts.relative_dot_segment, "input: {input:?}");
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
        }

        // Dot segments, with or without leading slashes, have no path.
        for (input, leading_slash) in [
            (".", false),
            ("..", false),
            ("/.", true),
            ("/..", true),
            ("///.", true),
            ("///..", true),
        ] {
            let parts = UrlParts::parse(input).unwrap();
            assert_eq!(parts.path, None, "input: {input:?}");
            assert_eq!(parts.is_relative_with_leading_slash, leading_slash, "input: {input:?}");
            assert!(parts.relative_dot_segment, "input: {input:?}");
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::MissingName),
                "input: {input:?}"
            );
            assert_matches!(
                RelativeComponentUrl::parse(&format!("{input}#res")),
                Err(ParseError::MissingName),
                "input: {input:?}"
            );
        }

        // Slashes-only inputs have no path and are rejected like any other leading-slash input.
        for input in ["/", "//", "///", "////"] {
            let parts = UrlParts::parse(input).unwrap();
            assert_eq!(parts.scheme, None, "input: {input:?}");
            assert_eq!(parts.host, None, "input: {input:?}");
            assert_eq!(parts.path, None, "input: {input:?}");
            assert!(parts.is_relative_with_leading_slash, "input: {input:?}");
            assert!(!parts.relative_dot_segment, "input: {input:?}");
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                RelativeComponentUrl::parse(&format!("{input}#res")),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                PackageUrl::parse(input).map(|_| ()),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                AbsolutePackageUrl::parse(input),
                Err(ParseError::MissingScheme),
                "input: {input:?}"
            );
            assert_matches!(
                FuchsiaPkgAbsolutePackageUrl::parse(input),
                Err(ParseError::MissingScheme),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn leading_slash_relative_urls_return_absolute_path_not_supported() {
        for input in ["/foo", "/foo/0", "/a/b/c", "///foo/0"] {
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                FuchsiaPkgPackageUrl::parse(input),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                PackageUrl::parse(input).map(|_| ()),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
        }
        for input in ["/foo#meta/a.cm", "/foo/0#meta/a.cm", "/a/b/c#meta/a.cm"] {
            assert_matches!(
                RelativeComponentUrl::parse(input),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                FuchsiaPkgComponentUrl::parse(input),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
            assert_matches!(
                ComponentUrl::parse(input).map(|_| ()),
                Err(ParseError::AbsolutePathNotSupported),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn rejects_malformed_network_path_authorities() {
        assert_matches!(
            FuchsiaPkgPackageUrl::parse("//:@/name"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(FuchsiaPkgPackageUrl::parse("//\t/name"), Err(ParseError::InvalidHost));
        assert_matches!(
            RelativePackageUrl::parse("//example.org:/name"),
            Err(ParseError::InvalidHost)
        );
        assert_matches!(
            RelativePackageUrl::parse("//@example.org/name"),
            Err(ParseError::CannotContainUsername)
        );
        assert_matches!(
            RelativePackageUrl::parse("//example.org:99999"),
            Err(ParseError::CannotContainPort)
        );
    }

    #[test]
    fn rejects_invalid_network_path_paths() {
        for (input, expected) in [
            ("//example.org/.", PackagePathSegmentError::DotSegment),
            ("//example.org/..", PackagePathSegmentError::DotDotSegment),
            ("//example.org//pkg", PackagePathSegmentError::Empty),
            ("//example.org/pkg/", PackagePathSegmentError::Empty),
            ("//example.org/pkg/.", PackagePathSegmentError::DotSegment),
            ("//example.org/pkg/..", PackagePathSegmentError::DotDotSegment),
            ("//example.org/Bad", PackagePathSegmentError::InvalidCharacter { character: 'B' }),
            ("//example.org/ pkg", PackagePathSegmentError::InvalidCharacter { character: ' ' }),
            ("//example.org/na\tme", PackagePathSegmentError::InvalidCharacter { character: '\t' }),
        ] {
            assert_matches!(
                UrlParts::parse(input),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {input:?}"
            );
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {input:?}"
            );
            assert_matches!(
                FuchsiaPkgAbsolutePackageUrl::parse(input),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn rejects_dot_segments_and_invalid_characters() {
        for (input, expected) in [
            ("./name", PackagePathSegmentError::DotSegment),
            ("../name", PackagePathSegmentError::DotDotSegment),
            ("name/.", PackagePathSegmentError::DotSegment),
            ("name/..", PackagePathSegmentError::DotDotSegment),
            (" name", PackagePathSegmentError::InvalidCharacter { character: ' ' }),
            ("name\n", PackagePathSegmentError::InvalidCharacter { character: '\n' }),
            ("na\tme", PackagePathSegmentError::InvalidCharacter { character: '\t' }),
            (" //:@/name", PackagePathSegmentError::InvalidCharacter { character: ' ' }),
            ("/\\:@/name", PackagePathSegmentError::InvalidCharacter { character: '\\' }),
            ("\\/:@/name", PackagePathSegmentError::InvalidCharacter { character: '\\' }),
            ("/\t/:@/name", PackagePathSegmentError::InvalidCharacter { character: '\t' }),
            (" //example.org:/name", PackagePathSegmentError::InvalidCharacter { character: ' ' }),
            (" //example.org:99999", PackagePathSegmentError::InvalidCharacter { character: ' ' }),
            (
                "/\t/example.org:/name",
                PackagePathSegmentError::InvalidCharacter { character: '\t' },
            ),
        ] {
            assert_matches!(
                RelativePackageUrl::parse(input),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {input:?}"
            );
            assert_matches!(
                FuchsiaPkgPackageUrl::parse(input),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {input:?}"
            );
            let component_url = format!("{input}#meta/a.cm");
            assert_matches!(
                RelativeComponentUrl::parse(&component_url),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {component_url:?}"
            );
            assert_matches!(
                FuchsiaPkgComponentUrl::parse(&component_url),
                Err(ParseError::InvalidPathSegment(e)) if e == expected,
                "input: {component_url:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_ord {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn byte_wise_ord_across_url_types() {
        // `'/'` (0x2F) > `'-'` (0x2D) in raw ASCII, so `"fuchsia-pkg://example.org/a/0"` >
        // `"fuchsia-pkg://example.org/a-b"` in byte-wise order.
        let u1 =
            FuchsiaPkgUnpinnedAbsolutePackageUrl::parse("fuchsia-pkg://example.org/a/0").unwrap();
        let u2 =
            FuchsiaPkgUnpinnedAbsolutePackageUrl::parse("fuchsia-pkg://example.org/a-b").unwrap();
        assert!(u1.to_string() > u2.to_string());
        assert!(u1 > u2);

        // Regression test: ordered sets of URLs sort identically to their `Display` strings.
        let set: BTreeSet<FuchsiaPkgUnpinnedAbsolutePackageUrl> = [
            "fuchsia-pkg://h/pkg",
            "fuchsia-pkg://h/pkg/0",
            "fuchsia-pkg://h/pkg-b",
            "fuchsia-pkg://a/x",
            "fuchsia-pkg://a.b/x",
        ]
        .into_iter()
        .map(|s| FuchsiaPkgUnpinnedAbsolutePackageUrl::parse(s).unwrap())
        .collect();
        let ordered_strs: Vec<String> = set.iter().map(|u| u.to_string()).collect();
        assert_eq!(
            ordered_strs,
            vec![
                "fuchsia-pkg://a.b/x",
                "fuchsia-pkg://a/x",
                "fuchsia-pkg://h/pkg",
                "fuchsia-pkg://h/pkg-b",
                "fuchsia-pkg://h/pkg/0",
            ]
        );
        for u in &set {
            assert!(set.contains(u));
        }

        let hash_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let p1 = FuchsiaPkgPinnedAbsolutePackageUrl::parse(&format!(
            "fuchsia-pkg://example.org/a/0?hash={hash_hex}"
        ))
        .unwrap();
        let p2 = FuchsiaPkgPinnedAbsolutePackageUrl::parse(&format!(
            "fuchsia-pkg://example.org/a-b?hash={hash_hex}"
        ))
        .unwrap();
        assert!(p1.to_string() > p2.to_string());
        assert!(p1 > p2);

        let abs_pkg1 =
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/a/0").unwrap();
        let abs_pkg2 =
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/a-b").unwrap();
        let abs_pkg1_pinned = FuchsiaPkgAbsolutePackageUrl::parse(&format!(
            "fuchsia-pkg://example.org/a/0?hash={hash_hex}"
        ))
        .unwrap();
        assert!(abs_pkg1 > abs_pkg2);
        assert!(abs_pkg1 < abs_pkg1_pinned);
        assert!(abs_pkg1_pinned > abs_pkg2);

        // Component URLs compare their package URL, `'#'`, and decoded resource byte-wise (`'#'`
        // 0x23 < `'-'` 0x2D < `'/'` 0x2F).
        let c1 = FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/a/0#z").unwrap();
        let c2 = FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/a-b#a").unwrap();
        assert!(c1.to_string() > c2.to_string());
        assert!(c1 > c2);

        let rc1 = RelativeComponentUrl::parse("a#z").unwrap();
        let rc2 = RelativeComponentUrl::parse("a-b#a").unwrap();
        assert!(rc1.to_string() < rc2.to_string());
        assert!(rc1 < rc2);

        // Enum URLs also compare byte-wise, so absolute and relative URLs are interleaved.
        let enum_abs = FuchsiaPkgPackageUrl::parse("fuchsia-pkg://z.org/z").unwrap();
        let enum_rel_a = FuchsiaPkgPackageUrl::parse("a").unwrap();
        let enum_rel_z = FuchsiaPkgPackageUrl::parse("z").unwrap();
        assert!(enum_rel_a < enum_abs);
        assert!(enum_abs < enum_rel_z);

        let comp_enum_abs = FuchsiaPkgComponentUrl::parse("fuchsia-pkg://z.org/z#z").unwrap();
        let comp_enum_rel_a = FuchsiaPkgComponentUrl::parse("a#a").unwrap();
        let comp_enum_rel_z = FuchsiaPkgComponentUrl::parse("z#a").unwrap();
        assert!(comp_enum_rel_a < comp_enum_abs);
        assert!(comp_enum_abs < comp_enum_rel_z);
    }

    fn assert_ord_matches_key<T: Ord + std::fmt::Debug>(
        mut urls: Vec<T>,
        key: impl Fn(&T) -> String,
    ) {
        let mut expected: Vec<String> = urls.iter().map(&key).collect();
        expected.sort();

        urls.sort();
        assert_eq!(urls.iter().map(&key).collect::<Vec<_>>(), expected);

        for a in &urls {
            let key_a = key(a);
            for b in &urls {
                let key_b = key(b);
                let expected_ord = key_a.as_bytes().cmp(key_b.as_bytes());
                assert_eq!(a.cmp(b), expected_ord, "Ord mismatch for {a:?} vs {b:?}");
                assert_eq!(
                    a.partial_cmp(b),
                    Some(expected_ord),
                    "PartialOrd mismatch for {a:?} vs {b:?}"
                );
                assert_eq!(
                    a == b,
                    expected_ord == std::cmp::Ordering::Equal,
                    "Eq/Ord mismatch for {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn package_url_ord_matches_display_order() {
        let hash_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let unpinned_urls = [
            "fuchsia-pkg://a/x".to_string(),
            "fuchsia-pkg://a.b/x".to_string(),
            "fuchsia-pkg://a-b/x".to_string(),
            "fuchsia-pkg://h/foo".to_string(),
            "fuchsia-pkg://h/foo/0".to_string(),
            "fuchsia-pkg://h/foo-bar/0".to_string(),
            "fuchsia-pkg://h/foo.bar/0".to_string(),
            "fuchsia-pkg://h/foo_bar/0".to_string(),
        ];

        // Cover high/low nibble ordering (0x01 vs 0x10), decimal-to-hex transitions (0x09 vs 0x0a,
        // 0x90 vs 0xa0), and trailing-byte differences in pinned hashes.
        let hashes = [
            "0".repeat(64),
            format!("{}01", "0".repeat(62)),
            format!("{}09", "0".repeat(62)),
            format!("{}0a", "0".repeat(62)),
            format!("{}10", "0".repeat(62)),
            format!("01{}", "0".repeat(62)),
            format!("09{}", "0".repeat(62)),
            format!("0a{}", "0".repeat(62)),
            format!("10{}", "0".repeat(62)),
            format!("90{}", "0".repeat(62)),
            format!("a0{}", "0".repeat(62)),
            hash_hex.to_string(),
            "f".repeat(64),
        ];
        let mut pinned_urls: Vec<String> =
            hashes.iter().map(|hash| format!("fuchsia-pkg://h/foo?hash={hash}")).collect();
        pinned_urls.extend([
            format!("fuchsia-pkg://h/foo/0?hash={hash_hex}"),
            format!("fuchsia-pkg://h/foo-bar?hash={hash_hex}"),
            format!("fuchsia-pkg://h/foo.bar?hash={hash_hex}"),
            format!("fuchsia-pkg://h/foo_bar?hash={hash_hex}"),
        ]);

        let unpinned: Vec<FuchsiaPkgUnpinnedAbsolutePackageUrl> =
            unpinned_urls.iter().map(|url| url.parse().unwrap()).collect();
        assert_ord_matches_key(unpinned, ToString::to_string);

        let pinned: Vec<FuchsiaPkgPinnedAbsolutePackageUrl> =
            pinned_urls.iter().map(|url| url.parse().unwrap()).collect();
        assert_ord_matches_key(pinned, ToString::to_string);

        let absolute_urls: Vec<String> =
            unpinned_urls.iter().chain(&pinned_urls).cloned().collect();
        let absolute: Vec<FuchsiaPkgAbsolutePackageUrl> =
            absolute_urls.iter().map(|url| url.parse().unwrap()).collect();
        assert_ord_matches_key(absolute, ToString::to_string);

        // Include relative package names sharing the `"fuchsia-pkg"` scheme prefix with characters
        // bracketing `':'` (0x3A): end-of-string, `'-'` (0x2D), `'.'` (0x2E), `'9'` (0x39), `'_'`
        // (0x5F), and `'a'` (0x61).
        let relative_urls = [
            "foo",
            "fuchsia-pkg",
            "fuchsia-pkg-a",
            "fuchsia-pkg.a",
            "fuchsia-pkg9",
            "fuchsia-pkg_a",
            "fuchsia-pkga",
            "zzz",
        ];
        let package: Vec<FuchsiaPkgPackageUrl> = absolute_urls
            .iter()
            .map(String::as_str)
            .chain(relative_urls)
            .map(|url| url.parse().unwrap())
            .collect();
        assert_ord_matches_key(package, ToString::to_string);
    }

    #[test]
    fn component_url_ord_matches_decoded_canonical_order() {
        let hash_01 = format!("01{}", "0".repeat(62));
        let hash_09 = format!("09{}", "0".repeat(62));
        let hash_0a = format!("0a{}", "0".repeat(62));
        let hash_10 = format!("10{}", "0".repeat(62));

        // Cover package-URL prefix boundaries across `'#'` (0x23 < `'-'` < `'.'` < `'/'` < `'?'` <
        // `'_'`), pinned hash nibbles, and decoded resource bytes.
        let absolute_urls = [
            "fuchsia-pkg://a/p#z".to_string(),
            "fuchsia-pkg://a/p#a".to_string(),
            "fuchsia-pkg://a/p#meta/a%20b.cm".to_string(),
            "fuchsia-pkg://a/p#meta/a!b.cm".to_string(),
            "fuchsia-pkg://a/p-b#a".to_string(),
            "fuchsia-pkg://a/p.b#a".to_string(),
            "fuchsia-pkg://a/p/0#z".to_string(),
            format!("fuchsia-pkg://a/p/0?hash={hash_01}#a"),
            format!("fuchsia-pkg://a/p?hash={hash_01}#z"),
            format!("fuchsia-pkg://a/p?hash={hash_09}#z"),
            format!("fuchsia-pkg://a/p?hash={hash_0a}#a"),
            format!("fuchsia-pkg://a/p?hash={hash_10}#a"),
            "fuchsia-pkg://a/p_b#a".to_string(),
        ];

        let absolute: Vec<FuchsiaPkgAbsoluteComponentUrl> =
            absolute_urls.iter().map(|url| url.parse().unwrap()).collect();
        assert_ord_matches_key(absolute, |url| {
            format!("{}#{}", url.package_url(), url.resource().as_ref())
        });

        let relative_urls = [
            "a#z",
            "a-b#a",
            "fuchsia-pkg#z",
            "fuchsia-pkg-a#a",
            "fuchsia-pkg.a#a",
            "fuchsia-pkg9#a",
            "fuchsia-pkg_a#a",
            "fuchsia-pkga#a",
            "p#meta/a%20b.cm",
            "p#meta/a!b.cm",
            "zzz#a",
        ];
        let component: Vec<FuchsiaPkgComponentUrl> = absolute_urls
            .iter()
            .map(String::as_str)
            .chain(relative_urls)
            .map(|url| url.parse().unwrap())
            .collect();
        assert_ord_matches_key(component, |url| {
            format!("{}#{}", url.package_url(), url.resource().as_ref())
        });
    }

    #[test]
    fn component_url_ord_compares_decoded_resource_bytes() {
        let with_space =
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://a.com/p#meta/a%20b.cm").unwrap();
        let with_bang =
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://a.com/p#meta/a!b.cm").unwrap();

        // Decoded resources compare `' '` (`0x20`) < `'!'` (`0x21`), whereas percent-encoded
        // `Display` output compares `'%'` (`0x25`) > `'!'` (`0x21`).
        assert!(with_space < with_bang);
        assert!(with_space.to_string() > with_bang.to_string());
        assert!(
            FuchsiaPkgComponentUrl::parse("fuchsia-pkg://a.com/p#meta/a%20b.cm").unwrap()
                < FuchsiaPkgComponentUrl::parse("fuchsia-pkg://a.com/p#meta/a!b.cm").unwrap()
        );
    }
}

#[cfg(test)]
mod test_error_order {
    use super::*;
    use assert_matches::assert_matches;

    const HASH_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    // URL types check the parts of a URL in the order in which they appear: the scheme, host, path,
    // hash, and resource.

    #[test]
    fn scheme_before_host() {
        assert_matches!(RepositoryUrl::parse("fuchsia-boot://"), Err(ParseError::InvalidScheme));
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-boot:///name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            FuchsiaPkgUnpinnedAbsolutePackageUrl::parse("fuchsia-boot:///name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            FuchsiaPkgPinnedAbsolutePackageUrl::parse(&format!(
                "fuchsia-boot:///name?hash={HASH_HEX}"
            )),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-boot:///name#meta/a.cm"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            FuchsiaPkgPackageUrl::parse("fuchsia-boot:///name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            FuchsiaPkgComponentUrl::parse("fuchsia-boot:///name#meta/a.cm"),
            Err(ParseError::InvalidScheme)
        );
    }

    #[test]
    fn scheme_before_path_hash_and_resource() {
        assert_matches!(
            RepositoryUrl::parse("fuchsia-boot://example.org/name"),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            RepositoryUrl::parse(&format!("fuchsia-boot://example.org?hash={HASH_HEX}")),
            Err(ParseError::InvalidScheme)
        );
        assert_matches!(
            RepositoryUrl::parse("fuchsia-boot://example.org#meta/a.cm"),
            Err(ParseError::InvalidScheme)
        );
    }

    #[test]
    fn path_before_hash_and_resource() {
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org#meta/a.cm"),
            Err(ParseError::MissingName)
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/a/b/c#meta/a.cm"),
            Err(ParseError::ExtraPathSegments)
        );
        assert_matches!(
            FuchsiaPkgPackageUrl::parse("fuchsia-pkg://example.org/#meta/a.cm"),
            Err(ParseError::MissingName)
        );
        assert_matches!(
            builtin_url::BuiltinUrl::parse(&format!("fuchsia-builtin:///name?hash={HASH_HEX}")),
            Err(ParseError::PathMustBeRoot)
        );

        macro_rules! assert_relative_err {
            ($url:expr, $err:pat) => {
                let url: &str = $url;
                assert_matches!(RelativePackageUrl::parse(url), Err($err), "input: {url:?}");
                assert_matches!(FuchsiaPkgPackageUrl::parse(url), Err($err), "input: {url:?}");
            };
        }
        assert_relative_err!(&format!("?hash={HASH_HEX}"), ParseError::MissingName);
        assert_relative_err!("#meta/a.cm", ParseError::MissingName);
        assert_relative_err!(
            &format!("name/0?hash={HASH_HEX}"),
            ParseError::RelativePathCannotSpecifyVariant
        );
        assert_relative_err!("name/0#meta/a.cm", ParseError::RelativePathCannotSpecifyVariant);
        assert_relative_err!(&format!("a/b/c?hash={HASH_HEX}"), ParseError::ExtraPathSegments);
        assert_matches!(
            RelativeComponentUrl::parse(&format!("name/0?hash={HASH_HEX}#meta/a.cm")),
            Err(ParseError::RelativePathCannotSpecifyVariant)
        );
    }

    #[test]
    fn hash_before_resource() {
        assert_matches!(
            FuchsiaPkgUnpinnedAbsolutePackageUrl::parse(&format!(
                "fuchsia-pkg://example.org/name?hash={HASH_HEX}#meta/a.cm"
            )),
            Err(ParseError::CannotContainHash)
        );
        assert_matches!(
            FuchsiaPkgPinnedAbsolutePackageUrl::parse("fuchsia-pkg://example.org/name#meta/a.cm"),
            Err(ParseError::MissingHash)
        );
    }
}

#[cfg(test)]
mod test_query {
    use super::*;
    use assert_matches::assert_matches;

    #[test]
    fn rejects_malformed_queries_and_percent_encoded_query_keys() {
        let hash_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/name?"),
            Err(ParseError::ExtraQueryParameters)
        );
        assert_matches!(
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/name?#meta/comp.cm"),
            Err(ParseError::ExtraQueryParameters)
        );
        for bad_query in [
            "fuchsia-pkg://example.org/name?".to_string(),
            "fuchsia-pkg://example.org/name?hash".to_string(),
            format!("fuchsia-pkg://example.org/name?hash={hash_hex}&"),
            format!("fuchsia-pkg://example.org/name?&hash={hash_hex}"),
            format!("fuchsia-pkg://example.org/name?h%61sh={hash_hex}"),
            format!("fuchsia-pkg://example.org/name?h\tash={hash_hex}"),
            format!("fuchsia-pkg://example.org/name?\thash={hash_hex}"),
        ] {
            assert_matches!(
                FuchsiaPkgPinnedAbsolutePackageUrl::parse(&bad_query),
                Err(ParseError::ExtraQueryParameters),
                "input: {bad_query:?}"
            );
        }

        for bad_hash_query in [
            "fuchsia-pkg://example.org/name?hash=%3000000000000000000000000000000000000000000000000000000000000000".to_string(),
            format!("fuchsia-pkg://example.org/name?hash={hash_hex} "),
            format!("fuchsia-pkg://example.org/name?hash={hash_hex}\r\n"),
            format!("fuchsia-pkg://example.org/name?hash={hash_hex}\x07"),
            format!("fuchsia-pkg://example.org/name?hash=\t{hash_hex}"),
        ] {
            assert_matches!(
                FuchsiaPkgPinnedAbsolutePackageUrl::parse(&bad_hash_query),
                Err(ParseError::InvalidHash(_)),
                "input: {bad_hash_query:?}"
            );
        }
        assert_matches!(
            FuchsiaPkgAbsoluteComponentUrl::parse(&format!(
                "fuchsia-pkg://example.org/name?hash={hash_hex}\t#meta/comp.cm"
            )),
            Err(ParseError::InvalidHash(_))
        );
    }

    #[test]
    fn rejects_empty_query_across_url_shapes() {
        for bad_empty_query in [
            "fuchsia-pkg://example.org/pkg?",
            "fuchsia-pkg://example.org/pkg?#my%20res",
            "fuchsia-pkg://example.org?",
            "fuchsia-boot:///?#%20",
            "a?",
            "a?#b",
            "?",
        ] {
            assert_matches!(
                UrlParts::parse(bad_empty_query),
                Err(ParseError::ExtraQueryParameters),
                "input: {bad_empty_query:?}"
            );
        }
        assert_matches!(
            RepositoryUrl::parse("fuchsia-pkg://example.org?"),
            Err(ParseError::ExtraQueryParameters)
        );
        assert_matches!(RelativePackageUrl::parse("name?"), Err(ParseError::ExtraQueryParameters));
    }
}

#[cfg(test)]
mod test_fragment {
    use super::*;
    use assert_matches::assert_matches;

    const HASH_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn rejects_unencoded_whitespace_and_control_characters() {
        // Trailing whitespace and unencoded C0/C1 control characters in `#<fragment>` are rejected
        // rather than stripped; they must be percent-encoded.
        for (bad_control_fragment, character) in [
            ("fuchsia-pkg://example.org/name#meta/a\tb.cm", '\t'),
            ("fuchsia-pkg://example.org/name#meta/a\rb.cm", '\r'),
            ("fuchsia-pkg://example.org/name#meta/a\x07b.cm", '\x07'),
            ("fuchsia-pkg://example.org/name#meta/a\x7fb.cm", '\x7f'),
            ("fuchsia-pkg://example.org/name#meta/a\u{0085}b.cm", '\u{0085}'),
        ] {
            assert_matches!(
                FuchsiaPkgAbsoluteComponentUrl::parse(bad_control_fragment),
                Err(ParseError::InvalidResourcePath(
                    ResourcePathError::UrlCannotContainUnencodedCharacter { character: c }
                )) if c == character,
                "input: {bad_control_fragment:?}"
            );
        }
        assert_matches!(
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/name#meta/a\0b.cm"),
            Err(ParseError::InvalidResourcePath(ResourcePathError::NameContainsNull))
        );
        assert_matches!(
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/name#meta/a\nb.cm"),
            Err(ParseError::InvalidResourcePath(ResourcePathError::NameContainsNewline))
        );
        // Trailing ASCII whitespace gets no special treatment: a trailing `' '` is rejected like
        // any other unencoded `' '`, and all other ASCII whitespace characters are control
        // characters.
        for (bad_trailing_ws_fragment, expected) in [
            (
                "fuchsia-pkg://example.org/name#meta/a.cm ",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' },
            ),
            (
                "fuchsia-pkg://example.org/name# ",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' },
            ),
            (
                "name#meta/a.cm ",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' },
            ),
            (
                "fuchsia-pkg://example.org/name#meta/a.cm\t",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\t' },
            ),
            (
                "fuchsia-pkg://example.org/name#meta/a.cm\r",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\r' },
            ),
            ("fuchsia-pkg://example.org/name#meta/a.cm\n", ResourcePathError::NameContainsNewline),
            (
                "fuchsia-pkg://example.org/name#meta/a.cm\x0c",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\x0c' },
            ),
        ] {
            assert_matches!(
                ComponentUrl::parse(bad_trailing_ws_fragment),
                Err(ParseError::InvalidResourcePath(e)) if e == expected,
                "input: {bad_trailing_ws_fragment:?}"
            );
        }
        let encoded_space_comp =
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/name#meta/a%20b.cm")
                .unwrap();
        assert_eq!(encoded_space_comp.resource().as_ref(), "meta/a b.cm");
        assert_eq!(encoded_space_comp.to_string(), "fuchsia-pkg://example.org/name#meta/a%20b.cm");
        let encoded_trailing_space_comp = FuchsiaPkgAbsoluteComponentUrl::parse(
            "fuchsia-pkg://example.org/name#meta/a%20b.cm%20",
        )
        .unwrap();
        assert_eq!(encoded_trailing_space_comp.resource().as_ref(), "meta/a b.cm ");
        assert_eq!(
            encoded_trailing_space_comp.to_string(),
            "fuchsia-pkg://example.org/name#meta/a%20b.cm%20"
        );
        let encoded_tab_comp =
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/name#meta/a%09b.cm")
                .unwrap();
        assert_eq!(encoded_tab_comp.resource().as_ref(), "meta/a\tb.cm");
        assert_eq!(encoded_tab_comp.to_string(), "fuchsia-pkg://example.org/name#meta/a%09b.cm");
    }

    #[test]
    fn fragment_requires_percent_encoding_of_reserved_characters() {
        // `' '`, `'"'`, `'#'`, `'%'`, `'<'`, `'>'`, `` '`' ``, and non-ASCII characters (including
        // those that render invisibly or like other characters) must be percent-encoded anywhere in
        // `#<fragment>` (leading, interior, or trailing) for every URL shape with a fragment.
        // None of the prefixes or suffixes below begin with two hex digits, so `'%'` never begins
        // a valid `%HH` escape here.
        for (character, encoded) in [
            (' ', "%20"),
            ('"', "%22"),
            ('#', "%23"),
            ('%', "%25"),
            ('<', "%3C"),
            ('>', "%3E"),
            ('`', "%60"),
            ('é', "%C3%A9"),
            // No-break space.
            ('\u{a0}', "%C2%A0"),
            // Zero-width space.
            ('\u{200b}', "%E2%80%8B"),
            // Right-to-left override.
            ('\u{202e}', "%E2%80%AE"),
            // Cyrillic small letter o.
            ('\u{43e}', "%D0%BE"),
        ] {
            for (prefix, suffix) in [("", "meta/a.cm"), ("meta/a", "b.cm"), ("meta/a.cm", "")] {
                let expected = ResourcePathError::UrlCannotContainUnencodedCharacter { character };
                let fragment = format!("{prefix}{character}{suffix}");
                for raw_url in [
                    format!("fuchsia-pkg://example.org/name#{fragment}"),
                    format!("fuchsia-pkg://example.org/name?hash={HASH_HEX}#{fragment}"),
                    format!("name#{fragment}"),
                    format!("fuchsia-boot:///path#{fragment}"),
                    format!("fuchsia-builtin://#{fragment}"),
                    format!("custom-scheme://example.org/path#{fragment}"),
                ] {
                    assert_matches!(
                        UrlParts::parse(&raw_url),
                        Err(ParseError::InvalidResourcePath(e)) if e == expected,
                        "input: {raw_url:?}"
                    );
                    assert_matches!(
                        ComponentUrl::parse(&raw_url),
                        Err(ParseError::InvalidResourcePath(e)) if e == expected,
                        "input: {raw_url:?}"
                    );
                }

                // The percent-encoded form is accepted, decoded into the `Resource`, and
                // re-encoded identically by `Display`.
                let decoded_resource = format!("{prefix}{character}{suffix}");
                let encoded_url =
                    format!("fuchsia-pkg://example.org/name#{prefix}{encoded}{suffix}");
                let comp = FuchsiaPkgAbsoluteComponentUrl::parse(&encoded_url).unwrap();
                assert_eq!(comp.resource().as_ref(), decoded_resource, "input: {encoded_url:?}");
                assert_eq!(comp.to_string(), encoded_url);
            }
        }

        // Each URL type rejects the unencoded form, including package URL types, which validate
        // `#<fragment>` before rejecting a resource.
        assert_matches!(
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://example.org/name#a<b"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '<' }
            ))
        );
        assert_matches!(
            RelativeComponentUrl::parse("name#a\"b"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '"' }
            ))
        );
        assert_matches!(
            RelativeComponentUrl::parse("name#café"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: 'é' }
            ))
        );
        assert_matches!(
            boot::AbsoluteComponentUrl::parse("fuchsia-boot:///#meta/a b.cm"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' }
            ))
        );
        assert_matches!(
            builtin_url::BuiltinUrl::parse("fuchsia-builtin://#a`b"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '`' }
            ))
        );
        assert_matches!(
            FuchsiaPkgComponentUrl::parse("fuchsia-pkg://example.org/name#a#b"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '#' }
            ))
        );
        assert_matches!(
            AbsoluteComponentUrl::parse("custom-scheme://example.org/path#100%"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '%' }
            ))
        );
        assert_matches!(
            FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://example.org/name#a>b"),
            Err(ParseError::InvalidResourcePath(
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '>' }
            ))
        );
        assert_eq!(
            ResourcePathError::UrlCannotContainUnencodedCharacter { character: '#' }.to_string(),
            "URL fragments cannot contain unencoded '#'; it must be percent-encoded"
        );

        // Lowercase escapes are accepted and displayed with uppercase hex digits.
        let lowercase = FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://a/b#%3ca%3e").unwrap();
        assert_eq!(lowercase.resource().as_ref(), "<a>");
        assert_eq!(lowercase.to_string(), "fuchsia-pkg://a/b#%3Ca%3E");

        // `?` may remain unencoded, while a literal `%` and non-ASCII characters must be encoded.
        let mixed =
            FuchsiaPkgAbsoluteComponentUrl::parse("fuchsia-pkg://a/b#100%25/?/%C3%A9").unwrap();
        assert_eq!(mixed.resource().as_ref(), "100%/?/é");
        assert_eq!(mixed.to_string(), "fuchsia-pkg://a/b#100%25/?/%C3%A9");
        let relative = RelativeComponentUrl::parse("name#100%25/?/%C3%A9").unwrap();
        assert_eq!(relative.resource().as_ref(), "100%/?/é");
        assert_eq!(relative.to_string(), "name#100%25/?/%C3%A9");

        // The requirement only applies to URL syntax: a decoded `Resource` may contain these
        // characters, and `Display` always percent-encodes them.
        let pkg = FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://a/b").unwrap();
        let comp = FuchsiaPkgAbsoluteComponentUrl::from_package_url_and_resource(
            pkg,
            "a b\"#%<>`cé".to_string(),
        )
        .unwrap();
        assert_eq!(comp.to_string(), "fuchsia-pkg://a/b#a%20b%22%23%25%3C%3E%60c%C3%A9");
        assert_eq!(FuchsiaPkgAbsoluteComponentUrl::parse(&comp.to_string()).unwrap(), comp);
        let boot_comp = boot::AbsoluteComponentUrl::new(None, "a b\"#%<>`cé".parse().unwrap());
        assert_eq!(boot_comp.to_string(), "fuchsia-boot://#a%20b%22%23%25%3C%3E%60c%C3%A9");
        assert_eq!(
            boot::AbsoluteComponentUrl::parse(&boot_comp.to_string()).unwrap().resource(),
            boot_comp.resource()
        );
    }

    #[test]
    fn fragment_must_percent_encode_matches_fragment_set() {
        // An ASCII or non-ASCII character must be percent-encoded in `#<fragment>` exactly when
        // `Display` percent-encodes it.
        let ascii = (0u8..0x80).map(char::from);
        let non_ascii = [
            '\u{80}', '\u{85}', '\u{9f}', 'é', '☺', '𝄞', '\u{a0}', '\u{200b}', '\u{202e}',
            '\u{feff}',
        ];
        for character in ascii.chain(non_ascii) {
            let unencoded = character.to_string();
            let encoded_by_display = percent_encoding::utf8_percent_encode(&unencoded, FRAGMENT)
                .to_string()
                != unencoded;
            if character.is_ascii() {
                assert_eq!(
                    character.is_ascii_control()
                        || FRAGMENT_MUST_PERCENT_ENCODE.contains(&(character as u8)),
                    encoded_by_display,
                    "character {character:?}"
                );
            }
            assert_eq!(
                find_unencoded_fragment_char(&format!("a{character}b")),
                encoded_by_display.then_some(character),
                "character {character:?}"
            );
        }
        // A `%` that begins a valid `%HH` escape is encoded; any other `%` is not.
        for (fragment, expected) in [
            ("%41", None),
            ("%4a%4A%aa", None),
            ("a%2Fb%25", None),
            ("%C3%A9", None),
            ("%", Some('%')),
            ("%4", Some('%')),
            ("%4g", Some('%')),
            ("%g4", Some('%')),
            ("%%41", Some('%')),
            ("%41%", Some('%')),
            ("%C3%A9%", Some('%')),
            ("%é", Some('%')),
            ("é%", Some('é')),
        ] {
            assert_eq!(find_unencoded_fragment_char(fragment), expected, "fragment {fragment:?}");
        }
    }

    #[test]
    fn rejects_first_unencoded_character() {
        // The first character that must be percent-encoded determines the error, where an
        // unencoded NUL or newline is rejected like its percent-encoded form.
        for (fragment, expected) in [
            ("a b\0c", ResourcePathError::UrlCannotContainUnencodedCharacter { character: ' ' }),
            ("a\0b c", ResourcePathError::NameContainsNull),
            ("a\tb\nc", ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\t' }),
            ("a\nb\0c", ResourcePathError::NameContainsNewline),
            ("100%\t", ResourcePathError::UrlCannotContainUnencodedCharacter { character: '%' }),
            ("é\u{85}", ResourcePathError::UrlCannotContainUnencodedCharacter { character: 'é' }),
            (
                "\u{85}é",
                ResourcePathError::UrlCannotContainUnencodedCharacter { character: '\u{85}' },
            ),
        ] {
            let url = format!("fuchsia-pkg://example.org/name#{fragment}");
            assert_matches!(
                FuchsiaPkgAbsoluteComponentUrl::parse(&url),
                Err(ParseError::InvalidResourcePath(e)) if e == expected,
                "input: {url:?}"
            );
        }
    }

    #[test]
    fn percent_encoded_fragments_round_trip() {
        // Every `%` must begin a valid `%HH` escape.
        for url in [
            "fuchsia-pkg://example.org/name#100%",
            "fuchsia-pkg://example.org/name#%4",
            "fuchsia-pkg://example.org/name#a%2",
            "fuchsia-pkg://example.org/name#%zz",
            "fuchsia-pkg://example.org/name#%4g",
            "fuchsia-pkg://example.org/name#%g4",
            "fuchsia-pkg://example.org/name#%%20",
            "fuchsia-pkg://example.org/name#%20%",
            "fuchsia-pkg://example.org/name#%FF%",
        ] {
            assert_matches!(
                FuchsiaPkgAbsoluteComponentUrl::parse(url),
                Err(ParseError::InvalidResourcePath(
                    ResourcePathError::UrlCannotContainUnencodedCharacter { character: '%' }
                )),
                "input: {url:?}"
            );
            assert_matches!(
                serde_json::from_value::<FuchsiaPkgAbsoluteComponentUrl>(
                    serde_json::Value::String(url.to_string())
                ),
                Err(_),
                "input: {url:?}"
            );
        }

        // Valid lowercase UTF-8 escapes, decoded interior slashes, and encoded `%` (decoded
        // exactly once), `#`, and `?` combined with `?hash=` round-trip through `Display`.
        for (raw_url, expected_res, expected_display) in [
            (
                "fuchsia-pkg://example.org/name#%e2%98%ba".to_string(),
                "☺",
                "fuchsia-pkg://example.org/name#%E2%98%BA".to_string(),
            ),
            (
                "fuchsia-pkg://example.org/name#a%2Fb".to_string(),
                "a/b",
                "fuchsia-pkg://example.org/name#a/b".to_string(),
            ),
            (
                "fuchsia-pkg://example.org/name#100%25".to_string(),
                "100%",
                "fuchsia-pkg://example.org/name#100%25".to_string(),
            ),
            (
                "fuchsia-pkg://example.org/name#%25zz".to_string(),
                "%zz",
                "fuchsia-pkg://example.org/name#%25zz".to_string(),
            ),
            (
                "fuchsia-pkg://example.org/name#%2520".to_string(),
                "%20",
                "fuchsia-pkg://example.org/name#%2520".to_string(),
            ),
            (
                "fuchsia-pkg://example.org/name#%25%20".to_string(),
                "% ",
                "fuchsia-pkg://example.org/name#%25%20".to_string(),
            ),
            (
                format!("fuchsia-pkg://example.org/name?hash={HASH_HEX}#a%23b?c"),
                "a#b?c",
                format!("fuchsia-pkg://example.org/name?hash={HASH_HEX}#a%23b?c"),
            ),
        ] {
            let parsed = FuchsiaPkgAbsoluteComponentUrl::parse(&raw_url).unwrap();
            assert_eq!(parsed.resource().as_ref(), expected_res, "input: {raw_url:?}");
            assert_eq!(parsed.to_string(), expected_display, "input: {raw_url:?}");
            assert_eq!(
                FuchsiaPkgAbsoluteComponentUrl::parse(&expected_display).unwrap(),
                parsed,
                "input: {raw_url:?}"
            );
            let from_serde: FuchsiaPkgAbsoluteComponentUrl =
                serde_json::from_value(serde_json::Value::String(raw_url.clone())).unwrap();
            assert_eq!(from_serde, parsed, "input: {raw_url:?}");
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            failure_persistence: None,
            ..Default::default()
        })]

        #[test]
        fn display_round_trips(res in crate::test::random_resource_path(1, 5)) {
            // Every resource path, including those with control, reserved, and non-ASCII
            // characters, displays as an ASCII URL that parses back to the same resource.
            let pkg = FuchsiaPkgAbsolutePackageUrl::parse("fuchsia-pkg://a/b").unwrap();
            let url =
                FuchsiaPkgAbsoluteComponentUrl::from_package_url_and_resource(pkg, res.clone())
                    .unwrap();
            let displayed = url.to_string();
            proptest::prop_assert!(displayed.is_ascii(), "{displayed:?}");
            proptest::prop_assert_eq!(
                FuchsiaPkgAbsoluteComponentUrl::parse(&displayed).unwrap(),
                url
            );

            let resource: Resource = res.parse().unwrap();
            let relative = format!("name#{}", resource.percent_encode());
            let relative = RelativeComponentUrl::parse(&relative).unwrap();
            proptest::prop_assert_eq!(relative.resource(), &resource);

            let boot = boot::AbsoluteComponentUrl::new(None, resource.clone());
            let reparsed = boot::AbsoluteComponentUrl::parse(&boot.to_string()).unwrap();
            proptest::prop_assert_eq!(reparsed.resource(), &resource);

            let builtin = format!("fuchsia-builtin://#{}", resource.percent_encode());
            let builtin = builtin_url::BuiltinUrl::parse(&builtin).unwrap();
            proptest::prop_assert_eq!(builtin.resource(), Some(&resource));
        }
    }
}

#[cfg(test)]
mod test_url_type_aliases {
    use super::*;

    #[test]
    fn component_url_round_trip() {
        let abs_empty = "fuchsia-boot://#my-resource";
        assert_eq!(ComponentUrl::parse(abs_empty).unwrap().to_string(), abs_empty);

        let abs_present = "fuchsia-boot://my-host/my/path\
            ?hash=0000000000000000000000000000000000000000000000000000000000000000#my-resource";
        assert_eq!(ComponentUrl::parse(abs_present).unwrap().to_string(), abs_present);

        let abs_encoded = "fuchsia-boot://my-host/my/path#my%20resource%25";
        assert_eq!(ComponentUrl::parse(abs_encoded).unwrap().to_string(), abs_encoded);

        let rel = "my-path#my-resource";
        assert_eq!(ComponentUrl::parse(rel).unwrap().to_string(), rel);
    }

    #[test]
    fn package_url_round_trip() {
        let abs_empty = "fuchsia-boot://";
        assert_eq!(PackageUrl::parse(abs_empty).unwrap().to_string(), abs_empty);

        let abs_present = "fuchsia-boot://my-host/my/path\
            ?hash=0000000000000000000000000000000000000000000000000000000000000000";
        assert_eq!(PackageUrl::parse(abs_present).unwrap().to_string(), abs_present);

        let rel = "my-path";
        assert_eq!(PackageUrl::parse(rel).unwrap().to_string(), rel);
    }
}

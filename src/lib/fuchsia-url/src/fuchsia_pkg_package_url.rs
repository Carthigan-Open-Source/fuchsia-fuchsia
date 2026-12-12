// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::ParseError;
use crate::{FuchsiaPkgAbsolutePackageUrl, RelativePackageUrl, UrlParts};

/// A URL locating a Fuchsia package. Can be either absolute or relative.
/// See `FuchsiaPkgAbsolutePackageUrl` and `RelativePackageUrl` for more details.
/// https://fuchsia.dev/fuchsia-src/concepts/packages/package_url
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FuchsiaPkgPackageUrl {
    Absolute(FuchsiaPkgAbsolutePackageUrl),
    Relative(RelativePackageUrl),
}

impl FuchsiaPkgPackageUrl {
    /// Parse a package URL.
    pub fn parse(url: &str) -> Result<Self, ParseError> {
        let parts = UrlParts::parse(url)?;
        Ok(if parts.scheme.is_some() {
            Self::Absolute(FuchsiaPkgAbsolutePackageUrl::from_parts(parts)?)
        } else {
            Self::Relative(RelativePackageUrl::from_parts(parts)?)
        })
    }

    /// The bytes of this URL's `Display` form, which determine its order.
    pub(crate) fn canonical_bytes(&self) -> impl Iterator<Item = u8> + '_ {
        let (absolute, relative) = match self {
            Self::Absolute(absolute) => (Some(absolute), None),
            Self::Relative(relative) => (None, Some(relative)),
        };
        absolute
            .into_iter()
            .flat_map(FuchsiaPkgAbsolutePackageUrl::canonical_bytes)
            .chain(relative.into_iter().flat_map(|relative| relative.as_ref().bytes()))
    }
}

/// Orders URLs by the bytes of their `Display` form, so absolute and relative URLs are
/// interleaved.
impl Ord for FuchsiaPkgPackageUrl {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.canonical_bytes().cmp(other.canonical_bytes())
    }
}

impl PartialOrd for FuchsiaPkgPackageUrl {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::str::FromStr for FuchsiaPkgPackageUrl {
    type Err = ParseError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        Self::parse(url)
    }
}

impl std::convert::TryFrom<&str> for FuchsiaPkgPackageUrl {
    type Error = ParseError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<FuchsiaPkgAbsolutePackageUrl> for FuchsiaPkgPackageUrl {
    fn from(absolute: FuchsiaPkgAbsolutePackageUrl) -> Self {
        Self::Absolute(absolute)
    }
}

impl From<RelativePackageUrl> for FuchsiaPkgPackageUrl {
    fn from(relative: RelativePackageUrl) -> Self {
        Self::Relative(relative)
    }
}

impl std::fmt::Display for FuchsiaPkgPackageUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absolute(absolute) => absolute.fmt(f),
            Self::Relative(relative) => relative.fmt(f),
        }
    }
}

impl serde::Serialize for FuchsiaPkgPackageUrl {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.to_string().serialize(ser)
    }
}

impl<'de> serde::Deserialize<'de> for FuchsiaPkgPackageUrl {
    fn deserialize<D>(de: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let url = String::deserialize(de)?;
        Ok(Self::parse(&url).map_err(|err| serde::de::Error::custom(err))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use std::convert::TryFrom as _;

    #[test]
    fn parse_err() {
        for url in [
            "fuchsia-boot://example.org/name",
            "fuchsia-pkg://",
            "fuchsia-pkg://example.org/",
            "fuchsia-pkg://example.org//",
            "fuchsia-pkg://exaMple.org/name",
            "fuchsia-pkg:///name",
            "fuchsia-pkg://name",
            "example.org/name",
            "name/variant",
            "name#resource",
            "name?hash=0000000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert_matches!(FuchsiaPkgPackageUrl::parse(url), Err(_), "the url {:?}", url);
            assert_matches!(url.parse::<FuchsiaPkgPackageUrl>(), Err(_), "the url {:?}", url);
            assert_matches!(FuchsiaPkgPackageUrl::try_from(url), Err(_), "the url {:?}", url);
            assert_matches!(
                serde_json::from_str::<FuchsiaPkgPackageUrl>(&serde_json::to_string(url).unwrap()),
                Err(_),
                "the url {:?}",
                url
            );
        }
    }

    #[test]
    fn parse_ok_absolute() {
        for url in [
            "fuchsia-pkg://example.org/name",
            "fuchsia-pkg://example.org/name/variant",
            "fuchsia-pkg://example.org/name?hash=0000000000000000000000000000000000000000000000000000000000000000",
            "fuchsia-pkg://example.org/name/variant?hash=0000000000000000000000000000000000000000000000000000000000000000",
        ] {
            let json_url = format!("\"{url}\"");
            let validate = |parsed: &FuchsiaPkgPackageUrl| {
                assert_eq!(parsed.to_string(), url);
                assert_eq!(serde_json::to_string(&parsed).unwrap(), json_url);
            };
            validate(&FuchsiaPkgPackageUrl::parse(url).unwrap());
            validate(&url.parse::<FuchsiaPkgPackageUrl>().unwrap());
            validate(&FuchsiaPkgPackageUrl::try_from(url).unwrap());
            validate(&serde_json::from_str::<FuchsiaPkgPackageUrl>(&json_url).unwrap());
        }
    }

    #[test]
    fn parse_ok_relative() {
        for url in ["name", "other3-name"] {
            let json_url = format!("\"{url}\"");
            let validate = |parsed: &FuchsiaPkgPackageUrl| {
                assert_eq!(parsed.to_string(), url);
                assert_eq!(serde_json::to_string(&parsed).unwrap(), json_url);
            };
            validate(&FuchsiaPkgPackageUrl::parse(url).unwrap());
            validate(&url.parse::<FuchsiaPkgPackageUrl>().unwrap());
            validate(&FuchsiaPkgPackageUrl::try_from(url).unwrap());
            validate(&serde_json::from_str::<FuchsiaPkgPackageUrl>(&json_url).unwrap());
        }
    }
}

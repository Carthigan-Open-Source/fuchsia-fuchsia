// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::ParseError;
use crate::{
    FuchsiaPkgAbsoluteComponentUrl, FuchsiaPkgPackageUrl, RelativeComponentUrl, Resource, UrlParts,
};

/// A URL locating a Fuchsia component. Can be either absolute or relative.
/// See `FuchsiaPkgAbsoluteComponentUrl` and `RelativeComponentUrl` for more details.
/// https://fuchsia.dev/fuchsia-src/concepts/packages/package_url
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FuchsiaPkgComponentUrl {
    package: FuchsiaPkgPackageUrl,
    resource: Resource,
}

impl FuchsiaPkgComponentUrl {
    /// Parse a FuchsiaPkgComponentUrl URL.
    pub fn parse(url: &str) -> Result<Self, ParseError> {
        let parts = UrlParts::parse(url)?;
        Ok(if parts.scheme.is_some() {
            let (absolute, resource) =
                FuchsiaPkgAbsoluteComponentUrl::from_parts(parts)?.into_package_and_resource();
            Self { package: absolute.into(), resource }
        } else {
            let (relative, resource) =
                RelativeComponentUrl::from_parts(parts)?.into_package_and_resource();
            Self { package: relative.into(), resource }
        })
    }

    /// The package URL of this URL (this URL without the resource path).
    pub fn package_url(&self) -> &FuchsiaPkgPackageUrl {
        &self.package
    }

    /// The resource path of this URL.
    pub fn resource(&self) -> &Resource {
        &self.resource
    }

    /// The bytes of this URL's `Display` form, but with the resource not percent-encoded, which
    /// determine its order.
    fn canonical_bytes(&self) -> impl Iterator<Item = u8> + '_ {
        self.package
            .canonical_bytes()
            .chain(std::iter::once(b'#'))
            .chain(self.resource.as_ref().bytes())
    }
}

/// Orders URLs by the bytes of their `Display` form, but with resources not percent-encoded, so
/// absolute and relative URLs are interleaved.
impl Ord for FuchsiaPkgComponentUrl {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.canonical_bytes().cmp(other.canonical_bytes())
    }
}

impl PartialOrd for FuchsiaPkgComponentUrl {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::str::FromStr for FuchsiaPkgComponentUrl {
    type Err = ParseError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        Self::parse(url)
    }
}

impl std::convert::TryFrom<&str> for FuchsiaPkgComponentUrl {
    type Error = ParseError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl std::fmt::Display for FuchsiaPkgComponentUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.package, self.resource.percent_encode())
    }
}

impl serde::Serialize for FuchsiaPkgComponentUrl {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.to_string().serialize(ser)
    }
}

impl<'de> serde::Deserialize<'de> for FuchsiaPkgComponentUrl {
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
            "fuchsia-boot://example.org/name#resource",
            "fuchsia-pkg://name#resource",
            "fuchsia-pkg://example.org#resource",
            "fuchsia-pkg://example.org/#resource",
            "fuchsia-pkg://example.org//#resource",
            "fuchsia-pkg://example.org/name",
            "fuchsia-pkg://exaMple.org/name#resource",
            "fuchsia-pkg:///name#resource",
            "fuchsia-pkg://#resource",
            "example.org/name#resource",
            "name/variant#resource",
            "name",
            "name?hash=0000000000000000000000000000000000000000000000000000000000000000",
            "#resource",
        ] {
            assert_matches!(FuchsiaPkgComponentUrl::parse(url), Err(_), "the url {:?}", url);
            assert_matches!(url.parse::<FuchsiaPkgComponentUrl>(), Err(_), "the url {:?}", url);
            assert_matches!(FuchsiaPkgComponentUrl::try_from(url), Err(_), "the url {:?}", url);
            assert_matches!(
                serde_json::from_str::<FuchsiaPkgComponentUrl>(
                    &serde_json::to_string(url).unwrap(),
                ),
                Err(_),
                "the url {:?}",
                url
            );
        }
    }

    #[test]
    fn parse_ok_absolute() {
        for url in [
            "fuchsia-pkg://example.org/name#resource",
            "fuchsia-pkg://example.org/name#resource%09",
            "fuchsia-pkg://example.org/name/variant#resource",
            "fuchsia-pkg://example.org/name?hash=0000000000000000000000000000000000000000000000000000000000000000#resource",
            "fuchsia-pkg://example.org/name/variant?hash=0000000000000000000000000000000000000000000000000000000000000000#resource",
        ] {
            let json_url = format!("\"{url}\"");
            let validate = |parsed: &FuchsiaPkgComponentUrl| {
                assert_eq!(parsed.to_string(), url);
                assert_eq!(serde_json::to_string(&parsed).unwrap(), json_url);
            };
            validate(&FuchsiaPkgComponentUrl::parse(url).unwrap());
            validate(&url.parse::<FuchsiaPkgComponentUrl>().unwrap());
            validate(&FuchsiaPkgComponentUrl::try_from(url).unwrap());
            validate(&serde_json::from_str::<FuchsiaPkgComponentUrl>(&json_url).unwrap());
        }
    }

    #[test]
    fn parse_ok_relative() {
        for url in ["name#resource", "other-name#resource%09"] {
            let json_url = format!("\"{url}\"");
            let validate = |parsed: &FuchsiaPkgComponentUrl| {
                assert_eq!(parsed.to_string(), url);
                assert_eq!(serde_json::to_string(&parsed).unwrap(), json_url);
            };
            validate(&FuchsiaPkgComponentUrl::parse(url).unwrap());
            validate(&url.parse::<FuchsiaPkgComponentUrl>().unwrap());
            validate(&FuchsiaPkgComponentUrl::try_from(url).unwrap());
            validate(&serde_json::from_str::<FuchsiaPkgComponentUrl>(&json_url).unwrap());
        }
    }
}

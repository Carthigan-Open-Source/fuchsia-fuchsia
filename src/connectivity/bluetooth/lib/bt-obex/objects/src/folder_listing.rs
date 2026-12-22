// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitflags::bitflags;
use chrono::naive::NaiveDateTime;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use xml::EventWriter;
use xml::attribute::OwnedAttribute;
use xml::name::OwnedName;
use xml::reader::{ParserConfig, XmlEvent};
use xml::writer::{EmitterConfig, XmlEvent as XmlWriteEvent};

use crate::error::Error;
use crate::{Builder, Parser};

/// Element names
const FILE_ELEM: &str = "file";
const FOLDER_ELEM: &str = "folder";
const PARENT_FOLDER_ELEM: &str = "parent-folder";
const FOLDER_LISTING_ELEM: &str = "folder-listing";

const VERSION_ATTR: &str = "version";
const NAME_ATTR: &str = "name";
const SIZE_ATTR: &str = "size";
const MODIFIED_ATTR: &str = "modified";
const CREATED_ATTR: &str = "created";
const ACCESSED_ATTR: &str = "accessed";
const USER_PERM_ATTR: &str = "user-perm";
const GROUP_PERM_ATTR: &str = "group-perm";
const OTHER_PERM_ATTR: &str = "other-perm";
const OWNER_ATTR: &str = "owner";
const GROUP_ATTR: &str = "group";
const TYPE_ATTR: &str = "type";
const LANG_ATTR: &str = "lang";
const XML_LANG_ATTR: &str = "xml:lang";

fn is_unqualified_element(name: &OwnedName, expected: &str) -> bool {
    name.prefix.is_none() && name.namespace.is_none() && name.local_name == expected
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Permission : u8 {
        const READ = 0x1;
        const WRITE = 0x2;
        const DELETE = 0x4;
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.contains(Self::READ) {
            write!(f, "R")?;
        }
        if self.contains(Self::WRITE) {
            write!(f, "W")?;
        }
        if self.contains(Self::DELETE) {
            write!(f, "D")?;
        }
        Ok(())
    }
}

impl FromStr for Permission {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut perm = Permission::empty();
        for c in s.chars() {
            match c.to_ascii_uppercase() {
                'R' => perm |= Permission::READ,
                'W' => perm |= Permission::WRITE,
                'D' => perm |= Permission::DELETE,
                _ => return Err(Error::InvalidData(s.to_string())),
            }
        }
        Ok(perm)
    }
}

// Naive date time object with format string to use for formatting.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FormattedDateTimeObj(NaiveDateTime, String);

impl FormattedDateTimeObj {
    /// The ISO 8601 time format used in the Time Header packet.
    /// The format is YYYYMMDDTHHMMSS where "T" delimits the date from the time. It is assumed that
    /// the time is the local time, but per OBEX 2.2.5, a suffix of "Z" can be included to indicate
    /// UTC time.
    const ISO_8601_UTC_TIME_FORMAT: &'static str = "%Y%m%dT%H%M%SZ";
    const ISO_8601_TIME_FORMAT: &'static str = "%Y%m%dT%H%M%S";

    fn new(dt: NaiveDateTime) -> Self {
        Self(dt, Self::ISO_8601_TIME_FORMAT.to_string())
    }
    fn new_utc(dt: NaiveDateTime) -> Self {
        Self(dt, Self::ISO_8601_UTC_TIME_FORMAT.to_string())
    }
}

impl FromStr for FormattedDateTimeObj {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (raw, is_utc) = match s.strip_suffix('Z') {
            Some(raw) => (raw, true),
            None => (s, false),
        };
        let is_canonical = raw.len() == 15
            && raw
                .as_bytes()
                .iter()
                .enumerate()
                .all(|(i, b)| if i == 8 { *b == b'T' } else { b.is_ascii_digit() });
        if !is_canonical {
            return Err(Error::InvalidData(s.to_string()));
        }
        let dt = NaiveDateTime::parse_from_str(raw, Self::ISO_8601_TIME_FORMAT)
            .map_err(|_| Error::InvalidData(s.to_string()))?;
        Ok(if is_utc { Self::new_utc(dt) } else { Self::new(dt) })
    }
}

impl fmt::Display for FormattedDateTimeObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.format(self.1.as_str()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FolderListingAttribute {
    Name(String),
    Size(String),
    Modified(FormattedDateTimeObj),
    Created(FormattedDateTimeObj),
    Accessed(FormattedDateTimeObj),
    UserPerm(Permission),
    GroupPerm(Permission),
    OtherPerm(Permission),
    Owner(String),
    Group(String),
    XmlLang(String),
    Type(String),
}

pub(crate) type Attributes = BTreeMap<&'static str, FolderListingAttribute>;

impl FolderListingAttribute {
    fn try_from_xml_attribute(a: &OwnedAttribute) -> Result<Self, Error> {
        let v = a.value.clone();
        Ok(match (a.name.prefix.as_deref(), a.name.local_name.as_str()) {
            (None, NAME_ATTR) => Self::Name(v),
            (None, SIZE_ATTR) => Self::Size(v),
            (None, MODIFIED_ATTR) => Self::Modified(v.parse()?),
            (None, CREATED_ATTR) => Self::Created(v.parse()?),
            (None, ACCESSED_ATTR) => Self::Accessed(v.parse()?),
            (None, USER_PERM_ATTR) => Self::UserPerm(v.parse()?),
            (None, GROUP_PERM_ATTR) => Self::GroupPerm(v.parse()?),
            (None, OTHER_PERM_ATTR) => Self::OtherPerm(v.parse()?),
            (None, OWNER_ATTR) => Self::Owner(v),
            (None, GROUP_ATTR) => Self::Group(v),
            (Some("xml"), LANG_ATTR) => Self::XmlLang(v),
            (None, TYPE_ATTR) => Self::Type(v),
            _ => return Err(Error::InvalidData(format!("{a:?}"))),
        })
    }

    const fn xml_attribute_name(&self) -> &'static str {
        match self {
            Self::Name(_) => NAME_ATTR,
            Self::Size(_) => SIZE_ATTR,
            Self::Modified(_) => MODIFIED_ATTR,
            Self::Created(_) => CREATED_ATTR,
            Self::Accessed(_) => ACCESSED_ATTR,
            Self::UserPerm(_) => USER_PERM_ATTR,
            Self::GroupPerm(_) => GROUP_PERM_ATTR,
            Self::OtherPerm(_) => OTHER_PERM_ATTR,
            Self::Owner(_) => OWNER_ATTR,
            Self::Group(_) => GROUP_ATTR,
            Self::XmlLang(_) => XML_LANG_ATTR,
            Self::Type(_) => TYPE_ATTR,
        }
    }

    fn xml_attribute_value(&self) -> String {
        match self {
            Self::Name(v)
            | Self::Size(v)
            | Self::Owner(v)
            | Self::Group(v)
            | Self::XmlLang(v)
            | Self::Type(v) => v.clone(),
            Self::Modified(dt) | Self::Created(dt) | Self::Accessed(dt) => dt.to_string(),
            Self::UserPerm(p) | Self::GroupPerm(p) | Self::OtherPerm(p) => p.to_string(),
        }
    }
}

fn parse_attributes(attributes: &[OwnedAttribute]) -> Result<Attributes, Error> {
    let mut attrs = Attributes::new();
    for a in attributes {
        let attr = FolderListingAttribute::try_from_xml_attribute(a)?;
        if attrs.insert(attr.xml_attribute_name(), attr).is_some() {
            return Err(Error::InvalidData(format!("duplicate \"{}\"", a.name.local_name)));
        }
    }
    Ok(attrs)
}

/// See OBEX v1.4 section 9.1.1.2.2 for attributes for File elements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    data: Option<String>,
    attributes: Attributes,
}

impl File {
    fn write<W: std::io::prelude::Write>(&self, writer: &mut EventWriter<W>) -> Result<(), Error> {
        // Build the file XML element.
        let mut builder = XmlWriteEvent::start_element(FILE_ELEM);
        let attrs: Vec<(&str, String)> = self
            .attributes
            .values()
            .map(|a| (a.xml_attribute_name(), a.xml_attribute_value()))
            .collect();
        for a in &attrs {
            builder = builder.attr(a.0, &a.1);
        }
        writer.write(builder)?;

        if let Some(data) = &self.data {
            writer.write(data.as_str())?;
        }

        // Write the end element.
        writer.write(XmlWriteEvent::end_element()).map_err(Into::into)
    }

    fn validate(&self) -> Result<(), Error> {
        // Name is a required field.
        if !self.attributes.contains_key(NAME_ATTR) {
            return Err(Error::MissingData(NAME_ATTR.to_string()));
        }
        Ok(())
    }
}

impl TryFrom<XmlEvent> for File {
    type Error = Error;
    fn try_from(src: XmlEvent) -> Result<Self, Error> {
        let XmlEvent::StartElement { ref name, ref attributes, .. } = src else {
            return Err(Error::InvalidData(format!("{:?}", src)));
        };
        if !is_unqualified_element(name, FILE_ELEM) {
            return Err(Error::InvalidData(name.to_string()));
        }

        let file = File { data: None, attributes: parse_attributes(attributes)? };
        file.validate()?;
        Ok(file)
    }
}

/// See OBEX v1.4 section 9.1.1.2.2 for attributes for Folder elements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    data: Option<String>,
    attributes: Attributes,
}

impl Folder {
    fn write<W: std::io::prelude::Write>(&self, writer: &mut EventWriter<W>) -> Result<(), Error> {
        // Build the file XML element.
        let mut builder = XmlWriteEvent::start_element(FOLDER_ELEM);
        let attrs: Vec<(&str, String)> = self
            .attributes
            .values()
            .map(|a| (a.xml_attribute_name(), a.xml_attribute_value()))
            .collect();
        for a in &attrs {
            builder = builder.attr(a.0, a.1.as_str());
        }
        writer.write(builder)?;

        if let Some(data) = &self.data {
            writer.write(data.as_str())?;
        }

        // Write the end element.
        Ok(writer.write(XmlWriteEvent::end_element())?)
    }

    fn validate(&self) -> Result<(), Error> {
        // Name is a required field.
        if !self.attributes.contains_key(NAME_ATTR) {
            return Err(Error::MissingData(NAME_ATTR.to_string()));
        }
        // Type field only applies to File elements.
        if self.attributes.contains_key(TYPE_ATTR) {
            return Err(Error::InvalidData(TYPE_ATTR.to_string()));
        }
        Ok(())
    }
}

impl TryFrom<XmlEvent> for Folder {
    type Error = Error;
    fn try_from(src: XmlEvent) -> Result<Self, Error> {
        let XmlEvent::StartElement { ref name, ref attributes, .. } = src else {
            return Err(Error::InvalidData(format!("{:?}", src)));
        };
        if !is_unqualified_element(name, FOLDER_ELEM) {
            return Err(Error::InvalidData(name.to_string()));
        }

        let folder = Folder { data: None, attributes: parse_attributes(attributes)? };
        folder.validate()?;
        Ok(folder)
    }
}

enum ParsedXmlEvent {
    DocumentStart,
    FolderListingElement,
    ParentFolderElement,
    FolderElement(Folder),
    FileElement(File),
}

impl ParsedXmlEvent {
    fn append_text(event: Option<&mut Self>, data: String) -> Result<(), Error> {
        match event {
            Some(
                Self::FolderElement(Folder { data: target, .. })
                | Self::FileElement(File { data: target, .. }),
            ) => {
                if !data.is_empty() {
                    target.get_or_insert_with(String::new).push_str(&data);
                }
            }
            _ => return Err(Error::InvalidData(data)),
        }
        Ok(())
    }
}

/// FolderListing struct represents the list of the objects in the current folder.
/// See OBEX v1.4 section 9.1.4 for XML Document Definition for OBEX folder listing.
/// Version field is not stated explicitly since we only support version 1.0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderListing {
    // Whether or current folder has a parent folder.
    parent_folder: bool,
    files: Vec<File>,
    folders: Vec<Folder>,
}

impl FolderListing {
    const DEFAULT_VERSION: &'static str = "1.0";

    fn new_empty() -> Self {
        Self { parent_folder: false, files: Vec::new(), folders: Vec::new() }
    }

    // Given the XML StartElement, checks whether or not it is a valid folder
    // listing element.
    fn validate_folder_listing_element(element: XmlEvent) -> Result<(), Error> {
        let XmlEvent::StartElement { ref name, ref attributes, .. } = element else {
            return Err(Error::InvalidData(format!("{:?}", element)));
        };

        if !is_unqualified_element(name, FOLDER_LISTING_ELEM) {
            return Err(Error::InvalidData(name.to_string()));
        }
        // If the version attribute is missing, assume 1.0.
        let mut version = Self::DEFAULT_VERSION;
        for a in attributes {
            match (a.name.prefix.as_deref(), a.name.local_name.as_str()) {
                (None, VERSION_ATTR) => version = a.value.as_str(),
                _ => return Err(Error::InvalidData(format!("{a:?}"))),
            }
        }
        if version != Self::DEFAULT_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        Ok(())
    }
}

impl Parser for FolderListing {
    type Error = Error;

    /// Parses FolderListing from raw bytes of XML data.
    fn parse<R: std::io::prelude::Read>(buf: R) -> Result<Self, Self::Error> {
        let mut reader = ParserConfig::new().ignore_comments(false).create_reader(buf);
        let mut prev = Vec::new();

        // Process start of document.
        match reader.next() {
            Ok(XmlEvent::StartDocument { .. }) => {
                prev.push(ParsedXmlEvent::DocumentStart);
            }
            Ok(element) => return Err(Error::InvalidData(format!("{:?}", element))),
            Err(e) => return Err(Error::ReadXml(e)),
        };

        // Process start of folder listing element.
        let mut xml_event = reader.next()?;
        while matches!(
            xml_event,
            XmlEvent::Doctype { .. } | XmlEvent::Comment(_) | XmlEvent::Whitespace(_)
        ) {
            xml_event = reader.next()?;
        }
        let _ = Self::validate_folder_listing_element(xml_event)?;

        prev.push(ParsedXmlEvent::FolderListingElement);
        let mut folder_listing = Self::new_empty();

        // Process remaining elements elements.
        let mut finished_document = false;
        let mut finished_folder_listing = false;
        while !finished_document {
            // Could be either end of folder listing element,
            let e = reader.next()?;
            let invalid_elem_err = Err(Error::InvalidData(format!("{:?}", e)));
            match e {
                XmlEvent::StartElement { ref name, ref attributes, .. } => {
                    if !matches!(prev.last(), Some(ParsedXmlEvent::FolderListingElement)) {
                        return Err(Error::InvalidData(name.to_string()));
                    }
                    match (
                        name.prefix.as_deref(),
                        name.namespace.as_deref(),
                        name.local_name.as_str(),
                    ) {
                        (None, None, PARENT_FOLDER_ELEM) => {
                            if let Some(a) = attributes.first() {
                                return Err(Error::InvalidData(format!("{a:?}")));
                            }
                            prev.push(ParsedXmlEvent::ParentFolderElement);
                        }
                        (None, None, FOLDER_ELEM) => {
                            prev.push(ParsedXmlEvent::FolderElement(e.try_into()?))
                        }
                        (None, None, FILE_ELEM) => {
                            prev.push(ParsedXmlEvent::FileElement(e.try_into()?))
                        }
                        _ => return Err(Error::InvalidData(name.to_string())),
                    };
                }
                XmlEvent::EndElement { ref name } => {
                    let Some(parsed_elem) = prev.pop() else {
                        return invalid_elem_err;
                    };
                    match name.local_name.as_str() {
                        FOLDER_LISTING_ELEM => {
                            let ParsedXmlEvent::FolderListingElement = parsed_elem else {
                                return Err(Error::MissingData(format!(
                                    "closing {FOLDER_LISTING_ELEM}"
                                )));
                            };
                            finished_folder_listing = true;
                        }
                        PARENT_FOLDER_ELEM => {
                            let ParsedXmlEvent::ParentFolderElement = parsed_elem else {
                                return Err(Error::MissingData(format!(
                                    "closing {PARENT_FOLDER_ELEM}"
                                )));
                            };
                            folder_listing.parent_folder = true;
                        }
                        FOLDER_ELEM => {
                            let ParsedXmlEvent::FolderElement(f) = parsed_elem else {
                                return Err(Error::MissingData(format!("closing {FOLDER_ELEM}")));
                            };
                            folder_listing.folders.push(f);
                        }
                        FILE_ELEM => {
                            let ParsedXmlEvent::FileElement(f) = parsed_elem else {
                                return Err(Error::MissingData(format!("closing {FILE_ELEM}")));
                            };
                            folder_listing.files.push(f);
                        }
                        _ => return invalid_elem_err,
                    };
                }
                XmlEvent::Characters(data) | XmlEvent::CData(data) => {
                    ParsedXmlEvent::append_text(prev.last_mut(), data)?;
                }
                XmlEvent::Whitespace(data) => match prev.last() {
                    Some(ParsedXmlEvent::DocumentStart | ParsedXmlEvent::FolderListingElement) => {}
                    _ => ParsedXmlEvent::append_text(prev.last_mut(), data)?,
                },
                XmlEvent::EndDocument => {
                    if !finished_folder_listing {
                        return Err(Error::MissingData(format!("closing {FOLDER_LISTING_ELEM}")));
                    }
                    finished_document = true;
                }
                XmlEvent::Doctype { .. } => {}
                XmlEvent::Comment(data) => {
                    if matches!(prev.last(), Some(ParsedXmlEvent::ParentFolderElement)) {
                        return Err(Error::InvalidData(data));
                    }
                }
                _ => return invalid_elem_err,
            }
        }
        Ok(folder_listing)
    }
}

impl Builder for FolderListing {
    type Error = Error;

    // Returns the MIME type of the raw bytes of data.
    fn mime_type(&self) -> String {
        "application/xml".to_string()
    }

    /// Builds self into raw bytes of the specific Document Type.
    fn build<W: std::io::Write>(&self, buf: W) -> Result<(), Self::Error> {
        let mut w = EmitterConfig::new()
            .write_document_declaration(true)
            .perform_indent(true)
            .create_writer(buf);

        // Begin `folder-listing` element.
        let folder_listing = XmlWriteEvent::start_element(FOLDER_LISTING_ELEM)
            .attr(VERSION_ATTR, Self::DEFAULT_VERSION);
        w.write(folder_listing)?;

        if self.parent_folder {
            w.write(XmlWriteEvent::start_element(PARENT_FOLDER_ELEM))?;
            w.write(XmlWriteEvent::end_element())?;
        }
        self.folders.iter().try_for_each(|f| f.write(&mut w))?;
        self.files.iter().try_for_each(|f| f.write(&mut w))?;

        // End `folder-listing` element.
        w.write(XmlWriteEvent::end_element())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, NaiveTime};

    use std::io::Cursor;

    fn attrs(items: impl IntoIterator<Item = FolderListingAttribute>) -> Attributes {
        items.into_iter().map(|a| (a.xml_attribute_name(), a)).collect()
    }

    #[test]
    fn parse_empty_folder_listing_success() {
        const EMPTY_FOLDER_LISTING_TEST_BYTES: &[u8] =
            include_bytes!("../test/sample_folder_listing_1.xml");
        let folder_listing = FolderListing::parse(Cursor::new(EMPTY_FOLDER_LISTING_TEST_BYTES))
            .expect("should be ok");
        assert_eq!(folder_listing, FolderListing::new_empty());
    }

    #[test]
    fn parse_simple_folder_listing_success() {
        const FOLDER_LISTING_TEST_BYTES: &[u8] =
            include_bytes!("../test/sample_folder_listing_2.xml");
        let folder_listing =
            FolderListing::parse(Cursor::new(FOLDER_LISTING_TEST_BYTES)).expect("should be ok");
        assert_eq!(
            folder_listing,
            FolderListing {
                parent_folder: true,
                files: vec![
                    File {
                        data: Some("Jumar Handling Guide".to_string()),
                        attributes: attrs([
                            FolderListingAttribute::Name("Jumar.txt".to_string()),
                            FolderListingAttribute::Size("6672".to_string()),
                        ]),
                    },
                    File {
                        data: Some("OBEX Specification v1.0".to_string()),
                        attributes: attrs([
                            FolderListingAttribute::Name("Obex.doc".to_string()),
                            FolderListingAttribute::Type("application/msword".to_string()),
                        ]),
                    },
                ],
                folders: vec![
                    Folder {
                        data: None,
                        attributes: attrs([FolderListingAttribute::Name("System".to_string())])
                    },
                    Folder {
                        data: None,
                        attributes: attrs([FolderListingAttribute::Name("IR Inbox".to_string())])
                    },
                ],
            }
        );
    }

    #[test]
    fn parse_detailed_folder_listing_success() {
        const DETAILED_FOLDER_LISTING_TEST_BYTES: &[u8] =
            include_bytes!("../test/sample_folder_listing_3.xml");
        let folder_listing = FolderListing::parse(Cursor::new(DETAILED_FOLDER_LISTING_TEST_BYTES))
            .expect("should be ok");
        assert_eq!(
            folder_listing,
            FolderListing {
                parent_folder: true,
                files: vec![
                    File {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("Jumar.txt".to_string()),
                            FolderListingAttribute::Created(FormattedDateTimeObj(
                                NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1997, 12, 09).unwrap(),
                                    NaiveTime::from_hms_opt(09, 03, 00).unwrap(),
                                ),
                                FormattedDateTimeObj::ISO_8601_TIME_FORMAT.to_string(),
                            )),
                            FolderListingAttribute::Size("6672".to_string()),
                            FolderListingAttribute::Modified(FormattedDateTimeObj(
                                NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1997, 12, 22).unwrap(),
                                    NaiveTime::from_hms_opt(16, 41, 00).unwrap(),
                                ),
                                FormattedDateTimeObj::ISO_8601_TIME_FORMAT.to_string(),
                            )),
                            FolderListingAttribute::UserPerm(Permission::READ | Permission::WRITE),
                        ]),
                    },
                    File {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("Obex.doc".to_string()),
                            FolderListingAttribute::Created(FormattedDateTimeObj(
                                NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1997, 01, 22).unwrap(),
                                    NaiveTime::from_hms_opt(10, 23, 00).unwrap(),
                                ),
                                FormattedDateTimeObj::ISO_8601_UTC_TIME_FORMAT.to_string(),
                            )),
                            FolderListingAttribute::Size("41042".to_string()),
                            FolderListingAttribute::Type("application/msword".to_string()),
                            FolderListingAttribute::Modified(FormattedDateTimeObj(
                                NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1997, 01, 22).unwrap(),
                                    NaiveTime::from_hms_opt(10, 23, 00).unwrap(),
                                ),
                                FormattedDateTimeObj::ISO_8601_UTC_TIME_FORMAT.to_string(),
                            )),
                        ]),
                    },
                ],
                folders: vec![
                    Folder {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("System".to_string()),
                            FolderListingAttribute::Created(FormattedDateTimeObj(
                                NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1996, 11, 03).unwrap(),
                                    NaiveTime::from_hms_opt(14, 15, 00).unwrap(),
                                ),
                                FormattedDateTimeObj::ISO_8601_TIME_FORMAT.to_string(),
                            )),
                        ]),
                    },
                    Folder {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("IR Inbox".to_string()),
                            FolderListingAttribute::Created(FormattedDateTimeObj(
                                NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1995, 03, 30).unwrap(),
                                    NaiveTime::from_hms_opt(10, 50, 00).unwrap(),
                                ),
                                FormattedDateTimeObj::ISO_8601_UTC_TIME_FORMAT.to_string(),
                            )),
                        ]),
                    },
                ],
            }
        );
    }

    #[test]
    fn parse_folder_listing_fail() {
        let bad_sample_xml_files: &[&[u8]] = &[
            include_bytes!("../test/bad_sample.xml"),
            include_bytes!("../test/bad_sample_folder_listing_1.xml"),
            include_bytes!("../test/bad_sample_folder_listing_2.xml"),
            include_bytes!("../test/bad_sample_folder_listing_3.xml"),
            include_bytes!("../test/bad_sample_folder_listing_4.xml"),
            include_bytes!("../test/bad_sample_folder_listing_5.xml"),
            include_bytes!("../test/bad_sample_folder_listing_6.xml"),
            include_bytes!("../test/bad_sample_folder_listing_7.xml"),
            include_bytes!("../test/bad_sample_folder_listing_8.xml"),
        ];

        for bytes in bad_sample_xml_files {
            let _ = FolderListing::parse(Cursor::new(bytes)).expect_err("should have failed");
        }
    }

    #[test]
    fn build_empty_folder_listing_success() {
        // Empty folder listing example.
        let empty_folder_listing = FolderListing::new_empty();
        let mut buf = Vec::new();
        assert_eq!(empty_folder_listing.mime_type(), "application/xml");
        empty_folder_listing.build(&mut buf).expect("should have succeeded");
        assert_eq!(
            empty_folder_listing,
            FolderListing::parse(Cursor::new(buf)).expect("should be valid xml")
        );
    }

    #[test]
    fn build_simple_folder_listing_success() {
        let folder_listing = FolderListing {
            parent_folder: true,
            files: vec![File {
                data: Some("Jumar Handling Guide".to_string()),
                attributes: attrs([
                    FolderListingAttribute::Name("Jumar.txt".to_string()),
                    FolderListingAttribute::Size("6672".to_string()),
                ]),
            }],
            folders: vec![Folder {
                data: None,
                attributes: attrs([FolderListingAttribute::Name("System".to_string())]),
            }],
        };
        let mut buf = Vec::new();
        folder_listing.build(&mut buf).expect("should have succeeded");
        assert_eq!(
            folder_listing,
            FolderListing::parse(Cursor::new(buf)).expect("should be valid xml")
        );
    }

    #[test]
    fn build_detailed_folder_listing_success() {
        let detailed_folder_listing = FolderListing {
            parent_folder: true,
            files: vec![File {
                data: None,
                attributes: attrs([
                    FolderListingAttribute::Name("Jumar.txt".to_string()),
                    FolderListingAttribute::Created(FormattedDateTimeObj(
                        NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(1997, 12, 09).unwrap(),
                            NaiveTime::from_hms_opt(09, 03, 00).unwrap(),
                        ),
                        FormattedDateTimeObj::ISO_8601_TIME_FORMAT.to_string(),
                    )),
                    FolderListingAttribute::Size("6672".to_string()),
                    FolderListingAttribute::Modified(FormattedDateTimeObj(
                        NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(1997, 12, 22).unwrap(),
                            NaiveTime::from_hms_opt(16, 41, 00).unwrap(),
                        ),
                        FormattedDateTimeObj::ISO_8601_TIME_FORMAT.to_string(),
                    )),
                    FolderListingAttribute::UserPerm(Permission::READ | Permission::WRITE),
                ]),
            }],
            folders: vec![Folder {
                data: None,
                attributes: attrs([
                    FolderListingAttribute::Name("System".to_string()),
                    FolderListingAttribute::Created(FormattedDateTimeObj(
                        NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(1996, 11, 03).unwrap(),
                            NaiveTime::from_hms_opt(14, 15, 00).unwrap(),
                        ),
                        FormattedDateTimeObj::ISO_8601_TIME_FORMAT.to_string(),
                    )),
                ]),
            }],
        };
        let mut buf = Vec::new();
        assert_eq!(detailed_folder_listing.mime_type(), "application/xml");
        detailed_folder_listing.build(&mut buf).expect("should have succeeded");

        assert_eq!(
            detailed_folder_listing,
            FolderListing::parse(Cursor::new(buf)).expect("should be valid xml")
        );
    }

    #[test]
    fn partial_eq_compares_values() {
        use std::collections::HashSet;

        let name_a = FolderListingAttribute::Name("a".to_string());
        let name_b = FolderListingAttribute::Name("b".to_string());
        assert_ne!(name_a, name_b);
        assert_eq!(HashSet::from([name_a, name_b]).len(), 2);

        let dt = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(1997, 12, 09).unwrap(),
            NaiveTime::from_hms_opt(09, 03, 00).unwrap(),
        );
        assert_ne!(
            FolderListingAttribute::Created(FormattedDateTimeObj::new(dt)),
            FolderListingAttribute::Created(FormattedDateTimeObj::new_utc(dt)),
        );
        assert_ne!(
            FolderListingAttribute::UserPerm(Permission::READ),
            FolderListingAttribute::UserPerm(Permission::WRITE),
        );

        let base = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><folder name="inbox"/><file name="a.txt" size="1"/></folder-listing>"#,
        ))
        .expect("should parse");
        let diff_folder = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><folder name="outbox"/><file name="a.txt" size="1"/></folder-listing>"#,
        ))
        .expect("should parse");
        let diff_file = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><folder name="inbox"/><file name="a.txt" size="2"/></folder-listing>"#,
        ))
        .expect("should parse");
        assert_ne!(base, diff_folder);
        assert_ne!(base, diff_file);
        assert_eq!(base, base.clone());
    }

    #[test]
    fn parse_attributes_rejects_duplicate_and_build_order_is_deterministic() {
        let dup_attrs = [
            OwnedAttribute::new(xml::name::OwnedName::local(NAME_ATTR), "a"),
            OwnedAttribute::new(xml::name::OwnedName::local(NAME_ATTR), "b"),
        ];
        assert!(matches!(parse_attributes(&dup_attrs), Err(Error::InvalidData(_))));

        let a = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><file size="10" name="a.txt" created="19971209T090300"/></folder-listing>"#,
        ))
        .expect("should parse");
        let b = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><file created="19971209T090300" name="a.txt" size="10"/></folder-listing>"#,
        ))
        .expect("should parse");
        let (mut buf_a, mut buf_b) = (Vec::new(), Vec::new());
        a.build(&mut buf_a).expect("build a");
        b.build(&mut buf_b).expect("build b");
        assert_eq!(buf_a, buf_b);
    }

    #[test]
    fn parse_xml_lang_and_case_insensitive_permissions_success() {
        let listing = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><folder name="Inbox" xml:lang="en" user-perm="rwd" group-perm="Rw" other-perm="d"/></folder-listing>"#,
        ))
        .expect("should parse");
        assert_eq!(
            listing,
            FolderListing {
                parent_folder: false,
                files: vec![],
                folders: vec![Folder {
                    data: None,
                    attributes: attrs([
                        FolderListingAttribute::Name("Inbox".to_string()),
                        FolderListingAttribute::XmlLang("en".to_string()),
                        FolderListingAttribute::UserPerm(
                            Permission::READ | Permission::WRITE | Permission::DELETE
                        ),
                        FolderListingAttribute::GroupPerm(Permission::READ | Permission::WRITE),
                        FolderListingAttribute::OtherPerm(Permission::DELETE),
                    ]),
                }],
            }
        );

        let mut buf = Vec::new();
        listing.build(&mut buf).expect("should build");
        assert_eq!(listing, FolderListing::parse(Cursor::new(buf)).expect("should roundtrip"));
    }

    #[test]
    fn parse_rejects_unknown_prefix_and_invalid_datetime() {
        for bad_xml in [
            br#"<folder-listing xmlns:foo="urn:test" version="1.0"><folder foo:name="Inbox"/></folder-listing>"#.as_slice(),
            br#"<folder-listing xmlns:foo="urn:test" version="1.0"><foo:folder name="Inbox"/></folder-listing>"#.as_slice(),
            br#"<folder-listing xmlns:foo="urn:test" version="1.0"><foo:parent-folder/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><folder name="Inbox" lang="en"/></folder-listing>"#.as_slice(),
            br#"<folder-listing xmlns:foo="urn:test" version="1.0" foo:version="2.0"/>"#.as_slice(),
            br#"<folder-listing xmlns:foo="urn:test" foo:version="1.0"/>"#.as_slice(),
            br#"<folder-listing version="1.0" unknown="1"/>"#.as_slice(),
            br#"<foo:folder-listing xmlns:foo="urn:test" version="1.0"/>"#.as_slice(),
            br#"<folder-listing xmlns="urn:test" version="1.0"/>"#.as_slice(),
            br#"<folder-listing version="1.0"><folder xmlns="urn:test" name="a"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file xmlns="urn:test" name="a"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder xmlns="urn:test"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="a" created="19971209t090300"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="a" modified="19971209T090300z"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="a" accessed="+19971209T090300"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="a" created="19971209T090300Z "/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="a" created=" 19971209T090300"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="a" modified="1997129T090300"/></folder-listing>"#.as_slice(),
        ] {
            let err = FolderListing::parse(Cursor::new(bad_xml)).expect_err("should fail");
            assert!(matches!(err, Error::InvalidData(_)), "unexpected error {err:?}");
        }
        assert!(matches!(
            FolderListing::parse(Cursor::new(br#"<folder-listing version="2.0"/>"#)),
            Err(Error::UnsupportedVersion)
        ));
        assert!(FormattedDateTimeObj::from_str("19971209T090300").is_ok());
        assert!(FormattedDateTimeObj::from_str("19971209T090300Z").is_ok());
        assert!(FormattedDateTimeObj::from_str("19971209T090300z").is_err());
        assert!(FormattedDateTimeObj::from_str("-00011209T090300").is_err());
        // Inputs chrono's `%Y%m%dT%H%M%S` parser accepts, which strict canonical validation rejects.
        for non_canonical in [
            " 19971209T090300",
            "1997 12 09T09 03 00",
            "1997\t12\t09T090300",
            "1997129T090300",
            "19971209T09030Z",
            "+1997 1209T090300",
            "-0001 1209T090300",
        ] {
            let raw = non_canonical.strip_suffix('Z').unwrap_or(non_canonical);
            assert!(
                NaiveDateTime::parse_from_str(raw, FormattedDateTimeObj::ISO_8601_TIME_FORMAT)
                    .is_ok(),
                "expected chrono to accept {non_canonical:?}"
            );
            assert!(
                FormattedDateTimeObj::from_str(non_canonical).is_err(),
                "expected canonical check to reject {non_canonical:?}"
            );
        }
    }

    #[test]
    fn parse_and_build_preserves_display_name_whitespace_and_concatenates_chunks() {
        let xml = br#"<folder-listing version="1.0">
            <folder name="A">  spaced folder  </folder>
            <folder name="B"><![CDATA[]]></folder>
            <file name="b.txt">part1 <!-- comment --> part2</file>
            <file name="c.txt">   </file>
            <file name="d.txt"><![CDATA[  cdata & text  ]]></file>
            <file name="e.txt"><![CDATA[]]></file>
            <file name="f.txt"><![CDATA[   ]]></file>
            <file name="g.txt">a<![CDATA[]]>b</file>
        </folder-listing>"#;
        let listing = FolderListing::parse(Cursor::new(xml)).expect("should parse");
        assert_eq!(
            listing,
            FolderListing {
                parent_folder: false,
                folders: vec![
                    Folder {
                        data: Some("  spaced folder  ".to_string()),
                        attributes: attrs([FolderListingAttribute::Name("A".to_string())]),
                    },
                    Folder {
                        data: None,
                        attributes: attrs([FolderListingAttribute::Name("B".to_string())]),
                    },
                ],
                files: vec![
                    File {
                        data: Some("part1  part2".to_string()),
                        attributes: attrs([FolderListingAttribute::Name("b.txt".to_string())]),
                    },
                    File {
                        data: Some("   ".to_string()),
                        attributes: attrs([FolderListingAttribute::Name("c.txt".to_string())]),
                    },
                    File {
                        data: Some("  cdata & text  ".to_string()),
                        attributes: attrs([FolderListingAttribute::Name("d.txt".to_string())]),
                    },
                    File {
                        data: None,
                        attributes: attrs([FolderListingAttribute::Name("e.txt".to_string())]),
                    },
                    File {
                        data: Some("   ".to_string()),
                        attributes: attrs([FolderListingAttribute::Name("f.txt".to_string())]),
                    },
                    File {
                        data: Some("ab".to_string()),
                        attributes: attrs([FolderListingAttribute::Name("g.txt".to_string())]),
                    },
                ],
            }
        );

        let mut buf = Vec::new();
        listing.build(&mut buf).expect("should build");
        assert_eq!(listing, FolderListing::parse(Cursor::new(buf)).expect("should roundtrip"));
    }

    #[test]
    fn parse_rejects_nested_trailing_elements_and_parent_folder_content() {
        let parent_attr_err = FolderListing::parse(Cursor::new(
            br#"<folder-listing version="1.0"><parent-folder name="up"/></folder-listing>"#,
        ))
        .expect_err("parent-folder attribute should fail");
        assert!(
            matches!(&parent_attr_err, Error::InvalidData(msg) if msg.contains("name") && !msg.contains("parent-folder")),
            "unexpected error {parent_attr_err:?}"
        );

        for bad_xml in [
            br#"<folder-listing version="1.0"><folder name="A"><file name="B"/></folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><file name="A"><file name="B"/></file></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><folder-listing version="1.0"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder><folder name="A"/></parent-folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder name="up"/></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"/><folder name="A"/>"#.as_slice(),
            br#"<folder-listing version="1.0"></folder-listing><folder-listing version="1.0"/>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder> </parent-folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder>x</parent-folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder><!-- comment --></parent-folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder><![CDATA[]]></parent-folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><parent-folder><![CDATA[ ]]></parent-folder></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><![CDATA[]]></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0"><![CDATA[   ]]></folder-listing>"#.as_slice(),
            br#"<folder-listing version="1.0">stray</folder-listing>"#.as_slice(),
        ] {
            let err = FolderListing::parse(Cursor::new(bad_xml)).expect_err("should fail");
            assert!(matches!(err, Error::InvalidData(_)), "unexpected error {err:?}");
        }
    }
}

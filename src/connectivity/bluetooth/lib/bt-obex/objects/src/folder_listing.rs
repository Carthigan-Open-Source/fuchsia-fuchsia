// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitflags::bitflags;
use chrono::{DateTime, Datelike, NaiveDateTime, Utc};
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

/// OBEX ISO 8601 timestamp at 1-second resolution in either local time or UTC
/// (`YYYYMMDDTHHMMSS` or `YYYYMMDDTHHMMSSZ`, years `0000..=9999`). Subseconds are truncated when
/// formatted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FormattedDateTimeObj(DateTimeKind);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DateTimeKind {
    Local(NaiveDateTime),
    Utc(DateTime<Utc>),
}

impl FormattedDateTimeObj {
    /// The ISO 8601 time format used in the Time Header packet.
    /// The format is YYYYMMDDTHHMMSS where "T" delimits the date from the time. It is assumed that
    /// the time is the local time, but per OBEX 2.2.5, a suffix of "Z" can be included to indicate
    /// UTC time.
    const ISO_8601_UTC_TIME_FORMAT: &'static str = "%Y%m%dT%H%M%SZ";
    const ISO_8601_TIME_FORMAT: &'static str = "%Y%m%dT%H%M%S";
    const MIN_YEAR: i32 = 0;
    const MAX_YEAR: i32 = 9999;

    fn validate_year(year: i32) -> Result<(), Error> {
        if !(Self::MIN_YEAR..=Self::MAX_YEAR).contains(&year) {
            return Err(Error::InvalidData(format!(
                "ISO 8601 year {year} out of supported range {}..={}",
                Self::MIN_YEAR,
                Self::MAX_YEAR,
            )));
        }
        Ok(())
    }

    /// Creates a local OBEX ISO 8601 timestamp if its year is within `0000..=9999`.
    pub fn try_new_local(dt: NaiveDateTime) -> Result<Self, Error> {
        Self::validate_year(dt.year())?;
        Ok(Self(DateTimeKind::Local(dt)))
    }

    /// Creates a UTC OBEX ISO 8601 timestamp if its year is within `0000..=9999`.
    pub fn try_new_utc(dt: DateTime<Utc>) -> Result<Self, Error> {
        Self::validate_year(dt.year())?;
        Ok(Self(DateTimeKind::Utc(dt)))
    }

    /// Returns the inner local timestamp if this value is in local time.
    pub fn as_local(&self) -> Option<NaiveDateTime> {
        match self.0 {
            DateTimeKind::Local(dt) => Some(dt),
            DateTimeKind::Utc(_) => None,
        }
    }

    /// Returns the inner UTC timestamp if this value is in UTC.
    pub fn as_utc(&self) -> Option<DateTime<Utc>> {
        match self.0 {
            DateTimeKind::Local(_) => None,
            DateTimeKind::Utc(dt) => Some(dt),
        }
    }
}

impl TryFrom<NaiveDateTime> for FormattedDateTimeObj {
    type Error = Error;

    fn try_from(dt: NaiveDateTime) -> Result<Self, Self::Error> {
        Self::try_new_local(dt)
    }
}

impl TryFrom<DateTime<Utc>> for FormattedDateTimeObj {
    type Error = Error;

    fn try_from(dt: DateTime<Utc>) -> Result<Self, Self::Error> {
        Self::try_new_utc(dt)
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
        if is_utc { Self::try_new_utc(dt.and_utc()) } else { Self::try_new_local(dt) }
    }
}

impl fmt::Display for FormattedDateTimeObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            DateTimeKind::Local(dt) => write!(f, "{}", dt.format(Self::ISO_8601_TIME_FORMAT)),
            DateTimeKind::Utc(dt) => write!(f, "{}", dt.format(Self::ISO_8601_UTC_TIME_FORMAT)),
        }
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

fn insert_attribute(attrs: &mut Attributes, attr: FolderListingAttribute) -> Result<(), Error> {
    let key = attr.xml_attribute_name();
    if attrs.contains_key(key) {
        return Err(Error::InvalidData(format!("duplicate \"{key}\"")));
    }
    let _ = attrs.insert(key, attr);
    Ok(())
}

fn required_name(attrs: &Attributes) -> &str {
    match attrs.get(NAME_ATTR) {
        Some(FolderListingAttribute::Name(name)) => name.as_str(),
        _ => unreachable!("File and Folder require a Name attribute"),
    }
}

fn normalize_display_name(display_name: impl Into<String>) -> Option<String> {
    let display_name = display_name.into();
    (!display_name.is_empty()).then_some(display_name)
}

fn parse_attributes(attributes: &[OwnedAttribute]) -> Result<Attributes, Error> {
    let mut attrs = Attributes::new();
    for a in attributes {
        insert_attribute(&mut attrs, FolderListingAttribute::try_from_xml_attribute(a)?)?;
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
    /// Creates a new file element with the required name attribute.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            data: None,
            attributes: Attributes::from([(NAME_ATTR, FolderListingAttribute::Name(name.into()))]),
        }
    }

    /// Returns the required file name.
    pub fn name(&self) -> &str {
        required_name(&self.attributes)
    }

    /// Returns the optional file display name.
    pub fn display_name(&self) -> Option<&str> {
        self.data.as_deref()
    }

    /// Sets the optional file display name, clearing it if empty.
    pub fn set_display_name(&mut self, display_name: impl Into<String>) {
        self.data = normalize_display_name(display_name);
    }

    /// Returns an iterator over the file's attributes.
    pub fn attributes(&self) -> impl Iterator<Item = &FolderListingAttribute> {
        self.attributes.values()
    }

    /// Adds an attribute to this file, returning an error if it already exists.
    pub fn try_add_attribute(&mut self, attr: FolderListingAttribute) -> Result<(), Error> {
        insert_attribute(&mut self.attributes, attr)
    }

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
    /// Creates a new folder element with the required name attribute.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            data: None,
            attributes: Attributes::from([(NAME_ATTR, FolderListingAttribute::Name(name.into()))]),
        }
    }

    /// Returns the required folder name.
    pub fn name(&self) -> &str {
        required_name(&self.attributes)
    }

    /// Returns the optional folder display name.
    pub fn display_name(&self) -> Option<&str> {
        self.data.as_deref()
    }

    /// Sets the optional folder display name, clearing it if empty.
    pub fn set_display_name(&mut self, display_name: impl Into<String>) {
        self.data = normalize_display_name(display_name);
    }

    /// Returns an iterator over the folder's attributes.
    pub fn attributes(&self) -> impl Iterator<Item = &FolderListingAttribute> {
        self.attributes.values()
    }

    /// Adds an attribute to this folder, rejecting duplicates and file-only attributes.
    pub fn try_add_attribute(&mut self, attr: FolderListingAttribute) -> Result<(), Error> {
        if matches!(attr, FolderListingAttribute::Type(_)) {
            return Err(Error::InvalidData(TYPE_ATTR.to_string()));
        }
        insert_attribute(&mut self.attributes, attr)
    }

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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderListing {
    // Whether or current folder has a parent folder.
    parent_folder: bool,
    files: Vec<File>,
    folders: Vec<Folder>,
}

impl FolderListing {
    const DEFAULT_VERSION: &'static str = "1.0";

    /// Creates a new folder listing with the given parent-folder flag, folders, and files.
    pub fn new(parent_folder: bool, folders: Vec<Folder>, files: Vec<File>) -> Self {
        Self { parent_folder, files, folders }
    }

    /// Returns whether the listing includes a parent folder entry.
    pub fn parent_folder(&self) -> bool {
        self.parent_folder
    }

    /// Returns the child folders in the listing.
    pub fn folders(&self) -> &[Folder] {
        &self.folders
    }

    /// Returns the child files in the listing.
    pub fn files(&self) -> &[File] {
        &self.files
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
        let mut folder_listing = Self::default();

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
        assert_eq!(folder_listing, FolderListing::default());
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
                            FolderListingAttribute::Created(
                                FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1997, 12, 09).unwrap(),
                                    NaiveTime::from_hms_opt(09, 03, 00).unwrap(),
                                ))
                                .unwrap(),
                            ),
                            FolderListingAttribute::Size("6672".to_string()),
                            FolderListingAttribute::Modified(
                                FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1997, 12, 22).unwrap(),
                                    NaiveTime::from_hms_opt(16, 41, 00).unwrap(),
                                ))
                                .unwrap(),
                            ),
                            FolderListingAttribute::UserPerm(Permission::READ | Permission::WRITE),
                        ]),
                    },
                    File {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("Obex.doc".to_string()),
                            FolderListingAttribute::Created(
                                FormattedDateTimeObj::try_new_utc(
                                    NaiveDateTime::new(
                                        NaiveDate::from_ymd_opt(1997, 01, 22).unwrap(),
                                        NaiveTime::from_hms_opt(10, 23, 00).unwrap(),
                                    )
                                    .and_utc(),
                                )
                                .unwrap(),
                            ),
                            FolderListingAttribute::Size("41042".to_string()),
                            FolderListingAttribute::Type("application/msword".to_string()),
                            FolderListingAttribute::Modified(
                                FormattedDateTimeObj::try_new_utc(
                                    NaiveDateTime::new(
                                        NaiveDate::from_ymd_opt(1997, 01, 22).unwrap(),
                                        NaiveTime::from_hms_opt(10, 23, 00).unwrap(),
                                    )
                                    .and_utc(),
                                )
                                .unwrap(),
                            ),
                        ]),
                    },
                ],
                folders: vec![
                    Folder {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("System".to_string()),
                            FolderListingAttribute::Created(
                                FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
                                    NaiveDate::from_ymd_opt(1996, 11, 03).unwrap(),
                                    NaiveTime::from_hms_opt(14, 15, 00).unwrap(),
                                ))
                                .unwrap(),
                            ),
                        ]),
                    },
                    Folder {
                        data: None,
                        attributes: attrs([
                            FolderListingAttribute::Name("IR Inbox".to_string()),
                            FolderListingAttribute::Created(
                                FormattedDateTimeObj::try_new_utc(
                                    NaiveDateTime::new(
                                        NaiveDate::from_ymd_opt(1995, 03, 30).unwrap(),
                                        NaiveTime::from_hms_opt(10, 50, 00).unwrap(),
                                    )
                                    .and_utc(),
                                )
                                .unwrap(),
                            ),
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
        let empty_folder_listing = FolderListing::default();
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
                    FolderListingAttribute::Created(
                        FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(1997, 12, 09).unwrap(),
                            NaiveTime::from_hms_opt(09, 03, 00).unwrap(),
                        ))
                        .unwrap(),
                    ),
                    FolderListingAttribute::Size("6672".to_string()),
                    FolderListingAttribute::Modified(
                        FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(1997, 12, 22).unwrap(),
                            NaiveTime::from_hms_opt(16, 41, 00).unwrap(),
                        ))
                        .unwrap(),
                    ),
                    FolderListingAttribute::UserPerm(Permission::READ | Permission::WRITE),
                ]),
            }],
            folders: vec![Folder {
                data: None,
                attributes: attrs([
                    FolderListingAttribute::Name("System".to_string()),
                    FolderListingAttribute::Created(
                        FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(1996, 11, 03).unwrap(),
                            NaiveTime::from_hms_opt(14, 15, 00).unwrap(),
                        ))
                        .unwrap(),
                    ),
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
            FolderListingAttribute::Created(FormattedDateTimeObj::try_new_local(dt).unwrap()),
            FolderListingAttribute::Created(
                FormattedDateTimeObj::try_new_utc(dt.and_utc()).unwrap()
            ),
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

    #[test]
    fn default_folder_listing_is_empty() {
        let default = FolderListing::default();
        assert!(!default.parent_folder());
        assert!(default.folders().is_empty());
        assert!(default.files().is_empty());
    }

    #[test]
    fn folder_and_file_roundtrip_with_attributes_and_display_name() {
        let local_dt = FormattedDateTimeObj::try_new_local(NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
            NaiveTime::from_hms_opt(11, 30, 00).unwrap(),
        ))
        .expect("valid local");
        let mut folder = Folder::new("inbox");
        folder.set_display_name("Inbox folder");
        folder.try_add_attribute(FolderListingAttribute::Created(local_dt)).expect("valid attr");
        assert_eq!(folder.name(), "inbox");
        assert_eq!(folder.display_name(), Some("Inbox folder"));
        assert_eq!(
            folder.attributes().collect::<Vec<_>>(),
            vec![
                &FolderListingAttribute::Created(local_dt),
                &FolderListingAttribute::Name("inbox".to_string()),
            ]
        );

        let utc_dt = FormattedDateTimeObj::try_new_utc(
            NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
                NaiveTime::from_hms_opt(12, 00, 00).unwrap(),
            )
            .and_utc(),
        )
        .expect("valid utc");
        let mut file = File::new("msg.txt");
        file.set_display_name("Message");
        file.try_add_attribute(FolderListingAttribute::Modified(utc_dt)).expect("valid attr");
        file.try_add_attribute(FolderListingAttribute::Type("text/plain".to_string()))
            .expect("valid attr");
        assert_eq!(file.name(), "msg.txt");
        assert_eq!(file.display_name(), Some("Message"));
        assert_eq!(
            file.attributes().collect::<Vec<_>>(),
            vec![
                &FolderListingAttribute::Modified(utc_dt),
                &FolderListingAttribute::Name("msg.txt".to_string()),
                &FolderListingAttribute::Type("text/plain".to_string()),
            ]
        );

        let listing = FolderListing::new(true, vec![folder.clone()], vec![file.clone()]);
        assert!(listing.parent_folder());
        assert_eq!(listing.folders(), &[folder]);
        assert_eq!(listing.files(), &[file]);

        let mut buf = Vec::new();
        listing.build(&mut buf).expect("should build");
        assert_eq!(listing, FolderListing::parse(Cursor::new(buf)).expect("should parse"));
    }

    #[test]
    fn formatted_datetime_year_bounds_and_accessors() {
        for (year, month, day, hour, min, sec, expected) in [
            (0, 1, 1, 0, 0, 0, "00000101T000000"),
            (5, 6, 3, 12, 34, 56, "00050603T123456"),
            (9999, 12, 31, 23, 59, 59, "99991231T235959"),
        ] {
            let naive = NaiveDate::from_ymd_opt(year, month, day)
                .unwrap()
                .and_hms_opt(hour, min, sec)
                .unwrap();
            let utc_dt = naive.and_utc();

            let local = FormattedDateTimeObj::try_new_local(naive).expect("valid local boundary");
            assert_eq!(FormattedDateTimeObj::try_from(naive).unwrap(), local);
            assert_eq!(local.as_local(), Some(naive));
            assert_eq!(local.as_utc(), None);
            assert_eq!(local.to_string(), expected);

            let utc = FormattedDateTimeObj::try_new_utc(utc_dt).expect("valid utc boundary");
            assert_eq!(FormattedDateTimeObj::try_from(utc_dt).unwrap(), utc);
            assert_eq!(utc.as_utc(), Some(utc_dt));
            assert_eq!(utc.as_local(), None);
            assert_eq!(utc.to_string(), format!("{expected}Z"));

            let mut file = File::new("boundary.txt");
            file.try_add_attribute(FolderListingAttribute::Created(local)).unwrap();
            file.try_add_attribute(FolderListingAttribute::Modified(utc)).unwrap();
            let listing = FolderListing::new(false, vec![], vec![file]);
            let mut buf = Vec::new();
            listing.build(&mut buf).expect("should build boundary years");
            assert_eq!(listing, FolderListing::parse(Cursor::new(buf)).expect("should roundtrip"));
        }

        for invalid_year in [-1, 10_000] {
            let naive =
                NaiveDate::from_ymd_opt(invalid_year, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
            let utc_dt = naive.and_utc();
            assert!(matches!(
                FormattedDateTimeObj::try_new_local(naive),
                Err(Error::InvalidData(_))
            ));
            assert!(matches!(FormattedDateTimeObj::try_from(naive), Err(Error::InvalidData(_))));
            assert!(matches!(
                FormattedDateTimeObj::try_new_utc(utc_dt),
                Err(Error::InvalidData(_))
            ));
            assert!(matches!(FormattedDateTimeObj::try_from(utc_dt), Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn empty_display_name_normalizes_to_none() {
        let mut file = File::new("empty.txt");
        file.set_display_name("Message");
        assert_eq!(file.display_name(), Some("Message"));
        file.set_display_name("");
        assert_eq!(file.display_name(), None);

        let mut folder = Folder::new("empty");
        folder.set_display_name("Inbox");
        assert_eq!(folder.display_name(), Some("Inbox"));
        folder.set_display_name("");
        assert_eq!(folder.display_name(), None);
    }

    #[test]
    fn try_add_attribute_rejects_duplicates_and_folder_type() {
        let mut folder = Folder::new("inbox");
        let dt = FormattedDateTimeObj::from_str("20261211T120000Z").expect("valid utc");
        let other_dt = FormattedDateTimeObj::from_str("20261212T130000Z").expect("valid utc");
        folder.try_add_attribute(FolderListingAttribute::Modified(dt)).expect("valid attr");
        let folder_snapshot = folder.clone();

        assert!(matches!(
            folder.try_add_attribute(FolderListingAttribute::Name("other".to_string())),
            Err(Error::InvalidData(_))
        ));
        assert!(matches!(
            folder.try_add_attribute(FolderListingAttribute::Modified(other_dt)),
            Err(Error::InvalidData(_))
        ));
        assert!(matches!(
            folder.try_add_attribute(FolderListingAttribute::Type("text/plain".to_string())),
            Err(Error::InvalidData(_))
        ));
        assert_eq!(folder, folder_snapshot);

        let mut file = File::new("msg.txt");
        file.try_add_attribute(FolderListingAttribute::Modified(dt)).expect("valid attr");
        let file_snapshot = file.clone();

        assert!(matches!(
            file.try_add_attribute(FolderListingAttribute::Name("other.txt".to_string())),
            Err(Error::InvalidData(_))
        ));
        assert!(matches!(
            file.try_add_attribute(FolderListingAttribute::Modified(other_dt)),
            Err(Error::InvalidData(_))
        ));
        assert_eq!(file, file_snapshot);
    }
}

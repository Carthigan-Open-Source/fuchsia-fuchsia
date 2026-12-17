// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use log::warn;
use objects::{Builder, ObexObjectError as Error, Parser};
use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;
use xml::EventWriter;
use xml::attribute::OwnedAttribute;
use xml::reader::{ParserConfig, XmlEvent};
use xml::writer::{EmitterConfig, XmlEvent as XmlWriteEvent};

use crate::MessageType;
use crate::packets::{MapTimestamp, bool_to_string, parse_handle, str_to_bool, truncate_string};

// From MAP v1.4.2 section 3.1.6 Message-Listing Object:
//
// <!DTD for the MAP Messages-Listing Object-->
// <!DOCTYPE MAP-msg-listing [
// <!ELEMENT MAP-msg-listing ( msg )* >
// <!ATTLIST MAP-msg-listing version CDATA #FIXED "1.1">
// <!ELEMENT msg EMPTY>
// <!ATTLIST msg
//     handle CDATA #REQUIRED
//     subject CDATA #REQUIRED
//     datetime CDATA #REQUIRED
//     sender_name CDATA #IMPLIED
//     sender_addressing CDATA #IMPLIED
//     replyto_addressing CDATA #IMPLIED
//     recipient_name CDATA #IMPLIED
//     recipient_addressing CDATA #REQUIRED
//     type CDATA #REQUIRED
//     size CDATA #REQUIRED
//     text (yes|no) "no"
//     reception_status CDATA #REQUIRED
//     attachment_size CDATA #REQUIRED
//     priority (yes|no) "no"
//     read (yes|no) "no"
//     sent (yes|no) "no"
//     protected (yes|no) "no"
//     delivery_status CDATA #IMPLIED
//     conversation_id CDATA #REQUIRED
//     conversation_name CDATA #IMPLIED
//     direction CDATA #REQUIRED
//     attachment_mime_types CDATA #IMPLIED
// >
// ]>

const MESSAGE_ELEM: &str = "msg";
const MESSAGES_LISTING_ELEM: &str = "MAP-msg-listing";

const VERSION_ATTR: &str = "version";

const HANDLE_ATTR: &str = "handle";
const SUBJECT_ATTR: &str = "subject";
const DATETIME_ATTR: &str = "datetime";
const SENDER_NAME_ATTR: &str = "sender_name";
const SENDER_ADDRESSING_ATTR: &str = "sender_addressing";
const REPLYTO_ADDRESSING_ATTR: &str = "relyto_addressing";
const RECIPIENT_NAME_ATTR: &str = "recipient_name";
const RECIPIENT_ADDRESSING_ATTR: &str = "recipient_addressing";
const TYPE_ATTR: &str = "type";

const SIZE_ATTR: &str = "size";
const TEXT_ATTR: &str = "text";
const RECEPTION_STATUS_ATTR: &str = "reception_status";
const ATTACHMENT_SIZE_ATTR: &str = "attachment_size";
const PRIORITY_ATTR: &str = "priority";
const READ_ATTR: &str = "read";
const SENT_ATTR: &str = "sent";
const PROTECTED_ATTR: &str = "protected";

// V1.1 specific attributes.
const DELIVERY_STATUS_ATTR: &str = "delivery_status";
const CONVERSATION_ID_ATTR: &str = "conversation_id";
const CONVERSATION_NAME_ATTR: &str = "conversation_name";
const DIRECTION_ATTR: &str = "direction";
const ATTACHMENT_MIME_TYPES_ATTR: &str = "attachment_mime_types";

#[derive(Debug, PartialEq)]
pub enum ReceptionStatus {
    // Complete message has been received by the MSE
    Complete,
    // Only a part of the message has been received by the MSE (e.g. fractioned email of
    // push-service)
    Fractioned,
    // Only a notification of the message has been received by the MSE
    Notification,
}

impl fmt::Display for ReceptionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete => write!(f, "complete"),
            Self::Fractioned => write!(f, "fractioned"),
            Self::Notification => write!(f, "notification"),
        }
    }
}

impl FromStr for ReceptionStatus {
    type Err = Error;
    fn from_str(src: &str) -> Result<Self, Self::Err> {
        match src {
            "complete" => Ok(Self::Complete),
            "fractioned" => Ok(Self::Fractioned),
            "notification" => Ok(Self::Notification),
            v => Err(Error::invalid_data(v)),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum DeliveryStatus {
    Unknown,
    Delivered,
    Sent,
}

impl fmt::Display for DeliveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => write!(f, "unknown"),
            Self::Delivered => write!(f, "delivered"),
            Self::Sent => write!(f, "sent"),
        }
    }
}

impl FromStr for DeliveryStatus {
    type Err = Error;
    fn from_str(src: &str) -> Result<Self, Self::Err> {
        match src {
            "unknown" => Ok(Self::Unknown),
            "delivered" => Ok(Self::Delivered),
            "sent" => Ok(Self::Sent),
            v => Err(Error::invalid_data(v)),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Direction {
    Incoming,
    Outgoing,
    OutgoingDraft,
    OutgoingPending,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incoming => write!(f, "incoming"),
            Self::Outgoing => write!(f, "outgoing"),
            Self::OutgoingDraft => write!(f, "outgoingdraft"),
            Self::OutgoingPending => write!(f, "outgoingpending"),
        }
    }
}

impl FromStr for Direction {
    type Err = Error;
    fn from_str(src: &str) -> Result<Self, Self::Err> {
        match src {
            "incoming" => Ok(Self::Incoming),
            "outgoing" => Ok(Self::Outgoing),
            "outgoingdraft" => Ok(Self::OutgoingDraft),
            "outgoingpending" => Ok(Self::OutgoingPending),
            v => Err(Error::invalid_data(v)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MessagesListingVersion {
    V1_0,
    V1_1,
}

impl fmt::Display for MessagesListingVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V1_0 => write!(f, "1.0"),
            Self::V1_1 => write!(f, "1.1"),
        }
    }
}

impl FromStr for MessagesListingVersion {
    type Err = Error;
    fn from_str(src: &str) -> Result<Self, Self::Err> {
        match src {
            "1.0" => Ok(Self::V1_0),
            "1.1" => Ok(Self::V1_1),
            _v => Err(Error::UnsupportedVersion),
        }
    }
}

/// List of attributes available for messages-listing v1.0 objects.
/// See MAP v1.4.2 section 3.1.6.1 for details.
#[derive(Debug)]
pub enum AttributeV1_0 {
    Handle(u64),
    Subject(String),
    Datetime(MapTimestamp),
    SenderName(String),
    SenderAddressing(String),
    ReplyToAddressing(String),
    RecipientName(String),
    RecipientAddressing(Vec<String>),
    Type(MessageType),
    // At least one of the below attributes shall be supported by the MSE.
    Size(u64),
    Text(bool),
    ReceiptionStatus(ReceptionStatus),
    AttachmentSize(u64),
    Priority(bool),
    Read(bool),
    Sent(bool),
    Protected(bool),
}

impl Hash for AttributeV1_0 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
    }
}

/// Note that partial equality for AttributeV1_0 indicates that two attributes
/// are of the same type, but not necessarily the same value.
impl PartialEq for AttributeV1_0 {
    fn eq(&self, other: &AttributeV1_0) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl Eq for AttributeV1_0 {}

impl AttributeV1_0 {
    /// Parses a known Messages-Listing v1.0 XML attribute, returning `Ok(None)` for unrecognized
    /// attribute names.
    fn from_xml_attribute(src: &OwnedAttribute) -> Result<Option<Self>, Error> {
        let attr_name = src.name.local_name.as_str();
        let attribute = match attr_name {
            HANDLE_ATTR => Self::Handle(parse_handle(&src.value)?),
            SUBJECT_ATTR => {
                // MAP v1.4.2 section 3.1.6.1 - "subject" parameter shall not exceed 256 bytes.
                if src.value.len() > 256 {
                    return Err(Error::invalid_data(&src.value));
                }
                Self::Subject(src.value.clone())
            }
            DATETIME_ATTR => Self::Datetime(src.value.parse()?),
            // Below attributes have max byte data length 256 limit. See MAP v1.5.2 section 3.1.6.1 for details.
            SENDER_NAME_ATTR => Self::SenderName(truncate_string(&src.value, 256)),
            SENDER_ADDRESSING_ATTR => Self::SenderAddressing(truncate_string(&src.value, 256)),
            REPLYTO_ADDRESSING_ATTR => Self::ReplyToAddressing(truncate_string(&src.value, 256)),
            RECIPIENT_NAME_ATTR => Self::RecipientName(truncate_string(&src.value, 256)),
            RECIPIENT_ADDRESSING_ATTR => {
                // Recipients shall be separated by semicolon.
                let mut recipients = Vec::new();
                src.value.split(";").for_each(|r| recipients.push(r.to_string()));
                Self::RecipientAddressing(recipients)
            }
            TYPE_ATTR => Self::Type(str::parse(src.value.as_str())?),
            SIZE_ATTR | ATTACHMENT_SIZE_ATTR => {
                let value =
                    src.value.parse::<u64>().map_err(|_| Error::invalid_data(&src.value))?;
                if attr_name == SIZE_ATTR {
                    Self::Size(value)
                } else
                /* attr_name == ATTACHMENT_SIZE_ATTR */
                {
                    Self::AttachmentSize(value)
                }
            }
            TEXT_ATTR => Self::Text(str_to_bool(&src.value)?),
            PRIORITY_ATTR => Self::Priority(str_to_bool(&src.value)?),
            READ_ATTR => Self::Read(str_to_bool(&src.value)?),
            SENT_ATTR => Self::Sent(str_to_bool(&src.value)?),
            PROTECTED_ATTR => Self::Protected(str_to_bool(&src.value)?),
            RECEPTION_STATUS_ATTR => Self::ReceiptionStatus(str::parse(src.value.as_str())?),
            _ => return Ok(None),
        };
        Ok(Some(attribute))
    }

    fn xml_attribute_name(&self) -> &'static str {
        match self {
            Self::Handle(_) => HANDLE_ATTR,
            Self::Subject(_) => SUBJECT_ATTR,
            Self::Datetime(_) => DATETIME_ATTR,
            Self::SenderName(_) => SENDER_NAME_ATTR,
            Self::SenderAddressing(_) => SENDER_ADDRESSING_ATTR,
            Self::ReplyToAddressing(_) => REPLYTO_ADDRESSING_ATTR,
            Self::RecipientName(_) => RECIPIENT_NAME_ATTR,
            Self::RecipientAddressing(_) => RECIPIENT_ADDRESSING_ATTR,
            Self::Type(_) => TYPE_ATTR,
            Self::Size(_) => SIZE_ATTR,
            Self::Text(_) => TEXT_ATTR,
            Self::ReceiptionStatus(_) => RECEPTION_STATUS_ATTR,
            Self::AttachmentSize(_) => ATTACHMENT_SIZE_ATTR,
            Self::Priority(_) => PRIORITY_ATTR,
            Self::Read(_) => READ_ATTR,
            Self::Sent(_) => SENT_ATTR,
            Self::Protected(_) => PROTECTED_ATTR,
        }
    }

    fn xml_attribute_value(&self) -> String {
        match self {
            Self::Handle(v) => hex::encode(v.to_be_bytes()),
            Self::Subject(v) => truncate_string(v, 256),
            Self::Datetime(v) => v.to_string(),
            Self::SenderName(v) => v.clone(),
            Self::SenderAddressing(v) => v.clone(),
            Self::ReplyToAddressing(v) => v.clone(),
            Self::RecipientName(v) => v.clone(),
            Self::RecipientAddressing(v) => v.join(";"),
            Self::Type(v) => v.to_string(),
            Self::Size(v) => v.to_string(),
            Self::Text(v)
            | Self::Priority(v)
            | Self::Read(v)
            | Self::Sent(v)
            | Self::Protected(v) => bool_to_string(*v),
            Self::ReceiptionStatus(v) => v.to_string(),
            Self::AttachmentSize(v) => v.to_string(),
        }
    }
}

impl TryFrom<&OwnedAttribute> for AttributeV1_0 {
    type Error = Error;

    fn try_from(src: &OwnedAttribute) -> Result<Self, Error> {
        Self::from_xml_attribute(src)?.ok_or_else(|| Error::invalid_data(&src.name.local_name))
    }
}

/// Additional information unique to messages-listing v1.1.
/// See MAP v1.4.2 section 3.1.6.2.
#[derive(Debug)]
pub enum AttributeV1_1 {
    DeliveryStatus(DeliveryStatus),
    ConversationId(u128),
    ConversationName(String),
    Direction(Direction),
    AttachmentMimeTypes(Vec<String>),
}

impl Hash for AttributeV1_1 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
    }
}

/// Note that partial equality for AttributeV1_1 indicates that two attributes
/// are of the same type, but not necessarily the same value.
impl PartialEq for AttributeV1_1 {
    fn eq(&self, other: &AttributeV1_1) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl Eq for AttributeV1_1 {}

impl AttributeV1_1 {
    /// Parses a known Messages-Listing v1.1 XML attribute, returning `Ok(None)` for unrecognized
    /// attribute names.
    fn from_xml_attribute(src: &OwnedAttribute) -> Result<Option<Self>, Error> {
        // See MAP v1.4.2 section 3.1.6.2 Messages-Listing Object.
        let attr = match src.name.local_name.as_str() {
            DELIVERY_STATUS_ATTR => Self::DeliveryStatus(str::parse(src.value.as_str())?),
            CONVERSATION_ID_ATTR => {
                let id = hex::decode(src.value.as_str()).map_err(|e| Error::invalid_data(e))?;
                if id.len() != 16 {
                    return Err(Error::invalid_data(&src.value));
                }
                let bytes: &[u8; 16] = id[..].try_into().unwrap();
                Self::ConversationId(u128::from_be_bytes(*bytes))
            }
            CONVERSATION_NAME_ATTR => Self::ConversationName(src.value.to_string()),
            DIRECTION_ATTR => Self::Direction(str::parse(src.value.as_str())?),
            ATTACHMENT_MIME_TYPES_ATTR => {
                // Mime type shall be separated by comma.
                let mut mime_types = Vec::new();
                src.value.split(",").for_each(|t| mime_types.push(t.to_string()));
                Self::AttachmentMimeTypes(mime_types)
            }
            _ => return Ok(None),
        };
        Ok(Some(attr))
    }

    fn xml_attribute_name(&self) -> &'static str {
        match self {
            Self::DeliveryStatus(_) => DELIVERY_STATUS_ATTR,
            Self::ConversationId(_) => CONVERSATION_ID_ATTR,
            Self::ConversationName(_) => CONVERSATION_NAME_ATTR,
            Self::Direction(_) => DIRECTION_ATTR,
            Self::AttachmentMimeTypes(_) => ATTACHMENT_MIME_TYPES_ATTR,
        }
    }

    fn xml_attribute_value(&self) -> String {
        match self {
            Self::DeliveryStatus(v) => v.to_string(),
            Self::ConversationId(v) => hex::encode_upper(v.to_be_bytes()),
            Self::ConversationName(v) => v.clone(),
            Self::Direction(v) => v.to_string(),
            Self::AttachmentMimeTypes(vals) => vals.join(","),
        }
    }
}

impl TryFrom<&OwnedAttribute> for AttributeV1_1 {
    type Error = Error;

    fn try_from(src: &OwnedAttribute) -> Result<Self, Error> {
        Self::from_xml_attribute(src)?.ok_or_else(|| Error::invalid_data(&src.name.local_name))
    }
}

#[derive(Debug, PartialEq)]
pub struct Message {
    version: MessagesListingVersion,
    attrs_v1_0: HashSet<AttributeV1_0>,
    attrs_v1_1: HashSet<AttributeV1_1>,
}

impl Message {
    /// Creates a new v1.0 message with the required `handle` attribute.
    pub fn v1_0(handle: u64) -> Self {
        Self {
            version: MessagesListingVersion::V1_0,
            attrs_v1_0: HashSet::from([AttributeV1_0::Handle(handle)]),
            attrs_v1_1: HashSet::new(),
        }
    }

    /// Creates a new v1.1 message with the required `handle` attribute.
    pub fn v1_1(handle: u64) -> Self {
        Self {
            version: MessagesListingVersion::V1_1,
            attrs_v1_0: HashSet::from([AttributeV1_0::Handle(handle)]),
            attrs_v1_1: HashSet::new(),
        }
    }

    /// Returns the listing format version of this message.
    pub fn version(&self) -> MessagesListingVersion {
        self.version
    }

    /// Returns the handle of this message.
    pub fn handle(&self) -> u64 {
        self.attrs_v1_0
            .get(&AttributeV1_0::Handle(0))
            .and_then(|a| match a {
                AttributeV1_0::Handle(h) => Some(*h),
                _ => None,
            })
            .expect("Message always contains a handle attribute")
    }

    /// Returns an iterator over the v1.0 attributes of this message.
    pub fn v1_0_attributes(&self) -> impl Iterator<Item = &AttributeV1_0> {
        self.attrs_v1_0.iter()
    }

    /// Returns an iterator over the v1.1 attributes of this message.
    pub fn v1_1_attributes(&self) -> impl Iterator<Item = &AttributeV1_1> {
        self.attrs_v1_1.iter()
    }

    /// Adds a v1.0 attribute to this message, returning an error if the attribute is disallowed
    /// for the message version or already present.
    pub fn try_add_v1_0_attribute(&mut self, attr: AttributeV1_0) -> Result<(), Error> {
        if self.version == MessagesListingVersion::V1_0
            && matches!(attr, AttributeV1_0::Type(MessageType::Im))
        {
            return Err(Error::invalid_data(MessageType::Im));
        }
        if self.attrs_v1_0.contains(&attr) {
            return Err(Error::DuplicateData(attr.xml_attribute_name().to_string()));
        }
        let _ = self.attrs_v1_0.insert(attr);
        Ok(())
    }

    /// Adds a v1.1 attribute to this message, returning an error if this is a v1.0 message or the
    /// attribute is already present.
    pub fn try_add_v1_1_attribute(&mut self, attr: AttributeV1_1) -> Result<(), Error> {
        if self.version != MessagesListingVersion::V1_1 {
            return Err(Error::invalid_data(self.version));
        }
        if self.attrs_v1_1.contains(&attr) {
            return Err(Error::DuplicateData(attr.xml_attribute_name().to_string()));
        }
        let _ = self.attrs_v1_1.insert(attr);
        Ok(())
    }

    fn write<W: std::io::Write>(&self, writer: &mut EventWriter<W>) -> Result<(), Error> {
        let mut builder = XmlWriteEvent::start_element(MESSAGE_ELEM);
        let attributes: Vec<(&str, String)> = self
            .attrs_v1_0
            .iter()
            .map(|a| (a.xml_attribute_name(), a.xml_attribute_value()))
            .chain(
                self.attrs_v1_1.iter().map(|a| (a.xml_attribute_name(), a.xml_attribute_value())),
            )
            .collect();
        for a in &attributes {
            builder = builder.attr(a.0, a.1.as_str());
        }
        writer.write(builder)?;
        Ok(writer.write(XmlWriteEvent::end_element())?)
    }

    fn validate(&self) -> Result<(), Error> {
        // Per MAP v1.4.2 Sections 3.1.6.1 and 5.5.4.4, ParameterMask may suppress DTD-required
        // attributes other than `handle`.
        if self.version == MessagesListingVersion::V1_0 {
            if let Some(AttributeV1_0::Type(MessageType::Im)) =
                self.attrs_v1_0.get(&AttributeV1_0::Type(MessageType::Im))
            {
                return Err(Error::invalid_data(MessageType::Im));
            }
            if !self.attrs_v1_1.is_empty() {
                return Err(Error::invalid_data(self.version));
            }
        }
        if !self.attrs_v1_0.contains(&AttributeV1_0::Handle(0)) {
            return Err(Error::MissingData(HANDLE_ATTR.to_string()));
        }
        Ok(())
    }

    fn insert_parsed_attr<'a, T: Eq + Hash>(
        set: &mut HashSet<T>,
        seen_attrs: &mut HashSet<&'a str>,
        attr_name: &'a str,
        parsed: Result<T, Error>,
    ) -> Result<(), Error> {
        if !seen_attrs.insert(attr_name) {
            return Err(Error::DuplicateData(attr_name.to_string()));
        }
        match parsed {
            Ok(attr) => {
                let _ = set.insert(attr);
            }
            Err(e) if attr_name == HANDLE_ATTR => return Err(e),
            Err(_) => warn!(attr = attr_name; "Ignoring unparsable MessagesListing attribute"),
        }
        Ok(())
    }
}

impl TryFrom<(XmlEvent, MessagesListingVersion)> for Message {
    type Error = Error;
    fn try_from(src: (XmlEvent, MessagesListingVersion)) -> Result<Self, Error> {
        let XmlEvent::StartElement { ref name, ref attributes, .. } = src.0 else {
            return Err(Error::InvalidData(format!("{:?}", src)));
        };
        if name.local_name.as_str() != MESSAGE_ELEM {
            return Err(Error::invalid_data(&name.local_name));
        }
        let mut seen_attrs: HashSet<&str> = HashSet::new();
        let mut attrs_v1_0 = HashSet::new();
        let mut attrs_v1_1 = HashSet::new();

        // Per MAP v1.4.2 Section 3.1.6, gracefully skip unknown attributes and unparsable
        // optional attribute values.
        for a in attributes {
            let attr_name = a.name.local_name.as_str();
            if let Some(parsed) = AttributeV1_0::from_xml_attribute(a).transpose() {
                Self::insert_parsed_attr(&mut attrs_v1_0, &mut seen_attrs, attr_name, parsed)?;
            } else if src.1 == MessagesListingVersion::V1_1 {
                if let Some(parsed) = AttributeV1_1::from_xml_attribute(a).transpose() {
                    Self::insert_parsed_attr(&mut attrs_v1_1, &mut seen_attrs, attr_name, parsed)?;
                }
            }
        }

        let msg = Message { version: src.1, attrs_v1_0, attrs_v1_1 };
        msg.validate()?;
        Ok(msg)
    }
}

enum ParsedXmlEvent {
    DocumentStart,
    MessagesListingElement,
    MessageElement(Message),
}

#[derive(Debug, PartialEq)]
pub struct MessagesListing {
    version: MessagesListingVersion,
    messages: Vec<Message>,
}

impl MessagesListing {
    /// Creates an empty messages listing with the given format version.
    pub fn new(version: MessagesListingVersion) -> MessagesListing {
        MessagesListing { version, messages: Vec::new() }
    }

    /// Returns the format version of this messages listing.
    pub fn version(&self) -> MessagesListingVersion {
        self.version
    }

    /// Returns the messages contained in this listing.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    fn validate_message(&self, message: &Message) -> Result<(), Error> {
        message.validate()?;
        if message.version() != self.version {
            return Err(Error::invalid_data(message.version()));
        }
        Ok(())
    }

    /// Adds a message to this listing after validating it and verifying its version matches.
    pub fn try_add_message(&mut self, message: Message) -> Result<(), Error> {
        self.validate_message(&message)?;
        self.messages.push(message);
        Ok(())
    }

    // Given the XML StartElement, checks whether or not it is a valid
    // `MAP-msg-listing` element.
    fn validate_messages_listing_element(
        element: XmlEvent,
    ) -> Result<MessagesListingVersion, Error> {
        let XmlEvent::StartElement { ref name, ref attributes, .. } = element else {
            return Err(Error::InvalidData(format!("{:?}", element)));
        };

        if name.local_name != MESSAGES_LISTING_ELEM {
            return Err(Error::invalid_data(&name.local_name));
        }

        let version_attr = &attributes
            .iter()
            .find(|a| a.name.local_name == VERSION_ATTR)
            .ok_or_else(|| Error::MissingData(VERSION_ATTR.to_string()))?
            .value;
        str::parse(version_attr.as_str())
    }
}

impl Parser for MessagesListing {
    type Error = Error;

    /// Parses MessagesListing from raw bytes of XML data.
    fn parse<R: std::io::prelude::Read>(buf: R) -> Result<Self, Self::Error> {
        let mut reader = ParserConfig::new()
            .ignore_comments(true)
            .whitespace_to_characters(true)
            .cdata_to_characters(true)
            .trim_whitespace(true)
            .create_reader(buf);
        let mut prev = Vec::new();

        // Process start of document.
        match reader.next() {
            Ok(XmlEvent::StartDocument { .. }) => {
                prev.push(ParsedXmlEvent::DocumentStart);
            }
            Ok(element) => return Err(Error::InvalidData(format!("{:?}", element))),
            Err(e) => return Err(Error::ReadXml(e)),
        };

        // Process start of messages listing element.
        let mut xml_event = reader.next()?;
        while matches!(xml_event, XmlEvent::Doctype { .. } | XmlEvent::Comment(_)) {
            xml_event = reader.next()?;
        }
        let version = MessagesListing::validate_messages_listing_element(xml_event)?;

        prev.push(ParsedXmlEvent::MessagesListingElement);
        let mut messages_listing = MessagesListing::new(version);

        // Process remaining elements.
        let mut finished_document = false;
        let mut finished_messages_listing = false;
        while !finished_document {
            // Could be a `msg` element or the end of `MAP-msg-listing`.
            let e = reader.next()?;
            let invalid_elem_err = Err(Error::InvalidData(format!("{:?}", e)));
            match e {
                XmlEvent::StartElement { ref name, .. } => {
                    if !matches!(prev.last(), Some(ParsedXmlEvent::MessagesListingElement)) {
                        return invalid_elem_err;
                    }
                    match name.local_name.as_str() {
                        MESSAGE_ELEM => prev.push(ParsedXmlEvent::MessageElement(
                            (e, messages_listing.version).try_into()?,
                        )),
                        _ => return invalid_elem_err,
                    };
                }
                XmlEvent::EndElement { ref name } => {
                    let Some(parsed_elem) = prev.pop() else {
                        return invalid_elem_err;
                    };
                    match name.local_name.as_str() {
                        MESSAGES_LISTING_ELEM => {
                            let ParsedXmlEvent::MessagesListingElement = parsed_elem else {
                                return Err(Error::MissingData(format!(
                                    "closing {MESSAGES_LISTING_ELEM}"
                                )));
                            };
                            finished_messages_listing = true;
                        }
                        MESSAGE_ELEM => {
                            let ParsedXmlEvent::MessageElement(m) = parsed_elem else {
                                return Err(Error::MissingData(format!("closing {MESSAGE_ELEM}")));
                            };
                            messages_listing.messages.push(m);
                        }
                        _ => return invalid_elem_err,
                    };
                }
                XmlEvent::EndDocument => {
                    if !finished_messages_listing {
                        return Err(Error::MissingData(format!("closing {MESSAGES_LISTING_ELEM}")));
                    }
                    finished_document = true;
                }
                XmlEvent::Doctype { .. } | XmlEvent::Comment(_) => {}
                _ => return invalid_elem_err,
            }
        }
        Ok(messages_listing)
    }
}

impl Builder for MessagesListing {
    type Error = Error;

    // Returns the document type of the raw bytes of data.
    fn mime_type(&self) -> String {
        "application/xml".to_string()
    }

    /// Builds self into raw bytes of the specific Document Type.
    fn build<W: std::io::Write>(&self, buf: W) -> Result<(), Self::Error> {
        // Validate each message against the listing version before writing.
        self.messages.iter().try_for_each(|m| self.validate_message(m))?;

        let mut w = EmitterConfig::new()
            .write_document_declaration(true)
            .perform_indent(true)
            .create_writer(buf);

        // Begin `MAP-msg-listing` element.
        let version = self.version.to_string();
        let messages_listing = XmlWriteEvent::start_element(MESSAGES_LISTING_ELEM)
            .attr(VERSION_ATTR, version.as_str());
        w.write(messages_listing)?;

        // Write each msg element.
        self.messages.iter().try_for_each(|m| m.write(&mut w))?;
        // End `MAP-msg-listing` element.
        Ok(w.write(XmlWriteEvent::end_element())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use chrono::{FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};
    use std::fs;
    use std::io::Cursor;

    fn make_v1_0_message(handle: u64, attrs: impl IntoIterator<Item = AttributeV1_0>) -> Message {
        let mut msg = Message::v1_0(handle);
        for attr in attrs {
            msg.try_add_v1_0_attribute(attr).expect("valid v1.0 attr");
        }
        msg
    }

    fn make_v1_1_message(
        handle: u64,
        attrs_v1_0: impl IntoIterator<Item = AttributeV1_0>,
        attrs_v1_1: impl IntoIterator<Item = AttributeV1_1>,
    ) -> Message {
        let mut msg = Message::v1_1(handle);
        for attr in attrs_v1_0 {
            msg.try_add_v1_0_attribute(attr).expect("valid v1.0 attr");
        }
        for attr in attrs_v1_1 {
            msg.try_add_v1_1_attribute(attr).expect("valid v1.1 attr");
        }
        msg
    }

    #[fuchsia::test]
    fn safe_truncate_string() {
        const TEST_STR: &str = "Löwe 老虎 Léopard";

        // Case 1. string is less than or equal to max length.
        let res = truncate_string(&TEST_STR.to_string(), 200);
        assert_eq!(TEST_STR.to_string(), res);

        // Case 2. string is greater than the max length, but the max length is on the char boundary.
        let res = truncate_string(&TEST_STR.to_string(), 6);
        assert_eq!("Löwe ", res);
        assert_eq!(6, res.len());

        // Case 3. string is greater than max length, max length is not on the char boundary.
        let res = truncate_string(&TEST_STR.to_string(), 8);
        assert_eq!("Löwe ", res); // truncated to cloest char boundary from desired length.
        assert_eq!(6, res.len());
    }

    #[fuchsia::test]
    fn parse_empty_messages_listing_success() {
        const V1_0_TEST_FILE: &str = "/pkg/data/sample_messages_listing_v1_0_1.xml";
        let bytes = fs::read(V1_0_TEST_FILE).expect("should be ok");
        let messages_listing = MessagesListing::parse(Cursor::new(bytes)).expect("should be ok");
        assert_eq!(messages_listing, MessagesListing::new(MessagesListingVersion::V1_0));

        const V1_1_TEST_FILE: &str = "/pkg/data/sample_messages_listing_v1_1_1.xml";
        let bytes = fs::read(V1_1_TEST_FILE).expect("should be ok");
        let messages_listing = MessagesListing::parse(Cursor::new(bytes)).expect("should be ok");
        assert_eq!(messages_listing, MessagesListing::new(MessagesListingVersion::V1_1));
    }

    #[fuchsia::test]
    fn parse_messages_listing_success() {
        const V1_0_TEST_FILE: &str = "/pkg/data/sample_messages_listing_v1_0_2.xml";
        let bytes = fs::read(V1_0_TEST_FILE).expect("should be ok");
        let messages_listing = MessagesListing::parse(Cursor::new(bytes)).expect("should be ok");
        assert_eq!(messages_listing.version, MessagesListingVersion::V1_0);
        assert_eq!(messages_listing.messages.len(), 4);
        assert_eq!(
            messages_listing.messages[0],
            make_v1_0_message(
                0x20000100001u64,
                [
                    AttributeV1_0::Subject("Hello".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2007, 12, 13).unwrap(),
                        NaiveTime::from_hms_opt(13, 05, 10).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Jamie".to_string()),
                    AttributeV1_0::SenderAddressing("+1-987-6543210".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["+1-0123-456789".to_string()]),
                    AttributeV1_0::Type(MessageType::SmsGsm),
                    AttributeV1_0::Size(256u64),
                    AttributeV1_0::AttachmentSize(0u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(true),
                    AttributeV1_0::Sent(false),
                    AttributeV1_0::Protected(false),
                ]
            )
        );
        assert_eq!(
            messages_listing.messages[1],
            make_v1_0_message(
                0x20000100002u64,
                [
                    AttributeV1_0::Subject("Guten Tag".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2007, 12, 14).unwrap(),
                        NaiveTime::from_hms_opt(09, 22, 00).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Dmitri".to_string()),
                    AttributeV1_0::SenderAddressing("8765432109".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["+49-9012-345678".to_string()]),
                    AttributeV1_0::Type(MessageType::SmsGsm),
                    AttributeV1_0::Size(512u64),
                    AttributeV1_0::AttachmentSize(3000u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(false),
                    AttributeV1_0::Sent(true),
                    AttributeV1_0::Protected(false),
                ]
            )
        );
        assert_eq!(
            messages_listing.messages[2],
            make_v1_0_message(
                0x20000100003u64,
                [
                    AttributeV1_0::Subject("Ohayougozaimasu".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2007, 12, 15).unwrap(),
                        NaiveTime::from_hms_opt(13, 43, 26).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Andy".to_string()),
                    AttributeV1_0::SenderAddressing("+49-7654-321098".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["+49-89-01234567".to_string()]),
                    AttributeV1_0::Type(MessageType::SmsGsm),
                    AttributeV1_0::Size(256u64),
                    AttributeV1_0::AttachmentSize(0u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(true),
                    AttributeV1_0::Sent(false),
                    AttributeV1_0::Protected(false),
                ]
            )
        );
        assert_eq!(
            messages_listing.messages[3],
            make_v1_0_message(
                0x20000100000u64,
                [
                    AttributeV1_0::Subject("Bonjour".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2007, 12, 15).unwrap(),
                        NaiveTime::from_hms_opt(17, 12, 04).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Marc".to_string()),
                    AttributeV1_0::SenderAddressing("marc@carworkinggroup.bluetooth".to_string()),
                    AttributeV1_0::RecipientAddressing(vec![
                        "burch@carworkinggroup.bluetoot7".to_string()
                    ]),
                    AttributeV1_0::Type(MessageType::Email),
                    AttributeV1_0::Size(1032u64),
                    AttributeV1_0::AttachmentSize(0u64),
                    AttributeV1_0::Priority(true),
                    AttributeV1_0::Read(true),
                    AttributeV1_0::Sent(false),
                    AttributeV1_0::Protected(true),
                ]
            )
        );

        const V1_1_TEST_FILE: &str = "/pkg/data/sample_messages_listing_v1_1_2.xml";
        let bytes = fs::read(V1_1_TEST_FILE).expect("should be ok");
        let messages_listing = MessagesListing::parse(Cursor::new(bytes)).expect("should be ok");
        assert_eq!(messages_listing.version, MessagesListingVersion::V1_1);
        assert_eq!(messages_listing.messages.len(), 2);
        assert_eq!(
            messages_listing.messages[0],
            make_v1_1_message(
                0x20000100001u64,
                [
                    AttributeV1_0::Subject("Welcome Clara Nicole".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2014, 07, 06).unwrap(),
                        NaiveTime::from_hms_opt(09, 50, 00).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Max".to_string()),
                    AttributeV1_0::SenderAddressing("4924689753@s.whateverapp.net".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["".to_string()]),
                    AttributeV1_0::Type(MessageType::Im),
                    AttributeV1_0::Size(256u64),
                    AttributeV1_0::AttachmentSize(0u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(false),
                    AttributeV1_0::Sent(false),
                    AttributeV1_0::Protected(false),
                ],
                [
                    AttributeV1_1::ConversationId(0xE1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4),
                    AttributeV1_1::Direction(Direction::Incoming),
                ],
            )
        );
        assert_eq!(
            messages_listing.messages[1],
            make_v1_1_message(
                0x20000100002u64,
                [
                    AttributeV1_0::Subject("What’s the progress Max?".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2014, 07, 05).unwrap(),
                        NaiveTime::from_hms_opt(09, 22, 00).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Jonas".to_string()),
                    AttributeV1_0::SenderAddressing("4913579864@s.whateverapp.net".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["".to_string()]),
                    AttributeV1_0::Type(MessageType::Im),
                    AttributeV1_0::Size(512u64),
                    AttributeV1_0::AttachmentSize(8671724u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(true),
                    AttributeV1_0::Sent(true),
                    AttributeV1_0::Protected(false),
                ],
                [
                    AttributeV1_1::ConversationId(0xE1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4),
                    AttributeV1_1::Direction(Direction::Incoming),
                    AttributeV1_1::AttachmentMimeTypes(vec!["video/mpeg".to_string()]),
                ],
            )
        );
    }

    #[fuchsia::test]
    fn parse_messages_listing_fail() {
        let bad_sample_xml_files =
            vec!["/pkg/data/bad_sample.xml", "/pkg/data/bad_sample_messages_listing_v1_0_2.xml"];

        bad_sample_xml_files.iter().for_each(|f| {
            let bytes = fs::read(f).expect("should be ok");
            let _ = MessagesListing::parse(Cursor::new(bytes)).expect_err("should have failed");
        });
    }

    #[fuchsia::test]
    fn build_empty_messages_listing_success() {
        // v1.0.
        let empty_messages_listing = MessagesListing::new(MessagesListingVersion::V1_0);
        let mut buf = Vec::new();
        assert_eq!(empty_messages_listing.mime_type(), "application/xml");
        empty_messages_listing.build(&mut buf).expect("should be ok");
        assert_eq!(
            empty_messages_listing,
            MessagesListing::parse(Cursor::new(buf)).expect("should be ok")
        );

        // v1.1.
        let empty_messages_listing = MessagesListing::new(MessagesListingVersion::V1_1);
        let mut buf = Vec::new();
        assert_eq!(empty_messages_listing.mime_type(), "application/xml");
        empty_messages_listing.build(&mut buf).expect("should be ok");
        assert_eq!(
            empty_messages_listing,
            MessagesListing::parse(Cursor::new(buf)).expect("should be ok")
        );
    }

    #[fuchsia::test]
    fn build_messages_listing_success() {
        // v1.0.
        let mut messages_listing = MessagesListing::new(MessagesListingVersion::V1_0);
        messages_listing
            .try_add_message(make_v1_0_message(
                0x20000100001u64,
                [
                    AttributeV1_0::Subject("Hello".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2007, 12, 13).unwrap(),
                        NaiveTime::from_hms_opt(13, 05, 10).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Jamie".to_string()),
                    AttributeV1_0::SenderAddressing("+1-987-6543210".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["+1-0123-456789".to_string()]),
                    AttributeV1_0::Type(MessageType::SmsGsm),
                    AttributeV1_0::Size(256u64),
                    AttributeV1_0::AttachmentSize(0u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(true),
                    AttributeV1_0::Sent(false),
                    AttributeV1_0::Protected(false),
                ],
            ))
            .expect("valid v1.0 message");
        let mut buf = Vec::new();
        assert_eq!(messages_listing.mime_type(), "application/xml");
        messages_listing.build(&mut buf).expect("should have succeeded");
        assert_eq!(
            messages_listing,
            MessagesListing::parse(Cursor::new(buf)).expect("should be valid xml")
        );

        // v1.1.
        let mut messages_listing = MessagesListing::new(MessagesListingVersion::V1_1);
        messages_listing
            .try_add_message(make_v1_1_message(
                0x20000100001u64,
                [
                    AttributeV1_0::Subject("Welcome Clara Nicole".to_string()),
                    AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                        NaiveDate::from_ymd_opt(2014, 07, 06).unwrap(),
                        NaiveTime::from_hms_opt(09, 50, 00).unwrap(),
                    ))),
                    AttributeV1_0::SenderName("Max".to_string()),
                    AttributeV1_0::SenderAddressing("4924689753@s.whateverapp.net".to_string()),
                    AttributeV1_0::RecipientAddressing(vec!["".to_string()]),
                    AttributeV1_0::Type(MessageType::Im),
                    AttributeV1_0::Size(256u64),
                    AttributeV1_0::AttachmentSize(0u64),
                    AttributeV1_0::Priority(false),
                    AttributeV1_0::Read(false),
                    AttributeV1_0::Sent(false),
                    AttributeV1_0::Protected(false),
                ],
                [
                    AttributeV1_1::ConversationId(0xE1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4),
                    AttributeV1_1::Direction(Direction::Incoming),
                ],
            ))
            .expect("valid v1.1 message");
        let mut buf = Vec::new();
        assert_eq!(messages_listing.mime_type(), "application/xml");
        messages_listing.build(&mut buf).expect("should be ok");
        assert_eq!(
            messages_listing,
            MessagesListing::parse(Cursor::new(buf)).expect("should be ok")
        );
    }

    #[fuchsia::test]
    fn build_messages_listing_fail() {
        // Inconsistent message versions.
        let messages_listing = MessagesListing {
            version: MessagesListingVersion::V1_0,
            messages: vec![
                make_v1_0_message(
                    0x20000100001u64,
                    [
                        AttributeV1_0::Subject("Hello".to_string()),
                        AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(2007, 12, 13).unwrap(),
                            NaiveTime::from_hms_opt(13, 05, 10).unwrap(),
                        ))),
                        AttributeV1_0::SenderName("Jamie".to_string()),
                        AttributeV1_0::SenderAddressing("+1-987-6543210".to_string()),
                        AttributeV1_0::RecipientAddressing(vec!["+1-0123-456789".to_string()]),
                        AttributeV1_0::Type(MessageType::SmsGsm),
                        AttributeV1_0::Size(256u64),
                        AttributeV1_0::AttachmentSize(0u64),
                        AttributeV1_0::Priority(false),
                        AttributeV1_0::Read(true),
                        AttributeV1_0::Sent(false),
                        AttributeV1_0::Protected(false),
                    ],
                ),
                make_v1_1_message(
                    0x20000100001u64,
                    [
                        AttributeV1_0::Subject("Welcome Clara Nicole".to_string()),
                        AttributeV1_0::Datetime(MapTimestamp::Local(NaiveDateTime::new(
                            NaiveDate::from_ymd_opt(2014, 07, 06).unwrap(),
                            NaiveTime::from_hms_opt(09, 50, 00).unwrap(),
                        ))),
                        AttributeV1_0::SenderName("Max".to_string()),
                        AttributeV1_0::SenderAddressing("4924689753@s.whateverapp.net".to_string()),
                        AttributeV1_0::RecipientAddressing(vec!["".to_string()]),
                        AttributeV1_0::Type(MessageType::Im),
                        AttributeV1_0::Size(256u64),
                        AttributeV1_0::AttachmentSize(0u64),
                        AttributeV1_0::Priority(false),
                        AttributeV1_0::Read(false),
                        AttributeV1_0::Sent(false),
                        AttributeV1_0::Protected(false),
                    ],
                    [
                        AttributeV1_1::ConversationId(0xE1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4),
                        AttributeV1_1::Direction(Direction::Incoming),
                    ],
                ),
            ],
        };
        let mut buf = Vec::new();
        assert_eq!(messages_listing.mime_type(), "application/xml");
        let _ = messages_listing.build(&mut buf).expect_err("should have failed");
    }

    #[fuchsia::test]
    fn parse_and_build_messages_listing_with_local_datetime() {
        let expected = MapTimestamp::Local(
            NaiveDate::from_ymd_opt(2014, 7, 6).unwrap().and_hms_opt(9, 50, 0).unwrap(),
        );

        let v1_1_xml = r#"<MAP-msg-listing version="1.1">
            <msg handle="1" subject="A" datetime="20140706T095000" recipient_addressing="" type="IM" size="10" conversation_id="E1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4" direction="incoming"/>
        </MAP-msg-listing>"#;
        let v1_1_listing =
            MessagesListing::parse(Cursor::new(v1_1_xml)).expect("valid v1.1 listing");
        let v1_1_msg = &v1_1_listing.messages()[0];
        assert_eq!(v1_1_msg.version(), MessagesListingVersion::V1_1);
        assert!(
            v1_1_msg
                .v1_0_attributes()
                .any(|a| matches!(a, AttributeV1_0::Datetime(dt) if *dt == expected))
        );
        let mut v1_1_buf = Vec::new();
        v1_1_listing.build(&mut v1_1_buf).expect("v1.1 build should succeed");
        assert!(
            String::from_utf8(v1_1_buf.clone()).unwrap().contains("datetime=\"20140706T095000\"")
        );
        assert_eq!(
            MessagesListing::parse(Cursor::new(v1_1_buf)).expect("v1.1 reparse should succeed"),
            v1_1_listing
        );

        let v1_0_xml = r#"<MAP-msg-listing version="1.0">
            <msg handle="1" subject="A" datetime="20140706T095000" recipient_addressing="+123" type="SMS_GSM" size="10"/>
        </MAP-msg-listing>"#;
        let v1_0_listing =
            MessagesListing::parse(Cursor::new(v1_0_xml)).expect("valid v1.0 listing");
        let v1_0_msg = &v1_0_listing.messages()[0];
        assert_eq!(v1_0_msg.version(), MessagesListingVersion::V1_0);
        assert!(
            v1_0_msg
                .v1_0_attributes()
                .any(|a| matches!(a, AttributeV1_0::Datetime(dt) if *dt == expected))
        );
        let mut v1_0_buf = Vec::new();
        v1_0_listing.build(&mut v1_0_buf).expect("v1.0 build should succeed");
        assert!(
            String::from_utf8(v1_0_buf.clone()).unwrap().contains("datetime=\"20140706T095000\"")
        );
        assert_eq!(
            MessagesListing::parse(Cursor::new(v1_0_buf)).expect("v1.0 reparse should succeed"),
            v1_0_listing
        );
    }

    #[fuchsia::test]
    fn parse_and_build_messages_listing_with_utc_offset_datetime() {
        let xml = r#"<MAP-msg-listing version="1.1">
            <msg handle="1" subject="A" datetime="20140706T095000+0530" recipient_addressing="" type="IM" size="10" conversation_id="E1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4" direction="incoming"/>
            <msg handle="2" subject="B" datetime="20140705T092200-0800" recipient_addressing="" type="IM" size="20" conversation_id="E1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4" direction="incoming"/>
        </MAP-msg-listing>"#;

        let listing = MessagesListing::parse(Cursor::new(xml)).expect("valid listing");
        assert_eq!(listing.messages.len(), 2);

        let extract_datetime = |msg: &Message| {
            msg.v1_0_attributes().find_map(|a| match a {
                AttributeV1_0::Datetime(dt) => Some(*dt),
                _ => None,
            })
        };

        let expected_first = MapTimestamp::Offset(
            NaiveDate::from_ymd_opt(2014, 7, 6)
                .unwrap()
                .and_hms_opt(9, 50, 0)
                .unwrap()
                .and_local_timezone(FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap())
                .unwrap(),
        );
        let expected_second = MapTimestamp::Offset(
            NaiveDate::from_ymd_opt(2014, 7, 5)
                .unwrap()
                .and_hms_opt(9, 22, 0)
                .unwrap()
                .and_local_timezone(FixedOffset::west_opt(8 * 3600).unwrap())
                .unwrap(),
        );

        assert_eq!(extract_datetime(&listing.messages[0]), Some(expected_first));
        assert_eq!(extract_datetime(&listing.messages[1]), Some(expected_second));

        let mut buf = Vec::new();
        listing.build(&mut buf).expect("build should succeed");
        let built_xml = String::from_utf8(buf.clone()).expect("valid utf8");
        assert!(built_xml.contains("datetime=\"20140706T095000+0530\""));
        assert!(built_xml.contains("datetime=\"20140705T092200-0800\""));

        let reparsed = MessagesListing::parse(Cursor::new(buf)).expect("reparse should succeed");
        assert_eq!(extract_datetime(&reparsed.messages[0]), Some(expected_first));
        assert_eq!(extract_datetime(&reparsed.messages[1]), Some(expected_second));

        let v1_0_xml = r#"<MAP-msg-listing version="1.0">
            <msg handle="1" subject="A" datetime="20140706T095000+0530" recipient_addressing="+123" type="SMS_GSM" size="10"/>
        </MAP-msg-listing>"#;
        let v1_0_listing =
            MessagesListing::parse(Cursor::new(v1_0_xml)).expect("valid v1.0 listing");
        let msg = &v1_0_listing.messages()[0];
        assert_eq!(msg.version(), MessagesListingVersion::V1_0);
        assert!(
            msg.v1_0_attributes()
                .any(|a| matches!(a, AttributeV1_0::Datetime(dt) if *dt == expected_first))
        );
        let mut v1_0_buf = Vec::new();
        v1_0_listing.build(&mut v1_0_buf).expect("v1.0 build should succeed");
        assert!(String::from_utf8(v1_0_buf).unwrap().contains("datetime=\"20140706T095000+0530\""));
    }

    #[test]
    fn parse_parameter_mask_filtered_messages() {
        let v1_0_handle_only =
            r#"<MAP-msg-listing version="1.0"><msg handle="1"/></MAP-msg-listing>"#;
        let parsed = MessagesListing::parse(Cursor::new(v1_0_handle_only))
            .expect("handle-only v1.0 listing should succeed");
        assert_eq!(parsed.messages().len(), 1);
        let msg = &parsed.messages()[0];
        assert_eq!(msg.version(), MessagesListingVersion::V1_0);
        assert_eq!(msg.handle(), 1);
        assert_eq!(msg.v1_0_attributes().count(), 1);
        assert_eq!(msg.v1_1_attributes().count(), 0);

        let v1_1_missing_direction = r#"<MAP-msg-listing version="1.1">
            <msg handle="20000100001" subject="A" datetime="20140706T095000" recipient_addressing="" type="IM" size="256" conversation_id="E1E2E3E4F1F2F3F4A1A2A3A4B1B2B3B4"/>
        </MAP-msg-listing>"#;
        let parsed = MessagesListing::parse(Cursor::new(v1_1_missing_direction))
            .expect("ParameterMask-filtered v1.1 listing should succeed");
        assert_eq!(parsed.messages().len(), 1);
    }

    #[test]
    fn parse_ignores_unknown_attributes_and_unparsable_optional_values() {
        let v1_0_xml = r#"<MAP-msg-listing version="1.0">
            <msg handle="1" thisisrandom="ignored" direction="outgoing" datetime="20140706T095000Z" size="not_a_num" type="UNKNOWN"/>
        </MAP-msg-listing>"#;
        let parsed_v1_0 = MessagesListing::parse(Cursor::new(v1_0_xml))
            .expect("unknown and unparsable optional attrs should be ignored in v1.0");
        let msg_v1_0 = &parsed_v1_0.messages()[0];
        assert_eq!(msg_v1_0.version(), MessagesListingVersion::V1_0);
        assert_eq!(msg_v1_0.handle(), 1);
        assert_eq!(msg_v1_0.v1_0_attributes().count(), 1);

        let v1_1_xml = r#"<MAP-msg-listing version="1.1">
            <msg handle="2" subject="Ok" unknown_attr="ignored" datetime="bad" conversation_id="short" direction="sideways"/>
        </MAP-msg-listing>"#;
        let parsed_v1_1 = MessagesListing::parse(Cursor::new(v1_1_xml))
            .expect("unknown and unparsable optional attrs should be ignored in v1.1");
        let msg_v1_1 = &parsed_v1_1.messages()[0];
        assert_eq!(msg_v1_1.version(), MessagesListingVersion::V1_1);
        assert_eq!(msg_v1_1.handle(), 2);
        assert_eq!(msg_v1_1.v1_0_attributes().count(), 2);
        assert!(msg_v1_1.v1_0_attributes().any(|a| matches!(a, AttributeV1_0::Handle(2))));
        assert!(
            msg_v1_1.v1_0_attributes().any(|a| matches!(a, AttributeV1_0::Subject(s) if s == "Ok"))
        );
        assert_eq!(msg_v1_1.v1_1_attributes().count(), 0);

        let unknown = OwnedAttribute::new(xml::name::OwnedName::local("unknown"), "v".to_string());
        let _ = AttributeV1_0::try_from(&unknown).expect_err("TryFrom rejects unknown v1.0 attr");
        let _ = AttributeV1_1::try_from(&unknown).expect_err("TryFrom rejects unknown v1.1 attr");
    }

    #[test]
    fn parse_rejects_nested_and_trailing_elements_and_duplicate_attrs() {
        let nested_xml = r#"<MAP-msg-listing version="1.0"><msg handle="1"><msg handle="2"/></msg></MAP-msg-listing>"#;
        assert!(matches!(
            MessagesListing::parse(Cursor::new(nested_xml)),
            Err(Error::InvalidData(_))
        ));

        let trailing_xml = r#"<MAP-msg-listing version="1.0"><msg handle="1"/></MAP-msg-listing><msg handle="2"/>"#;
        let _ = MessagesListing::parse(Cursor::new(trailing_xml))
            .expect_err("trailing element after closing tag should fail");

        let make_msg_event = |attrs: Vec<(&str, &str)>| XmlEvent::StartElement {
            name: xml::name::OwnedName::local(MESSAGE_ELEM),
            attributes: attrs
                .into_iter()
                .map(|(k, v)| OwnedAttribute::new(xml::name::OwnedName::local(k), v.to_string()))
                .collect(),
            namespace: xml::namespace::Namespace::empty(),
        };

        let dup_v1_0 =
            make_msg_event(vec![(HANDLE_ATTR, "1"), (SIZE_ATTR, "bad"), (SIZE_ATTR, "10")]);
        assert!(matches!(
            Message::try_from((dup_v1_0, MessagesListingVersion::V1_0)),
            Err(Error::DuplicateData(ref attr)) if attr == SIZE_ATTR
        ));

        let dup_v1_1 = make_msg_event(vec![
            (HANDLE_ATTR, "1"),
            (DIRECTION_ATTR, "bad"),
            (DIRECTION_ATTR, "incoming"),
        ]);
        assert!(matches!(
            Message::try_from((dup_v1_1, MessagesListingVersion::V1_1)),
            Err(Error::DuplicateData(ref attr)) if attr == DIRECTION_ATTR
        ));
    }

    #[test]
    fn validate_and_build_version_checks() {
        let v1_0_im =
            r#"<MAP-msg-listing version="1.0"><msg handle="1" type="IM"/></MAP-msg-listing>"#;
        let _ = MessagesListing::parse(Cursor::new(v1_0_im))
            .expect_err("type=IM must be rejected in v1.0");

        let built_v1_0_im = MessagesListing {
            version: MessagesListingVersion::V1_0,
            messages: vec![Message {
                version: MessagesListingVersion::V1_0,
                attrs_v1_0: HashSet::from([
                    AttributeV1_0::Handle(1),
                    AttributeV1_0::Type(MessageType::Im),
                ]),
                attrs_v1_1: HashSet::new(),
            }],
        };
        let mut buf = Vec::new();
        let _ = built_v1_0_im.build(&mut buf).expect_err("v1.0 build must reject type=IM");
        assert!(buf.is_empty());

        let mismatched_v1_0 = MessagesListing {
            version: MessagesListingVersion::V1_0,
            messages: vec![make_v1_1_message(
                1,
                [],
                [AttributeV1_1::Direction(Direction::Incoming)],
            )],
        };
        let _ = mismatched_v1_0.build(&mut buf).expect_err("v1.0 listing must reject v1.1 message");
        assert!(buf.is_empty());

        let mismatched_v1_1 = MessagesListing {
            version: MessagesListingVersion::V1_1,
            messages: vec![Message::v1_0(1)],
        };
        let _ = mismatched_v1_1.build(&mut buf).expect_err("v1.1 listing must reject v1.0 message");
        assert!(buf.is_empty());

        // Unparsable `handle` must fail parsing rather than being ignored.
        let bad_handle =
            r#"<MAP-msg-listing version="1.0"><msg handle="not_hex"/></MAP-msg-listing>"#;
        let _ = MessagesListing::parse(Cursor::new(bad_handle))
            .expect_err("unparsable handle must be rejected");

        // Missing `handle` must fail parsing in v1.1 and building with MissingData.
        let missing_v1_1_handle =
            r#"<MAP-msg-listing version="1.1"><msg subject="No handle"/></MAP-msg-listing>"#;
        assert!(matches!(
            MessagesListing::parse(Cursor::new(missing_v1_1_handle)),
            Err(Error::MissingData(ref attr)) if attr == HANDLE_ATTR
        ));

        let missing_build_handle = MessagesListing {
            version: MessagesListingVersion::V1_1,
            messages: vec![Message {
                version: MessagesListingVersion::V1_1,
                attrs_v1_0: HashSet::from([AttributeV1_0::Subject("No handle".to_string())]),
                attrs_v1_1: HashSet::new(),
            }],
        };
        assert!(matches!(
            missing_build_handle.build(&mut buf),
            Err(Error::MissingData(ref attr)) if attr == HANDLE_ATTR
        ));
        assert!(buf.is_empty());
    }

    #[test]
    fn public_message_and_listing_api() {
        // Test Message::v1_0 construction and attribute insertion/validation.
        let mut msg_v1_0 = Message::v1_0(0x10);
        assert_eq!(msg_v1_0.version(), MessagesListingVersion::V1_0);
        assert_eq!(msg_v1_0.handle(), 0x10);

        msg_v1_0
            .try_add_v1_0_attribute(AttributeV1_0::Subject("Original".to_string()))
            .expect("first subject should succeed");
        assert!(matches!(
            msg_v1_0.try_add_v1_0_attribute(AttributeV1_0::Subject("Duplicate".to_string())),
            Err(Error::DuplicateData(ref attr)) if attr == SUBJECT_ATTR
        ));
        // Existing subject must not be overwritten on duplicate rejection.
        assert!(
            msg_v1_0
                .v1_0_attributes()
                .any(|a| matches!(a, AttributeV1_0::Subject(s) if s == "Original"))
        );
        // Handle was already added at construction, so adding another handle must fail without
        // overwriting the existing handle.
        assert!(matches!(
            msg_v1_0.try_add_v1_0_attribute(AttributeV1_0::Handle(0x20)),
            Err(Error::DuplicateData(ref attr)) if attr == HANDLE_ATTR
        ));
        assert_eq!(msg_v1_0.handle(), 0x10);

        let _ = msg_v1_0
            .try_add_v1_0_attribute(AttributeV1_0::Type(MessageType::Im))
            .expect_err("v1.0 message must reject MessageType::Im");
        let _ = msg_v1_0
            .try_add_v1_1_attribute(AttributeV1_1::Direction(Direction::Incoming))
            .expect_err("v1.0 message must reject v1.1 attributes");

        // Test Message::v1_1 construction, attribute insertion, and MessagesListing builder API.
        let mut msg_v1_1 = Message::v1_1(0x20);
        assert_eq!(msg_v1_1.version(), MessagesListingVersion::V1_1);
        assert_eq!(msg_v1_1.handle(), 0x20);
        msg_v1_1
            .try_add_v1_0_attribute(AttributeV1_0::Type(MessageType::Im))
            .expect("v1.1 message allows MessageType::Im");
        msg_v1_1
            .try_add_v1_1_attribute(AttributeV1_1::Direction(Direction::Outgoing))
            .expect("first direction should succeed");
        assert!(matches!(
            msg_v1_1.try_add_v1_1_attribute(AttributeV1_1::Direction(Direction::Incoming)),
            Err(Error::DuplicateData(ref attr)) if attr == DIRECTION_ATTR
        ));
        assert!(
            msg_v1_1
                .v1_1_attributes()
                .any(|a| matches!(a, AttributeV1_1::Direction(Direction::Outgoing)))
        );

        let mut listing = MessagesListing::new(MessagesListingVersion::V1_1);
        assert_eq!(listing.version(), MessagesListingVersion::V1_1);
        assert!(listing.messages().is_empty());
        let _ =
            listing.try_add_message(msg_v1_0).expect_err("v1.1 listing must reject v1.0 message");
        listing.try_add_message(msg_v1_1).expect("v1.1 message should succeed");
        assert_eq!(listing.messages().len(), 1);

        let mut buf = Vec::new();
        listing.build(&mut buf).expect("build should succeed");
        let reparsed = MessagesListing::parse(Cursor::new(buf)).expect("reparse should succeed");
        assert_eq!(reparsed.version(), MessagesListingVersion::V1_1);
        assert_eq!(reparsed.messages().len(), 1);
        let parsed_msg = &reparsed.messages()[0];
        assert_eq!(parsed_msg.handle(), 0x20);
        assert!(
            parsed_msg.v1_0_attributes().any(|a| matches!(a, AttributeV1_0::Type(MessageType::Im)))
        );
        assert!(
            parsed_msg
                .v1_1_attributes()
                .any(|a| matches!(a, AttributeV1_1::Direction(Direction::Outgoing)))
        );
    }
}

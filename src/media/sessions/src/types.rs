// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Validated types for the `fuchsia.media.sessions2` FIDL library.
//!
//! All wrappers enforce strict FIDL table field coverage (`#[fidl_table_strict]`) so new table
//! fields fail to compile rather than being silently dropped, and [`ValidPlayerStatus`] and
//! [`ValidPlayerInfoDelta`] provide flat Inspect recording helpers matching `mediasession`'s
//! selectors.

use fidl_fuchsia_media_common::{AudioRenderUsage, AudioRenderUsage2, Metadata, TimelineFunction};
use fidl_fuchsia_media_sessions2_common::{
    ContentType, Error, ImageSizeVariant, InterruptionBehavior, MediaImage, MediaImageType,
    PlayerCapabilities, PlayerCapabilityFlags, PlayerInfoDelta, PlayerRegistration, PlayerState,
    PlayerStatus, RepeatMode,
};
use fidl_table_validation::{ValidFidlTable, Validate};
use fuchsia_inspect as inspect;

/// Default audio render usage for a [`ValidPlayerRegistration`] when `usage2` is omitted.
pub const DEFAULT_PLAYER_USAGE: AudioRenderUsage2 = AudioRenderUsage2::Media;

/// A validated representation of [`PlayerRegistration`].
///
/// Requires `domain` to be present and defaults `usage2` to [`DEFAULT_PLAYER_USAGE`] when omitted.
#[derive(Debug, Clone, ValidFidlTable, PartialEq)]
#[fidl_table_src(PlayerRegistration)]
#[fidl_table_strict]
pub struct ValidPlayerRegistration {
    /// Domain identifying the ecosystem in which the session takes place.
    pub domain: String,
    /// Deprecated audio render usage, retained for backward compatibility.
    #[fidl_field_type(optional)]
    pub usage: Option<AudioRenderUsage>,
    /// Audio render usage of the player's output.
    #[fidl_field_with_default(DEFAULT_PLAYER_USAGE)]
    pub usage2: AudioRenderUsage2,
}

/// A validated representation of [`PlayerStatus`].
///
/// Converting from [`PlayerStatus`] requires `player_state`, `repeat_mode`,
/// `shuffle_on`, and `content_type` to be present, and defaults `is_live` to
/// `false` when omitted.
#[derive(Debug, Clone, ValidFidlTable, PartialEq)]
#[fidl_table_src(PlayerStatus)]
#[fidl_table_strict]
pub struct ValidPlayerStatus {
    /// Total duration of the playing media in nanoseconds, if known.
    #[fidl_field_type(optional)]
    pub duration: Option<i64>,
    /// Whether the playing media is a live stream.
    #[fidl_field_type(default = false)]
    pub is_live: bool,
    /// Current playback state of the player.
    pub player_state: PlayerState,
    /// Timeline function mapping monotonic time to media playback position.
    #[fidl_field_type(optional)]
    pub timeline_function: Option<TimelineFunction>,
    /// Current repeat mode of the player.
    pub repeat_mode: RepeatMode,
    /// Whether shuffle playback is enabled.
    pub shuffle_on: bool,
    /// Type of content playing back.
    pub content_type: ContentType,
    /// Error encountered by the player, if any.
    #[fidl_field_type(optional)]
    pub error: Option<Error>,
}

impl ValidPlayerStatus {
    /// Records the player status fields as flat Inspect properties on `node`.
    ///
    /// Appends properties via `node.record_*` without clearing existing entries, so callers
    /// reusing an existing `inspect::Node` should call `clear_recorded()` first rather than
    /// expecting in-place replacement.
    ///
    /// Optional fields (`duration`, `timeline_function`, and `error`) are
    /// omitted when `None`. `timeline_function` is recorded as a debug-formatted
    /// string property rather than a child node so the Inspect schema matches
    /// existing `mediasession` selectors.
    pub fn record_inspect(&self, node: &inspect::Node) {
        let Self {
            duration,
            is_live,
            player_state,
            timeline_function,
            repeat_mode,
            shuffle_on,
            content_type,
            error,
        } = self;
        if let Some(duration) = duration {
            node.record_int("duration", *duration);
        }
        node.record_bool("is_live", *is_live);
        node.record_string("player_state", format!("{player_state:?}"));
        if let Some(timeline_function) = timeline_function {
            node.record_string("timeline_function", format!("{timeline_function:?}"));
        }
        node.record_string("repeat_mode", format!("{repeat_mode:?}"));
        node.record_bool("shuffle_on", *shuffle_on);
        node.record_string("content_type", format!("{content_type:?}"));
        if let Some(error) = error {
            node.record_string("error", format!("{error:?}"));
        }
    }
}

/// A validated representation of [`PlayerCapabilities`].
///
/// Converting from [`PlayerCapabilities`] requires `flags` to be present.
#[derive(Debug, Clone, ValidFidlTable, PartialEq)]
#[fidl_table_src(PlayerCapabilities)]
#[fidl_table_strict]
pub struct ValidPlayerCapabilities {
    /// Capabilities supported by the player.
    pub flags: PlayerCapabilityFlags,
}

/// Logical validation error for [`ValidMediaImage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaImageError {
    /// The `sizes` vector was empty.
    NoSizesEnumerated,
}

impl std::fmt::Display for MediaImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSizesEnumerated => write!(f, "MediaImage sizes vector must not be empty"),
        }
    }
}

impl std::error::Error for MediaImageError {}

/// Validator ensuring a [`ValidMediaImage`] advertises at least one size variant.
#[derive(Debug)]
pub struct MediaImageValidator;

impl Validate<ValidMediaImage> for MediaImageValidator {
    type Error = MediaImageError;
    fn validate(candidate: &ValidMediaImage) -> Result<(), Self::Error> {
        if candidate.sizes.is_empty() {
            return Err(MediaImageError::NoSizesEnumerated);
        }
        Ok(())
    }
}

/// A validated representation of [`MediaImage`].
///
/// Rejects images whose `sizes` list is empty.
#[derive(Debug, Clone, ValidFidlTable, PartialEq)]
#[fidl_table_src(MediaImage)]
#[fidl_table_validator(MediaImageValidator)]
#[fidl_table_strict]
pub struct ValidMediaImage {
    /// Category of the image (artwork or source icon).
    pub image_type: MediaImageType,
    /// Non-empty list of available image variants.
    pub sizes: Vec<ImageSizeVariant>,
}

/// A validated representation of [`PlayerInfoDelta`].
///
/// All fields are optional during conversion from [`PlayerInfoDelta`].
#[derive(Default, Debug, Clone, ValidFidlTable, PartialEq)]
#[fidl_table_src(PlayerInfoDelta)]
#[fidl_table_strict]
pub struct ValidPlayerInfoDelta {
    /// Whether the entry point for the media is on the local device.
    #[fidl_field_type(optional)]
    pub local: Option<bool>,
    /// Current validated status of the player.
    #[fidl_field_type(optional)]
    pub player_status: Option<ValidPlayerStatus>,
    /// Metadata describing the playing media.
    #[fidl_field_type(optional)]
    pub metadata: Option<Metadata>,
    /// Images associated with the playing media.
    #[fidl_field_type(optional)]
    pub media_images: Option<Vec<ValidMediaImage>>,
    /// Capabilities supported by the player.
    #[fidl_field_type(optional)]
    pub player_capabilities: Option<ValidPlayerCapabilities>,
    /// Behavior enforced on the player when interrupted.
    #[fidl_field_type(optional)]
    pub interruption_behavior: Option<InterruptionBehavior>,
}

impl ValidPlayerInfoDelta {
    /// Updates this delta with a newer delta, overwriting now-out-of-date information.
    pub fn apply(self, delta: ValidPlayerInfoDelta) -> Self {
        Self {
            local: delta.local.or(self.local),
            player_status: delta.player_status.or(self.player_status),
            metadata: delta.metadata.or(self.metadata),
            media_images: delta.media_images.or(self.media_images),
            player_capabilities: delta.player_capabilities.or(self.player_capabilities),
            interruption_behavior: delta.interruption_behavior.or(self.interruption_behavior),
        }
    }

    /// Returns whether the state represented by this delta is active.
    pub fn is_active(&self) -> Option<bool> {
        self.player_status.as_ref().map(|status| status.player_state == PlayerState::Playing)
    }

    /// Records the populated delta fields as flat Inspect properties on `node`.
    ///
    /// Appends properties via `node.record_*` without clearing existing entries, so callers
    /// reusing an existing `inspect::Node` should call `clear_recorded()` first rather than
    /// expecting in-place replacement.
    ///
    /// Nested fields are flattened or debug-formatted to preserve existing
    /// `mediasession` Inspect selectors.
    pub fn record_inspect(&self, node: &inspect::Node) {
        let Self {
            local,
            player_status,
            metadata,
            media_images,
            player_capabilities,
            interruption_behavior,
        } = self;
        if let Some(local) = local {
            node.record_bool("local", *local);
        }
        if let Some(player_status) = player_status {
            player_status.record_inspect(node);
        }
        if let Some(metadata) = metadata {
            node.record_string("metadata", format!("{metadata:#?}"));
        }
        if let Some(media_images) = media_images {
            node.record_string("media_images", format!("{media_images:#?}"));
        }
        if let Some(player_capabilities) = player_capabilities {
            node.record_string("player_capabilities", format!("{player_capabilities:?}"));
        }
        if let Some(interruption_behavior) = interruption_behavior {
            node.record_string("interruption_behavior", format!("{interruption_behavior:?}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use diagnostics_assertions::assert_data_tree;
    use fidl_fuchsia_media_common::Property;
    use inspect::Inspector;

    #[fuchsia::test]
    fn player_registration_defaults_usage2_to_media() {
        let fidl_reg = PlayerRegistration {
            domain: Some("domain://example".to_string()),
            ..Default::default()
        };
        let valid = ValidPlayerRegistration::try_from(fidl_reg).expect("valid registration");
        assert_eq!(
            valid,
            ValidPlayerRegistration {
                domain: "domain://example".to_string(),
                usage: None,
                usage2: AudioRenderUsage2::Media,
            }
        );

        let missing = ValidPlayerRegistration::try_from(PlayerRegistration::default());
        assert_matches!(
            missing,
            Err(PlayerRegistrationValidationError::MissingField(
                PlayerRegistrationMissingFieldError::Domain
            ))
        );
    }

    #[fuchsia::test]
    fn player_registration_explicit_usage_and_round_trip() {
        let fidl_reg = PlayerRegistration {
            domain: Some("domain://explicit".to_string()),
            usage: Some(AudioRenderUsage::Communication),
            usage2: Some(AudioRenderUsage2::Communication),
            ..Default::default()
        };
        let valid =
            ValidPlayerRegistration::try_from(fidl_reg.clone()).expect("valid registration");
        assert_eq!(
            valid,
            ValidPlayerRegistration {
                domain: "domain://explicit".to_string(),
                usage: Some(AudioRenderUsage::Communication),
                usage2: AudioRenderUsage2::Communication,
            }
        );
        let round_trip: PlayerRegistration = valid.into();
        assert_eq!(round_trip, fidl_reg);

        let defaulted_usage2 = ValidPlayerRegistration::try_from(PlayerRegistration {
            domain: Some("domain://legacy".to_string()),
            usage: Some(AudioRenderUsage::SystemAgent),
            usage2: None,
            ..Default::default()
        })
        .expect("valid legacy registration");
        assert_eq!(defaulted_usage2.usage, Some(AudioRenderUsage::SystemAgent));
        assert_eq!(defaulted_usage2.usage2, DEFAULT_PLAYER_USAGE);
        let defaulted_round_trip: PlayerRegistration = defaulted_usage2.into();
        assert_eq!(
            defaulted_round_trip,
            PlayerRegistration {
                domain: Some("domain://legacy".to_string()),
                usage: Some(AudioRenderUsage::SystemAgent),
                usage2: Some(DEFAULT_PLAYER_USAGE),
                ..Default::default()
            }
        );
    }

    #[fuchsia::test]
    fn player_capabilities_round_trip_and_missing_flags() {
        let flags = PlayerCapabilityFlags::PLAY | PlayerCapabilityFlags::PAUSE;
        let fidl_caps = PlayerCapabilities { flags: Some(flags), ..Default::default() };
        let valid = ValidPlayerCapabilities::try_from(fidl_caps.clone()).expect("valid caps");
        assert_eq!(valid.flags, flags);
        assert_eq!(PlayerCapabilities::from(valid), fidl_caps);

        let missing = ValidPlayerCapabilities::try_from(PlayerCapabilities::default());
        assert_matches!(
            missing,
            Err(PlayerCapabilitiesValidationError::MissingField(
                PlayerCapabilitiesMissingFieldError::Flags
            ))
        );
    }

    #[fuchsia::test]
    fn media_image_validates_non_empty_sizes() {
        let empty = MediaImage {
            image_type: Some(MediaImageType::Artwork),
            sizes: Some(vec![]),
            ..Default::default()
        };
        assert_matches!(
            ValidMediaImage::try_from(empty),
            Err(MediaImageValidationError::Logical(MediaImageError::NoSizesEnumerated))
        );

        let valid_fidl = MediaImage {
            image_type: Some(MediaImageType::SourceIcon),
            sizes: Some(vec![ImageSizeVariant {
                url: "https://example.com/icon.png".to_string(),
                width: 64,
                height: 64,
            }]),
            ..Default::default()
        };
        let valid = ValidMediaImage::try_from(valid_fidl.clone()).expect("valid media image");
        assert_eq!(MediaImage::from(valid), valid_fidl);
    }

    #[fuchsia::test]
    fn media_image_missing_required_fields_fails() {
        let sample_sizes = vec![ImageSizeVariant {
            url: "https://example.com/icon.png".to_string(),
            width: 64,
            height: 64,
        }];
        assert_matches!(
            ValidMediaImage::try_from(MediaImage {
                image_type: None,
                sizes: Some(sample_sizes),
                ..Default::default()
            }),
            Err(MediaImageValidationError::MissingField(MediaImageMissingFieldError::ImageType))
        );
        assert_matches!(
            ValidMediaImage::try_from(MediaImage {
                image_type: Some(MediaImageType::Artwork),
                sizes: None,
                ..Default::default()
            }),
            Err(MediaImageValidationError::MissingField(MediaImageMissingFieldError::Sizes))
        );
    }

    #[fuchsia::test]
    fn player_status_try_from_defaults_is_live_to_false() {
        let fidl_status = PlayerStatus {
            player_state: Some(PlayerState::Playing),
            repeat_mode: Some(RepeatMode::Off),
            shuffle_on: Some(false),
            content_type: Some(ContentType::Audio),
            ..Default::default()
        };

        let valid = ValidPlayerStatus::try_from(fidl_status).expect("valid player status");
        assert_eq!(
            valid,
            ValidPlayerStatus {
                duration: None,
                is_live: false,
                player_state: PlayerState::Playing,
                timeline_function: None,
                repeat_mode: RepeatMode::Off,
                shuffle_on: false,
                content_type: ContentType::Audio,
                error: None,
            }
        );

        let round_trip: PlayerStatus = valid.into();
        assert_eq!(
            round_trip,
            PlayerStatus {
                duration: None,
                is_live: Some(false),
                player_state: Some(PlayerState::Playing),
                timeline_function: None,
                repeat_mode: Some(RepeatMode::Off),
                shuffle_on: Some(false),
                content_type: Some(ContentType::Audio),
                error: None,
                ..Default::default()
            }
        );
    }

    #[fuchsia::test]
    fn player_status_try_from_round_trip_all_fields() {
        let timeline = TimelineFunction {
            subject_time: 10,
            reference_time: 20,
            subject_delta: 1,
            reference_delta: 2,
        };
        let fidl_status = PlayerStatus {
            duration: Some(5000),
            is_live: Some(true),
            player_state: Some(PlayerState::Paused),
            timeline_function: Some(timeline),
            repeat_mode: Some(RepeatMode::Single),
            shuffle_on: Some(true),
            content_type: Some(ContentType::Music),
            error: Some(Error::Other),
            ..Default::default()
        };

        let valid = ValidPlayerStatus::try_from(fidl_status.clone()).expect("valid player status");
        assert_eq!(PlayerStatus::from(valid), fidl_status);
    }

    #[fuchsia::test]
    fn player_status_try_from_missing_required_fields_fails() {
        let base = PlayerStatus {
            player_state: Some(PlayerState::Idle),
            repeat_mode: Some(RepeatMode::Off),
            shuffle_on: Some(false),
            content_type: Some(ContentType::Other),
            ..Default::default()
        };

        assert_matches!(
            ValidPlayerStatus::try_from(PlayerStatus { player_state: None, ..base.clone() }),
            Err(PlayerStatusValidationError::MissingField(
                PlayerStatusMissingFieldError::PlayerState
            ))
        );
        assert_matches!(
            ValidPlayerStatus::try_from(PlayerStatus { repeat_mode: None, ..base.clone() }),
            Err(PlayerStatusValidationError::MissingField(
                PlayerStatusMissingFieldError::RepeatMode
            ))
        );
        assert_matches!(
            ValidPlayerStatus::try_from(PlayerStatus { shuffle_on: None, ..base.clone() }),
            Err(PlayerStatusValidationError::MissingField(
                PlayerStatusMissingFieldError::ShuffleOn
            ))
        );
        assert_matches!(
            ValidPlayerStatus::try_from(PlayerStatus { content_type: None, ..base }),
            Err(PlayerStatusValidationError::MissingField(
                PlayerStatusMissingFieldError::ContentType
            ))
        );
    }

    #[fuchsia::test]
    async fn player_status_record_inspect_minimal() {
        let inspector = Inspector::default();
        let status = ValidPlayerStatus {
            duration: None,
            is_live: false,
            player_state: PlayerState::Idle,
            timeline_function: None,
            repeat_mode: RepeatMode::Off,
            shuffle_on: false,
            content_type: ContentType::Audio,
            error: None,
        };

        let node = inspector.root().create_child("state");
        status.record_inspect(&node);

        assert_data_tree!(inspector, root: {
            state: {
                is_live: false,
                player_state: "Idle",
                repeat_mode: "Off",
                shuffle_on: false,
                content_type: "Audio",
            }
        });
    }

    #[fuchsia::test]
    async fn player_status_record_inspect_full() {
        let inspector = Inspector::default();
        let timeline = TimelineFunction {
            subject_time: 1_000_000_000,
            reference_time: 7000,
            subject_delta: 1,
            reference_delta: 1,
        };
        let status = ValidPlayerStatus {
            duration: Some(237_000_000_000),
            is_live: true,
            player_state: PlayerState::Playing,
            timeline_function: Some(timeline),
            repeat_mode: RepeatMode::Single,
            shuffle_on: true,
            content_type: ContentType::Music,
            error: Some(Error::Other),
        };

        let node = inspector.root().create_child("state");
        status.record_inspect(&node);

        assert_data_tree!(inspector, root: {
            state: {
                duration: 237_000_000_000i64,
                is_live: true,
                player_state: "Playing",
                timeline_function: format!("{timeline:?}"),
                repeat_mode: "Single",
                shuffle_on: true,
                content_type: "Music",
                error: "Other",
            }
        });
    }

    #[fuchsia::test]
    fn player_info_delta_try_from_round_trip_and_invalid_nested() {
        let empty = ValidPlayerInfoDelta::try_from(PlayerInfoDelta::default())
            .expect("empty delta is valid");
        assert_eq!(empty, ValidPlayerInfoDelta::default());
        let empty_fidl: PlayerInfoDelta = empty.into();
        assert_eq!(empty_fidl, PlayerInfoDelta::default());

        let populated_fidl = PlayerInfoDelta {
            local: Some(true),
            player_status: Some(PlayerStatus {
                duration: Some(1234),
                is_live: Some(false),
                player_state: Some(PlayerState::Playing),
                timeline_function: None,
                repeat_mode: Some(RepeatMode::Group),
                shuffle_on: Some(true),
                content_type: Some(ContentType::Music),
                error: None,
                ..Default::default()
            }),
            metadata: Some(Metadata {
                properties: vec![Property {
                    label: "title".to_string(),
                    value: "Track".to_string(),
                }],
            }),
            media_images: Some(vec![MediaImage {
                image_type: Some(MediaImageType::Artwork),
                sizes: Some(vec![ImageSizeVariant {
                    url: "https://example.com/art.png".to_string(),
                    width: 64,
                    height: 64,
                }]),
                ..Default::default()
            }]),
            player_capabilities: Some(PlayerCapabilities {
                flags: Some(PlayerCapabilityFlags::PLAY),
                ..Default::default()
            }),
            interruption_behavior: Some(InterruptionBehavior::Pause),
            ..Default::default()
        };
        let valid = ValidPlayerInfoDelta::try_from(populated_fidl.clone())
            .expect("populated delta is valid");
        let round_trip: PlayerInfoDelta = valid.into();
        assert_eq!(round_trip, populated_fidl);

        let invalid_status = ValidPlayerInfoDelta::try_from(PlayerInfoDelta {
            player_status: Some(PlayerStatus::default()),
            ..Default::default()
        });
        assert_matches!(invalid_status, Err(PlayerInfoDeltaValidationError::InvalidField(_)));

        let invalid_images = ValidPlayerInfoDelta::try_from(PlayerInfoDelta {
            media_images: Some(vec![MediaImage {
                image_type: Some(MediaImageType::Artwork),
                sizes: Some(vec![]),
                ..Default::default()
            }]),
            ..Default::default()
        });
        assert_matches!(invalid_images, Err(PlayerInfoDeltaValidationError::InvalidField(_)));
    }

    #[fuchsia::test]
    fn player_info_delta_apply_and_is_active() {
        let empty = ValidPlayerInfoDelta::default();
        assert_eq!(empty.is_active(), None);

        let playing = ValidPlayerStatus {
            duration: None,
            is_live: false,
            player_state: PlayerState::Playing,
            timeline_function: None,
            repeat_mode: RepeatMode::Off,
            shuffle_on: false,
            content_type: ContentType::Audio,
            error: None,
        };
        let paused = ValidPlayerStatus { player_state: PlayerState::Paused, ..playing.clone() };
        let base_metadata = Metadata {
            properties: vec![Property { label: "title".to_string(), value: "Old".to_string() }],
        };
        let updated_metadata = Metadata {
            properties: vec![Property { label: "title".to_string(), value: "New".to_string() }],
        };
        let base_images = vec![ValidMediaImage {
            image_type: MediaImageType::Artwork,
            sizes: vec![ImageSizeVariant {
                url: "https://example.com/old.png".to_string(),
                width: 64,
                height: 64,
            }],
        }];
        let updated_images = vec![ValidMediaImage {
            image_type: MediaImageType::SourceIcon,
            sizes: vec![ImageSizeVariant {
                url: "https://example.com/new.png".to_string(),
                width: 128,
                height: 128,
            }],
        }];

        let merged = ValidPlayerInfoDelta {
            local: Some(true),
            player_status: Some(playing),
            metadata: Some(base_metadata),
            media_images: Some(base_images),
            interruption_behavior: Some(InterruptionBehavior::Pause),
            ..Default::default()
        }
        .apply(ValidPlayerInfoDelta {
            player_status: Some(paused.clone()),
            metadata: Some(updated_metadata.clone()),
            media_images: Some(updated_images.clone()),
            player_capabilities: Some(ValidPlayerCapabilities {
                flags: PlayerCapabilityFlags::PLAY,
            }),
            ..Default::default()
        });

        assert_eq!(merged.local, Some(true));
        assert_eq!(merged.player_status.as_ref(), Some(&paused));
        assert_eq!(merged.metadata.as_ref(), Some(&updated_metadata));
        assert_eq!(merged.media_images.as_ref(), Some(&updated_images));
        assert_eq!(merged.interruption_behavior, Some(InterruptionBehavior::Pause));
        assert_eq!(
            merged.player_capabilities,
            Some(ValidPlayerCapabilities { flags: PlayerCapabilityFlags::PLAY })
        );
        assert_eq!(merged.is_active(), Some(false));

        let active = merged.apply(ValidPlayerInfoDelta {
            player_status: Some(ValidPlayerStatus { player_state: PlayerState::Playing, ..paused }),
            ..Default::default()
        });
        assert_eq!(active.metadata, Some(updated_metadata));
        assert_eq!(active.media_images, Some(updated_images));
        assert_eq!(active.is_active(), Some(true));
    }

    #[fuchsia::test]
    async fn player_info_delta_record_inspect_empty_and_full() {
        let inspector = Inspector::default();
        let empty_node = inspector.root().create_child("empty");
        ValidPlayerInfoDelta::default().record_inspect(&empty_node);

        let timeline = TimelineFunction {
            subject_time: 100,
            reference_time: 200,
            subject_delta: 1,
            reference_delta: 1,
        };
        let metadata = Metadata {
            properties: vec![Property { label: "title".to_string(), value: "Song".to_string() }],
        };
        let media_images = vec![ValidMediaImage {
            image_type: MediaImageType::Artwork,
            sizes: vec![ImageSizeVariant {
                url: "https://example.com/art.png".to_string(),
                width: 128,
                height: 128,
            }],
        }];
        let caps = ValidPlayerCapabilities {
            flags: PlayerCapabilityFlags::PLAY | PlayerCapabilityFlags::PAUSE,
        };
        let full = ValidPlayerInfoDelta {
            local: Some(true),
            player_status: Some(ValidPlayerStatus {
                duration: Some(5000),
                is_live: false,
                player_state: PlayerState::Playing,
                timeline_function: Some(timeline),
                repeat_mode: RepeatMode::Off,
                shuffle_on: false,
                content_type: ContentType::Music,
                error: None,
            }),
            metadata: Some(metadata.clone()),
            media_images: Some(media_images.clone()),
            player_capabilities: Some(caps.clone()),
            interruption_behavior: Some(InterruptionBehavior::Pause),
        };
        let full_node = inspector.root().create_child("full");
        full.record_inspect(&full_node);

        assert_data_tree!(inspector, root: {
            empty: {},
            full: {
                local: true,
                duration: 5000i64,
                is_live: false,
                player_state: "Playing",
                timeline_function: format!("{timeline:?}"),
                repeat_mode: "Off",
                shuffle_on: false,
                content_type: "Music",
                metadata: format!("{metadata:#?}"),
                media_images: format!("{media_images:#?}"),
                player_capabilities: format!("{caps:?}"),
                interruption_behavior: "Pause",
            },
        });
    }
}

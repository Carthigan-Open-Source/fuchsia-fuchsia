// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hashes video frames.

use async_trait::async_trait;
use fidl_fuchsia_images2 as images2;
use hex::encode;
use mundane::hash::{Digest, Hasher, Sha256};
use std::convert::*;
use std::fmt;
use stream_processor_test::{ExpectedDigest, FatalError, Output, OutputPacket, OutputValidator};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    DataTooSmallToBeFrame { expected_size: usize, actual_size: usize },
    FormatDetailsNotUncompressedVideo,
    MissingImageFormatField(&'static str),
    InconsistentFormatDimensions,
    FormatHasNonZeroDisplayOrigin,
    FrameSizeOverflow,
    UnsupportedPixelFormat(images2::PixelFormat),
    FormatHasNoPlane { plane_requested: usize, planes_in_format: usize },
}

impl fmt::Display for Error {
    fn fmt(&self, w: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self, w)
    }
}

struct Frame<'a> {
    data: &'a [u8],
    format: images2::ImageFormat,
}

fn display_dimensions(format: &images2::ImageFormat) -> Result<(u32, u32), Error> {
    let size = format.size.as_ref().ok_or(Error::MissingImageFormatField("size"))?;
    if let Some(rect) = &format.display_rect {
        if rect.x != 0 || rect.y != 0 {
            return Err(Error::FormatHasNonZeroDisplayOrigin);
        }
        Ok((rect.width, rect.height))
    } else if let Some(valid) = &format.valid_size {
        Ok((valid.width, valid.height))
    } else {
        Ok((size.width, size.height))
    }
}

trait Subsample420 {
    const CHROMA_SUBSAMPLE_RATIO: usize = 2;

    fn frame_size(format: &images2::ImageFormat) -> Result<usize, Error> {
        // For 4:2:0 YUV, the UV data is 1/2 the size of the Y data,
        // so the size of the frame is 3/2 the size of the Y plane.
        let bytes_per_row =
            *format.bytes_per_row.as_ref().ok_or(Error::MissingImageFormatField("bytes_per_row"))?
                as usize;
        let size = format.size.as_ref().ok_or(Error::MissingImageFormatField("size"))?;
        let coded_width = size.width as usize;
        let coded_height = size.height as usize;
        let (display_width, display_height) = display_dimensions(format)?;
        let display_width = display_width as usize;
        let display_height = display_height as usize;
        if bytes_per_row < Self::CHROMA_SUBSAMPLE_RATIO
            || coded_width == 0
            || coded_height == 0
            || coded_width > bytes_per_row
            || display_width == 0
            || display_height == 0
            || display_width > coded_width
            || display_height > coded_height
        {
            return Err(Error::InconsistentFormatDimensions);
        }
        bytes_per_row
            .checked_mul(coded_height)
            .and_then(|y| y.checked_mul(3))
            .map(|n| n / 2)
            .ok_or(Error::FrameSizeOverflow)
    }
}

struct Yv12Frame<'a> {
    frame: Frame<'a>,
}

impl<'a> Subsample420 for Yv12Frame<'a> {}

impl<'a> Yv12Frame<'a> {
    /// Returns an iterator over the display data in Yv12 format.
    fn yv12_iter(&self) -> impl Iterator<Item = u8> + 'a {
        let luminance_plane_stride = *self.frame.format.bytes_per_row.as_ref().unwrap() as usize;
        let (display_width, display_height) =
            display_dimensions(&self.frame.format).expect("validated by TryFrom");
        let luminance_plane_display_width = display_width as usize;
        let luminance_plane_display_height = display_height as usize;
        let luminance = self
            .frame
            .data
            .chunks(luminance_plane_stride)
            .take(luminance_plane_display_height)
            .flat_map(move |row| row.iter().take(luminance_plane_display_width));

        let luminance_plane_coded_size =
            luminance_plane_stride * self.frame.format.size.as_ref().unwrap().height as usize;
        let chroma_plane_display_height =
            luminance_plane_display_height / Self::CHROMA_SUBSAMPLE_RATIO;
        let chroma_plane_display_width =
            luminance_plane_display_width / Self::CHROMA_SUBSAMPLE_RATIO;

        // V rows followed by U rows.
        let chroma_rows = self.frame.data[luminance_plane_coded_size..]
            .chunks(luminance_plane_stride / Self::CHROMA_SUBSAMPLE_RATIO);

        let chroma_v = chroma_rows
            .clone()
            .take(chroma_plane_display_height)
            .flat_map(move |row| row.iter().take(chroma_plane_display_width));

        let chroma_plane_coded_height =
            self.frame.format.size.as_ref().unwrap().height as usize / Self::CHROMA_SUBSAMPLE_RATIO;
        let chroma_u = chroma_rows
            .clone()
            .skip(chroma_plane_coded_height)
            .take(chroma_plane_display_height)
            .flat_map(move |row| row.iter().take(chroma_plane_display_width));

        luminance.chain(chroma_v).chain(chroma_u).cloned()
    }
}

impl<'a> TryFrom<Frame<'a>> for Yv12Frame<'a> {
    type Error = Error;
    fn try_from(frame: Frame<'a>) -> Result<Self, Self::Error> {
        let expected_size = Self::frame_size(&frame.format)?;
        if frame.data.len() < expected_size {
            return Err(Error::DataTooSmallToBeFrame {
                actual_size: frame.data.len(),
                expected_size,
            });
        }

        Ok(Yv12Frame { frame })
    }
}

struct Nv12Frame<'a> {
    frame: Frame<'a>,
}

impl<'a> Subsample420 for Nv12Frame<'a> {}

impl<'a> Nv12Frame<'a> {
    /// Returns an iterator over the display data in Yv12 format.
    fn yv12_iter(&self) -> impl Iterator<Item = u8> + 'a {
        let rows =
            self.frame.data.chunks(*self.frame.format.bytes_per_row.as_ref().unwrap() as usize);
        let (display_width, display_height) =
            display_dimensions(&self.frame.format).expect("validated by TryFrom");
        let row_length = display_width as usize;
        let luminance_row_count = display_height as usize;
        let chroma_row_count = luminance_row_count / Self::CHROMA_SUBSAMPLE_RATIO;

        let luminance =
            rows.clone().take(luminance_row_count).flat_map(move |row| row.iter().take(row_length));
        let chroma_rows = rows
            .skip(self.frame.format.size.as_ref().unwrap().height as usize)
            .take(chroma_row_count);
        let chroma_u =
            chroma_rows.clone().flat_map(move |row| row.iter().take(row_length).step_by(2));
        let chroma_v =
            chroma_rows.flat_map(move |row| row.iter().take(row_length).skip(1).step_by(2));

        luminance.chain(chroma_v).chain(chroma_u).cloned()
    }
}

impl<'a> TryFrom<Frame<'a>> for Nv12Frame<'a> {
    type Error = Error;
    fn try_from(frame: Frame<'a>) -> Result<Self, Self::Error> {
        let expected_size = Self::frame_size(&frame.format)?;
        if frame.data.len() < expected_size {
            return Err(Error::DataTooSmallToBeFrame {
                actual_size: frame.data.len(),
                expected_size,
            });
        }

        Ok(Nv12Frame { frame })
    }
}

fn packet_display_data<'a>(
    src: &'a OutputPacket,
) -> Result<Box<dyn Iterator<Item = u8> + 'a>, Error> {
    let format = src
        .format
        .format_details
        .image_format
        .clone()
        .ok_or(Error::FormatDetailsNotUncompressedVideo)?;

    let pixel_format =
        *format.pixel_format.as_ref().ok_or(Error::MissingImageFormatField("pixel_format"))?;
    Ok(match pixel_format {
        images2::PixelFormat::Yv12 => {
            Box::new(Yv12Frame::try_from(Frame { data: src.data.as_slice(), format })?.yv12_iter())
        }
        images2::PixelFormat::Nv12 => {
            Box::new(Nv12Frame::try_from(Frame { data: src.data.as_slice(), format })?.yv12_iter())
        }
        _ => Err(Error::UnsupportedPixelFormat(pixel_format))?,
    })
}

pub struct VideoFrameHasher {
    pub expected_digest: ExpectedDigest,
}

#[async_trait(?Send)]
impl OutputValidator for VideoFrameHasher {
    async fn validate(&self, output: &[Output]) -> Result<(), anyhow::Error> {
        let mut hasher = Sha256::default();
        let mut frame_ordinal = 0;

        if let Some(per_frame_bytes) = &self.expected_digest.per_frame_bytes {
            let packet_count = output
                .iter()
                .filter(|item| {
                    if let Output::Packet(_packet) = item {
                        return true;
                    }
                    false
                })
                .count();
            if per_frame_bytes.len() != packet_count {
                return Err(FatalError(format!(
                    "per_frame_bytes.len() != output.len() - {} vs {}",
                    per_frame_bytes.len(),
                    output.len()
                ))
                .into());
            }
        }

        output
            .iter()
            .map(|output| {
                if let Output::Packet(packet) = output {
                    packet_display_data(packet)?.for_each(|b| hasher.update(&[b]));
                    let tmp_hasher = hasher.clone();
                    let frame_digest = tmp_hasher.finish().bytes();
                    if let Some(per_frame_bytes) = &self.expected_digest.per_frame_bytes {
                        if per_frame_bytes[frame_ordinal] != frame_digest {
                            return Err(FatalError(format!(
                                "frame_ordinal {} digest mismatch - expected {}; got {}",
                                frame_ordinal,
                                encode(per_frame_bytes[frame_ordinal]),
                                encode(frame_digest)
                            ))
                            .into());
                        }
                    }

                    frame_ordinal += 1;
                }
                Ok(())
            })
            .collect::<Result<(), anyhow::Error>>()?;

        let digest = hasher.finish().bytes();
        if self.expected_digest.bytes != digest {
            return Err(FatalError(format!(
                "Expected {}; got {}",
                self.expected_digest,
                encode(digest)
            ))
            .into());
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fidl_fuchsia_images2::{self as fimages2, *};
    use fidl_fuchsia_math::{RectU, SizeU};
    use fidl_fuchsia_media::FormatDetails;
    use fuchsia_stream_processors::{ValidPacket, ValidPacketHeader};
    use rand::prelude::*;
    use std::rc::Rc;
    use stream_processor_test::ValidStreamOutputFormat;

    #[derive(Debug, Copy, Clone)]
    struct TestSpec {
        pixel_format: PixelFormat,
        coded_width: usize, // coded_height() is in the impl
        display_width: usize,
        display_height: usize,
        bytes_per_row: usize,
    }

    impl TestSpec {
        fn coded_height(&self) -> usize {
            // This just makes sure that coded_height() is > height.
            self.display_height * 2
        }
    }

    impl Into<OutputPacket> for TestSpec {
        fn into(self) -> OutputPacket {
            let mut format_details = FormatDetails::default();
            format_details.image_format = Some(ImageFormat {
                pixel_format: Some(self.pixel_format),
                size: Some(SizeU {
                    width: self.coded_width.try_into().unwrap(),
                    height: self.coded_height().try_into().unwrap(),
                }),
                bytes_per_row: Some(self.bytes_per_row.try_into().unwrap()),
                display_rect: Some(RectU {
                    x: 0,
                    y: 0,
                    width: self.display_width.try_into().unwrap(),
                    height: self.display_height.try_into().unwrap(),
                }),
                color_space: Some(fimages2::ColorSpace::Rec709),
                ..Default::default()
            });
            OutputPacket {
                data: vec![0; (self.bytes_per_row * self.coded_height() * 3 / 2) as usize],
                format: Rc::new(ValidStreamOutputFormat {
                    stream_lifetime_ordinal: 0,
                    format_details,
                }),
                packet: ValidPacket {
                    header: ValidPacketHeader { buffer_lifetime_ordinal: 0, packet_index: 0 },
                    buffer_index: 0,
                    stream_lifetime_ordinal: 0,
                    start_offset: 0,
                    valid_length_bytes: 0,
                    timestamp_ish: None,
                    start_access_unit: false,
                    known_end_access_unit: false,
                },
            }
        }
    }

    fn specs(pixel_format: PixelFormat) -> impl Iterator<Item = TestSpec> {
        vec![
            TestSpec {
                pixel_format,
                coded_width: 16,
                display_width: 10,
                display_height: 16,
                bytes_per_row: 20,
            },
            TestSpec {
                pixel_format,
                coded_width: 16,
                display_width: 14,
                display_height: 8,
                bytes_per_row: 16,
            },
            TestSpec {
                pixel_format,
                coded_width: 32,
                display_width: 12,
                display_height: 4,
                bytes_per_row: 54,
            },
            TestSpec {
                pixel_format,
                coded_width: 16,
                display_width: 2,
                display_height: 100,
                bytes_per_row: 1200,
            },
        ]
        .into_iter()
    }

    #[fuchsia::test]
    fn packets_of_different_formats_hash_same_with_matching_data() -> Result<(), Error> {
        let mut rng = StdRng::seed_from_u64(45);

        for (nv12_spec, yv12_spec) in specs(PixelFormat::Nv12).zip(specs(PixelFormat::Yv12)) {
            // Initialize two packets with random data. Then set every display byte to
            // `global_index % 256`, where `global_index` is a count of every display byte so far
            // in the frame.

            let mut nv12_packet: OutputPacket = nv12_spec.into();
            rng.fill(nv12_packet.data.as_mut_slice());

            let mut nv12_global_index: usize = 0;
            let mut assign_index = |b: &mut u8| {
                *b = (nv12_global_index % 256) as u8;
                nv12_global_index += 1;
            };

            // NV12 Luminance plane.
            for row in
                nv12_packet.data.chunks_mut(nv12_spec.bytes_per_row).take(nv12_spec.display_height)
            {
                row.iter_mut().take(nv12_spec.display_width).for_each(&mut assign_index);
            }

            // NV12 Chroma V plane.
            for row in nv12_packet
                .data
                .chunks_mut(nv12_spec.bytes_per_row)
                .skip(nv12_spec.coded_height() as usize)
                .take(nv12_spec.display_height / Nv12Frame::CHROMA_SUBSAMPLE_RATIO)
            {
                row.iter_mut()
                    .take(nv12_spec.display_width)
                    .skip(1)
                    .step_by(2)
                    .for_each(&mut assign_index)
            }

            // NV12 Chroma U plane.
            for row in nv12_packet
                .data
                .chunks_mut(nv12_spec.bytes_per_row)
                .skip(nv12_spec.coded_height() as usize)
                .take(nv12_spec.display_height / Nv12Frame::CHROMA_SUBSAMPLE_RATIO)
            {
                row.iter_mut().take(nv12_spec.display_width).step_by(2).for_each(&mut assign_index)
            }

            let mut yv12_packet: OutputPacket = yv12_spec.into();
            rng.fill(yv12_packet.data.as_mut_slice());

            let mut yv12_global_index: usize = 0;
            let mut assign_index = |b: &mut u8| {
                *b = (yv12_global_index % 256) as u8;
                yv12_global_index += 1;
            };

            // YV12 Luminance plane.
            for row in
                yv12_packet.data.chunks_mut(yv12_spec.bytes_per_row).take(yv12_spec.display_height)
            {
                row.iter_mut().take(yv12_spec.display_width).for_each(&mut assign_index);
            }

            // YV12 Chroma V plane.
            let luminance_plane_size = yv12_spec.bytes_per_row * yv12_spec.coded_height();
            for row in yv12_packet.data[luminance_plane_size..]
                .chunks_mut(yv12_spec.bytes_per_row / Yv12Frame::CHROMA_SUBSAMPLE_RATIO)
                .take(yv12_spec.display_height / Yv12Frame::CHROMA_SUBSAMPLE_RATIO)
            {
                row.iter_mut()
                    .take(yv12_spec.display_width / Yv12Frame::CHROMA_SUBSAMPLE_RATIO)
                    .for_each(&mut assign_index)
            }

            // YV12 Chroma U plane.
            let chrominance_plane_size =
                luminance_plane_size / Yv12Frame::CHROMA_SUBSAMPLE_RATIO.pow(2);
            for row in yv12_packet.data[(luminance_plane_size + chrominance_plane_size)..]
                .chunks_mut(yv12_spec.bytes_per_row / Yv12Frame::CHROMA_SUBSAMPLE_RATIO)
                .take(yv12_spec.display_height / Yv12Frame::CHROMA_SUBSAMPLE_RATIO)
            {
                row.iter_mut()
                    .take(yv12_spec.display_width / Yv12Frame::CHROMA_SUBSAMPLE_RATIO)
                    .for_each(&mut assign_index)
            }

            let from_yv12 = packet_display_data(&yv12_packet)?;
            let from_nv12 = packet_display_data(&nv12_packet)?;

            let yv12_hash = Sha256::hash(&from_yv12.collect::<Vec<u8>>().as_slice());
            let nv12_hash = Sha256::hash(&from_nv12.collect::<Vec<u8>>().as_slice());

            assert_eq!(yv12_hash, nv12_hash);
        }

        Ok(())
    }

    #[fuchsia::test]
    fn sanity_test_that_different_packets_hash_differently() -> Result<(), Error> {
        let mut rng = StdRng::seed_from_u64(45);

        for (nv12_spec, yv12_spec) in specs(PixelFormat::Nv12).zip(specs(PixelFormat::Yv12)) {
            let mut nv12_packet: OutputPacket = nv12_spec.into();
            rng.fill(nv12_packet.data.as_mut_slice());

            let mut yv12_packet: OutputPacket = yv12_spec.into();
            yv12_packet.data.iter_mut().enumerate().for_each(|(i, b)| *b = nv12_packet.data[i]);

            // Change a random display byte.
            let x = rng.random_range(0..nv12_spec.display_width);
            let y = {
                let y_range = [
                    // Luminance plane rows.
                    (0..nv12_spec.display_height),
                    // Chrominance plane rows.
                    {
                        let start = nv12_spec.coded_height();
                        let end = start + (nv12_spec.display_height / 2);
                        start..end
                    },
                ]
                .choose(&mut rng)
                .expect("Sampling from nonempty slice")
                .clone();
                rng.random_range(y_range)
            };
            let idx = y * nv12_spec.bytes_per_row + x;
            nv12_packet.data[idx] = nv12_packet.data[idx].overflowing_add(1).0;

            let from_yv12 = packet_display_data(&yv12_packet)?;
            let from_nv12 = packet_display_data(&nv12_packet)?;

            let yv12_hash = Sha256::hash(&from_yv12.collect::<Vec<u8>>().as_slice());
            let nv12_hash = Sha256::hash(&from_nv12.collect::<Vec<u8>>().as_slice());

            assert_ne!(yv12_hash, nv12_hash);
        }

        Ok(())
    }

    #[fuchsia::test]
    fn missing_size_returns_err_without_panic() {
        let mut rng = StdRng::seed_from_u64(46);
        let spec = specs(PixelFormat::Nv12).next().unwrap();
        let mut packet: OutputPacket = spec.into();
        rng.fill(packet.data.as_mut_slice());

        // Missing `size` fails with `MissingImageFormatField("size")` without panicking.
        let saved_size = {
            let image_format = Rc::get_mut(&mut packet.format)
                .unwrap()
                .format_details
                .image_format
                .as_mut()
                .unwrap();
            image_format.size.take()
        };
        assert_eq!(
            packet_display_data(&packet).err(),
            Some(Error::MissingImageFormatField("size"))
        );

        // Restoring `size` and clearing `display_rect` (with `valid_size` unset) falls back to the
        // coded-size display area.
        {
            let image_format = Rc::get_mut(&mut packet.format)
                .unwrap()
                .format_details
                .image_format
                .as_mut()
                .unwrap();
            image_format.size = saved_size;
            image_format.display_rect = None;
            image_format.valid_size = None;
        }
        let coded_display_bytes: Vec<u8> =
            packet_display_data(&packet).expect("fallback to coded size should succeed").collect();
        let expected_coded_display_len = spec.coded_width * spec.coded_height() * 3 / 2;
        assert_eq!(coded_display_bytes.len(), expected_coded_display_len);

        // `valid_size`-only (with `display_rect == None`) yields the exact same bytes as a twin
        // packet carrying the equivalent `display_rect`.
        let mut valid_size_packet: OutputPacket = spec.into();
        valid_size_packet.data.copy_from_slice(&packet.data);
        {
            let image_format = Rc::get_mut(&mut valid_size_packet.format)
                .unwrap()
                .format_details
                .image_format
                .as_mut()
                .unwrap();
            image_format.display_rect = None;
            image_format.valid_size = Some(SizeU {
                width: spec.display_width.try_into().unwrap(),
                height: spec.display_height.try_into().unwrap(),
            });
        }
        let mut twin_display_rect_packet: OutputPacket = spec.into();
        twin_display_rect_packet.data.copy_from_slice(&packet.data);

        let from_valid_size: Vec<u8> = packet_display_data(&valid_size_packet)
            .expect("valid_size fallback should succeed")
            .collect();
        let from_display_rect: Vec<u8> = packet_display_data(&twin_display_rect_packet)
            .expect("display_rect packet should succeed")
            .collect();
        assert_eq!(from_valid_size, from_display_rect);
    }

    #[fuchsia::test]
    fn format_rejection_cases_return_expected_errors() {
        type Mutator = fn(&mut OutputPacket);
        let cases: &[(&str, Mutator, Error)] = &[
            (
                "missing image_format",
                |p| {
                    Rc::get_mut(&mut p.format).unwrap().format_details.image_format = None;
                },
                Error::FormatDetailsNotUncompressedVideo,
            ),
            (
                "bytes_per_row < 2",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.bytes_per_row = Some(1);
                    fmt.size = Some(SizeU { width: 1, height: 2 });
                    fmt.display_rect = Some(RectU { x: 0, y: 0, width: 1, height: 2 });
                },
                Error::InconsistentFormatDimensions,
            ),
            (
                "zero coded width",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.size.as_mut().unwrap().width = 0;
                },
                Error::InconsistentFormatDimensions,
            ),
            (
                "zero coded height",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.size.as_mut().unwrap().height = 0;
                },
                Error::InconsistentFormatDimensions,
            ),
            (
                "coded_width > bytes_per_row",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.size.as_mut().unwrap().width = fmt.bytes_per_row.unwrap() + 2;
                },
                Error::InconsistentFormatDimensions,
            ),
            (
                "zero display dimension",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.display_rect.as_mut().unwrap().width = 0;
                },
                Error::InconsistentFormatDimensions,
            ),
            (
                "display larger than coded",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    let coded_w = fmt.size.as_ref().unwrap().width;
                    fmt.display_rect.as_mut().unwrap().width = coded_w + 2;
                },
                Error::InconsistentFormatDimensions,
            ),
            (
                "missing bytes_per_row",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.bytes_per_row = None;
                },
                Error::MissingImageFormatField("bytes_per_row"),
            ),
            (
                "missing pixel_format",
                |p| {
                    let fmt = Rc::get_mut(&mut p.format)
                        .unwrap()
                        .format_details
                        .image_format
                        .as_mut()
                        .unwrap();
                    fmt.pixel_format = None;
                },
                Error::MissingImageFormatField("pixel_format"),
            ),
        ];

        let spec = specs(PixelFormat::Nv12).next().unwrap();
        for (name, mutate, expected_err) in cases {
            let mut packet: OutputPacket = spec.into();
            mutate(&mut packet);
            assert_eq!(packet_display_data(&packet).err().as_ref(), Some(expected_err), "{name}");
        }
    }

    #[fuchsia::test]
    fn non_zero_display_origin_returns_err() {
        let spec = specs(PixelFormat::Nv12).next().unwrap();
        for (x, y) in [(2, 0), (0, 2)] {
            let mut packet: OutputPacket = spec.into();
            let rect = Rc::get_mut(&mut packet.format)
                .unwrap()
                .format_details
                .image_format
                .as_mut()
                .unwrap()
                .display_rect
                .as_mut()
                .unwrap();
            rect.x = x;
            rect.y = y;
            assert_eq!(
                packet_display_data(&packet).err(),
                Some(Error::FormatHasNonZeroDisplayOrigin)
            );
        }
    }

    #[fuchsia::test]
    fn frame_size_overflow_returns_err() {
        let spec = specs(PixelFormat::Yv12).next().unwrap();
        let mut packet: OutputPacket = spec.into();
        packet.data.clear();
        let image_format =
            Rc::get_mut(&mut packet.format).unwrap().format_details.image_format.as_mut().unwrap();
        image_format.size = Some(SizeU { width: u32::MAX, height: u32::MAX });
        image_format.bytes_per_row = Some(u32::MAX);
        image_format.display_rect = None;
        image_format.valid_size = None;
        // With `u32` inputs on a 64-bit `usize`, `bytes_per_row.checked_mul(coded_height)` fits in
        // `usize` and only the subsequent `.checked_mul(3)` overflows. Check both `Yv12Frame` and
        // `Nv12Frame` in case either overrides `Subsample420::frame_size` in the future.
        assert_eq!(Yv12Frame::frame_size(image_format), Err(Error::FrameSizeOverflow));
        assert_eq!(Nv12Frame::frame_size(image_format), Err(Error::FrameSizeOverflow));
        assert_eq!(packet_display_data(&packet).err(), Some(Error::FrameSizeOverflow));
    }
}

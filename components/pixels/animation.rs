/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;
use std::time::Duration;

use image::{AnimationDecoder, Delay, Frames, ImageFormat};
use malloc_size_of_derive::MallocSizeOf;
use servo_base::generic_channel::GenericSharedMemory;

use crate::{GenericImageDecoder, detect_image_format, make_decoder, rgba8_premultiply_inplace};

#[derive(Clone, MallocSizeOf)]
pub struct EncodedAnimation(#[conditional_malloc_size_of] pub(crate) Arc<Vec<u8>>);

impl AsRef<[u8]> for EncodedAnimation {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl EncodedAnimation {
    pub fn to_shared(&self) -> GenericSharedMemory {
        GenericSharedMemory::from_arc_vec(self.0.clone())
    }
}

/// Owned by the painter thread. The image crate's iterator is not Send and holds
/// the unpremultiplied canvas and disposal history needed for the next frame.
pub struct AnimationPlayer {
    source: Arc<Vec<u8>>,
    first: Arc<Vec<u8>>,
    current: Arc<Vec<u8>>,
    index: usize,
    frame_count: usize,
    decoder: Option<Frames<'static>>,
    failed_at: Option<usize>,
}

impl AnimationPlayer {
    pub fn new(source: Arc<Vec<u8>>, first: Arc<Vec<u8>>, frame_count: usize) -> Self {
        Self {
            source,
            first: first.clone(),
            current: first,
            index: 0,
            frame_count,
            decoder: None,
            failed_at: None,
        }
    }

    fn start(&self) -> Option<Frames<'static>> {
        let format = detect_image_format(&self.source).ok()?;
        Some(
            match make_decoder(format, EncodedAnimation(self.source.clone())).ok()? {
                GenericImageDecoder::Gif(decoder) => decoder.into_frames(),
                GenericImageDecoder::Png(decoder) => decoder.apng().ok()?.into_frames(),
                GenericImageDecoder::Webp(decoder) => decoder.into_frames(),
                _ => return None,
            },
        )
    }

    pub fn frame(&mut self, target: usize) -> Option<Arc<Vec<u8>>> {
        if target == 0 {
            return Some(self.first.clone());
        }
        if target == self.index {
            return Some(self.current.clone());
        }
        if self.failed_at.is_some_and(|index| target >= index) {
            return None;
        }

        // Replay only on a backward seek (including loop wrap). Skipped frames
        // still affect compositing, but need neither premultiplication nor caching.
        let (mut decoder, start) = match self.decoder.take() {
            Some(decoder) if target > self.index => (decoder, self.index + 1),
            _ => (self.start()?, 0),
        };
        for index in start..=target {
            let Some(Ok(frame)) = decoder.next() else {
                // Never poll a failed iterator again (image-rs/image#2442).
                self.failed_at = Some(index);
                return None;
            };
            if index == target {
                let mut bytes = frame.into_buffer().into_raw();
                if bytes.len() != self.first.len() {
                    self.failed_at = Some(index);
                    return None;
                }
                rgba8_premultiply_inplace(&mut bytes);
                self.current = Arc::new(bytes);
                self.index = index;
            }
        }
        // After the last frame, a loop or backward seek starts a fresh decoder.
        // Keep the displayed pixels, but release the decoder's disposal canvas.
        self.decoder = (target + 1 < self.frame_count).then_some(decoder);
        Some(self.current.clone())
    }
}

// AnimationDecoder exposes delays only after decompression. Walk container
// boundaries instead, leaving all pixel decoding and blending to image.
pub(crate) fn delays(mut bytes: &[u8], mut emit: impl FnMut(Duration)) -> Option<()> {
    match detect_image_format(bytes).ok()? {
        ImageFormat::Gif => {
            fn palette(flags: u8) -> usize {
                if flags & 0x80 == 0 {
                    0
                } else {
                    6 << (flags & 7)
                }
            }
            bytes = bytes.get(13 + palette(*bytes.get(10)?)..)?;
            let mut delay = Duration::ZERO;
            loop {
                match *bytes.first()? {
                    0x3b => break,
                    0x21 => {
                        if *bytes.get(1)? == 0xf9 && *bytes.get(2)? == 4 {
                            let ticks = u16::from_le_bytes(bytes.get(4..6)?.try_into().ok()?);
                            delay = Duration::from_millis(u64::from(ticks) * 10);
                        }
                        bytes = bytes.get(2..)?;
                    },
                    0x2c => {
                        // Image descriptor, optional local palette, LZW code size.
                        bytes = bytes.get(11 + palette(*bytes.get(9)?)..)?;
                        emit(std::mem::take(&mut delay));
                    },
                    _ => return None,
                }
                while let Some((&len, rest)) = bytes.split_first() {
                    bytes = rest.get(usize::from(len)..)?;
                    if len == 0 {
                        break;
                    }
                }
            }
        },
        ImageFormat::Png => {
            bytes = bytes.get(8..)?;
            while !bytes.is_empty() {
                let len = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
                let data = bytes.get(8..)?.get(..len)?;
                match bytes.get(4..8)? {
                    b"IEND" => break,
                    b"fcTL" => {
                        let num = u16::from_be_bytes(data.get(20..22)?.try_into().ok()?);
                        let den = u16::from_be_bytes(data.get(22..24)?.try_into().ok()?);
                        let den = if den == 0 { 100 } else { u32::from(den) };
                        emit(Delay::from_numer_denom_ms(u32::from(num) * 1000, den).into());
                    },
                    _ => {},
                }
                bytes = bytes.get(len.checked_add(12)?..)?;
            }
        },
        ImageFormat::WebP => {
            let size = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
            bytes = bytes.get(8..)?.get(4..size)?;
            while !bytes.is_empty() {
                let len = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
                let data = bytes.get(8..)?.get(..len)?;
                if bytes.starts_with(b"ANMF") {
                    let &[a, b, c] = data.get(12..15)? else {
                        return None;
                    };
                    emit(Duration::from_millis(
                        u32::from_le_bytes([a, b, c, 0]).into(),
                    ));
                }
                bytes = bytes.get(len.checked_add(8 + len % 2)?..)?;
            }
        },
        _ => return None,
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::AnimationPlayer;
    use crate::{CorsStatus, load_from_memory, rgba8_premultiply_inplace};

    const GIF: &[u8] = include_bytes!("../../tests/wpt/tests/webcodecs/animated-zero-delay.gif");

    #[test]
    fn loading_reads_only_the_first_frame() {
        use std::io::Cursor;

        use image::codecs::gif::GifDecoder;
        use image::{AnimationDecoder, Frames};

        struct PosterOnly;
        impl AnimationDecoder<'static> for PosterOnly {
            fn into_frames(self) -> Frames<'static> {
                let decoder = GifDecoder::new(Cursor::new(GIF)).unwrap();
                let mut frames = decoder.into_frames();
                Frames::new(Box::new(std::iter::once(frames.next().unwrap()).chain(
                    std::iter::once_with(|| panic!("loading requested a second frame")),
                )))
            }
        }

        let image = crate::decode_animated_image(CorsStatus::Safe, PosterOnly, GIF).unwrap();
        assert_eq!(image.frames.len(), 2);
        assert_eq!(image.bytes.len(), 2 * 2 * 4);
    }

    #[test]
    fn sequential_playback_and_backward_seeks_match_full_decode() {
        let fixtures: &[&[u8]] = &[
            GIF,
            include_bytes!("../../tests/wpt/tests/images/anim-rgb.gif"),
            include_bytes!("../../tests/wpt/tests/images/webp-animated.webp"),
            include_bytes!("../../tests/wpt/tests/images/apng.png"),
            // APNG disposal to previous, regional background, and source-over.
            include_bytes!("../../tests/wpt/tests/png/apng/support/010.png"),
            include_bytes!("../../tests/wpt/tests/png/apng/support/015.png"),
            include_bytes!("../../tests/wpt/tests/png/apng/support/020.png"),
        ];
        for &bytes in fixtures {
            let image = load_from_memory(bytes, CorsStatus::Safe).unwrap();
            let source = image.animation.as_ref().unwrap();
            let (descriptor, poster, cache) =
                image.webrender_image_descriptor_and_data_for_frame(0);
            assert!(cache);
            assert_eq!(descriptor.offset, 0);
            let mut player = AnimationPlayer::new(
                source.to_shared().into_arc_vec(),
                poster.into_arc_vec(),
                image.frames.len(),
            );
            assert_eq!(player.frame(0).unwrap(), image.bytes);
            assert!(player.decoder.is_none());
            let mut reference = player.start().unwrap().collect_frames().unwrap();
            assert_eq!(image.frames.len(), reference.len());
            assert_eq!(image.bytes.len(), reference[0].buffer().len());
            let mut previous = std::sync::Weak::new();
            for (index, frame) in reference.iter_mut().enumerate() {
                let metadata = image.frame_data(index).unwrap();
                assert_eq!(metadata.delay, Some(frame.delay().into()));
                rgba8_premultiply_inplace(frame.buffer_mut());
                let actual = player.frame(metadata.byte_range.start).unwrap();
                assert_eq!(
                    player.decoder.is_some(),
                    index > 0 && index + 1 < image.frames.len()
                );
                assert_eq!(&*actual, frame.buffer().as_raw());
                assert!(Arc::ptr_eq(&actual, &player.frame(index).unwrap()));
                assert!(previous.upgrade().is_none());
                if index != 0 {
                    previous = Arc::downgrade(&actual);
                }
            }
            for index in [0, 1, reference.len() - 1] {
                let expected = reference[index].buffer().as_raw();
                assert_eq!(&*player.frame(index).unwrap(), expected);
                assert_eq!(image.frame(index).unwrap().bytes.as_ref(), expected);
            }
        }
    }

    #[test]
    fn truncated_tail_does_not_break_the_poster_or_retry_a_failed_iterator() {
        let image = load_from_memory(&GIF[..GIF.len() - 6], CorsStatus::Safe).unwrap();
        assert_eq!(
            image.first_frame().delay(),
            Some(Duration::from_millis(100))
        );
        let source = image.animation.as_ref().unwrap();
        let mut player =
            AnimationPlayer::new(source.0.clone(), image.bytes.clone(), image.frames.len());
        assert!(player.frame(1).is_none());
        assert!(player.frame(1).is_none());
        assert_eq!(player.frame(0).unwrap(), image.bytes);
    }
}

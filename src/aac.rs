//! AAC decoding through libavcodec, plugged into symphonia's codec registry.
//!
//! symphonia 0.5's AAC decoder implements AAC-LC only. HE-AAC (`mp4a.40.5`, TIDAL's `LOW` tier,
//! and the only AAC TIDAL serves some clients for some tracks) carries its upper band as SBR
//! data, which symphonia skips: it plays the 22.05 kHz core and everything above ~11 kHz is
//! gone. libavcodec decodes SBR and PS, so HE-AAC comes out full-band at 44.1 kHz as it does in
//! TIDAL's own clients. AAC-LC goes through the same decoder; the demuxers stay symphonia's.

use std::sync::{LazyLock, Mutex, PoisonError};

use ffmpeg_next as ffmpeg;
use symphonia::core::audio::{
    AsAudioBufferRef, AudioBuffer, AudioBufferRef, Channels, Signal, SignalSpec,
};
use symphonia::core::codecs::{
    CodecDescriptor, CodecParameters, CodecRegistry, Decoder, DecoderOptions, FinalizeResult,
    CODEC_TYPE_AAC,
};
use symphonia::core::errors::{Error, Result};
use symphonia::core::formats::Packet;
use symphonia::core::support_codec;

/// symphonia's enabled codecs, with AAC served by [`AvAacDecoder`].
pub(crate) static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    // Registered last, so it replaces symphonia's AAC-LC-only decoder.
    registry.register_all::<AvAacDecoder>();
    registry
});

/// The sampling frequencies an AudioSpecificConfig can name by index.
const SAMPLE_RATES: [u32; 13] =
    [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// An AAC-LC AudioSpecificConfig for a stream that arrives without one (ADTS: the demuxer strips
/// the headers and reports only the rate and channel count).
fn lc_audio_specific_config(rate: u32, channels: u32) -> Vec<u8> {
    let (mut bits, mut len) = (2u64, 5u32); // audioObjectType: AAC LC
    let mut put = |value: u64, width: u32| {
        bits = (bits << width) | value;
        len += width;
    };
    match SAMPLE_RATES.iter().position(|&known| known == rate) {
        Some(index) => put(index as u64, 4),
        None => {
            put(0xF, 4);
            put(u64::from(rate), 24);
        }
    }
    put(u64::from(channels.min(15)), 4);
    put(0, 3); // frameLengthFlag, dependsOnCoreCoder, extensionFlag
    let padding = (8 - len % 8) % 8;
    bits <<= padding;
    let bytes = ((len + padding) / 8) as usize;
    bits.to_be_bytes()[8 - bytes..].to_vec()
}

/// symphonia channel positions for `count` channels. Only the count matters downstream: the
/// player maps and downmixes by position in the interleaved frame.
fn channel_positions(count: usize) -> Option<Channels> {
    match count {
        1..=26 => Channels::from_bits((1u32 << count) - 1),
        _ => None,
    }
}

struct AvAacDecoder {
    params: CodecParameters,
    /// A `Mutex` only because [`Decoder`] must be `Sync`; every use is through `&mut self`, so it
    /// is never locked.
    decoder: Mutex<ffmpeg::decoder::Audio>,
    frame: ffmpeg::frame::Audio,
    buf: AudioBuffer<f32>,
}

impl AvAacDecoder {
    /// Decodes `packet` into `self.buf`.
    fn decode_inner(&mut self, packet: &Packet) -> Result<()> {
        self.buf.clear();
        let decoder = self.decoder.get_mut().unwrap_or_else(PoisonError::into_inner);
        decoder
            .send_packet(&ffmpeg::Packet::copy(packet.buf()))
            .map_err(|_| Error::DecodeError("aac: libavcodec rejected the packet"))?;
        // libavcodec's AAC decoder has no delay (no AV_CODEC_CAP_DELAY): each packet yields its
        // frame at once, or nothing when the packet carried no audio.
        match decoder.receive_frame(&mut self.frame) {
            Ok(()) => {}
            Err(ffmpeg::Error::Other { errno: ffmpeg::error::EAGAIN }) => return Ok(()),
            Err(_) => return Err(Error::DecodeError("aac: libavcodec could not decode the packet")),
        }
        let frame = &self.frame;
        if frame.format() != ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar) {
            return Err(Error::Unsupported("aac: libavcodec produced an unexpected sample format"));
        }
        let count = usize::from(frame.channels());
        let channels =
            channel_positions(count).ok_or(Error::Unsupported("aac: unsupported channel count"))?;
        let spec = SignalSpec::new(frame.rate(), channels);
        let frames = frame.samples();
        if *self.buf.spec() != spec || self.buf.capacity() < frames {
            self.buf = AudioBuffer::new(frames as u64, spec);
        }
        self.buf.render_reserved(Some(frames));
        for channel in 0..count {
            self.buf.chan_mut(channel).copy_from_slice(&frame.plane::<f32>(channel)[..frames]);
        }
        Ok(())
    }
}

impl Decoder for AvAacDecoder {
    fn try_new(params: &CodecParameters, _: &DecoderOptions) -> Result<Self> {
        if params.codec != CODEC_TYPE_AAC {
            return Err(Error::Unsupported("aac: invalid codec type"));
        }
        let channels = params
            .channels
            .map(Channels::count)
            .or_else(|| params.channel_layout.map(|layout| layout.into_channels().count()));
        let config = match (&params.extra_data, params.sample_rate, channels) {
            (Some(config), _, _) => config.to_vec(),
            (None, Some(rate), Some(channels)) => lc_audio_specific_config(rate, channels as u32),
            (None, _, _) => {
                return Err(Error::Unsupported("aac: no AudioSpecificConfig, rate or channel count"));
            }
        };

        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::AAC)
            .ok_or(Error::Unsupported("aac: libavcodec has no AAC decoder"))?;
        let mut context = ffmpeg::codec::context::Context::new_with_codec(codec);
        // SAFETY: `context` owns a freshly allocated AVCodecContext. libavcodec takes ownership of
        // `extradata` (freed with the context), which must come from av_malloc and carry
        // AV_INPUT_BUFFER_PADDING_SIZE zeroed bytes past its end; av_mallocz zeroes them.
        unsafe {
            let padded = config.len() + ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
            let extradata = ffmpeg::ffi::av_mallocz(padded).cast::<u8>();
            if extradata.is_null() {
                return Err(Error::Unsupported("aac: out of memory"));
            }
            std::ptr::copy_nonoverlapping(config.as_ptr(), extradata, config.len());
            let raw = context.as_mut_ptr();
            (*raw).extradata = extradata;
            (*raw).extradata_size = config.len() as i32;
        }
        let decoder = context
            .decoder()
            .audio()
            .map_err(|_| Error::Unsupported("aac: libavcodec could not open the decoder"))?;

        // Until the first frame names the real format, an empty buffer still has to report a
        // channel count; the rate is the container's (the core rate is replaced by the first
        // decoded frame's for HE-AAC).
        let spec = SignalSpec::new(
            params.sample_rate.unwrap_or(44_100),
            channel_positions(channels.unwrap_or(2)).unwrap_or(Channels::FRONT_LEFT | Channels::FRONT_RIGHT),
        );
        Ok(AvAacDecoder {
            params: params.clone(),
            decoder: Mutex::new(decoder),
            frame: ffmpeg::frame::Audio::empty(),
            buf: AudioBuffer::new(2048, spec),
        })
    }

    fn supported_codecs() -> &'static [CodecDescriptor] {
        &[support_codec!(CODEC_TYPE_AAC, "aac", "Advanced Audio Coding (libavcodec)")]
    }

    fn reset(&mut self) {
        self.decoder.get_mut().unwrap_or_else(PoisonError::into_inner).flush();
    }

    fn codec_params(&self) -> &CodecParameters {
        &self.params
    }

    fn decode(&mut self, packet: &Packet) -> Result<AudioBufferRef<'_>> {
        match self.decode_inner(packet) {
            Ok(()) => Ok(self.buf.as_audio_buffer_ref()),
            Err(error) => {
                self.buf.clear();
                Err(error)
            }
        }
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> AudioBufferRef<'_> {
        self.buf.as_audio_buffer_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesized_config_matches_the_standard_encoding() {
        // AAC LC, 44.1 kHz (index 4), stereo: 00010 0100 0010 000.
        assert_eq!(lc_audio_specific_config(44_100, 2), [0x12, 0x10]);
        // A rate outside the table is written out after the 0xF escape.
        assert_eq!(lc_audio_specific_config(44_000, 1), [0x17, 0x80, 0x55, 0xF0, 0x08]);
    }
}

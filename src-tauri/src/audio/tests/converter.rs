//! The streaming converter against the one-pass conversion of a finished recording.
use crate::audio::converter::Converter;
use crate::audio::encode_wav;
use crate::audio::resample::normalize_mono;
use crate::audio::wav::{pcm16, pcm16_mono_data};

// Keep: a live provider hears the same samples as the file of the same recording, however the
// device cuts its callbacks. Split frames, odd block sizes and unusable samples are included.
#[test]
fn irregular_device_blocks_convert_to_the_samples_of_one_pass() {
    for (rate, channels) in [(48_000_u32, 2_u16), (44_100, 1)] {
        let mut input: Vec<f32> = (0..(rate as usize * 3 / 2 + 17) * usize::from(channels))
            .map(|i| (i as f32 * 0.0371).sin() * 0.7 + (i as f32 * 0.311).cos() * 0.4)
            .collect();
        input[3] = f32::NAN;
        input[1_001] = f32::INFINITY;
        let mut converter = Converter::new(rate, channels).unwrap();
        let mut streamed = Vec::new();
        let mut keep = |sample| {
            streamed.push(sample);
            Ok(())
        };
        let mut rest = input.as_slice();
        for size in [1, 7, 480, 3, 513, 1_023, 2, 4_096, 1, 881].iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (block, later) = rest.split_at((*size).min(rest.len()));
            converter.push(block, &mut keep).unwrap();
            rest = later;
        }
        converter.finish(&mut keep).unwrap();

        let whole = normalize_mono(&input, rate, channels);
        assert_eq!(streamed.len(), whole.len(), "{rate} Hz");
        let first = streamed
            .iter()
            .zip(&whole)
            .position(|(left, right)| left.to_bits() != right.to_bits());
        assert_eq!(first, None, "{rate} Hz: first differing sample");
        let bytes: Vec<u8> = streamed
            .iter()
            .flat_map(|sample| pcm16(*sample).to_le_bytes())
            .collect();
        let wav = encode_wav(&input, rate, channels);
        assert!(
            pcm16_mono_data(&wav) == Some(bytes.as_slice()),
            "{rate} Hz: PCM16 differs"
        );
    }
}

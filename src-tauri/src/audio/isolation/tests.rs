use super::*;
use crate::audio::resample::normalize_mono;

// Independent Silero v6.2 ONNX output with 64 samples of carried context.
#[test]
fn vad_matches_recurrent_reference_and_starts_fresh_per_recording() {
    for (case, expected) in [
        [0.00166982, 0.00688395, 0.00891075, 0.00785717],
        [0.00089073, 0.00201789, 0.00358611, 0.00316051],
        [0.0851768, 0.03027946, 0.00538129, 0.00182173],
    ]
    .into_iter()
    .enumerate()
    {
        let vad = SileroVad::new().unwrap();
        for (window, reference) in expected.into_iter().enumerate() {
            let pcm = std::array::from_fn(|offset| {
                let i = (window * WINDOW + offset) as i32;
                let sample = match case {
                    0 => 0,
                    1 if i % 80 < 40 => 8192,
                    1 => -8192,
                    _ => ((i * 521) % 65536 - 32768).div_euclid(4),
                };
                sample as f32 / 32768.0
            });
            let actual = probability(&vad, &pcm).unwrap();
            assert!(
                (actual - reference).abs() < 0.000002,
                "{case}/{window}: {actual}"
            );
        }
    }
}

#[test]
fn streaming_conversion_matches_one_pass_despite_split_frames_and_filter_history() {
    for rate in [8_000, 16_000, 16_001, 44_100, 48_000, 96_000, 192_000] {
        let mut input: Vec<_> = (0..rate / 4 + 13)
            .flat_map(|i| [(i as f32 * 0.213).sin(), (i as f32 * 0.123).cos()])
            .collect();
        input[..4].copy_from_slice(&[f32::INFINITY, f32::NAN, 2.0, -4.0]);
        input.push(1.0);
        let mut converter = Converter::new(rate, 2).unwrap();
        let mut out = Vec::new();
        for chunk in input.chunks(137) {
            converter
                .push(chunk, |sample| {
                    out.push(sample);
                    Ok(())
                })
                .unwrap();
        }
        converter
            .finish(|sample| {
                out.push(sample);
                Ok(())
            })
            .unwrap();
        let reference = normalize_mono(&input, rate, 2);
        assert_eq!(out.len(), reference.len());
        assert!(out == reference, "different output at {rate}");
    }
}

#[test]
fn preroll_and_hangover_preserve_boundaries_without_joining_gaps() {
    let mut gate = Gate::default();
    let mut retained = Vec::new();
    let mut active = Vec::new();
    let mut emit = |window: Window<'_>| {
        retained.extend(std::iter::repeat_n(true, window.keep));
        retained.extend(std::iter::repeat_n(
            false,
            window.samples.len() - window.keep,
        ));
        active.push(window.active);
    };
    for i in 0..42 {
        let p = match i {
            10 | 36 => 0.5,
            9 | 11 => 0.35,
            _ => 0.34,
        };
        gate.observe([0.2; WINDOW], WINDOW, p, &mut emit).unwrap();
    }
    gate.finish(&mut emit);
    assert_eq!(
        active
            .iter()
            .enumerate()
            .filter_map(|(i, flag)| flag.then_some(i))
            .collect::<Vec<_>>(),
        [10, 11, 36]
    );
    for (i, kept) in retained.into_iter().enumerate() {
        assert_eq!(
            kept,
            (2 * 512..12 * 512 + 6400).contains(&i) || i >= 28 * 512
        );
    }
}

#[test]
fn invalid_settings_and_invalid_inference_fail_closed() {
    assert!(Isolation::new(0, 1).is_err());
    assert!(Isolation::new(16_000, 0).is_err());
    for p in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
        assert!(Gate::default()
            .observe([0.; WINDOW], WINDOW, p, &mut |_| panic!())
            .is_err());
    }
}

#[test]
fn real_isolation_keeps_exact_timeline_and_silence_across_irregular_input() {
    for (rate, frames) in [
        (16_000, 0),
        (16_000, 1),
        (16_000, 512),
        (16_000, 513),
        (44_100, 44_111),
        (48_000, 48_017),
    ] {
        let mut processor = Isolation::new(rate, 2).unwrap();
        let input = vec![0.0; frames * 2 + 1];
        let mut count = 0;
        let mut check = |window: Window<'_>| {
            assert_eq!(window.keep, 0);
            assert!(!window.active);
            assert!(window
                .samples
                .iter()
                .all(|s| s.is_finite() && s.abs() < 0.0001));
            count += window.samples.len();
        };
        for chunk in input.chunks(319) {
            processor.push(chunk, &mut check).unwrap();
        }
        processor.finish(&mut check).unwrap();
        assert_eq!(count, (frames * 16_000 + rate as usize / 2) / rate as usize);
    }
}

// A pitched pulse train with moving formants supplies distinct timing markers
// without recordings, synthesis services or claims about word recognition.
pub(crate) fn vowel(i: usize) -> f32 {
    use std::f32::consts::TAU;
    let time = i as f32 / 16_000.;
    let phase = TAU * (121. * time + 32. * time * time);
    let pitch = 121. + 64. * time;
    let bend = (TAU * 3. * time).sin();
    let envelope = 0.12 * (1.0 - (TAU * 4. * time).cos());
    (1..24)
        .map(|harmonic| {
            let h = harmonic as f32;
            let peak = |center: f32| (-((h * pitch - center) / 130.).powi(2)).exp();
            (h * phase).sin()
                * (1. / h + peak(580. + 180. * bend) + 0.35 * peak(1550. - 440. * bend))
        })
        .sum::<f32>()
        * envelope
}

#[test]
fn compensated_markers_and_committed_prefix_survive_a_different_suffix() {
    let prefix: Vec<_> = (0..16_037).map(vowel).collect();
    let run = |chunk_size, suffix: f32| {
        let mut isolation = Isolation::new(16_000, 1).unwrap();
        let mut output = Vec::new();
        let mut active = Vec::new();
        for chunk in prefix.chunks(chunk_size) {
            isolation
                .push(chunk, |w| {
                    output.extend_from_slice(w.samples);
                    active.push(w.active);
                })
                .unwrap();
        }
        let committed = output.len();
        assert!(prefix.len() - committed <= 933 + 2 * WINDOW + 4096);
        let mut emit = |w: Window<'_>| output.extend_from_slice(w.samples);
        isolation.push(&[suffix; 1025], &mut emit).unwrap();
        isolation.finish(emit).unwrap();
        assert_eq!(output.len(), prefix.len() + 1025);
        (output, committed, active)
    };
    let (output, committed, active) = run(157, 0.);
    let (other, end, other_active) = run(4096, 0.4);
    assert_eq!(committed, end);
    assert_eq!(active, other_active);
    let energy = |samples: &[f32]| samples.iter().map(|x| x * x).sum::<f32>();
    let difference = output[..end]
        .iter()
        .zip(&other)
        .map(|(a, b)| (a - b).powi(2))
        .sum::<f32>();
    let prefix_energy = energy(&output[..end]);
    assert!(active.iter().any(|a| *a));
    assert!(prefix_energy > 0.001 && difference < 0.01 * prefix_energy);
    for center in [2_000, 14_000] {
        let lag = (-1200_i32..=1200)
            .max_by(|&a, &b| {
                let correlation = |lag: i32| {
                    (center - 790..center + 790)
                        .map(|i| prefix[i as usize] * output[(i + lag) as usize])
                        .sum::<f32>()
                        / energy(
                            &output[(center + lag - 790) as usize..(center + lag + 790) as usize],
                        )
                        .sqrt()
                };
                correlation(a).total_cmp(&correlation(b))
            })
            .unwrap();
        assert!(lag.abs() <= 16, "marker lag {lag}");
    }
}

#[test]
fn short_quiet_vowel_keeps_onset_and_soft_release_through_drain() {
    let input: Vec<_> = (0..4_097)
        .map(|i| {
            vowel(i)
                * if (1200..=3000).contains(&i) {
                    0.1
                } else {
                    0.02
                }
        })
        .collect();
    let mut processor = Isolation::new(16_000, 1).unwrap();
    let mut output = Vec::new();
    let mut voiced = false;
    let mut emit = |window: Window<'_>| {
        voiced |= window.active;
        output.extend_from_slice(&window.samples[..window.keep]);
    };
    processor.push(&input, &mut emit).unwrap();
    processor.finish(emit).unwrap();
    assert!(voiced);
    assert_eq!(output.len(), input.len());
    for range in [0..1200, 3000..4097] {
        assert!(output[range].iter().any(|x| x.abs() > 0.0001));
    }
}

#[test]
fn hum_and_steady_noise_stay_inactive() {
    let mut processor = Isolation::new(48_000, 1).unwrap();
    let mut seed = 13_u32;
    let input: Vec<_> = (0..96_000)
        .map(|i| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (seed as f32 / u32::MAX as f32 - 0.5) * 0.04;
            noise + 0.1 * (std::f32::consts::TAU * 60. * i as f32 / 48_000.).sin()
        })
        .collect();
    let mut count = 0;
    let mut quiet = |window: Window<'_>| {
        assert_eq!(window.keep, 0);
        count += window.samples.len();
    };
    processor.push(&input, &mut quiet).unwrap();
    processor.finish(quiet).unwrap();
    assert_eq!(count, 32_000);
}

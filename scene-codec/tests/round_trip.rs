//! The decoder must end every frame with the encoder's reference picture,
//! or errors would build up unseen.

const WIDTH: usize = 256;
const HEIGHT: usize = 128;

/// A textured scene that sways by fractions of a pixel, brightens, and has
/// a square moving across it, plus noise.
fn frame(t: usize, seed: &mut u32) -> Vec<u8> {
    let sway = (t as f32 * 0.3).sin() * 1.3;
    let mut frame = vec![0u8; WIDTH * HEIGHT * 3 / 2];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let (fx, fy) = (x as f32 + sway, y as f32 - sway * 0.5);
            let mut value = 100.0 + 40.0 * (fx * 0.37).sin() * (fy * 0.23).cos() + t as f32 * 0.5;
            if (x as i32 - (20 + 3 * t as i32)).abs() < 12 && (y as i32 - 60).abs() < 12 {
                value = 230.0;
            }
            *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            value += ((*seed >> 24) as f32 - 128.0) / 40.0;
            frame[y * WIDTH + x] = value.clamp(0.0, 255.0) as u8;
        }
    }
    for (i, v) in frame[WIDTH * HEIGHT..].iter_mut().enumerate() {
        *v = (128 + (i % 7) as i32 - 3 + (t % 5) as i32) as u8;
    }
    frame
}

fn planes(frame: &[u8]) -> [&[u8]; 3] {
    let (y, rest) = frame.split_at(WIDTH * HEIGHT);
    let (u, v) = rest.split_at(WIDTH * HEIGHT / 4);
    [y, u, v]
}

#[test]
fn the_decoder_keeps_the_encoders_reference_through_sway_and_keyframes() {
    let mut encoder = scene_codec::Encoder::new(WIDTH, HEIGHT, Default::default());
    let mut decoder = scene_codec::Decoder::new();
    let mut output = vec![0u8; WIDTH * HEIGHT * 3 / 2];
    let mut seed = 7;
    let mut displaced = 0;
    for t in 0..60 {
        let source = frame(t, &mut seed);
        let mut coded = Vec::new();
        let summary = encoder.encode(planes(&source), t % 20 == 0, None, &mut coded);
        displaced += (summary.offset != [0, 0]) as usize;
        let (y, rest) = output.split_at_mut(WIDTH * HEIGHT);
        let (u, v) = rest.split_at_mut(WIDTH * HEIGHT / 4);
        decoder.decode(&coded[4..], [y, u, v]).unwrap();
        if encoder.reference() != decoder.reference() {
            for (plane, (a, b)) in encoder.reference().iter().zip(decoder.reference()).enumerate() {
                let w = if plane == 0 { WIDTH } else { WIDTH / 2 };
                let differing: Vec<usize> = (0..a.len()).filter(|&i| a[i] != b[i]).collect();
                if let Some(&first) = differing.first() {
                    eprintln!("plane {plane}: {} samples differ, first at ({}, {}): {} vs {}; offset {:?}, summary {summary:?}", differing.len(), first % w, first / w, a[first], b[first], summary.offset);
                }
            }
            panic!("references differ after frame {t}");
        }
    }
    assert!(displaced > 10, "the sway should have been followed");
}

#[test]
fn damaged_frames_are_refused_rather_than_decoded() {
    let mut encoder = scene_codec::Encoder::new(WIDTH, HEIGHT, Default::default());
    let mut seed = 3;
    let mut coded = Vec::new();
    encoder.encode(planes(&frame(0, &mut seed)), true, None, &mut coded);
    let coded = coded[4..].to_vec();
    let mut output = vec![0u8; WIDTH * HEIGHT * 3 / 2];
    for cut in [1, 5, coded.len() / 2, coded.len() - 1] {
        let mut decoder = scene_codec::Decoder::new();
        let (y, rest) = output.split_at_mut(WIDTH * HEIGHT);
        let (u, v) = rest.split_at_mut(WIDTH * HEIGHT / 4);
        assert!(decoder.decode(&coded[..cut], [y, u, v]).is_err(), "a frame cut to {cut} bytes decoded");
    }
}

#[test]
fn a_stream_of_records_decodes_with_repeats_standing_for_missed_frames() {
    let mut encoder = scene_codec::Encoder::new(WIDTH, HEIGHT, Default::default());
    let mut seed = 11;
    let sources: Vec<Vec<u8>> = (0..6).map(|t| frame(t, &mut seed)).collect();
    let mut stream = Vec::new();
    let mut expected = Vec::new();
    for (t, source) in sources.iter().enumerate() {
        encoder.encode(planes(source), t == 3, None, &mut stream);
        expected.push(t);
        if t == 2 {
            stream.extend_from_slice(&scene_codec::REPEAT_RECORD);
            expected.push(t);
        }
    }
    let mut decoder = scene_codec::Decoder::new();
    let mut output = vec![0u8; WIDTH * HEIGHT * 3 / 2];
    let mut decoded = Vec::new();
    for frame in scene_codec::frames(&stream) {
        let (y, rest) = output.split_at_mut(WIDTH * HEIGHT);
        let (u, v) = rest.split_at_mut(WIDTH * HEIGHT / 4);
        decoder.decode(frame.unwrap(), [y, u, v]).unwrap();
        decoded.push(output.clone());
    }
    assert_eq!(decoded.len(), expected.len());
    // A repeat is the frame before it again.
    assert_eq!(decoded[3], decoded[2]);
    assert!(scene_codec::frames(&stream[..stream.len() - 1]).last().unwrap().is_err());
}

#[test]
fn quality_scales_as_jpeg_tables_do() {
    assert_eq!(scene_codec::quality_scale(80), 0.4);
    assert_eq!(scene_codec::quality_scale(50), 1.0);
    assert_eq!(scene_codec::quality_scale(25), 2.0);
}

#[test]
fn within_a_budget_a_changed_picture_comes_in_over_several_frames() {
    let mut encoder = scene_codec::Encoder::new(WIDTH, HEIGHT, Default::default());
    let mut decoder = scene_codec::Decoder::new();
    let mut output = vec![0u8; WIDTH * HEIGHT * 3 / 2];
    let mut seed = 23;
    let before = frame(0, &mut seed);
    // A different scene altogether: every macroblock changes.
    let after: Vec<u8> = before.iter().map(|&v| 255 - v).collect();
    let mut errors = Vec::new();
    for t in 0..12 {
        let source = if t == 0 { &before } else { &after };
        let mut coded = Vec::new();
        let summary = encoder.encode(planes(source), t == 0, (t > 0).then_some(40), &mut coded);
        if t > 0 {
            assert!(summary.inter + summary.intra <= 40, "frame {t} coded {} macroblocks", summary.inter + summary.intra);
        }
        let (y, rest) = output.split_at_mut(WIDTH * HEIGHT);
        let (u, v) = rest.split_at_mut(WIDTH * HEIGHT / 4);
        decoder.decode(&coded[4..], [y, u, v]).unwrap();
        assert!(encoder.reference() == decoder.reference(), "references differ after frame {t}");
        let error = output[..WIDTH * HEIGHT].iter().zip(&after).map(|(&a, &b)| (a as f64 - b as f64).powi(2)).sum::<f64>() / (WIDTH * HEIGHT) as f64;
        errors.push(error);
    }
    // 128 macroblocks, 40 a frame: all in by the fourth frame after the change.
    assert!(errors[4] < 30.0, "still {:.0} away after four frames: {errors:?}", errors[4]);
    assert!(errors[1] > errors[2] && errors[2] > errors[3] && errors[3] > errors[4], "{errors:?}");
}

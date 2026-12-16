// Used only in the temporary checkout created by bench_audio.sh. Never linked into the app.
use crate::decoder::Decoder;
use crate::ultra::Resample;
use std::{f64::consts::TAU, fs::File, hint::black_box, time::Instant};

fn median_us(mut run: impl FnMut()) -> u128 {
    run(); // warm up
    let mut times = [0u128; 11];
    for time in &mut times {
        let start = Instant::now();
        run();
        *time = start.elapsed().as_micros();
    }
    times.sort_unstable();
    times[times.len() / 2]
}

#[allow(dead_code)]
fn read_and_cast(
    dec: &mut Decoder,
    wide: &mut Vec<f64>,
    pcm: &mut Vec<f32>,
) -> Result<bool, crate::error::Error> {
    wide.clear();
    let result = dec.read(wide, 4096);
    pcm.extend(wide.iter().map(|&v| v as f32));
    result
}

#[test]
#[allow(unused_variables, unused_mut)]
fn measure() {
    println!("\nGaming, microseconds per 3 s stereo file (open + decode + float conversion)");
    for name in ["tone.wav", "tone.flac", "tone.mp3"] {
        let time = median_us(|| {
            let mut dec = Decoder::open(File::open(name).unwrap()).unwrap();
            let mut pcm = Vec::with_capacity(12_288);
            let mut wide = Vec::<f64>::with_capacity(12_288);
            loop {
                pcm.clear();
                let more = dec.read_f32(&mut pcm, 4096).unwrap();
                black_box(&pcm);
                if !more {
                    break;
                }
            }
        });
        println!("{name} {time} us");
    }
    println!("Ultra, microseconds per 1 s stereo buffer (process + flush, no filter construction)");
    for (src, dst) in [
        (44100_u32, 48000_u32),
        (96000, 48000),
        (192000, 48000),
        (384000, 48000),
        (192000, 44100),
    ] {
        for hz in [20000, 25000] {
            if hz >= src / 2 {
                continue;
            }
            let input: Vec<_> = (0..src)
                .flat_map(|i| {
                    let s = 0.5 * (TAU * hz as f64 * i as f64 / src as f64).sin();
                    [s, s]
                })
                .collect();
            let mut out = Vec::with_capacity(dst as usize * 2);
            let mut times = Vec::new();
            for i in 0..12 {
                let mut r = Resample::new(src, dst, 2).unwrap();
                out.clear();
                let start = Instant::now();
                for chunk in input.chunks(8192) {
                    r.process(black_box(chunk), &mut out).unwrap();
                }
                r.flush(&mut out).unwrap();
                black_box(&out);
                if i != 0 {
                    times.push(start.elapsed().as_micros());
                }
            }
            times.sort_unstable();
            assert_eq!(out.len(), dst as usize * 2);
            // Middle 0.8 s contains whole cycles of both tones and any folded image.
            let skip = dst as usize / 10;
            let energy: f64 = out
                .chunks_exact(2)
                .skip(skip)
                .take(8 * skip)
                .map(|f| f[0] * f[0])
                .sum();
            let db = 10.0 * (energy / (8 * skip) as f64 / 0.125).log10();
            println!("{src} -> {dst} @ {hz} Hz  {:.6} dB  {} us", db, times[5]);
        }
    }
}

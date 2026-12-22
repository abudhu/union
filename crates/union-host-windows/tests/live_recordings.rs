//! Reproduce the live producer → wire → Mac decoder boundary without a socket.
//! UNION_CODEC_RESULTS must be a local scratch directory with the six synthetic
//! .ucb files. Never overwrite an existing wire recording.
use std::{
    fs::File,
    io::{BufWriter, Read, Write},
    path::PathBuf,
};
use union_core::{
    codec_bench::{Codec, FPS, FRAMES, HEIGHT, MAX_CASE, Recording, WIDTH, matrix, scene},
    video::{VideoScope, VideoSender},
};
use union_host_windows::{
    codec,
    stream::{GenerationConfig, Produced, Stamp},
};

fn record(out: &mut impl Write, parts: &[&[u8]]) {
    let len: usize = parts.iter().map(|part| part.len()).sum();
    out.write_all(&u32::try_from(len).unwrap().to_be_bytes())
        .unwrap();
    for part in parts {
        out.write_all(part).unwrap();
    }
}

#[test]
#[ignore = "requires synthetic Windows codec benchmark output"]
fn normalize_surface_recordings() {
    let dir = PathBuf::from(std::env::var_os("UNION_CODEC_RESULTS").unwrap());
    for case in matrix().filter(|case| case.codec != Codec::Main10) {
        let name = case.name();
        let mut bytes = Vec::new();
        File::open(dir.join(format!("{name}.ucb")))
            .unwrap()
            .take(MAX_CASE as u64 + 1)
            .read_to_end(&mut bytes)
            .unwrap();
        let recording = Recording::parse(&bytes, case).unwrap();
        let mut stream = match case.codec {
            Codec::H264 => {
                let mut s = GenerationConfig::new(1, WIDTH as u16, HEIGHT as u16).unwrap();
                if !recording.header.is_empty() {
                    s.update_header(codec::parse_config(recording.header).unwrap())
                        .unwrap();
                }
                s
            }
            Codec::Hevc => {
                let mut s = GenerationConfig::new_hevc(1, WIDTH as u16, HEIGHT as u16).unwrap();
                s.update_hevc_header(recording.header).unwrap();
                s
            }
            Codec::Main10 => unreachable!(),
        };
        let mut out = BufWriter::new(File::create_new(dir.join(format!("{name}.wire"))).unwrap());
        let scope = VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        };
        let mut sender = VideoSender::new(scope).unwrap();
        let mut max_inter_us = 0;
        for (i, sample) in recording.frames.iter().enumerate() {
            let now = (i * 1_000_000 / FPS) as u64;
            let stamp = Stamp {
                capture_us: now,
                duration_us: 1_000_000_u32.div_ceil(FPS as u32),
            };
            let frame = match stream
                .sample(i as u64, stamp, sample.data, None)
                .unwrap_or_else(|err| panic!("{name} frame {i}: {err}"))
            {
                Produced::Bootstrap { config, first } => {
                    assert_eq!(i, 0);
                    let cfg = config.record().unwrap();
                    assert_eq!(cfg.codec().name(), case.codec.name());
                    sender.install_config(scope, cfg).unwrap();
                    if let Some(vps) = cfg.vps() {
                        record(
                            &mut out,
                            &[
                                &cfg.prefix(),
                                &(vps.len() as u16).to_be_bytes(),
                                vps,
                                cfg.sps(),
                                cfg.pps(),
                            ],
                        );
                    } else {
                        record(&mut out, &[&cfg.prefix(), cfg.sps(), cfg.pps()]);
                    }
                    first
                }
                Produced::Frame(frame) => frame,
            };
            let au = frame.record().unwrap();
            sender.offer(scope, now, ()).unwrap();
            let (ticket, ()) = sender.submit(scope, now).unwrap().unwrap();
            sender.check_output(ticket, au, now).unwrap();
            record(&mut out, &[&au.prefix(), au.avcc()]);
            sender.finish_delivered(ticket, now).unwrap();
            if au.meta().keyframe {
                println!(
                    "{name} IDR {i} {} {} bytes {} us",
                    scene(i),
                    au.avcc().len(),
                    sample.encode_us
                );
            } else {
                max_inter_us = max_inter_us.max(sample.encode_us);
            }
        }
        out.flush().unwrap();
        assert_eq!(recording.frames.len(), FRAMES);
        println!("{name} maximum inter encode {max_inter_us} us");
    }
}

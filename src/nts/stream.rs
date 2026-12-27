//! One thread per channel: GET the live MP3 stream (following the relay's
//! redirects), decode with symphonia, resample 44.1 kHz -> 48 kHz with rubato,
//! and push interleaved s16 stereo into the channel's Feed. Reconnects with
//! backoff forever; the thread ends only when `stop` is raised. The thread runs
//! below normal priority and reuses its buffers: it never competes with the
//! game for a core and allocates nothing per packet.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rubato::{FftFixedIn, Resampler};
use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;

use crate::feed::{Feed, CHANNELS, RATE};
use crate::log;

pub struct StreamThread {
    pub stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    pub handle: Option<std::thread::JoinHandle<()>>,
}

pub fn start(channel: u8, url: String, feed: Arc<Feed>) -> StreamThread {
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::Builder::new()
        .name(format!("nts-stream-{channel}"))
        .stack_size(1 << 20)
        .spawn(move || run(channel, &url, feed, stop2))
        .ok();
    StreamThread { stop, handle }
}

impl Drop for StreamThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Don't join: a blocked socket read may take seconds; the thread checks
        // `stop` after every packet and exits on its own.
    }
}

fn run(channel: u8, url: &str, feed: Arc<Feed>, stop: Arc<AtomicBool>) {
    crate::win::lower_thread_priority();
    let mut backoff = 1u64;
    while !stop.load(Ordering::Relaxed) {
        match connect_and_decode(channel, url, &feed, &stop) {
            Ok(()) => backoff = 1,
            Err(e) => {
                feed.connected.store(false, Ordering::Relaxed);
                feed.reset();
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                log::warn(&format!("NTS {channel} stream: {e}; retry in {backoff}s"));
                let until = std::time::Instant::now() + Duration::from_secs(backoff);
                while std::time::Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(30);
            }
        }
    }
    feed.connected.store(false, Ordering::Relaxed);
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(10)))
        // Endless body: no cap on the whole response, only on a single read
        // (a stalled edge is noticed within 20 s and reconnected).
        .timeout_recv_body(None)
        .timeout_per_read(Some(Duration::from_secs(20)))
        .timeout_global(None)
        .max_redirects(10)
        .user_agent(concat!("nts_radio-gta6/", env!("CARGO_PKG_VERSION")))
        .http_status_as_error(true)
        .build()
        .new_agent()
}

fn connect_and_decode(channel: u8, url: &str, feed: &Arc<Feed>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let agent = agent();
    let response = agent.get(url).call().map_err(|e| format!("connect: {e}"))?;
    let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let icy_name = response.headers().get("icy-name").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    log::info(&format!("NTS {channel} connected: {content_type} {icy_name}"));
    let reader = StopReader { inner: response.into_body().into_reader(), stop: stop.clone() };
    decode(channel, reader, &content_type, feed, stop)
}

/// Decodes an MP3 byte stream into the feed until it ends, breaks, or `stop` is raised.
fn decode(channel: u8, reader: impl Read + Send + Sync + 'static, content_type: &str, feed: &Feed, stop: &AtomicBool) -> Result<(), String> {
    let mss = MediaSourceStream::new(Box::new(ReadOnlySource::new(reader)), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    if content_type.contains("mpeg") {
        hint.mime_type("audio/mpeg");
    }
    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?;
    let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
    let track_id = track.id;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        return Err("no audio codec parameters".into());
    };
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| format!("decoder: {e}"))?;

    feed.connected.store(true, Ordering::Relaxed);
    let mut conv: Option<Converter> = None;
    let mut interleaved: Vec<f32> = Vec::with_capacity(1152 * 2);
    let mut errors = 0u32;

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => return Err("stream ended".into()),
            Err(e) => return Err(format!("read: {e}")),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(symphonia::core::errors::Error::DecodeError(e)) => {
                errors += 1;
                if errors > 50 {
                    return Err(format!("too many decode errors ({e})"));
                }
                continue;
            }
            Err(e) => return Err(format!("decode: {e}")),
        };
        errors = 0;
        let (rate, chans) = spec_of(&decoded);
        if rate == 0 || chans == 0 {
            continue;
        }
        interleaved.clear();
        decoded.copy_to_vec_interleaved::<f32>(&mut interleaved);
        if interleaved.len() < chans {
            continue;
        }
        if conv.as_ref().is_none_or(|c| c.in_rate != rate || c.in_chans != chans) {
            conv = Some(Converter::new(rate, chans).map_err(|e| format!("resampler: {e}"))?);
            log::info(&format!("NTS {channel} audio: {rate} Hz, {chans} ch -> {RATE} Hz stereo"));
        }
        let out = conv.as_mut().unwrap().convert(&interleaved);
        if !out.is_empty() {
            feed.push(out);
        }
    }
}

fn spec_of(buf: &GenericAudioBufferRef<'_>) -> (u32, usize) {
    let spec = buf.spec();
    (spec.rate(), spec.channels().count())
}

/// A Read adapter that reports EOF once `stop` is raised, so the decoder loop
/// unwinds instead of blocking in a socket read on unload.
struct StopReader<R: Read> {
    inner: R,
    stop: Arc<AtomicBool>,
}

impl<R: Read> Read for StopReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

/// Converts decoded f32 (any rate, 1 or 2 channels) to interleaved s16 stereo 48 kHz.
/// All buffers are allocated once and reused for every packet.
struct Converter {
    in_rate: u32,
    in_chans: usize,
    resampler: Option<FftFixedIn<f32>>,
    chunk: usize,
    pending: [Vec<f32>; 2], // planar L, R waiting for a full resampler chunk
    planar_out: Vec<Vec<f32>>,
    out: Vec<i16>,
}

impl Converter {
    fn new(in_rate: u32, in_chans: usize) -> Result<Self, String> {
        let chunk = 1152; // one MPEG-1 Layer III frame
        let resampler = if in_rate != RATE {
            Some(FftFixedIn::<f32>::new(in_rate as usize, RATE as usize, chunk, 2, CHANNELS).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let planar_out = match &resampler {
            Some(rs) => rs.output_buffer_allocate(true),
            None => vec![Vec::new(), Vec::new()],
        };
        Ok(Self {
            in_rate,
            in_chans,
            resampler,
            chunk,
            pending: [Vec::with_capacity(chunk * 4), Vec::with_capacity(chunk * 4)],
            planar_out,
            out: Vec::with_capacity(chunk * 8),
        })
    }

    fn convert(&mut self, interleaved: &[f32]) -> &[i16] {
        let Converter { in_chans, resampler, chunk, pending, planar_out, out, .. } = self;
        out.clear();
        let chans = *in_chans;
        for frame in interleaved.chunks_exact(chans) {
            pending[0].push(frame[0]);
            pending[1].push(if chans > 1 { frame[1] } else { frame[0] });
        }
        match resampler.as_mut() {
            None => {
                for i in 0..pending[0].len() {
                    out.push(to_i16(pending[0][i]));
                    out.push(to_i16(pending[1][i]));
                }
                pending[0].clear();
                pending[1].clear();
            }
            Some(rs) => {
                let chunk = *chunk;
                let mut done = 0;
                while pending[0].len() - done >= chunk {
                    let input = [&pending[0][done..done + chunk], &pending[1][done..done + chunk]];
                    // A chunk the resampler refuses is dropped; the stream continues.
                    if let Ok((_, frames)) = rs.process_into_buffer(&input, planar_out, None) {
                        for i in 0..frames {
                            out.push(to_i16(planar_out[0][i]));
                            out.push(to_i16(planar_out[1][i]));
                        }
                    }
                    done += chunk;
                }
                if done > 0 {
                    pending[0].drain(..done);
                    pending[1].drain(..done);
                }
            }
        }
        out
    }
}

#[inline]
fn to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converter_resamples_44100_to_48000_stereo() {
        let mut c = Converter::new(44_100, 2).unwrap();
        let mut total = 0usize;
        // 1 second of a 440 Hz tone, fed in mp3-sized packets
        let frames = 44_100usize;
        let mut pkt = Vec::new();
        for i in 0..frames {
            let s = (i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5;
            pkt.push(s);
            pkt.push(s);
            if pkt.len() == 1152 * 2 {
                total += c.convert(&pkt).len() / 2;
                pkt.clear();
            }
        }
        // Within a chunk of the ideal 48000 frames (resampler latency aside).
        assert!(total > 44_000 && total <= 48_000, "got {total}");
    }

    /// A dropped, repeated or misplaced chunk would show as a jump in the wave.
    #[test]
    fn resampled_audio_is_continuous_across_packets_of_any_size() {
        for packet_frames in [1152usize, 1000, 577, 4096] {
            let mut c = Converter::new(44_100, 2).unwrap();
            let mut out: Vec<i16> = Vec::new();
            let mut n = 0usize;
            while n < 44_100 * 2 {
                let pkt: Vec<f32> = (n..n + packet_frames)
                    .flat_map(|i| {
                        let s = (i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5;
                        [s, s]
                    })
                    .collect();
                out.extend_from_slice(c.convert(&pkt));
                n += packet_frames;
            }
            let left: Vec<i32> = out.chunks_exact(2).map(|f| f[0] as i32).collect();
            assert!(out.chunks_exact(2).all(|f| f[0] == f[1]), "both sides carry the same wave");
            // Past the resampler's start-up, a 440 Hz tone at half scale bends by at
            // most ~55 per sample step (amplitude x angular step squared).
            let settled = &left[4096..];
            assert!(settled.len() > 80_000, "about two seconds came out ({} frames)", left.len());
            let bend = settled.windows(3).map(|w| (w[2] - 2 * w[1] + w[0]).abs()).max().unwrap();
            assert!(bend < 80, "packets of {packet_frames}: jump of {bend} in the output");
            let peak = settled.iter().map(|s| s.abs()).max().unwrap();
            assert!((16_000..=16_800).contains(&peak), "level kept: peak {peak}");
        }
    }

    /// End to end on a real MP3 (set NTS_TEST_MP3; made by the release check, not part of the repo).
    #[test]
    #[ignore]
    fn decodes_a_real_mp3_into_the_feed() {
        let path = std::env::var("NTS_TEST_MP3").expect("NTS_TEST_MP3");
        let seconds: f32 = std::env::var("NTS_TEST_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(60.0);
        let feed = Arc::new(Feed::new(2.5));
        let stop = AtomicBool::new(false);
        // A listener that drains the feed as fast as it fills, counting what it hears.
        let listener = {
            let feed = feed.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0i16; 4800];
                let (mut heard, mut loud, mut quiet_polls) = (0u64, 0u64, 0u32);
                while quiet_polls < 200 {
                    if feed.pull(&mut buf) && buf.iter().any(|s| *s != 0) {
                        heard += buf.len() as u64 / 2;
                        loud += buf.iter().filter(|s| s.unsigned_abs() > 8000).count() as u64;
                        quiet_polls = 0;
                    } else {
                        quiet_polls += 1;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                (heard, loud)
            })
        };
        let started = std::time::Instant::now();
        let cpu0 = cpu_seconds();
        let end = decode(1, std::fs::File::open(&path).unwrap(), "audio/mpeg", &feed, &stop);
        let cpu = cpu_seconds() - cpu0;
        let wall = started.elapsed().as_secs_f32();
        assert_eq!(end, Err("stream ended".to_string()));
        let (heard, loud) = listener.join().unwrap();
        let heard_seconds = heard as f32 / RATE as f32;
        println!("decoded {seconds:.0} s of MP3 in {wall:.2} s wall; decoder thread CPU {cpu:.3} s = {:.2}% of one core at real time; listener heard {heard_seconds:.1} s", cpu / seconds * 100.0);
        assert!(heard_seconds > seconds - 4.0 && heard_seconds <= seconds + 0.5, "heard {heard_seconds} of {seconds} s");
        assert!(loud > heard / 100, "the audio came through at level ({loud} loud samples in {heard} frames)");
    }

    /// CPU time of the calling thread, in seconds.
    fn cpu_seconds() -> f32 {
        let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
        let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 2..].split(' ').collect();
        (fields[11].parse::<f32>().unwrap() + fields[12].parse::<f32>().unwrap()) / 100.0
    }

    #[test]
    fn mono_is_duplicated() {
        let mut c = Converter::new(48_000, 1).unwrap();
        let out = c.convert(&[0.5, -0.5]);
        assert_eq!(out, &[16383, 16383, -16383, -16383]);
    }
}

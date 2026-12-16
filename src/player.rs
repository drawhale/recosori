//! 녹음 원본(audio.wav) 재생. 기본 출력 장치로 내보내고, 파일은 통째로 올리지 않고 필요한 만큼씩 읽는다.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use serde_json::json;

use crate::log;

/// 한 번에 읽어 두는 샘플 수 (16비트 모노).
const READ_SAMPLES: usize = 8192;

/// 모노 16비트 wav 에서 소리를 꺼내는 쪽. 출력 스트림의 콜백과 UI 가 함께 쓴다.
struct Source<R> {
    reader: R,
    data_start: u64,
    /// 전체 샘플 수.
    frames: u64,
    rate: u32,
    /// 지금 위치(원본 샘플 단위). 출력 샘플레이트가 달라서 소수다.
    pos: f64,
    playing: bool,
    buf: Vec<i16>,
    buf_start: u64,
}

impl<R: Read + Seek> Source<R> {
    /// wav 머리글을 읽는다. 앱이 죽어 머리글의 길이가 실제보다 짧거나 길어도 파일 크기에 맞춘다.
    fn open(mut reader: R) -> Result<Self, String> {
        let file_len = reader.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        reader.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        let mut riff = [0u8; 12];
        reader.read_exact(&mut riff).map_err(|_| "wav 파일이 아닙니다")?;
        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return Err("wav 파일이 아닙니다".into());
        }
        let mut rate = None;
        loop {
            let mut head = [0u8; 8];
            reader.read_exact(&mut head).map_err(|_| "소리 데이터가 없습니다")?;
            let len = u32::from_le_bytes(head[4..8].try_into().unwrap()) as u64;
            match &head[0..4] {
                b"fmt " => {
                    let mut fmt = [0u8; 16];
                    reader.read_exact(&mut fmt).map_err(|_| "wav 형식 정보가 잘렸습니다")?;
                    let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
                    let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
                    if u16::from_le_bytes([fmt[0], fmt[1]]) != 1 || channels != 1 || bits != 16 {
                        return Err("모노 16비트 PCM wav 만 재생할 수 있습니다".into());
                    }
                    rate = Some(u32::from_le_bytes(fmt[4..8].try_into().unwrap()));
                    reader.seek(SeekFrom::Current(len as i64 - 16)).map_err(|e| e.to_string())?;
                }
                b"data" => {
                    let rate = rate.ok_or("wav 형식 정보가 없습니다")?;
                    let data_start = reader.stream_position().map_err(|e| e.to_string())?;
                    let len = len.min(file_len - data_start);
                    return Ok(Self { reader, data_start, frames: len / 2, rate, pos: 0.0, playing: false, buf: Vec::new(), buf_start: 0 });
                }
                _ => {
                    reader.seek(SeekFrom::Current(len as i64 + (len & 1) as i64)).map_err(|e| e.to_string())?;
                }
            }
        }
    }

    fn duration_ms(&self) -> u64 {
        self.frames * 1000 / self.rate as u64
    }

    fn pos_ms(&self) -> u64 {
        (self.pos * 1000.0 / self.rate as f64) as u64
    }

    fn seek_ms(&mut self, ms: u64) {
        self.pos = (ms as f64 * self.rate as f64 / 1000.0).min(self.frames as f64);
    }

    /// `i` 번째 샘플(-1..1). 읽어 둔 범위 밖이면 그 자리부터 다시 읽는다.
    fn sample(&mut self, i: u64) -> f32 {
        if i >= self.frames {
            return 0.0;
        }
        if i < self.buf_start || i >= self.buf_start + self.buf.len() as u64 {
            self.buf.clear();
            self.buf_start = i;
            let want = READ_SAMPLES.min((self.frames - i) as usize);
            let mut bytes = vec![0u8; want * 2];
            let read = self.reader.seek(SeekFrom::Start(self.data_start + i * 2)).and_then(|_| self.reader.read_exact(&mut bytes));
            if let Err(e) = read {
                log::error("playback_read_failed", json!({ "error": e.to_string(), "sample": i }));
                self.playing = false;
                return 0.0;
            }
            self.buf.extend(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
        }
        self.buf[(i - self.buf_start) as usize] as f32 / 32768.0
    }

    /// 출력 샘플레이트 `out_rate` 로 `out` 을 채운다. 사이 값은 앞뒤 샘플로 이어 붙인다.
    /// 끝에 닿으면 멈추고 처음으로 돌아간다.
    fn fill(&mut self, out: &mut [f32], channels: usize, out_rate: u32) {
        let step = self.rate as f64 / out_rate as f64;
        for frame in out.chunks_mut(channels) {
            let value = if self.playing && self.pos < self.frames as f64 {
                let i = self.pos as u64;
                let t = (self.pos - i as f64) as f32;
                let (a, b) = (self.sample(i), self.sample(i + 1));
                self.pos += step;
                a + (b - a) * t
            } else {
                if self.playing {
                    self.playing = false;
                    self.pos = 0.0;
                }
                0.0
            };
            frame.fill(value);
        }
    }
}

type Shared = Arc<Mutex<Source<BufReader<File>>>>;

/// 기록 하나의 원본을 재생한다. 출력 스트림은 처음 재생할 때 연다.
pub struct Player {
    source: Shared,
    stream: Option<cpal::Stream>,
}

impl Player {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let source = Source::open(BufReader::new(file))?;
        Ok(Self { source: Arc::new(Mutex::new(source)), stream: None })
    }

    fn with<T>(&self, f: impl FnOnce(&mut Source<BufReader<File>>) -> T) -> T {
        f(&mut self.source.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn duration_ms(&self) -> u64 {
        self.with(|s| s.duration_ms())
    }

    pub fn pos_ms(&self) -> u64 {
        self.with(|s| s.pos_ms())
    }

    pub fn is_playing(&self) -> bool {
        self.with(|s| s.playing)
    }

    pub fn seek_ms(&self, ms: u64) {
        self.with(|s| s.seek_ms(ms));
    }

    pub fn set_playing(&mut self, playing: bool) -> Result<(), String> {
        if playing && self.stream.is_none() {
            self.stream = Some(open_output(self.source.clone())?);
        }
        self.with(|s| s.playing = playing);
        Ok(())
    }
}

fn open_output(source: Shared) -> Result<cpal::Stream, String> {
    let device = cpal::default_host().default_output_device().ok_or("소리를 낼 출력 장치가 없습니다")?;
    let config = device.default_output_config().map_err(|e| format!("출력 장치 설정을 읽을 수 없습니다: {e}"))?;
    let stream = match config.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, source),
        SampleFormat::I16 => build::<i16>(&device, &config, source),
        SampleFormat::I32 => build::<i32>(&device, &config, source),
        other => Err(format!("지원하지 않는 출력 샘플 형식입니다: {other}")),
    }?;
    stream.play().map_err(|e| format!("재생을 시작할 수 없습니다: {e}"))?;
    Ok(stream)
}

fn build<T>(device: &cpal::Device, config: &cpal::SupportedStreamConfig, source: Shared) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels() as usize;
    let rate = config.sample_rate();
    let mut scratch: Vec<f32> = Vec::new();
    device
        .build_output_stream(
            config.clone().into(),
            move |out: &mut [T], _: &_| {
                scratch.resize(out.len(), 0.0);
                // UI 가 위치를 옮기는 중이면 이번 조각은 무음으로 둔다. 콜백이 기다리면 소리가 끊긴다.
                match source.try_lock() {
                    Ok(mut s) => s.fill(&mut scratch, channels, rate),
                    Err(_) => scratch.fill(0.0),
                }
                for (o, v) in out.iter_mut().zip(&scratch) {
                    *o = T::from_sample(*v);
                }
            },
            |e| log::warn("playback_stream_error", json!({ "error": e.to_string() })),
            None,
        )
        .map_err(|e| format!("출력 장치를 열 수 없습니다: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn wav(rate: u32, samples: &[i16], header_len: Option<u32>) -> Cursor<Vec<u8>> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let len = header_len.unwrap_or(data.len() as u32);
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + len).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&[1, 0, 1, 0]);
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * 2).to_le_bytes());
        b.extend_from_slice(&[2, 0, 16, 0]);
        b.extend_from_slice(b"data");
        b.extend_from_slice(&len.to_le_bytes());
        b.extend_from_slice(&data);
        Cursor::new(b)
    }

    #[test]
    fn reads_length_even_when_header_is_stale() {
        let samples = vec![0i16; 16_000];
        assert_eq!(Source::open(wav(16_000, &samples, None)).unwrap().duration_ms(), 1000);
        // 앱이 죽어 머리글 길이가 실제 파일보다 길게 적혀 있어도, 파일에 있는 만큼만 재생한다.
        assert_eq!(Source::open(wav(16_000, &samples, Some(u32::MAX - 100))).unwrap().duration_ms(), 1000);
        assert!(Source::open(Cursor::new(b"not a wav".to_vec())).is_err());
    }

    #[test]
    fn resamples_seeks_and_stops_at_end() {
        // 0, 1000, 2000, ... 으로 오르는 소리를 두 배 빠른 출력(스테레오)으로 내보낸다.
        let samples: Vec<i16> = (0..20_000).map(|i| (i % 30) as i16 * 1000).collect();
        let mut s = Source::open(wav(8_000, &samples, None)).unwrap();
        s.playing = true;
        let mut out = vec![0.0; 6];
        s.fill(&mut out, 2, 16_000);
        let k = 1000.0 / 32768.0;
        let expect = [0.0, 0.0, 0.5 * k, 0.5 * k, k, k];
        assert!(out.iter().zip(expect).all(|(a, b)| (a - b).abs() < 1e-6), "사이 값을 이어 붙여야 한다: {out:?}");

        // 읽어 둔 범위 밖으로 옮겨도 그 자리 소리가 나온다.
        s.seek_ms(2000);
        assert_eq!(s.pos_ms(), 2000);
        let mut one = vec![0.0; 1];
        s.fill(&mut one, 1, 8_000);
        assert!((one[0] - (16_000 % 30) as f32 * k).abs() < 1e-6);

        // 끝에 닿으면 멈추고 처음으로 돌아간다.
        s.seek_ms(2_499);
        let mut tail = vec![0.0; 100];
        s.fill(&mut tail, 1, 8_000);
        assert!(!s.playing && s.pos_ms() == 0);
    }

    /// 실제 출력 장치로 무음 파일을 재생해 위치가 실제 시간만큼 나아가는지 본다: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn plays_on_real_output_device() {
        let path = std::env::temp_dir().join(format!("recosori-play-test-{}.wav", std::process::id()));
        std::fs::write(&path, wav(16_000, &vec![0i16; 16_000 * 5], None).into_inner()).unwrap();
        let mut player = Player::open(&path).unwrap();
        assert_eq!(player.duration_ms(), 5000);
        player.seek_ms(1000);
        player.set_playing(true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let pos = player.pos_ms();
        player.set_playing(false).unwrap();
        std::fs::remove_file(&path).unwrap();
        println!("pos after 1.5s from 1.0s: {pos}ms");
        assert!((2300..=2700).contains(&pos), "1초에서 1.5초 재생하면 2.5초 근처여야 한다: {pos}");
    }
}

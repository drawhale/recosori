//! 기본 마이크 캡처. 모노 s16le 로 바꿔 100ms 단위로 STT 채널에 넣고, 같은 소리를 wav 파일에도 쓴다.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::log;

/// 채널에 쌓아 둘 수 있는 오디오 길이(100ms 조각 수). 네트워크가 끊겨도 이만큼은 버틴다.
pub const BUFFER_CHUNKS: usize = 1200;

/// STT 로 넘기는 것.
pub enum Frame {
    /// 모노 s16le 소리.
    Audio(Vec<u8>),
    /// 지금까지 보낸 소리를 모두 확정해 달라는 요청. 일시정지할 때 보낸다.
    Finalize,
}

/// 캡처한 소리를 STT 채널로 넘기는 문. 일시정지 중에는 소리를 버린다.
struct Gate {
    tx: mpsc::Sender<Frame>,
    /// 원본 저장 스레드로 보낸다. 파일 쓰기가 캡처 콜백을 막지 않게 스레드를 나눈다.
    wav: std_mpsc::Sender<Vec<u8>>,
    paused: Arc<AtomicBool>,
    was_paused: bool,
    /// 채널이 가득 차서 연달아 버린 조각 수.
    dropped: u64,
    /// 200ms 분량의 바이트 수. Soniox 는 확정 요청 앞에 이만큼의 무음을 권한다.
    silence: usize,
}

impl Gate {
    fn send(&mut self, chunk: Vec<u8>) {
        let paused = self.paused.load(Ordering::Relaxed);
        // 채널이 가득 차면(오래 끊긴 네트워크) 이 조각은 버린다. 메모리는 늘지 않는다.
        if !paused {
            // STT 채널이 가득 차서 버리는 조각도 원본에는 남긴다.
            let _ = self.wav.send(chunk.clone());
            match self.tx.try_send(Frame::Audio(chunk)) {
                Ok(()) if self.dropped > 0 => {
                    log::warn("audio_drop_ended", json!({ "dropped_chunks": self.dropped }));
                    self.dropped = 0;
                }
                Err(TrySendError::Full(_)) => {
                    if self.dropped == 0 {
                        log::warn("audio_dropped", json!({ "reason": "STT 로 보내는 버퍼가 가득 찼다" }));
                    }
                    self.dropped += 1;
                }
                _ => {}
            }
        } else if !self.was_paused {
            let _ = self.tx.try_send(Frame::Audio(vec![0; self.silence]));
            let _ = self.tx.try_send(Frame::Finalize);
        }
        self.was_paused = paused;
    }
}

pub struct Mic {
    pub sample_rate: u32,
    /// 고른 마이크를 찾지 못해 기본 마이크로 녹음한다.
    pub fell_back: bool,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
}

impl Mic {
    /// 마이크를 열고 캡처를 시작한다. 캡처가 끝나면 `tx` 가 drop 되어 STT 스트림 끝을 알린다.
    /// 일시정지 구간을 뺀 소리는 `wav_path` 에 저장한다. `mic` 이 비어 있으면 시스템 기본 마이크를 쓴다.
    pub fn start(tx: mpsc::Sender<Frame>, wav_path: &Path, mic: &str) -> Result<Self, String> {
        let file = File::create(wav_path).map_err(|e| format!("녹음 파일을 만들 수 없습니다: {e}"))?;
        let (wav_tx, wav_rx) = std_mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let (ready_tx, ready_rx) = std_mpsc::channel();

        // cpal::Stream 은 스레드를 옮길 수 없어서, 만든 스레드가 끝까지 들고 있는다.
        std::thread::spawn({
            let (stop, failed, level) = (stop.clone(), failed.clone(), level.clone());
            let mic = mic.to_string();
            let mut gate = Gate { tx, wav: wav_tx, paused: paused.clone(), was_paused: false, dropped: 0, silence: 0 };
            move || {
                // 개발용: 마이크 대신 16kHz 모노 s16 wav 를 실시간 속도로 흘리고, 끝나면 무음을 보낸다.
                // 값이 파일 경로가 아니면 처음부터 무음이다.
                if let Some(path) = std::env::var_os("RECOSORI_FAKE_MIC") {
                    let wav = std::fs::read(path).unwrap_or_default();
                    let start = wav.windows(4).position(|w| w == b"data").map_or(wav.len(), |p| p + 8);
                    let mut chunks = wav[start..].chunks(3200);
                    gate.silence = 6400;
                    let _ = ready_tx.send(Ok((16_000, false)));
                    while !stop.load(Ordering::Relaxed) {
                        let chunk = chunks.next().map_or_else(|| vec![0u8; 3200], <[u8]>::to_vec);
                        let peak = chunk.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs()).max().unwrap_or(0);
                        level.fetch_max((peak as f32 / 32768.0).to_bits(), Ordering::Relaxed);
                        gate.send(chunk);
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    return;
                }
                let stream = match open(&mic, gate, level, failed) {
                    Ok((stream, rate, fell_back)) => {
                        let _ = ready_tx.send(Ok((rate, fell_back)));
                        stream
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                drop(stream);
            }
        });

        let (sample_rate, fell_back) = ready_rx.recv().map_err(|_| "마이크를 시작하지 못했습니다".to_string())??;
        std::thread::spawn(move || write_wav(file, sample_rate, wav_rx));
        Ok(Self { sample_rate, fell_back, stop, paused, failed, level })
    }

    /// 일시정지하면 마이크는 열어 둔 채 소리만 버린다.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// 장치가 뽑히는 등 캡처 중 오류가 났는지.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// 마지막으로 읽은 뒤의 최대 입력 크기(0..1).
    pub fn take_level(&self) -> f32 {
        f32::from_bits(self.level.swap(0, Ordering::Relaxed))
    }
}

/// 받은 조각을 wav 로 이어 쓴다. 조각마다 헤더의 길이를 고쳐 써서, 앱이 죽어도 그때까지의 파일은 열린다.
/// 보내는 쪽(Gate)이 drop 되면 끝난다.
fn write_wav(mut file: File, sample_rate: u32, rx: std_mpsc::Receiver<Vec<u8>>) {
    let mut data_len = 0u32;
    let mut result = file.write_all(&wav_header(sample_rate, 0));
    for chunk in rx {
        if result.is_err() {
            continue;
        }
        data_len = data_len.saturating_add(chunk.len() as u32);
        result = file
            .write_all(&chunk)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| file.write_all(&wav_header(sample_rate, data_len)))
            .and_then(|()| file.seek(SeekFrom::End(0)).map(drop));
    }
    if let Err(e) = result {
        log::error("wav_write_failed", json!({ "error": e.to_string(), "written_bytes": data_len }));
    }
}

/// 모노 16비트 PCM wav 헤더(44바이트).
fn wav_header(sample_rate: u32, data_len: u32) -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&data_len.saturating_add(36).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&1u16.to_le_bytes()); // 모노
    h.extend_from_slice(&sample_rate.to_le_bytes());
    h.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_len.to_le_bytes());
    h
}

/// 연결된 입력 장치의 이름들.
pub fn input_names() -> Vec<String> {
    let devices = match cpal::default_host().input_devices() {
        Ok(devices) => devices,
        Err(e) => {
            log::warn("mic_list_failed", json!({ "error": e.to_string() }));
            return Vec::new();
        }
    };
    devices.filter_map(|d| d.description().ok().map(|d| d.name().to_string())).collect()
}

/// `mic` 이름의 장치를 연다. 없으면 기본 마이크를 연다. (스트림, 샘플레이트, 기본으로 대신 열었는지)
fn open(
    mic: &str,
    gate: Gate,
    level: Arc<AtomicU32>,
    failed: Arc<AtomicBool>,
) -> Result<(cpal::Stream, u32, bool), String> {
    let host = cpal::default_host();
    let chosen = if mic.is_empty() {
        None
    } else {
        host.input_devices().ok().and_then(|mut ds| ds.find(|d| d.description().is_ok_and(|d| d.name() == mic)))
    };
    let fell_back = !mic.is_empty() && chosen.is_none();
    if fell_back {
        log::warn("mic_not_found", json!({ "mic": mic }));
    }
    let device = match chosen {
        Some(device) => device,
        None => host.default_input_device().ok_or("사용할 수 있는 마이크가 없습니다")?,
    };
    let config = device.default_input_config().map_err(|e| format!("마이크 설정을 읽을 수 없습니다: {e}"))?;
    let stream = match config.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, gate, level, failed),
        SampleFormat::I16 => build::<i16>(&device, &config, gate, level, failed),
        SampleFormat::I32 => build::<i32>(&device, &config, gate, level, failed),
        other => Err(format!("지원하지 않는 마이크 샘플 형식입니다: {other}")),
    }?;
    stream.play().map_err(|e| format!("마이크를 시작할 수 없습니다: {e}"))?;
    Ok((stream, config.sample_rate(), fell_back))
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    mut gate: Gate,
    level: Arc<AtomicU32>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels() as usize;
    let chunk_bytes = (config.sample_rate() / 10) as usize * 2;
    let mut buf: Vec<u8> = Vec::with_capacity(chunk_bytes * 2);
    gate.silence = chunk_bytes * 2;
    device
        .build_input_stream(
            config.clone().into(),
            move |data: &[T], _: &_| {
                let mut peak = 0f32;
                for frame in data.chunks(channels) {
                    let s = frame.iter().map(|&x| f32::from_sample(x)).sum::<f32>() / channels as f32;
                    peak = peak.max(s.abs());
                    buf.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
                }
                // 양수 f32 는 비트 표현의 크기 순서가 값의 순서와 같다.
                level.fetch_max(peak.min(1.0).to_bits(), Ordering::Relaxed);
                while buf.len() >= chunk_bytes {
                    let rest = buf.split_off(chunk_bytes);
                    gate.send(std::mem::replace(&mut buf, rest));
                }
            },
            move |e: cpal::Error| {
                // 소리가 잠깐 튀거나(Xrun), 실시간 우선순위를 못 받았거나, 장치가 자동으로 바뀐 것은
                // 녹음을 이어 갈 수 있다. 첫 녹음을 시작할 때 Xrun 이 한 번 나는데, 이걸로 녹음을 끊으면 안 된다.
                match e.kind() {
                    ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => {
                        log::warn("mic_stream_glitch", json!({ "error": e.to_string() }));
                    }
                    _ => {
                        log::error("mic_stream_error", json!({ "error": e.to_string() }));
                        failed.store(true, Ordering::Relaxed);
                    }
                }
            },
            None,
        )
        .map_err(|e| format!("마이크를 열 수 없습니다: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_len(bytes: &[u8]) -> u32 {
        u32::from_le_bytes(bytes[40..44].try_into().unwrap())
    }

    #[test]
    fn wav_stays_readable_while_and_after_writing() {
        let path = std::env::temp_dir().join(format!("recosori-wav-test-{}.wav", std::process::id()));
        let (tx, rx) = std_mpsc::channel();
        let writer = std::thread::spawn({
            let file = File::create(&path).unwrap();
            move || write_wav(file, 16_000, rx)
        });
        tx.send(vec![1u8; 3200]).unwrap();
        tx.send(vec![2u8; 3200]).unwrap();
        // 아직 끝나지 않은(앱이 죽은) 상태에서도 헤더 길이가 쓴 만큼 맞아야 한다.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::fs::read(&path).map_or(0, |b| b.len()) < 44 + 6400 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mid = std::fs::read(&path).unwrap();
        assert_eq!(data_len(&mid), 6400);
        drop(tx);
        writer.join().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 6400);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 16_000);
        assert_eq!(data_len(&bytes), 6400);
        assert_eq!(bytes.len(), 44 + 6400);
        assert_eq!((bytes[44], bytes[44 + 3200]), (1, 2));
    }
}

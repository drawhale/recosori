//! 기본 마이크 녹음. 들어온 소리를 wav 로 저장하면서 STT 스트림으로 보낸다.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use tokio::sync::mpsc;

use crate::audio_file::{downmix_to_i16, to_le_bytes};

const NO_INPUT_LIMIT: Duration = Duration::from_secs(5);

/// 녹음 제어. UI 가 켜고 끄고, 녹음 스레드가 읽는다.
#[derive(Default)]
pub struct MicControl {
    /// 켜지면 녹음을 끝낸다.
    pub stop: AtomicBool,
    /// 켜져 있는 동안은 wav 에도 쓰지 않고 STT 로도 보내지 않는다.
    pub paused: AtomicBool,
}

pub struct Mic {
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
    name: String,
}

impl Mic {
    pub fn open_default() -> Result<Self, String> {
        let device = cpal::default_host().default_input_device().ok_or("사용할 수 있는 마이크가 없습니다")?;
        let config = device.default_input_config().map_err(|e| format!("마이크 설정을 읽을 수 없습니다: {e}"))?;
        let name = device.description().map_or("마이크".into(), |d| d.name().to_string());
        Ok(Self { device, config, name })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sample_rate(&self) -> u32 {
        self.config.sample_rate()
    }

    /// 녹음 스레드를 시작한다. 모노 s16 으로 바꿔 `wav_path` 에 쓰고, 100ms 단위로 `audio` 에 보낸다.
    /// `progress` 는 지금까지 녹음한 길이(ms, 일시 정지 구간 제외). 끝나면 `audio` 를 drop 해서 STT 스트림 끝을 알린다.
    pub fn record(
        self,
        wav_path: PathBuf,
        audio: mpsc::Sender<Vec<u8>>,
        control: Arc<MicControl>,
        mut progress: impl FnMut(u64) + Send + 'static,
    ) -> JoinHandle<Result<(), String>> {
        std::thread::spawn(move || {
            let rate = self.sample_rate();
            let channels = self.config.channels() as usize;
            let (tx, rx) = std::sync::mpsc::channel::<Vec<i16>>();
            let stream_error: Arc<Mutex<Option<String>>> = Arc::default();

            let stream = match self.config.sample_format() {
                SampleFormat::F32 => build::<f32>(&self.device, &self.config, channels, tx, stream_error.clone()),
                SampleFormat::I16 => build::<i16>(&self.device, &self.config, channels, tx, stream_error.clone()),
                SampleFormat::I32 => build::<i32>(&self.device, &self.config, channels, tx, stream_error.clone()),
                other => Err(format!("지원하지 않는 마이크 샘플 형식입니다: {other}")),
            }?;
            stream.play().map_err(|e| format!("마이크를 시작할 수 없습니다: {e}"))?;

            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: rate,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut wav = hound::WavWriter::create(&wav_path, spec).map_err(|e| format!("녹음 파일을 만들 수 없습니다: {e}"))?;

            let chunk = (rate / 10) as usize;
            let mut pending: Vec<i16> = Vec::with_capacity(chunk * 2);
            let mut recorded: u64 = 0;
            let started = std::time::Instant::now();
            let mut heard = false;
            while !control.stop.load(Ordering::Relaxed) {
                if let Some(e) = stream_error.lock().unwrap().take() {
                    return Err(format!("마이크 오류: {e}"));
                }
                let samples = match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(s) => s,
                    // macOS 는 마이크 권한이 없으면 오류 없이 소리를 한 번도 넘기지 않는다.
                    Err(RecvTimeoutError::Timeout) if !heard && started.elapsed() > NO_INPUT_LIMIT => {
                        return Err("마이크 소리가 들어오지 않습니다. 시스템 설정 › 개인정보 보호 및 보안 › 마이크에서 이 앱을 실행한 앱(터미널 등)을 허용한 뒤 다시 녹음해 주세요.".into());
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return Err("마이크 연결이 끊겼습니다".into()),
                };
                heard = true;
                if control.paused.load(Ordering::Relaxed) {
                    continue;
                }
                for &s in &samples {
                    wav.write_sample(s).map_err(|e| format!("녹음 파일 쓰기 실패: {e}"))?;
                }
                pending.extend(samples);
                while pending.len() >= chunk {
                    // STT 쪽이 먼저 끝나면 전송은 실패한다 (오류는 이벤트로 전달된다). 녹음은 계속 파일에 남긴다.
                    let _ = audio.blocking_send(to_le_bytes(&pending[..chunk]));
                    pending.drain(..chunk);
                    recorded += chunk as u64;
                    progress(recorded * 1000 / rate as u64);
                }
            }
            drop(stream);
            if !pending.is_empty() {
                let _ = audio.blocking_send(to_le_bytes(&pending));
                recorded += pending.len() as u64;
                progress(recorded * 1000 / rate as u64);
            }
            wav.finalize().map_err(|e| format!("녹음 파일 마무리 실패: {e}"))?;
            Ok(())
        })
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    channels: usize,
    tx: std::sync::mpsc::Sender<Vec<i16>>,
    stream_error: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut scratch: Vec<f32> = Vec::new();
    device
        .build_input_stream(
            config.clone().into(),
            move |data: &[T], _: &_| {
                scratch.clear();
                scratch.extend(data.iter().map(|&s| f32::from_sample(s)));
                let _ = tx.send(downmix_to_i16(&scratch, channels));
            },
            move |e| {
                *stream_error.lock().unwrap() = Some(e.to_string());
            },
            None,
        )
        .map_err(|e| format!("마이크를 열 수 없습니다: {e}"))
}

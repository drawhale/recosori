//! 음성 파일(m4a, mp3, wav, flac ...)을 모노 PCM s16 으로 변환하고,
//! STT 스트림에 실시간 속도로 흘려보낸다.
//! Soniox 실시간 API 는 실시간 속도 전송을 요구한다 (docs: stt/rt/error-handling › Real-time cadence).

use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use tokio::sync::mpsc;

pub struct FileDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    sample_rate: u32,
    duration_ms: Option<u64>,
    scratch: Vec<f32>,
}

impl FileDecoder {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("파일을 열 수 없습니다: {e}"))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| format!("지원하지 않는 파일 형식입니다: {e}"))?;
        let track = format.default_track(TrackType::Audio).ok_or("오디오 트랙이 없습니다")?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or("오디오 코덱 정보를 읽을 수 없습니다")?;
        let sample_rate = params.sample_rate.ok_or("샘플레이트를 알 수 없는 파일입니다")?;
        let duration_ms = track.num_frames.map(|n| n * 1000 / sample_rate as u64);
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(|e| format!("지원하지 않는 코덱입니다: {e}"))?;
        let track_id = track.id;
        Ok(Self { format, decoder, track_id, sample_rate, duration_ms, scratch: Vec::new() })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }

    /// 다음 패킷을 모노 s16 으로 디코딩한다. 파일 끝이면 None.
    pub fn next_mono(&mut self) -> Result<Option<Vec<i16>>, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(None),
                Err(e) => return Err(format!("파일 읽기 오류: {e}")),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    let channels = buf.spec().channels().count().max(1);
                    self.scratch.resize(buf.samples_interleaved(), 0.0);
                    buf.copy_to_slice_interleaved(&mut self.scratch);
                    return Ok(Some(downmix_to_i16(&self.scratch, channels)));
                }
                // 손상된 패킷 하나는 건너뛴다.
                Err(SymError::DecodeError(_)) => continue,
                Err(e) => return Err(format!("디코딩 오류: {e}")),
            }
        }
    }
}

/// interleaved f32 [-1, 1] → 모노 i16 (채널 평균).
pub fn downmix_to_i16(interleaved: &[f32], channels: usize) -> Vec<i16> {
    interleaved
        .chunks_exact(channels)
        .map(|frame| {
            let avg = frame.iter().sum::<f32>() / channels as f32;
            (avg.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
        })
        .collect()
}

/// 모노 i16 → PCM s16le 바이트.
pub fn to_le_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// 파일을 100ms 청크로 실시간 속도에 맞춰 보낸다.
/// `progress` 는 지금까지 보낸 오디오 길이(ms). `cancel` 이 켜지면 멈춘다.
/// 끝나면 `audio` 를 drop 해서 STT 스트림 끝을 알린다.
pub fn stream_realtime(
    mut decoder: FileDecoder,
    audio: mpsc::Sender<Vec<u8>>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<(), String> {
    let rate = decoder.sample_rate as u64;
    let chunk = (rate / 10) as usize;
    let mut pending: Vec<i16> = Vec::with_capacity(chunk * 2);
    let mut sent: u64 = 0;
    let mut eof = false;
    let started = Instant::now();

    while !cancel.load(Ordering::Relaxed) {
        while !eof && pending.len() < chunk {
            match decoder.next_mono()? {
                Some(samples) => pending.extend(samples),
                None => eof = true,
            }
        }
        if pending.is_empty() {
            break;
        }
        let n = pending.len().min(chunk);
        let bytes = to_le_bytes(&pending[..n]);
        pending.drain(..n);
        if audio.blocking_send(bytes).is_err() {
            break; // STT 쪽이 먼저 끝남 (오류는 이벤트로 전달된다)
        }
        sent += n as u64;
        progress(sent * 1000 / rate);

        let due = started + Duration::from_millis(sent * 1000 / rate);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_averages_channels() {
        let out = downmix_to_i16(&[1.0, 0.0, -1.0, -1.0, 0.5, 0.5], 2);
        assert_eq!(out, vec![16384, -32767, 16384]);
    }

    #[test]
    fn downmix_clamps() {
        assert_eq!(downmix_to_i16(&[2.0, -3.0], 1), vec![32767, -32767]);
    }

    #[test]
    fn le_bytes() {
        assert_eq!(to_le_bytes(&[1, -2]), vec![1, 0, 0xfe, 0xff]);
    }
}

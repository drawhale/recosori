//! STT 엔진 추상화. 엔진마다 `SttAdapter` 를 구현한다.

pub mod soniox;

use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub text: String,
    /// 화자 구분 라벨 ("1", "2", ...). 화자 구분을 끄면 None.
    pub speaker: Option<String>,
    pub start_ms: u32,
    pub end_ms: u32,
    pub is_final: bool,
}

#[derive(Debug)]
pub enum SttEvent {
    /// 한 번의 응답에 담긴 토큰. final 토큰은 한 번만 오고,
    /// non-final 토큰은 응답마다 통째로 교체된다.
    Tokens(Vec<Token>),
    /// 스트림이 정상적으로 끝났다.
    Finished,
    Error(String),
}

/// 엔진으로 보내는 원시 PCM(s16le) 형식.
#[derive(Debug, Clone, Copy)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

pub struct SttStream {
    /// PCM s16le 청크를 보낸다. drop 하면 스트림 끝을 알린다.
    pub audio: mpsc::Sender<Vec<u8>>,
    pub events: mpsc::Receiver<SttEvent>,
}

pub trait SttAdapter {
    fn start(&self, format: PcmFormat) -> SttStream;
}

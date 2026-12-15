//! Soniox 실시간 STT (WebSocket).
//! 문서: https://docs.soniox.com/stt/rt/real-time-transcription

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::Message;

use super::{PcmFormat, SttAdapter, SttEvent, SttStream, Token};

const URL: &str = "wss://stt-rt.soniox.com/transcribe-websocket";
const MODEL: &str = "stt-rt-v6";
/// 오디오가 이만큼 끊기면 keepalive 를 보낸다. 서버 유휴 제한은 20초.
const KEEPALIVE_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

pub struct SonioxAdapter {
    api_key: String,
    runtime: Handle,
    language_hints: Vec<String>,
}

impl SonioxAdapter {
    pub fn new(api_key: String, runtime: Handle, language_hints: &[&str]) -> Self {
        Self {
            api_key,
            runtime,
            language_hints: language_hints.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl SttAdapter for SonioxAdapter {
    fn start(&self, format: PcmFormat) -> SttStream {
        let (audio_tx, audio_rx) = mpsc::channel(64);
        let (event_tx, event_rx) = mpsc::channel(256);
        let config = start_config(format, &self.language_hints);
        let key = self.api_key.clone();
        self.runtime.spawn(async move {
            if let Err(e) = run(key, config, audio_rx, event_tx.clone()).await {
                let _ = event_tx.send(SttEvent::Error(e)).await;
            }
        });
        SttStream { audio: audio_tx, events: event_rx }
    }
}

fn start_config(format: PcmFormat, language_hints: &[String]) -> serde_json::Value {
    json!({
        "model": MODEL,
        "audio_format": "pcm_s16le",
        "sample_rate": format.sample_rate,
        "num_channels": format.channels,
        "language_hints": language_hints,
        "enable_speaker_diarization": true,
        "enable_endpoint_detection": true,
    })
}

async fn run(
    key: String,
    config: serde_json::Value,
    mut audio: mpsc::Receiver<Vec<u8>>,
    events: mpsc::Sender<SttEvent>,
) -> Result<(), String> {
    let mut request = URL.into_client_request().map_err(|e| e.to_string())?;
    let auth = format!("Bearer {key}").parse().map_err(|_| "API 키 형식이 올바르지 않습니다".to_string())?;
    request.headers_mut().insert(AUTHORIZATION, auth);

    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| format!("Soniox 연결 실패: {e}"))?;
    let (mut sink, mut stream) = ws.split();
    sink.send(Message::text(config.to_string()))
        .await
        .map_err(|e| format!("Soniox 설정 전송 실패: {e}"))?;

    // 오디오가 끝나면(송신자 drop) 빈 텍스트 프레임으로 스트림 끝을 알린다.
    // 녹음을 일시 정지해 오디오가 끊기면 keepalive 를 보낸다 (유휴 20초면 서버가 끊는다).
    let writer = tokio::spawn(async move {
        loop {
            let message = match tokio::time::timeout(KEEPALIVE_AFTER, audio.recv()).await {
                Ok(Some(chunk)) => Message::binary(chunk),
                Ok(None) => break,
                Err(_) => Message::text(r#"{"type":"keepalive"}"#),
            };
            if sink.send(message).await.is_err() {
                return;
            }
        }
        let _ = sink.send(Message::text("")).await;
    });

    let result = async {
        while let Some(msg) = stream.next().await {
            let msg = msg.map_err(|e| format!("Soniox 연결이 끊겼습니다: {e}"))?;
            let Message::Text(text) = msg else { continue };
            match parse_response(text.as_str())? {
                Response::Tokens(tokens) => {
                    if events.send(SttEvent::Tokens(tokens)).await.is_err() {
                        return Ok(()); // 받는 쪽이 사라짐
                    }
                }
                Response::Finished(tokens) => {
                    let _ = events.send(SttEvent::Tokens(tokens)).await;
                    let _ = events.send(SttEvent::Finished).await;
                    return Ok(());
                }
            }
        }
        Err("Soniox 연결이 finished 응답 없이 닫혔습니다".to_string())
    }
    .await;

    writer.abort();
    result
}

#[derive(Deserialize)]
struct RawResponse {
    #[serde(default)]
    tokens: Vec<RawToken>,
    #[serde(default)]
    finished: bool,
    error_code: Option<u32>,
    error_type: Option<String>,
    error_message: Option<String>,
}

#[derive(Deserialize)]
struct RawToken {
    text: String,
    start_ms: Option<u32>,
    end_ms: Option<u32>,
    #[serde(default)]
    is_final: bool,
    speaker: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Response {
    Tokens(Vec<Token>),
    Finished(Vec<Token>),
}

fn parse_response(text: &str) -> Result<Response, String> {
    let raw: RawResponse = serde_json::from_str(text).map_err(|e| format!("Soniox 응답 해석 실패: {e}"))?;
    if let Some(code) = raw.error_code {
        return Err(format!(
            "Soniox 오류 {code} ({}): {}",
            raw.error_type.unwrap_or_default(),
            raw.error_message.unwrap_or_default()
        ));
    }
    let tokens = raw
        .tokens
        .into_iter()
        .map(|t| Token {
            text: t.text,
            speaker: t.speaker,
            start_ms: t.start_ms.unwrap_or(0),
            end_ms: t.end_ms.unwrap_or(0),
            is_final: t.is_final,
        })
        .collect();
    Ok(if raw.finished { Response::Finished(tokens) } else { Response::Tokens(tokens) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tokens() {
        let r = parse_response(
            r#"{"tokens":[{"text":"안녕","start_ms":600,"end_ms":760,"confidence":0.97,"is_final":true,"speaker":"1"},
                          {"text":"하","is_final":false}],
                "final_audio_proc_ms":760,"total_audio_proc_ms":900}"#,
        )
        .unwrap();
        let Response::Tokens(t) = r else { panic!() };
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].speaker.as_deref(), Some("1"));
        assert_eq!((t[0].start_ms, t[0].end_ms, t[0].is_final), (600, 760, true));
        assert!(!t[1].is_final);
    }

    #[test]
    fn parses_finished() {
        let r = parse_response(r#"{"tokens":[],"finished":true}"#).unwrap();
        assert_eq!(r, Response::Finished(vec![]));
    }

    #[test]
    fn parses_error() {
        let e = parse_response(
            r#"{"error_code":401,"error_type":"unauthenticated","error_message":"Invalid API key."}"#,
        )
        .unwrap_err();
        assert!(e.contains("401") && e.contains("unauthenticated"));
    }
}

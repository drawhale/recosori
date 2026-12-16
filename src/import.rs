//! 녹음 파일 가져오기. Soniox 파일 전사(비동기) API 에 올려 받아쓴다.
//! 문서: https://docs.soniox.com/stt/async/async-transcription

use std::path::Path;
use std::time::Duration;

use reqwest::multipart::{Form, Part};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::store::Line;

const API: &str = "https://api.soniox.com/v1";
const MODEL: &str = "stt-async-v6";
const POLL: Duration = Duration::from_secs(2);
/// 상태 확인이 연달아 이만큼 실패하면 포기한다.
const POLL_FAILURES: u32 = 5;

pub struct Transcript {
    pub lines: Vec<Line>,
    pub duration_secs: u64,
}

#[derive(Deserialize)]
struct Token {
    text: String,
    #[serde(default)]
    start_ms: u64,
    #[serde(default)]
    end_ms: u64,
    speaker: Option<String>,
}

pub async fn transcribe(key: &str, path: &Path) -> Result<Transcript, String> {
    let client = Client::new();
    let part = Part::file(path).await.map_err(|e| format!("파일을 읽을 수 없습니다: {e}"))?;
    let file = send(client.post(format!("{API}/files")).bearer_auth(key).multipart(Form::new().part("file", part))).await?;
    let file_id = file["id"].as_str().ok_or("Soniox 가 파일 번호를 돌려주지 않았습니다")?;

    let result = run_job(&client, key, file_id).await;
    // 올린 파일은 스스로 지워야 한다. 실패해도 30일 뒤에는 Soniox 가 지운다.
    let _ = client.delete(format!("{API}/files/{file_id}")).bearer_auth(key).send().await;
    result
}

async fn run_job(client: &Client, key: &str, file_id: &str) -> Result<Transcript, String> {
    let body = json!({ "model": MODEL, "file_id": file_id, "language_hints": ["ko", "en"], "enable_speaker_diarization": true });
    let job = send(client.post(format!("{API}/transcriptions")).bearer_auth(key).json(&body)).await?;
    let url = format!("{API}/transcriptions/{}", job["id"].as_str().ok_or("Soniox 가 작업 번호를 돌려주지 않았습니다")?);

    let mut failures = 0;
    let result = loop {
        tokio::time::sleep(POLL).await;
        let job = match send(client.get(&url).bearer_auth(key)).await {
            Ok(job) => job,
            Err(e) if failures + 1 >= POLL_FAILURES => break Err(e),
            Err(_) => {
                failures += 1;
                continue;
            }
        };
        failures = 0;
        match job["status"].as_str() {
            Some("completed") => {
                let duration_secs = job["audio_duration_ms"].as_u64().unwrap_or(0) / 1000;
                break send(client.get(format!("{url}/transcript")).bearer_auth(key)).await.and_then(|transcript| {
                    let tokens: Vec<Token> = serde_json::from_value(transcript["tokens"].clone()).map_err(|e| e.to_string())?;
                    Ok(Transcript { lines: paragraphs(&tokens), duration_secs })
                });
            }
            // 문서의 스키마는 "error", 오류 안내 쪽은 "failed" 라고 적혀 있다.
            Some("error" | "failed") => {
                break Err(format!("받아쓰지 못했습니다: {}", job["error_message"].as_str().unwrap_or("알 수 없는 오류")));
            }
            _ => {}
        }
    };
    let _ = client.delete(&url).bearer_auth(key).send().await;
    result
}

async fn send(request: RequestBuilder) -> Result<Value, String> {
    let response = request.send().await.map_err(|e| format!("Soniox 에 연결하지 못했습니다: {e}"))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!("Soniox 오류 {}: {}", status.as_u16(), body["message"].as_str().unwrap_or_default()))
    }
}

/// 토큰을 문단으로 묶는다. 화자가 바뀌거나, 1초 넘게 쉬었거나, 충분히 길어진 뒤 문장이 끝나면 끊는다.
fn paragraphs(tokens: &[Token]) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut cur = Line::default();
    for token in tokens {
        let paused = token.start_ms.saturating_sub(cur.end_ms) >= 1000;
        let ended = cur.text.len() >= 120 && cur.text.ends_with(['.', '?', '!']);
        if !cur.text.is_empty() && (token.speaker != cur.speaker || paused || ended) {
            lines.push(std::mem::take(&mut cur));
        }
        if cur.text.is_empty() {
            cur.speaker = token.speaker.clone();
            cur.start_ms = token.start_ms;
            cur.text.push_str(token.text.trim_start());
        } else {
            cur.text.push_str(&token.text);
        }
        cur.end_ms = token.end_ms;
    }
    if !cur.text.is_empty() {
        lines.push(cur);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str, start_ms: u64, end_ms: u64, speaker: &str) -> Token {
        Token { text: text.into(), start_ms, end_ms, speaker: Some(speaker.into()) }
    }

    #[test]
    fn breaks_on_speaker_pause_and_long_sentence() {
        let long = "가".repeat(40);
        let tokens = [
            token(" 안녕", 100, 400, "1"),
            token("하세요.", 400, 900, "1"),
            token(" 네.", 950, 1200, "2"),
            token(" Hello.", 2500, 3000, "2"),
            token(&format!(" {long}."), 3100, 9000, "2"),
            token(" 다음", 9100, 9400, "2"),
        ];
        let lines = paragraphs(&tokens);
        let got: Vec<_> = lines.iter().map(|l| (l.start_ms, l.end_ms, l.speaker.as_deref().unwrap(), l.text.as_str())).collect();
        let merged = format!("Hello. {long}.");
        assert_eq!(got, [(100, 900, "1", "안녕하세요."), (950, 1200, "2", "네."), (2500, 9000, "2", merged.as_str()), (9100, 9400, "2", "다음")]);
    }
}

//! 기록 저장소. 기록 하나가 폴더 하나다:
//! `~/Library/Application Support/Recosori/records/<id>/{meta.json, transcript.txt, summary.txt, audio.wav}`

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Meta {
    pub title: String,
    /// 녹음을 시작한 시각 (유닉스 초).
    pub created: i64,
    pub duration_secs: u64,
    /// 화자 라벨("1", "2", ...) → 사용자가 붙인 이름.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub speakers: HashMap<String, String>,
}

/// 받아쓴 문단 하나. 파일에는 `[시작ms-끝ms|화자] 문단` 한 줄로 적는다.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Line {
    pub start_ms: u64,
    pub end_ms: u64,
    pub speaker: Option<String>,
    pub text: String,
}

impl Line {
    pub fn encode(&self) -> String {
        format!("[{}-{}|{}] {}\n", self.start_ms, self.end_ms, self.speaker.as_deref().unwrap_or(""), self.text)
    }

    fn decode(line: &str) -> Self {
        let plain = || Self { text: line.to_string(), ..Self::default() };
        let Some((head, text)) = line.strip_prefix('[').and_then(|r| r.split_once("] ")) else { return plain() };
        let Some((range, speaker)) = head.split_once('|') else {
            // 화자 분리 이전 형식: `[mm:ss] 문단` 또는 `[h:mm:ss] 문단`.
            let Some(secs) = head.split(':').try_fold(0u64, |acc, part| Some(acc * 60 + part.parse::<u64>().ok()?)) else { return plain() };
            return Self { start_ms: secs * 1000, end_ms: secs * 1000, speaker: None, text: text.to_string() };
        };
        let Some((Ok(start_ms), Ok(end_ms))) = range.split_once('-').map(|(s, e)| (s.parse(), e.parse())) else { return plain() };
        Self { start_ms, end_ms, speaker: (!speaker.is_empty()).then(|| speaker.to_string()), text: text.to_string() }
    }
}

#[derive(Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub soniox_api_key: String,
    /// 녹음할 마이크의 이름. 비어 있으면 시스템 기본 마이크.
    #[serde(default)]
    pub mic: String,
}

fn root() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Application Support/Recosori")
}

fn dir(id: &str) -> PathBuf {
    root().join("records").join(id)
}

pub fn load_config() -> Config {
    fs::read(root().join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_config(config: &Config) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::io::Write;
    fs::create_dir_all(root())?;
    // API 키가 들어 있으므로 본인만 읽을 수 있게 한다.
    let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(root().join("config.json"))?;
    file.write_all(&serde_json::to_vec_pretty(config)?)
}

/// 모든 기록, 최신순.
pub fn list() -> Vec<(String, Meta)> {
    let Ok(entries) = fs::read_dir(root().join("records")) else { return Vec::new() };
    let mut records: Vec<(String, Meta)> = entries
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().into_string().ok()?;
            let meta = serde_json::from_slice(&fs::read(e.path().join("meta.json")).ok()?).ok()?;
            Some((id, meta))
        })
        .collect();
    records.sort_by(|a, b| b.0.cmp(&a.0));
    records
}

/// 새 기록 폴더를 만들고, 받아쓴 글을 이어 쓸 파일을 연다.
pub fn create(id: &str, meta: &Meta) -> std::io::Result<fs::File> {
    fs::create_dir_all(dir(id))?;
    save_meta(id, meta)?;
    fs::File::create(dir(id).join("transcript.txt"))
}

/// 녹음 원본. 가져온 기록에는 없다.
pub fn audio_path(id: &str) -> PathBuf {
    dir(id).join("audio.wav")
}

pub fn save_meta(id: &str, meta: &Meta) -> std::io::Result<()> {
    fs::write(dir(id).join("meta.json"), serde_json::to_vec_pretty(meta)?)
}

pub fn read_lines(id: &str) -> Vec<Line> {
    let text = fs::read_to_string(dir(id).join("transcript.txt")).unwrap_or_default();
    text.lines().filter(|l| !l.is_empty()).map(Line::decode).collect()
}

pub fn read_summary(id: &str) -> String {
    fs::read_to_string(dir(id).join("summary.txt")).unwrap_or_default()
}

pub fn save_summary(id: &str, summary: &str) -> std::io::Result<()> {
    fs::write(dir(id).join("summary.txt"), summary)
}

pub fn delete(id: &str) -> std::io::Result<()> {
    fs::remove_dir_all(dir(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_round_trips() {
        let line = Line { start_ms: 12_300, end_ms: 18_450, speaker: Some("2".into()), text: "안녕 [hello] world".into() };
        assert_eq!(Line::decode(line.encode().trim_end()), line);
        let unknown = Line { speaker: None, ..line };
        assert_eq!(Line::decode(unknown.encode().trim_end()), unknown);
        assert_eq!(Line::decode("머리말 없는 줄").text, "머리말 없는 줄");
        let old = Line::decode("[1:02:03] 예전 형식");
        assert_eq!((old.start_ms, old.speaker.as_deref(), old.text.as_str()), (3_723_000, None, "예전 형식"));
    }
}

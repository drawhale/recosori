//! 기록 저장소. 기록 하나가 폴더 하나다:
//! `~/Library/Application Support/Recosori/records/<id>/{meta.json, transcript.txt, summary.txt}`

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone)]
pub struct Meta {
    pub title: String,
    /// 녹음을 시작한 시각 (유닉스 초).
    pub created: i64,
    pub duration_secs: u64,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub soniox_api_key: String,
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

pub fn save_meta(id: &str, meta: &Meta) -> std::io::Result<()> {
    fs::write(dir(id).join("meta.json"), serde_json::to_vec_pretty(meta)?)
}

/// 받아쓴 글을 (시각, 문단) 목록으로 읽는다. 파일의 한 줄은 `[mm:ss] 문단`.
pub fn read_lines(id: &str) -> Vec<(String, String)> {
    let text = fs::read_to_string(dir(id).join("transcript.txt")).unwrap_or_default();
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| match l.strip_prefix('[').and_then(|r| r.split_once("] ")) {
            Some((time, body)) => (time.to_string(), body.to_string()),
            None => (String::new(), l.to_string()),
        })
        .collect()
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

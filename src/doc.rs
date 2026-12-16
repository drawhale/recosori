//! 한 기록의 문단·화자와 화자별 발언 통계.

use crate::store::Line;

/// 타임라인을 이만큼의 칸으로 나눠 그린다. 문단이 아무리 많아도 화면 조각 수는 이 안에서 끝난다.
const BUCKETS: usize = 300;

#[derive(Default)]
pub struct Doc {
    /// 확정된 문단.
    pub lines: Vec<Line>,
    /// 화자 라벨("1", "2", ...). 처음 나온 순서이고, 이 순서가 화면의 색 번호다.
    pub speakers: Vec<String>,
}

pub struct Stat {
    pub key: String,
    pub spoken_ms: u64,
    /// 전체 발언 시간 중 이 화자의 비중 (0..1).
    pub share: f32,
    /// 발언 구간. (시작, 길이)이며 전체 길이 대비 비율(0..1).
    pub parts: Vec<(f32, f32)>,
}

impl Doc {
    pub fn new(lines: Vec<Line>) -> Self {
        let mut doc = Self::default();
        for line in &lines {
            doc.speaker_index(line.speaker.as_deref());
        }
        doc.lines = lines;
        doc
    }

    /// 화자의 번호. 처음 보는 화자면 등록한다. 화자를 모르면 -1.
    pub fn speaker_index(&mut self, key: Option<&str>) -> i32 {
        let Some(key) = key else { return -1 };
        let index = self.speakers.iter().position(|s| s == key).unwrap_or_else(|| {
            self.speakers.push(key.to_string());
            self.speakers.len() - 1
        });
        index as i32
    }

    /// 화자별 통계와 타임라인의 전체 길이(ms). `open` 은 아직 확정되지 않은 지금 문단.
    pub fn stats(&self, open: Option<&Line>, total_ms: u64) -> (Vec<Stat>, u64) {
        let lines = || self.lines.iter().chain(open);
        let total_ms = lines().map(|l| l.end_ms).max().unwrap_or(0).max(total_ms).max(1);
        let mut spoken = vec![0u64; self.speakers.len()];
        let mut buckets = vec![[false; BUCKETS]; self.speakers.len()];
        for line in lines() {
            let Some(s) = line.speaker.as_ref().and_then(|key| self.speakers.iter().position(|k| k == key)) else { continue };
            spoken[s] += line.end_ms.saturating_sub(line.start_ms);
            let bucket = |ms: u64| ((ms * BUCKETS as u64 / total_ms) as usize).min(BUCKETS - 1);
            buckets[s][bucket(line.start_ms)..=bucket(line.end_ms.max(line.start_ms))].fill(true);
        }
        let all: u64 = spoken.iter().sum::<u64>().max(1);
        let stats = self
            .speakers
            .iter()
            .enumerate()
            .map(|(s, key)| Stat {
                key: key.clone(),
                spoken_ms: spoken[s],
                share: spoken[s] as f32 / all as f32,
                parts: runs(&buckets[s]),
            })
            .collect();
        (stats, total_ms)
    }
}

/// 이어진 칸을 한 구간으로 묶는다.
fn runs(buckets: &[bool; BUCKETS]) -> Vec<(f32, f32)> {
    let mut parts = Vec::new();
    let mut start = None;
    for i in 0..=BUCKETS {
        match (start, i < BUCKETS && buckets[i]) {
            (None, true) => start = Some(i),
            (Some(s), false) => {
                parts.push((s as f32 / BUCKETS as f32, (i - s) as f32 / BUCKETS as f32));
                start = None;
            }
            _ => {}
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start_ms: u64, end_ms: u64, speaker: &str) -> Line {
        Line { start_ms, end_ms, speaker: Some(speaker.into()), text: "x".into() }
    }

    #[test]
    fn share_and_timeline_per_speaker() {
        let doc = Doc::new(vec![line(0, 30_000, "1"), line(30_000, 40_000, "2"), line(90_000, 100_000, "1")]);
        assert_eq!(doc.speakers, ["1", "2"]);
        let (stats, total) = doc.stats(None, 100_000);
        assert_eq!(total, 100_000);
        assert_eq!((stats[0].spoken_ms, stats[1].spoken_ms), (40_000, 10_000));
        assert!((stats[0].share - 0.8).abs() < 1e-6);
        // 화자 1 은 처음 30% 와 마지막 10% 에 말했다.
        assert_eq!(stats[0].parts.len(), 2);
        assert!(stats[0].parts[0].0 == 0.0 && (stats[0].parts[0].1 - 0.3).abs() < 0.01);
        assert!((stats[0].parts[1].0 - 0.9).abs() < 0.01);
    }

    #[test]
    fn open_paragraph_counts() {
        let doc = Doc::new(vec![line(0, 1000, "1")]);
        let open = line(1000, 4000, "1");
        let (stats, total) = doc.stats(Some(&open), 2000);
        assert_eq!((stats[0].spoken_ms, total), (4000, 4000));
    }
}

//! 한 기록의 문단·화자와 화자별 발언 통계.

use crate::store::Line;

/// 타임라인을 이만큼의 칸으로 나눠 그린다. 문단이 아무리 많아도 화면 조각 수는 이 안에서 끝난다.
const BUCKETS: usize = 300;
/// 칸마다 말한 양을 이만큼의 단계로 나눈다. 같은 단계의 이웃 칸은 한 조각으로 묶는다.
const LEVELS: f32 = 8.0;
/// 글자(띄어쓰기·문장부호 제외)가 이 수 이하인 문단은 맞장구("네", "아, 네", "음")로 보고
/// 발언 비중과 타임라인에서 뺀다. 받아쓴 글에는 그대로 남는다.
const BACKCHANNEL_MAX_CHARS: usize = 3;

/// 맞장구 문단인지.
fn is_backchannel(line: &Line) -> bool {
    line.text.chars().filter(|c| c.is_alphanumeric()).count() <= BACKCHANNEL_MAX_CHARS
}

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
    /// 발언 구간. (시작, 길이, 세기)이며 시작·길이는 전체 길이 대비 비율(0..1),
    /// 세기는 그 구간에서 이 화자가 말한 시간의 비율을 LEVELS 단계로 올림한 값(0..1]이다.
    pub parts: Vec<(f32, f32, f32)>,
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
    /// 맞장구 문단은 발언 시간과 타임라인에 넣지 않는다.
    pub fn stats(&self, open: Option<&Line>, total_ms: u64) -> (Vec<Stat>, u64) {
        let lines = || self.lines.iter().chain(open);
        let total_ms = lines().map(|l| l.end_ms).max().unwrap_or(0).max(total_ms).max(1);
        let mut spoken = vec![0u64; self.speakers.len()];
        // 칸마다 이 화자가 말한 시간(ms). 짧은 맞장구가 칸 전체를 채운 것처럼 보이지 않게 양을 센다.
        let mut buckets = vec![[0f64; BUCKETS]; self.speakers.len()];
        let width = total_ms as f64 / BUCKETS as f64;
        for line in lines().filter(|l| !is_backchannel(l)) {
            let Some(s) = line.speaker.as_ref().and_then(|key| self.speakers.iter().position(|k| k == key)) else { continue };
            spoken[s] += line.end_ms.saturating_sub(line.start_ms);
            let (start, end) = (line.start_ms as f64, line.end_ms.max(line.start_ms) as f64);
            let first = ((start / width) as usize).min(BUCKETS - 1);
            let last = ((end / width) as usize).min(BUCKETS - 1);
            for (b, ms) in buckets[s].iter_mut().enumerate().take(last + 1).skip(first) {
                let (lo, hi) = (b as f64 * width, (b + 1) as f64 * width);
                *ms += (end.min(hi) - start.max(lo)).max(0.0);
            }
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
                parts: runs(&buckets[s], width),
            })
            .collect();
        (stats, total_ms)
    }
}

/// 칸마다의 발언 시간을 세기 단계로 바꾸고, 같은 단계로 이어진 칸을 한 구간으로 묶는다.
fn runs(buckets: &[f64; BUCKETS], width: f64) -> Vec<(f32, f32, f32)> {
    let level = |ms: f64| if ms <= 0.0 { 0.0 } else { ((ms / width) as f32 * LEVELS).ceil().clamp(1.0, LEVELS) / LEVELS };
    let mut parts = Vec::new();
    let mut start: Option<(usize, f32)> = None;
    for i in 0..=BUCKETS {
        let here = if i < BUCKETS { level(buckets[i]) } else { 0.0 };
        match start {
            Some((_, l)) if l == here => {}
            _ => {
                if let Some((s, l)) = start.take() {
                    parts.push((s as f32 / BUCKETS as f32, (i - s) as f32 / BUCKETS as f32, l));
                }
                if here > 0.0 {
                    start = Some((i, here));
                }
            }
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start_ms: u64, end_ms: u64, speaker: &str) -> Line {
        Line { start_ms, end_ms, speaker: Some(speaker.into()), text: "회의를 시작하겠습니다.".into() }
    }

    /// "네", "아, 네" 같은 맞장구는 발언 시간과 타임라인에서 빠지고, 네 글자부터는 센다.
    #[test]
    fn backchannels_are_left_out() {
        let say = |start_ms, end_ms, speaker: &str, text: &str| Line { text: text.into(), ..line(start_ms, end_ms, speaker) };
        let doc = Doc::new(vec![
            say(0, 10_000, "1", "오늘 회의를 시작하겠습니다."),
            say(10_000, 11_000, "2", "네."),
            say(11_000, 12_000, "2", "아, 네."),
            say(12_000, 13_000, "2", "음. 네."),
            say(13_000, 15_000, "2", "알겠어요."),
        ]);
        let (stats, _) = doc.stats(None, 15_000);
        assert_eq!((stats[0].spoken_ms, stats[1].spoken_ms), (10_000, 2_000), "세 글자 이하는 빼고 \"알겠어요\" 만 센다");
        assert!((stats[1].share - 2.0 / 12.0).abs() < 1e-6);
        let painted: f32 = stats[1].parts.iter().map(|p| p.1).sum();
        assert!(painted < 0.15, "맞장구 자리는 타임라인에 칠하지 않는다: {painted}");
        assert!(is_backchannel(&say(0, 1, "1", "Yes.")) && !is_backchannel(&say(0, 1, "1", "Okay")));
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
        assert!(stats[0].parts.iter().all(|p| p.2 == 1.0), "칸을 다 채워 말하면 가장 진하다");
    }

    /// 짧은 맞장구는 옅게, 길게 말한 곳은 진하게 그린다. 칸 전체를 채운 것처럼 보이면 안 된다.
    #[test]
    fn short_interjections_are_faint() {
        // 300초 녹음이라 한 칸이 1초다. 화자 2 는 칸마다 0.1초씩만 말한다.
        let mut lines = vec![line(0, 300_000, "1")];
        lines.extend((0..300).map(|i| line(i * 1000, i * 1000 + 100, "2")));
        let doc = Doc::new(lines);
        let (stats, _) = doc.stats(None, 300_000);
        let strength = |s: &Stat| s.parts.iter().map(|p| p.1 * p.2).sum::<f32>();
        assert!((strength(&stats[0]) - 1.0).abs() < 0.01, "내내 말한 화자는 꽉 찬다");
        assert!(strength(&stats[1]) <= 0.13, "0.1초씩 말한 화자는 옅어야 한다: {}", strength(&stats[1]));
        assert!(stats[1].parts.iter().all(|p| p.2 > 0.0), "그래도 말한 자리는 보인다");
        assert_eq!(stats[1].parts.len(), 1, "같은 세기로 이어진 칸은 한 조각으로 묶는다");
    }

    #[test]
    fn open_paragraph_counts() {
        let doc = Doc::new(vec![line(0, 1000, "1")]);
        let open = line(1000, 4000, "1");
        let (stats, total) = doc.stats(Some(&open), 2000);
        assert_eq!((stats[0].spoken_ms, total), (4000, 4000));
    }
}

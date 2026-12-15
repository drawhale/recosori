//! STT 토큰을 화자·발화 단위 문단으로 묶는다.

use serde::{Deserialize, Serialize};

use crate::stt::Token;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub speaker: Option<String>,
    pub start_ms: u32,
    pub end_ms: u32,
    pub text: String,
}

#[derive(Default)]
pub struct Transcript {
    finals: Vec<Token>,
    partial: Vec<Token>,
}

impl Transcript {
    /// 응답 하나를 반영한다. final 은 누적하고, non-final 은 이번 응답 것으로 교체한다.
    pub fn apply(&mut self, tokens: Vec<Token>) {
        self.partial.clear();
        for t in tokens {
            if t.is_final {
                self.finals.push(t);
            } else {
                self.partial.push(t);
            }
        }
    }

    /// 저장해 둔 문단으로 되살린다. 문단마다 발화 끝을 넣어 같은 화자 문단도 그대로 나뉜다.
    pub fn from_segments(segments: Vec<Segment>) -> Self {
        let mut finals = Vec::with_capacity(segments.len() * 2);
        for seg in segments {
            let end = Token { text: "<end>".into(), speaker: seg.speaker.clone(), start_ms: seg.end_ms, end_ms: seg.end_ms, is_final: true };
            finals.push(Token { text: seg.text, speaker: seg.speaker, start_ms: seg.start_ms, end_ms: seg.end_ms, is_final: true });
            finals.push(end);
        }
        Self { finals, partial: Vec::new() }
    }

    /// 확정된 문단.
    pub fn segments(&self) -> Vec<Segment> {
        group(&self.finals)
    }

    /// 아직 확정되지 않은(받아쓰는 중인) 문단.
    pub fn live_segments(&self) -> Vec<Segment> {
        group(&self.partial)
    }
}

/// 화자가 바뀌거나 발화 끝(`<end>`)이 오면 문단을 나눈다.
fn group(tokens: &[Token]) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut open = false;
    for t in tokens {
        // <end>, <fin> 같은 제어 토큰
        if t.text.starts_with('<') && t.text.ends_with('>') {
            open = false;
            continue;
        }
        match out.last_mut() {
            Some(seg) if open && seg.speaker == t.speaker => {
                seg.text.push_str(&t.text);
                seg.end_ms = t.end_ms;
            }
            _ => {
                let text = t.text.trim_start();
                if text.is_empty() {
                    continue;
                }
                out.push(Segment {
                    speaker: t.speaker.clone(),
                    start_ms: t.start_ms,
                    end_ms: t.end_ms,
                    text: text.to_string(),
                });
                open = true;
            }
        }
    }
    for seg in &mut out {
        seg.text.truncate(seg.text.trim_end().len());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(text: &str, speaker: &str, ms: u32, is_final: bool) -> Token {
        Token { text: text.into(), speaker: Some(speaker.into()), start_ms: ms, end_ms: ms + 100, is_final }
    }

    #[test]
    fn groups_by_speaker() {
        let mut t = Transcript::default();
        t.apply(vec![tok("안녕", "1", 0, true), tok("하세요", "1", 100, true), tok(" 네", "2", 300, true)]);
        let s = t.segments();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].text, "안녕하세요");
        assert_eq!((s[0].start_ms, s[0].end_ms), (0, 200));
        assert_eq!(s[1].text, "네");
        assert_eq!(s[1].speaker.as_deref(), Some("2"));
    }

    #[test]
    fn end_token_splits_same_speaker() {
        let mut t = Transcript::default();
        t.apply(vec![tok("하나", "1", 0, true), tok("<end>", "1", 100, true), tok(" 둘", "1", 200, true)]);
        let s = t.segments();
        assert_eq!(s.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(), vec!["하나", "둘"]);
    }

    #[test]
    fn partial_is_replaced_each_response() {
        let mut t = Transcript::default();
        t.apply(vec![tok("How", "1", 0, false), tok("'re", "1", 100, false)]);
        assert_eq!(t.live_segments()[0].text, "How're");
        t.apply(vec![tok("How", "1", 0, true), tok(" are", "1", 100, false)]);
        assert_eq!(t.segments()[0].text, "How");
        assert_eq!(t.live_segments()[0].text, "are");
        t.apply(vec![tok(" are", "1", 100, true)]);
        assert_eq!(t.segments()[0].text, "How are");
        assert!(t.live_segments().is_empty());
    }

    #[test]
    fn restores_saved_segments() {
        let mut t = Transcript::default();
        t.apply(vec![
            tok("하나", "1", 0, true),
            tok("<end>", "1", 100, true),
            tok(" 둘", "1", 200, true),
            tok(" 셋", "2", 300, true),
        ]);
        let saved = t.segments();
        assert_eq!(Transcript::from_segments(saved.clone()).segments(), saved);
    }

    #[test]
    fn trims_whitespace_only_tokens() {
        let mut t = Transcript::default();
        t.apply(vec![tok(" ", "1", 0, true), tok("네 ", "1", 100, true)]);
        assert_eq!(t.segments()[0].text, "네");
    }
}

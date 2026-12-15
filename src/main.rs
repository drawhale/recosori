mod mock;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use slint::{Color, ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

fn fmt_time(secs: u32) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

fn segment(speaker: usize, time: &str, text: &str) -> Segment {
    let s = &mock::SPEAKERS[speaker];
    let (r, g, b) = s.rgb;
    Segment {
        speaker: s.name.into(),
        initial: s.name.chars().next().unwrap().to_string().into(),
        tint: Color::from_rgb_u8(r, g, b),
        time: time.into(),
        text: text.into(),
    }
}

/// 목업 실시간 인식 상태: 현재 발화와 몇 단어까지 나왔는지.
struct LiveState {
    elapsed: u32,
    utterance: usize,
    words: usize,
    started_at: String,
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;

    let meetings: Vec<Meeting> = mock::MEETINGS
        .iter()
        .map(|(t, m)| Meeting { title: (*t).into(), meta: (*m).into() })
        .collect();
    ui.set_meetings(ModelRc::new(VecModel::from(meetings)));

    let segments = Rc::new(VecModel::from(
        mock::HISTORY.iter().map(|(sp, t, txt)| segment(*sp, t, txt)).collect::<Vec<_>>(),
    ));
    ui.set_segments(ModelRc::from(segments.clone()));
    ui.set_meeting_title("주간 제품 회의".into());
    ui.set_subtitle("2026년 12월 15일 · 참여자 3명 · 한국어".into());
    ui.set_recording(true);

    let state = Rc::new(RefCell::new(LiveState {
        elapsed: 52,
        utterance: 0,
        words: 0,
        started_at: fmt_time(52),
    }));

    let clock = Timer::default();
    {
        let ui = ui.as_weak();
        let state = state.clone();
        clock.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let ui = ui.unwrap();
            if !ui.get_recording() {
                return;
            }
            let mut st = state.borrow_mut();
            st.elapsed += 1;
            ui.set_elapsed(SharedString::from(fmt_time(st.elapsed)));
        });
    }

    // 단어 단위로 partial 텍스트를 늘리다가, 발화가 끝나면 확정 목록으로 옮긴다.
    let stream = Timer::default();
    {
        let ui = ui.as_weak();
        let state = state.clone();
        let segments = segments.clone();
        stream.start(TimerMode::Repeated, Duration::from_millis(220), move || {
            let ui = ui.unwrap();
            if !ui.get_recording() {
                return;
            }
            let mut st = state.borrow_mut();
            let Some(&(speaker, text)) = mock::LIVE.get(st.utterance) else {
                ui.set_has_partial(false);
                return;
            };
            let words: Vec<&str> = text.split(' ').collect();
            if st.words == 0 {
                st.started_at = fmt_time(st.elapsed);
            }
            st.words += 1;
            if st.words <= words.len() {
                let shown = words[..st.words].join(" ");
                ui.set_partial(segment(speaker, &st.started_at, &shown));
                ui.set_has_partial(true);
            } else if st.words > words.len() + 4 {
                // 발화 끝난 뒤 잠깐 머물렀다가 확정.
                segments.push(segment(speaker, &st.started_at, text));
                ui.set_has_partial(false);
                st.utterance += 1;
                st.words = 0;
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_recording(move || {
            let ui = ui_weak.unwrap();
            ui.set_recording(!ui.get_recording());
        });
    }

    ui.set_elapsed(fmt_time(52).into());
    ui.run()
}

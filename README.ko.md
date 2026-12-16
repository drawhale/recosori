<p align="center">
  <img src="assets/icon.svg" width="112" alt="Recosori 아이콘">
</p>

<h1 align="center">Recosori</h1>

<p align="center">
  실시간으로 받아쓰고, 화자를 나누고, Claude 로 요약하는 macOS 녹음 앱
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="라이선스: MIT"></a>
  <a href="https://slint.dev"><img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" height="20" alt="Made with Slint"></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <b>한국어</b>
</p>

---

Recosori(레코소리)는 회의, 인터뷰, 강의를 기록하는 작고 빠른 데스크톱 앱입니다. 말하는 동안 받아쓴 글을 보여 주고, 화자를 구분하고, 원본 소리를 남깁니다. 원하면 받아쓴 글을 정리된 요약으로 바꿉니다. Rust 와 [Slint](https://slint.dev) UI 로 만들었습니다.

앱 안에 AI 모델을 넣지 않았습니다. 받아쓰기는 [Soniox](https://soniox.com) 를 쓰고, 요약은 이 Mac 에 로그인된 [Claude Code](https://claude.com/claude-code) CLI 를 불러 사용자의 Claude 구독으로 실행합니다.

## 기능

- **실시간 받아쓰기**: 말하는 동안 글자가 나타납니다. 한국어와 영어를 섞어 말해도 함께 알아듣습니다.
- **화자 분리**: 문단마다 화자 1, 화자 2 … 를 붙입니다. 타임라인에서 화자별 발언 비중과 언제 말했는지를 볼 수 있습니다. 화자 이름을 바꾸면 받아쓴 글 전체에 반영됩니다.
- **원본 저장과 재생**: 녹음마다 원본 소리를 받아쓴 글과 같은 폴더에 `audio.wav` 로 남깁니다. 문단의 시각을 누르면 그 자리부터 재생하고, 화자 타임라인을 누르거나 끌면 재생 위치를 옮깁니다.
- **AI 요약**: 한 줄 요약, 주요 내용, 결정 사항, 할 일과 함께 **답이 나오지 않은 질문**을 질문한 사람·시각과 함께 정리합니다.
- **녹음 파일 가져오기**: m4a, mp3, wav, mp4, aac, flac, ogg, webm, aiff, amr 파일을 화자 분리와 함께 받아씁니다.
- **긴 녹음에 강함**: 확정된 글은 바로 디스크에 씁니다. 연결이 끊기면 스스로 다시 붙고, 앱이 죽어도 그때까지의 글과 소리는 남습니다.
- **일시정지와 재개**: 일시정지한 동안은 받아쓴 글에도, 원본 소리에도 들어가지 않습니다.
- **마이크 선택**: 설정에서 입력 장치를 고릅니다. 고른 마이크가 빠져 있으면 시스템 기본 마이크로 녹음하고 알려 줍니다.
- **키보드 조작**: 메뉴, 단축키, Tab 이동을 모두 지원합니다. 확인 창 안에서도 됩니다.

## 필요한 것

- macOS 11 이상
- 받아쓰기용 [Soniox](https://console.soniox.com) API 키
- 요약을 쓰려면(선택): [Claude Code](https://claude.com/claude-code) 를 설치하고 `claude auth login` 으로 로그인
- 직접 빌드하려면: Rust 1.85 이상 (edition 2024)

## 시작하기

```sh
git clone https://github.com/drawhale/recosori.git
cd recosori
./scripts/bundle.sh        # 릴리스 빌드 → dist/Recosori.app
open dist/Recosori.app
```

처음 실행하면:

1. **설정**(⌘,)을 열고 Soniox API 키를 붙여 넣습니다. 시스템 기본이 아닌 마이크를 쓰려면 여기서 고릅니다.
2. 설정의 Claude 항목을 확인합니다. 연결되어 있지 않다고 나오면 **Claude 로그인**을 눌러 터미널에서 로그인합니다.
3. 녹음 버튼이나 ⌘N 을 누릅니다. 처음에는 macOS 가 마이크 권한을 묻습니다.

> 앱은 임시(ad-hoc) 서명이라서, 다시 빌드할 때마다 마이크 권한을 다시 묻습니다.

`.app` 으로 묶지 않고 바로 실행하려면 `cargo run --release` 를 씁니다. 이때 마이크 권한은 터미널 앱이 받습니다.

## 단축키

| 동작 | 단축키 |
|---|---|
| 새 녹음 | ⌘N |
| 녹음 완료 | ⌘S |
| 일시정지 / 재개 | ⇧⌘P |
| 녹음 파일 가져오기 | ⌘O |
| 설정 | ⌘, |
| 받아쓴 글 복사 | ⇧⌘C |
| AI 요약 | ⌘R |
| 글자 크게 / 작게 / 기본 크기 | ⌘+ / ⌘- / ⌘0 |
| 타임라인에서 재생 위치 옮기기 (포커스가 있을 때) | ← / → (5초) |

## 데이터는 어디로 가나

| 무엇 | 어디 |
|---|---|
| 기록 | `~/Library/Application Support/Recosori/records/<id>/` (`meta.json`, `transcript.txt`, `summary.txt`, `audio.wav`) |
| 설정 (Soniox API 키가 평문으로 저장됨) | `~/Library/Application Support/Recosori/config.json` |
| 문제 로그 | `~/Library/Logs/Recosori/` |

- 마이크 소리와 가져온 파일은 받아쓰기를 위해 **Soniox** 로 보냅니다.
- 요약을 누르면 받아쓴 글을 로컬 `claude` CLI 를 거쳐 **Claude** 로 보냅니다.
- 그 밖에는 Mac 밖으로 나가는 것이 없습니다.
- 로그에는 문제가 생긴 때만, 그 직전에 무슨 일이 있었는지와 함께 남깁니다. 정상 동작은 남기지 않습니다.

## 개발

```sh
cargo test                  # 단위 테스트와 UI 테스트 (화면 없이)
cargo test -- --ignored     # 실제 장치·서비스까지 쓰는 시험 포함: Claude 계정, 스피커(무음 재생)
```

가짜 Soniox 서버로 마이크와 API 키 없이 긴 녹음을 흉내 낼 수 있습니다:

```sh
cargo run --example mock_soniox -- 2000 50     # 문단 수, 초당 문단 수
RECOSORI_STT_URL=ws://127.0.0.1:9123 RECOSORI_FAKE_MIC=1 SONIOX_API_KEY=x cargo run --release
```

개발용 환경 변수:

| 변수 | 동작 |
|---|---|
| `RECOSORI_STT_URL` | 실시간 STT 주소 (가짜 서버용) |
| `RECOSORI_FAKE_MIC` | 마이크 대신 16kHz 모노 16비트 wav 파일을 흘립니다. 파일 경로가 아니면 무음을 흘립니다. |
| `SONIOX_API_KEY` | 설정에 저장된 키가 없을 때 씁니다 |
| `RECOSORI_SELFTEST=<초>` | 켜자마자 녹음을 시작하고 `<초>` 뒤에 완료합니다 |
| `RECOSORI_SELFTEST_PAUSE=a,b` | 자체 시험 중 `a` 초에 일시정지하고 `b` 초에 재개합니다 |
| `RECOSORI_SELFTEST_SPEAKER=<이름>` | 자체 시험 녹음 뒤 화자 1 의 이름을 바꿉니다 |
| `RECOSORI_SELFTEST_SUMMARY=1` | 자체 시험 녹음 뒤 AI 요약을 실행합니다 |
| `RECOSORI_SELFTEST_IMPORT=<경로>` | 켜자마자 파일을 가져옵니다 |
| `RECOSORI_TRACE_STARTUP=1` | 첫 화면이 그려질 때까지 걸린 시간을 출력합니다 |

### 구조

```
src/
  main.rs      앱 상태, UI 연결, UI 테스트
  audio.rs     마이크 캡처(cpal) → STT 스트림과 audio.wav
  stt.rs       Soniox 실시간 WebSocket 클라이언트 (재연결 포함)
  import.rs    가져온 파일의 Soniox 파일 전사
  player.rs    audio.wav 재생 (출력 장치 샘플레이트에 맞춤)
  doc.rs       화자 통계와 타임라인
  summary.rs   로컬 Claude Code CLI 로 요약
  store.rs     기록과 설정 저장
  log.rs       문제만 남기는 로컬 로그
ui/app.slint   UI 전체
scripts/       bundle.sh (.app 만들기), icon.sh
docs/decisions.md   제품 결정 기록: 이유와 검토한 대안 포함
```

## 기여

이슈와 풀 리퀘스트를 환영합니다. PR 을 열기 전에 `cargo test` 를 돌려 주세요. 이전 결정을 뒤집는 변경이라면 [`docs/decisions.md`](docs/decisions.md) 에 한 줄 남겨 주세요.

## 라이선스

Recosori 는 [MIT 라이선스](LICENSE)로 배포합니다.

UI 는 [Slint](https://slint.dev) 로 만들었고, Slint 는 [Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md) 으로 씁니다. 위의 "Made with Slint" 배지가 이 라이선스가 요구하는 표시입니다. 직접 빌드해 배포한다면 이 표시를 유지하거나, Slint 의 다른 라이선스를 따라 주세요.

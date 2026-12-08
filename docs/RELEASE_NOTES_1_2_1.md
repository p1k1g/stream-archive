# Stream Archive 1.2.1 릴리스 노트

상태: **Windows 트레이 오탐 복구 개선 · 단일 인스턴스 기존 창 활성화 · 코드베이스 최적화 — 2026-12-08**

1.2.0 이후 원격 데스크톱/세션 전환 중 발생하던 Windows 트레이 오탐 복구 배너 문제를 해소하고, 이미 실행 중인 인스턴스가 있을 때 중복 실행 대신 기존 창을 전면으로 불러오도록 개선한 안정화 패치 릴리스입니다.

## 주요 변경사항

- **Windows 트레이 오탐 복구 개선 및 진단 로깅:**
  - `TrayHost::update_status()`가 툴팁 문자열이 동일하고 트레이 아이콘이 정상 등록된 상태일 때 불필요한 `Shell_NotifyIconW` 호출을 생략하도록 개선했고, 비재시작 주기 점검 간격을 5초에서 15초로 완화했습니다(`TaskbarCreated` 수신 시에는 즉시 재등록).
  - Chrome Remote Desktop·세션 전환·절전 복귀 중 발생하는 일시적 `ERROR_TIMEOUT(1460)`을 영구 트레이 소실과 분리해 숨김 창을 불필요하게 강제 복원하지 않도록 수정했습니다.
  - 트레이 연결이 정상 복구되면 상단 복구 배너가 자동으로 사라지며, 트레이 경고·복구 내역(`[TRAY:WARN]`/`[TRAY:INFO]`)이 일일 로그(`runtime-YYYY-MM-DD.log`)와 진단 로그 탭에 기록됩니다.
  - Windows 시작 직후 탐색기 준비 전 초기 트레이 등록이 지연되더라도 숨김 IPC 창을 유지해 이후 폴링에서 자동 등록·배너 해제가 이루어집니다.
- **단일 인스턴스 기존 창 전면 활성화 (Windows):**
  - 작업표시줄 아이콘 우클릭 메뉴·바로가기·실행 파일 등으로 같은 데이터 경로(`data/stream-archive.db`)의 `StreamArchive.exe`를 다시 실행하면 새 GPUI 창이나 런타임 잠금 오류를 띄우지 않고 기존 실행 중인 인스턴스의 창을 전면으로 복원(`SW_RESTORE` + `SetForegroundWindow`)한 뒤 즉시 종료합니다.
  - 인스턴스 식별자(`runtime_instance_id`)를 canonical DB 경로 단위로 스코프해 서로 다른 포터블 폴더나 테스트 환경과는 충돌하지 않습니다.
- **유지보수 · 코드베이스 최적화:**
  - `rust-runtime` 및 `rust-gui` 전반의 중복 보일러플레이트를 통합·정리해 유지보수성과 가독성을 높였습니다.

## 지원 범위

- Windows Native GPUI GUI 및 Linux/macOS CLI·headless
- SOOP 일반·구독·구독플러스 LIVE 및 VOD, CHZZK LIVE·VOD (H.264 / HEVC), KICK 공개 LIVE 및 공개·구독 VOD
- LIVE 무손실 자동 Remux, Discord/Telegram 외부 알림 웹훅, 다중 VOD URL 일괄 대기열 등록
- Queue / History, Backup / Restore, Diagnostics / Runtime Logs

## 패키지 및 외부 도구

| 플랫폼 | 배포 파일 |
|---|---|
| Windows x64 | `stream-archive-windows-x64.zip` |
| Linux x64 | `stream-archive-linux-x64.tar.gz` |
| macOS arm64 | `stream-archive-macos-arm64.tar.gz` |

`RELEASE_INFO.txt`, Windows EXE `ProductVersion`, Unix CLI version은 1.2.1이어야 합니다. Streamlink, yt-dlp, FFmpeg는 별도로 설치하며 공식 패키지에는 번들하지 않습니다.

## 업그레이드 안내 (upgrade)

1. 녹화·다운로드·Remux 작업을 정리하고 Backup을 생성하여 무결성을 확인합니다.
2. 앱을 정상 종료하고 이전 패키지와 백업을 보관합니다.
3. 1.2.1 archive를 새 디렉터리에 압축 해제하거나 실행 파일을 교체한 뒤 기존 `data` 경로를 유지해 실행하고 설정·Channels·Queue·History를 확인합니다.

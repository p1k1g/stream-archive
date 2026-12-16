# Stream Archive 1.3.0 릴리스 노트

2026-12-16 · Remux 상태·종료 보호, 이력 관리·SQL 검색 최적화, 채널별 오버라이드·JSON 입출력, VOD 대기열 고도화

## 주요 변경사항

- **Remux 진행 상태 표시 및 종료 보호** — 백그라운드 FFmpeg 무손실 Remux 진행 건수를 상태바와 Windows 시스템 트레이 툴팁에 실시간 표시하고, 앱 종료 확인(`PrepareExit`)에 Remux 진행 중 보호를 연동했습니다.
- **이력(History) 관리 및 SQL 검색 푸시다운** — 완료·실패한 LIVE/VOD 이력의 단건 삭제(선택적 미디어 파일 삭제 포함, 진행 중/중복 참조 파일 안전 가드 적용)와 실패 이력 일괄 정리를 추가했습니다. 검색·상태·기간 조건을 SQL `WHERE`로 푸시다운해 조회 성능을 높였습니다.
- **채널별 개별 설정 오버라이드** — 채널마다 개별 화질(`quality_override`), 자동 Remux 형식(`전역 기본`/`OFF`/`MP4`/`MKV`), 알림 무음(트레이·Discord/Telegram 웹훅 동시 억제), 검색 가능한 메모/태그를 설정할 수 있습니다. 저장 시 실행 중인 감시기에 핫 리로드로 즉시 반영되며 기존 SQLite DB·백업에서 무손실 마이그레이션됩니다.
- **채널 목록 JSON 가져오기 / 내보내기** — 버전 포함 JSON(`stream-archive-channels` v1) 및 단순 JSON 배열 형식으로 채널 목록과 개별 오버라이드를 백업·공유할 수 있습니다. 가져오기 시 기존 채널을 덮어쓰지 않고 중복을 건너뛰며 병합합니다.
- **VOD 대기열(Queue) 고도화** — 대기열 일시정지/재개(진행 중 작업은 완료 후 다음 작업만 보류), 대기 항목 순서 변경(`맨 위` / `▲` / `▼`, 실행·표시 순서 일치), 일시적 네트워크/HTTP 429·5xx 오류에 대한 지수 백오프 자동 재시도(최대 3회: 15초 → 30초 → 60초, 부분 완료 멀티파트 중복 재실행 방지) 및 즉시 재시도를 지원합니다.

## 지원 범위

- Windows Native GPUI GUI 및 Linux/macOS CLI·headless
- SOOP 일반·구독·구독플러스 LIVE 및 VOD, CHZZK LIVE·VOD (H.264 / HEVC), KICK 공개 LIVE 및 공개·구독 VOD
- LIVE 무손실 자동 Remux, 채널별 화질·Remux·알림 무음·메모 오버라이드, 채널 목록 JSON 입출력
- Discord/Telegram 외부 알림 웹훅, 다중 VOD URL 일괄 대기열 등록, VOD 대기열 일시정지·우선순위 변경·자동 재시도
- Queue / History 관리, Backup / Restore, Diagnostics / Runtime Logs

## 패키지 및 외부 도구

| 플랫폼 | 배포 파일 |
|---|---|
| Windows x64 | `stream-archive-windows-x64.zip` |
| Linux x64 | `stream-archive-linux-x64.tar.gz` |
| macOS arm64 | `stream-archive-macos-arm64.tar.gz` |

`RELEASE_INFO.txt`, Windows EXE `ProductVersion`, Unix CLI version은 1.3.0이어야 합니다. Streamlink, yt-dlp, FFmpeg는 별도로 설치하며 공식 패키지에는 번들하지 않습니다.

## 업그레이드 안내 (upgrade)

1. 녹화·다운로드·Remux 작업을 정리하고 Backup을 생성하여 무결성을 확인합니다.
2. 앱을 정상 종료하고 이전 패키지와 백업을 보관합니다.
3. 1.3.0 archive를 새 디렉터리에 압축 해제하거나 실행 파일을 교체한 뒤 기존 `data` 경로를 유지해 실행하고 설정·Channels·Queue·History를 확인합니다. 기존 DB의 `channels`·`vod_queue` 테이블은 최초 실행 시 자동으로 무손실 마이그레이션됩니다.

# Stream Archive 1.2.2 릴리스 노트

2026-12-15 · 이력 조회 성능 및 백업·녹화 파일 저장 안정성 개선

## 주요 변경사항

- **이력 조회** — VOD 정렬에 SQLite 인덱스를 추가했습니다. 필터가 없으면 요청한 건수만 조회하며, 검색 조건이 있으면 조건에 맞는 항목을 찾은 뒤 건수 제한을 적용합니다. 날짜 조건이 없을 때의 날짜 변환과 화면 표시용 문자열 복제도 줄였습니다.
- **백업 목록** — 파일 크기와 수정 시각이 그대로인 정상 백업은 마지막 검사 결과를 최대 10분간 재사용합니다. 목록에 검사 시각을 표시하며 복원과 자동 삭제 전에는 다시 검증합니다. 보관 기간 계산에는 정렬 시 수집한 수정 시각을 재사용합니다.
- **DB 복원** — 복원 후 오래된 백업 정리에 실패하면 복원 완료와 정리 경고를 함께 표시합니다. 이 경고가 나오면 백업 경로와 쓰기 권한을 확인하세요.
- **녹화 파일 보호** — LIVE Remux와 KICK VOD가 기존 파일을 덮어쓰지 않는 공통 저장 방식을 사용합니다. LIVE Remux 중 파일 이름이 겹치면 다음 이름을 시도합니다.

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

`RELEASE_INFO.txt`, Windows EXE `ProductVersion`, Unix CLI version은 1.2.2이어야 합니다. Streamlink, yt-dlp, FFmpeg는 별도로 설치하며 공식 패키지에는 번들하지 않습니다.

## 업그레이드 안내 (upgrade)

1. 녹화·다운로드·Remux 작업을 정리하고 Backup을 생성하여 무결성을 확인합니다.
2. 앱을 정상 종료하고 이전 패키지와 백업을 보관합니다.
3. 1.2.2 archive를 새 디렉터리에 압축 해제하거나 실행 파일을 교체한 뒤 기존 `data` 경로를 유지해 실행하고 설정·Channels·Queue·History를 확인합니다.

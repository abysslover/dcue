# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | **한국어**

**Data / Directory / Discipline CUE를 ~2 MiB 순수 Rust 단일 바이너리로.** 네이티브 데스크톱 프로젝트 트리, `<10ms` 로컬 카탈로그, 인터랙티브 웹 토폴로지를 한 번에 제공합니다.

![dcue 데모](../../doc/assets/dcue-demo.gif)

## 시작하기

[Releases](https://github.com/abysslover/dcue/releases)에서 `dcue-linux-x86_64` 또는 `dcue-windows-x86_64.exe`를 내려받은 뒤 실행하세요:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

`dcue`는 터미널을 막지 않고 네이티브 데스크톱 창을 띄우며(포트 비노출), `dcue -h`는 CLI 명령을, `dcue --web`은 HTTP 브라우저 뷰를 실행합니다.

## 프로젝트 트리와 스토리지 티어 시각화

깊이 제한 없는 Lazy-Loading으로 도메인, 카테고리, 실제 프로젝트 디렉터리를 필요할 때 즉시 펼치고, Hot/Warm 스토리지 사용률 바, 10종 필터, 제한 영역 `LOCK`(메타데이터 전용) 보호 상태를 한눈에 확인합니다.

![dcue 네이티브 데스크톱 GUI](../../doc/assets/dcue-gui.png)

## 브라우저 및 Lico에서 연결 관계 탐색

`dcue --web`을 실행하면 코드 저장소, Hot/Warm 워크스페이스, 중앙 참조 레포, 3-split 컴포넌트 간 SVG 곡선 토폴로지를 탐색할 수 있으며, [Lico](https://github.com/abysslover/lico)에서 `dcue tree --json`으로 바로 연동할 수 있습니다.

![dcue 웹 시각화](../../doc/assets/dcue-web.png)

## 터미널 및 스크립트 활용

```sh
dcue find my-project   # <10ms 로컬 카탈로그 검색 (재귀 find 대체)
dcue tree --json       # 프로젝트 트리 / 스토리지 / 토폴로지 JSON 스냅샷
dcue doctor            # 관리 루트, 매니페스트, 심볼릭 링크 일관성 진단
dcue gc                # 안전한 재현 캐시 정리 (기본 dry-run)
dcue repo list         # 중앙 참조 레포 인덱스 및 연결 링크 조회
dcue comp check .      # 3-split 컴포넌트 가드레일 및 SHA-256 신뢰 영수증 검증
```

## 더 보기

| 목적 | 문서 |
|---|---|
| 도메인, 루트, policy.toml 설정 | [가이드 / 설정](../../doc/guide.md#configuration) |
| 전체 CLI 명령어 및 GUI 단축키 | [가이드 / 명령 및 단축키](../../doc/guide.md#commands-and-shortcuts) |
| Lico 연동 (`catalog.json` / `--web`) | [가이드 / Lico 연동](../../doc/guide.md#lico-integration) |
| 소스 빌드 및 체크섬 검증 | [가이드 / 빌드](../../doc/guide.md#build-from-source) |
| 프로젝트 후원 | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

외부 GUI/HTTP 크레이트 없이 100% 순수 Rust로 작성된 단일 바이너리입니다(Linux 동적 X11 + Pango/Cairo UTF-8 렌더링, `--web` 내장 루프백 HTTP 서버).

[MIT](../../LICENSE).

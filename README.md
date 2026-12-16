# Spectrum

AI가 내 화면을 보고, **화면 위에 그려서** 알려 주는 도구입니다. Claude Code와 Codex의 플러그인으로 씁니다. Windows 10/11.

![Claude에게 "이 사진 PDF로 저장하려면 어떻게 해?"라고 묻자, 사진 편집기 창 위에 누를 순서대로 세 군데가 표시되는 모습](docs/demo.png)

<sub>데모 창에 실제로 물어본 결과입니다. 답을 기다리는 30초 남짓은 잘랐습니다.</sub>

*Spectrum lets an AI see the windows on your screen and explain things by drawing on top of them. It runs as a Claude Code or Codex plugin: an MCP server and a small desktop app. Windows 10/11.*

> [!NOTE]
> **100% 바이브코딩입니다 ㅋㅋ** 저는 말만 하고 코드는 AI(Claude 등)가 썼습니다. 이 README도요. 감안하고 써 주세요.
>
> *Fully vibe-coded. I talked, AI wrote the code (and this README). Use accordingly.*

## 들어 있는 것

- **Spectrum MCP** (`crates/`): 창 목록, 화면 읽기, 비밀값을 가린 화면 이미지. 클릭과 타이핑은 따로 켜야 됩니다.
- **Spectrum Canvas** (`apps/canvas/`): 창 위에 겹치는 그림 층. 사람과 AI가 같이 그리고, 채팅하고, (OpenAI 키가 있으면) 말로 대화합니다.
- **스킬** (`skills/`, `plugins/`): 그려서 설명하기, 앱 조작, 디자인 QA.

## 설치

Windows 10/11이면 됩니다.

### Claude Code

Claude Code에서 두 줄:

```
/plugin marketplace add konezero/spectrum
```

```
/plugin install spectrum@konezero
```

새 세션을 열고 "○○ 어디서 해? 화면에 그려서 알려줘"라고 말해 보세요. 처음 한 번, 프로그램 두 개(약 21MB)를 이 저장소의 [Releases](https://github.com/konezero/spectrum/releases)에서 받아 해시를 확인합니다. 첫 세션에 도구가 안 보이면 받는 중이니 세션을 한 번 더 여세요.

- 클릭·타이핑을 허용하려면 `/plugin`에서 spectrum의 `Let Claude click and type`을 켭니다. 기본은 꺼져 있습니다.
- 지우기: `/plugin uninstall spectrum@konezero`
- 프로그램에는 아직 코드 서명이 없습니다.

### Codex

터미널에서 두 줄:

```powershell
codex plugin marketplace add konezero/spectrum
```

```powershell
codex plugin add spectrum@konezero
```

- 첫 세션은 프로그램을 받는 동안이라 도구가 안 보입니다. 세션을 한 번 더 여세요.
- Codex는 그리기 전에 도구를 써도 되는지 물어봅니다. 허용하면 됩니다.
- Codex에서는 클릭·타이핑이 꺼진 채로 동작합니다.
- 지우기: `codex plugin remove spectrum@konezero`

### 소스에서 빌드

Git, [Rust](https://rustup.rs), [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)의 "C++를 사용한 데스크톱 개발"이 필요합니다.

```powershell
git clone https://github.com/konezero/spectrum
```

```powershell
cd spectrum
```

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package-claude-plugin.ps1 -Build -Install
```

## 알아 두세요

- 초기 버전입니다. 주로 Windows 11 PC 한 대에서 써 봤습니다. Linux는 일부만, macOS는 안 됩니다.
- AI에게 보여 준 화면은 그 AI 서비스로 전송됩니다. 음성을 켜면 음성은 OpenAI로 갑니다.
- 비밀값 가리기는 모든 것을 잡지 못합니다. 민감한 창을 띄운 채로 쓰지 마세요.
- 조작을 켜면 AI가 이 PC의 마우스와 키보드를 씁니다. 켜기 전에 생각해 보세요.

## 문서

[구조](docs/architecture.md), [계약](docs/contracts.md), [플랫폼](docs/platforms.md). 개발은 별도 저장소에서 하고 이곳에는 릴리스 시점의 소스를 올립니다. 소스 주석이 가리키는 문서 중 일부는 여기에 없습니다.

## 라이선스

[GNU Affero General Public License v3.0 only](LICENSE). Copyright (c) 2026 konezero. 외부 구성요소는 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

이슈는 환영하지만 PR은 받지 않습니다. Issues are welcome; pull requests are not accepted.

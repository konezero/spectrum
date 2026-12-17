// The words the person reads, in the system's language: Korean where the web view's
// language is Korean, the English of the source otherwise. The English text is the key,
// so a missing entry shows as English. Only what is shown to the person is translated:
// what goes to the model stays as written.
((root) => {
  const KO = {
    // The chat window
    "Canvas": "Canvas",
    "Point at something with the mouse and ask about it.": "마우스로 가리키고 물어보세요.",
    "The window Canvas observes; nothing else is seen without your permission":
      "Canvas가 보는 창입니다. 허락 없이 다른 것은 보지 않습니다",
    "Window": "창",
    "(none)": "(없음)",
    "(blocked)": "(차단됨)",
    "Mask secrets before anything is sent. Changing it also forgets the past frames":
      "보내기 전에 비밀값을 가립니다. 바꾸면 지난 화면도 지웁니다",
    "Masking": "비밀값 가리기",
    "With masking on, also give older frames in which a password or secret input may have been elsewhere. It is painted only where it is now, so its value can show. Off: such frames are refused":
      "가리기를 켠 상태에서, 비밀 입력란이 다른 자리에 있었을 수 있는 지난 화면도 줍니다. 지금 위치만 가리므로 값이 보일 수 있습니다. 끄면 그런 화면은 거절합니다",
    "Unverified past frames": "확인 안 된 지난 화면",
    "Drop the frames held from before now; only the current one stays. What was already sent is not taken back":
      "지금까지의 화면을 버리고 현재 화면만 남깁니다. 이미 보낸 것은 되돌릴 수 없습니다",
    "Forget past": "지난 화면 지우기",
    "Sent": "보낸 기록",
    "Draw on the chosen window itself, with this window as the chat beside it":
      "고른 창 위에 바로 그리고, 이 창은 대화 창으로 씁니다",
    "Draw on window": "창 위에 그리기",
    "Stop drawing on window": "창 위 그리기 끝내기",
    "The board in this window: draw on a picture of the window, save and open drawings":
      "이 창의 그림판: 창 사진에 그리고, 그림을 저장하고 엽니다",
    "Hide board": "그림판 숨기기",
    "Show board": "그림판 보기",
    "Let the model click and type in the designated window for 60 s":
      "60초 동안 모델이 고른 창을 클릭하고 입력하게 합니다",
    "Let the model act": "모델에게 조작 허용",
    "Allow": "허용",
    "Refuse": "거절",
    "Take back control": "조작 되찾기",
    "What was sent": "보낸 내용",
    "Close": "닫기",
    "What the model received, newest first. Masked values are shown only here, on this computer, when you reveal them.":
      "모델이 받은 내용입니다(최신순). 가린 값은 이 컴퓨터의 이 화면에서 직접 열 때만 보입니다.",
    "Drawing": "그리기",
    "Drawing tools": "그리기 도구",
    "Select and move; Delete removes": "선택하고 옮깁니다. Delete로 지웁니다",
    "Select": "선택",
    "Box": "상자",
    "Ellipse": "타원",
    "Pen": "펜",
    "Pen color": "펜 색상",
    "Red": "빨강",
    "Orange": "주황",
    "Green": "초록",
    "Black": "검정",
    "White": "흰색",
    "Put a picture of the window chosen above under the drawing": "위에서 고른 창의 사진을 그림 아래에 깝니다",
    "Capture window": "창 사진",
    "Remove picture": "사진 빼기",
    "Click where the text goes": "글자를 넣을 곳을 누르세요",
    "Text": "글자",
    "Click one object, then another": "하나를 누른 뒤 다른 하나를 누르세요",
    "Connect": "연결",
    "Text for Text": "넣을 글자",
    "Delete the selected object": "선택한 것을 지웁니다",
    "Delete": "삭제",
    "Undo your newest change (Ctrl+Z)": "마지막 변경을 되돌립니다 (Ctrl+Z)",
    "Undo": "되돌리기",
    "Full path of a scene file": "그림 파일의 전체 경로",
    "Save this revision to the file named here": "여기 적은 파일에 저장합니다",
    "Save": "저장",
    "Open the scene file named here in place of this scene": "여기 적은 그림 파일을 열어 지금 그림을 바꿉니다",
    "Open": "열기",
    "The scene": "그림",
    "Project": "프로젝트",
    "Provider": "제공자",
    "Model": "모델",
    "Effort": "사고 강도",
    "Persona": "페르소나",
    "New Desktop session": "새 Desktop 세션",
    "Starts a provider session in Universe Desktop": "Universe Desktop에서 세션을 시작합니다",
    "Start": "시작",
    "Cancel": "취소",
    "Desktop session": "Desktop 세션",
    "Retry": "다시 시도",
    "End": "끝내기",
    "Ask again": "다시 묻기",
    "1. Allow once": "1. 이번만 허용",
    "2. Deny": "2. 거절",
    "3. Deny and say what to do instead": "3. 거절하고 대신 할 일 말하기",
    "What to do instead": "대신 할 일",
    "Deny and send": "거절하고 보내기",
    "Ask about what you are pointing at": "가리키는 것에 대해 물어보세요",
    "Send": "보내기",
    // Said while running
    "pointing at {x}, {y}": "가리킨 곳 {x}, {y}",
    "voice (hold {key}): {state}": "음성 ({key} 누르는 동안): {state}",
    "ready": "준비됨",
    "thinking…": "생각 중…",
    "no key": "키 없음",
    "error": "오류",
    "listening…": "듣는 중…",
    "answering…": "답하는 중…",
    "You took control back. ": "조작을 되찾았습니다. ",
    "The harness asks to click and type in the designated window for up to {s} s. Moving the mouse or typing takes control back.":
      "연결된 도구(harness)가 고른 창을 최대 {s}초 동안 클릭하고 입력하려 합니다. 마우스를 움직이거나 입력하면 조작을 되찾습니다.",
    "The model asks to click and type in the designated window for up to {s} s. Moving the mouse or typing takes control back.":
      "모델이 고른 창을 최대 {s}초 동안 클릭하고 입력하려 합니다. 마우스를 움직이거나 입력하면 조작을 되찾습니다.",
    "The harness can click and type in the designated window ({s} s left). Moving the mouse or typing ends it.":
      "연결된 도구(harness)가 고른 창을 조작할 수 있습니다 ({s}초 남음). 마우스를 움직이거나 입력하면 끝납니다.",
    "The model can click and type in the designated window ({s} s left). Moving the mouse or typing ends it.":
      "모델이 고른 창을 조작할 수 있습니다 ({s}초 남음). 마우스를 움직이거나 입력하면 끝납니다.",
    "(the whole screen)": "(전체 화면)",
    "Observing: {title}": "보는 창: {title}",
    "Nothing is observed": "보는 창이 없습니다",
    "The model asks to see the window, region {w}x{h} at ({x}, {y}). An image of it would be sent.":
      "모델이 창의 {w}x{h} 영역 ({x}, {y})을 보려 합니다. 그 이미지가 전송됩니다.",
    "The model asks to see the WHOLE SCREEN, region {w}x{h} at ({x}, {y}). An image of it would be sent; blocked windows are painted over.":
      "모델이 전체 화면의 {w}x{h} 영역 ({x}, {y})을 보려 합니다. 그 이미지가 전송되며, 차단된 창은 칠해서 가립니다.",
    " (text in images is not masked yet)": " (이미지 속 글자는 아직 가리지 못합니다)",
    "masking on": "가리기 켬",
    "masking off": "가리기 끔",
    "image sent": "보낸 이미지",
    "Reveal {rule}": "{rule} 보기",
    "Type the text above first.": "위에 글자를 먼저 입력하세요.",
    "Click the first object.": "첫 번째 것을 누르세요.",
    "Click the object to connect it to.": "연결할 것을 누르세요.",
    "Type the text above, then click where it goes.": "위에 글자를 입력한 뒤 넣을 곳을 누르세요.",
    "A connector joins two different objects, not connectors.": "연결선은 연결선이 아닌 서로 다른 두 개를 잇습니다.",
    "Select an object first.": "먼저 하나를 선택하세요.",
    "The scene changed meanwhile; your change was not applied. Look and try again.":
      "그사이 그림이 바뀌어 적용하지 않았습니다. 확인하고 다시 해 주세요.",
    "No picture: {why}. Choose a window at the top first.": "사진을 못 가져왔습니다: {why}. 먼저 위에서 창을 고르세요.",
    "Saved revision {revision} to {path}.": "{path}에 저장했습니다 (버전 {revision}).",
    "Not saved: {why}": "저장하지 못했습니다: {why}",
    "Opened {path}.": "{path}을(를) 열었습니다.",
    "Not opened: {why}": "열지 못했습니다: {why}",
    // The drawing layer and its tools
    "Drawings over the window": "창 위의 그림",
    "Text to place": "넣을 글자",
    "Text, then Enter": "글자 입력 후 Enter",
    "Drawing menu": "그리기 메뉴",
    "Oval": "원",
    "Ask about this spot": "이 지점에 대해 묻기",
    "Delete this drawing": "이 그림 삭제",
    "Use the app": "앱 사용하기",
    "Bring the chat here": "대화 창 여기로",
    "Hide drawings": "그림 숨기기",
    "Stop drawing on this window": "이 창에 그리기 끝내기",
    "Draw on the window, or use the app under the drawings (Ctrl+Shift+D)":
      "창에 그리기와 아래 앱 사용을 바꿉니다 (Ctrl+Shift+D)",
    "Undo your newest drawing": "마지막에 그린 것을 되돌립니다",
    "Show drawings": "그림 보이기",
    "Voice": "음성",
    "Talk to the model with your voice": "모델과 음성으로 대화",
    "Voice uses your own OpenAI API key, billed by OpenAI for what you use (a ChatGPT subscription does not include it). Make one at platform.openai.com/api-keys. It is kept in this computer's credential store and used for voice only.": "음성은 본인의 OpenAI API 키를 쓰며 쓴 만큼 OpenAI가 과금합니다(ChatGPT 구독에는 포함되지 않습니다). 키는 platform.openai.com/api-keys에서 만듭니다. 이 컴퓨터의 자격 증명 저장소에 보관되고 음성에만 사용됩니다.",
    "OpenAI API key": "OpenAI API 키",
    "Save and turn on": "저장하고 켜기",
    "Talk with my voice": "음성으로 대화하기",
    "Hold to talk": "누르고 말할 키",
    "Point at something, hold the keys while you speak, and let go to hear the answer. The microphone is on only while you hold them.": "궁금한 곳을 가리키고, 키를 누른 채 말한 뒤 떼면 답이 들립니다. 마이크는 키를 누르고 있는 동안만 켜집니다.",
    "Delete the key": "키 삭제",
    "Another program uses these keys. Choose other keys.": "다른 프로그램이 이 키를 쓰고 있습니다. 다른 키를 골라 주세요.",
    "Voice is on.": "음성을 켰습니다.",
    "Voice is off.": "음성을 껐습니다.",
    "Delete the OpenAI key from this computer?": "이 컴퓨터에서 OpenAI 키를 삭제할까요?",
    "The key was deleted.": "키를 삭제했습니다.",
    "that does not look like an API key": "API 키 형식이 아닌 것 같습니다",
    "More": "더보기",
    "Save as document": "문서로 저장",
    "Save the drawings and the conversation as a document": "그림과 대화를 문서로 저장",
    "Title": "제목",
    "Include the window behind the drawings": "그림 뒤의 창 화면 포함",
    "Include the conversation": "대화 내용 포함",
    "This is the picture that will be saved. Check that it shows nothing private: masking does not catch everything.": "이 그림이 저장됩니다. 보이면 안 되는 내용이 없는지 확인하세요. 비밀값 가리기가 모든 것을 잡지는 못합니다.",
    "The picture that will be saved": "저장될 그림",
    "Open the folder": "폴더 열기",
    "Save to": "저장 위치",
    "Change": "변경",
    "The window behind the drawings could not be included: {why}": "그림 뒤의 창 화면은 넣을 수 없습니다: {why}",
    "There is nothing to save yet: draw something or talk first.": "아직 저장할 것이 없습니다. 먼저 그리거나 대화해 보세요.",
    "Saved in {path}": "저장했습니다: {path}",
    "Delete all drawings": "그림 모두 지우기",
    "Hide the drawing layer": "그림 층 숨기기 (아래 창 조작)",
    "Show the drawing layer": "그림 층 보이기",
    "Using app": "앱 사용 중",
    "Drawing mode": "그리는 중",
    "About the spot at {x}, {y} of the drawing layer: ": "그림 층의 {x}, {y} 지점에 대해: ",
    // The Desktop session
    "Reading projects…": "프로젝트를 읽는 중…",
    "Project…": "프로젝트…",
    "No persona": "페르소나 없음",
    "(unavailable)": "(사용할 수 없음)",
    "Reading the choices…": "선택지를 읽는 중…",
    "not sent": "보내지 않음",
    "queued": "대기 중",
    "waiting for the reply": "답을 기다리는 중",
    "A Desktop session was not closed ({pwd}). ": "닫지 못한 Desktop 세션이 있습니다 ({pwd}). ",
    "Close it": "닫기",
    "Forget": "기록 지우기",
    "Universe Desktop is too old for a chat session.": "Universe Desktop 버전이 낮아 대화 세션을 열 수 없습니다.",
    "Universe Desktop is unavailable: {why}": "Universe Desktop을 사용할 수 없습니다: {why}",
    "starting…": "시작 중…",
    "not reachable": "연결할 수 없음",
    "ended": "끝남",
    "Desktop session: {project} · {model} ({effort}) — {state}": "Desktop 세션: {project} · {model} ({effort}) — {state}",
    "Tool approvals are not available for this provider.": "이 제공자는 도구 승인을 지원하지 않습니다.",
    "Not asking for: {tools}": "묻지 않는 도구: {tools}",
    "Leave Desktop": "Desktop에서 나가기",
    "Message the Desktop session": "Desktop 세션에 보낼 말",
    " Scroll to see all of it.": " 스크롤해 전부 확인하세요.",
    "Refused in {s} s if not answered.": "{s}초 안에 답하지 않으면 거절됩니다.",
    "Expired: refused.": "시간이 지나 거절했습니다.",
    "In {cwd}": "위치: {cwd}",
    "Allow Claude to run this {tool} command?": "Claude가 이 {tool} 명령을 실행하도록 허용할까요?",
    "Allow Claude to use {tool}?": "Claude가 {tool} 도구를 쓰도록 허용할까요?",
    "4. Always allow any {tool} command in this session": "4. 이 세션에서 {tool} 명령은 항상 허용",
    "4. Always allow {tool} in this session": "4. 이 세션에서 {tool}은(는) 항상 허용",
    // Sent by the app
    "choose a window first": "먼저 창을 고르세요",
    "that window is gone": "그 창이 사라졌습니다",
    "The Desktop session is closed.": "Desktop 세션을 닫았습니다.",
    "Desktop no longer knows that session.": "Desktop에 그 세션이 더는 없습니다.",
    "Closing the Desktop session…": "Desktop 세션을 닫는 중…",
    "A tool request was not answered in time and was refused.": "도구 요청에 제때 답하지 않아 거절했습니다.",
    "Desktop has no chat provider for this project": "이 프로젝트에 쓸 수 있는 대화 제공자가 Desktop에 없습니다",
    "The request expired and was refused.": "요청 시간이 지나 거절했습니다.",
    "An earlier message is unresolved in Desktop.": "앞선 메시지가 Desktop에서 아직 처리되지 않았습니다.",
    "no key: run `spectrum-canvas key set openai` with the key on standard input":
      "API 키가 없습니다: `spectrum-canvas key set openai`를 실행해 키를 입력하세요",
  };

  // Messages of the app that end with a detail of their own.
  const PREFIXES = [
    ["A message was not sent. ", "메시지를 보내지 못했습니다. "],
    ["The reply could not be shown: ", "답을 표시하지 못했습니다: "],
    ["The provider did not answer: ", "제공자가 답하지 않았습니다: "],
    ["The session ended. ", "세션이 끝났습니다. "],
    ["Desktop cannot be reached. ", "Desktop에 연결할 수 없습니다. "],
    ["Still waiting. Last answer: ", "아직 기다리는 중입니다. 마지막 응답: "],
  ];

  const korean = typeof document !== "undefined" && /^ko\b/i.test(navigator.language);

  // `text` in the person's language, with each {name} replaced by `values.name`.
  function translate(text, values, inKorean) {
    // One English word, two meanings: the tool window's state is not the panel's name.
    let out = text === "Drawing mode" ? "Drawing" : text;
    if (inKorean) {
      if (Object.prototype.hasOwnProperty.call(KO, text)) out = KO[text];
      else {
        const prefix = PREFIXES.find(([en]) => text.startsWith(en));
        if (prefix) out = prefix[1] + text.slice(prefix[0].length);
      }
    }
    return values ? out.replace(/\{(\w+)\}/g, (all, k) => (k in values ? String(values[k]) : all)) : out;
  }
  const t = (text, values) => translate(text, values, korean);

  // The words written in a page, translated once, before any script reads them.
  function localize(page) {
    if (!korean) return;
    page.documentElement.lang = "ko";
    const walker = page.createTreeWalker(page.body, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (node.parentElement.closest("script, style")) continue;
      const words = node.data.replace(/\s+/g, " ").trim();
      if (words && KO[words] !== undefined) node.data = node.data.replace(/\S[\s\S]*\S|\S/, KO[words]);
    }
    for (const attribute of ["title", "placeholder", "aria-label", "alt"]) {
      for (const e of page.querySelectorAll("[" + attribute + "]")) {
        e.setAttribute(attribute, t(e.getAttribute(attribute)));
      }
    }
  }

  const api = { t, translate, localize, KO };
  if (typeof module !== "undefined" && module.exports) module.exports = api;
  else {
    root.I18n = api;
    localize(document);
  }
})(this);

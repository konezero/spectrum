//! `canvas`: lets a harness take part in a Canvas session from the command line.
//!
//! ```text
//! canvas state                 current revision, pointers, surface
//! canvas changes [--since N]   events after revision N (default 0)
//! canvas point X Y             move the LLM pointer (primary monitor, physical pixels)
//! canvas hide                  hide the LLM pointer
//! canvas say TEXT...           post a message as the LLM
//! canvas image --out FILE [--frame N] [--region X,Y,W,H] [--scale PERCENT]
//!                              a retained frame (default the newest) as PNG
//! canvas measure --region X,Y,W,H [--frame N] [--tolerance N] [--inset N]
//!                              the colours in a region and where things stand in it
//! canvas elements [--at X,Y] [--name TEXT] [--type TYPE] [--value TEXT] [--limit N]
//!                 [--offscreen]
//!                              the designated window's accessibility elements
//! canvas text [--region X,Y,W,H] [--contains TEXT]
//!                              the text OCR reads in its newest frame
//! canvas wait [--since N] [--region X,Y,W,H] [--quiet MS] [--timeout MS] [--still]
//!                              wait until the designated window (or a region) has
//!                              changed and then stayed unchanged
//! canvas wait --name TEXT | --type TYPE | --value TEXT | --at X,Y [--gone]
//!             [--offscreen] [--limit N] [--quiet MS] [--timeout MS]
//!                              wait until such elements are there and stay as they
//!                              are, or with --gone until there is none
//! canvas wait --text TEXT [--region X,Y,W,H] [--gone] [--quiet MS] [--timeout MS]
//!                              the same for a line of text OCR reads
//! canvas motion [--since N] [--region X,Y,W,H] [--gap MS]
//!                              when the window moved, for how long, and where
//! canvas filmstrip --out FILE [--since N] [--region X,Y,W,H] [--frames N]
//!                              one image of several moments of a motion
//! canvas lease [--seconds N]   ask for an input lease on the designated window and wait
//!                              for the person's answer
//! canvas release               end the harness's input lease
//! canvas click X Y [--right|--middle] [--double] [--generation N]
//! canvas type TEXT... | -      type text (`-`: from standard input, kept off the
//!                              command line; byte order marks at its start and
//!                              newlines at its end are dropped)
//! canvas key NAME              enter, tab, escape, backspace, delete, arrows, home, end,
//!                              pageup, pagedown
//! canvas scroll X Y DY [DX]    wheel notches (DY > 0 down)
//! canvas hover X Y [--generation N]
//!                              move the pointer there and leave it
//! canvas drag X Y TO_X TO_Y [--right|--middle] [--generation N]
//!                              press at one point, move there held, and release
//! canvas receipt ID
//! canvas response ID [--region X,Y,W,H] [--quiet MS] [--timeout MS]
//!                              how soon the window changed after an input, and until when            an action's receipt, with the first frame after it
//! canvas mcp                   serve these as tools over MCP on standard input/output
//! ```
//!
//! Input positions are in the designated window's pixels. Each action prints its receipt:
//! whether it was sent (not whether the UI changed) and the frames around it.
//!
//! Prints the app's JSON response. Exit status: 0 on success, 1 when the app refused
//! (for an action: unless its receipt says `sent`) or could not be reached, 2 for bad
//! usage.

mod mcp;

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use canvas_client::{Endpoint, Response, discovery_path, json_string, request};

const USAGE: &str = "\
usage: canvas state
       canvas changes [--since N]
       canvas point X Y
       canvas hide
       canvas say TEXT...
       canvas scene | canvas scene-edit BASE OPS_JSON | canvas scene-undo BASE
       canvas image --out FILE [--frame N] [--region X,Y,W,H] [--scale PERCENT]
       canvas measure --region X,Y,W,H [--frame N] [--tolerance N] [--inset N]
       canvas elements [--at X,Y] [--name TEXT] [--type TYPE] [--value TEXT]
                       [--limit N] [--offscreen]
       canvas text [--region X,Y,W,H] [--contains TEXT]
       canvas wait [--since N] [--region X,Y,W,H] [--quiet MS] [--timeout MS] [--still]
       canvas wait --name TEXT | --type TYPE | --value TEXT | --at X,Y [--gone]
                   [--offscreen] [--limit N] [--quiet MS] [--timeout MS]
       canvas wait --text TEXT [--region X,Y,W,H] [--gone] [--quiet MS] [--timeout MS]
       canvas motion [--since N] [--region X,Y,W,H] [--gap MS]
       canvas filmstrip --out FILE [--since N] [--region X,Y,W,H] [--frames N]
       canvas lease [--seconds N]
       canvas release
       canvas click X Y [--right|--middle] [--double] [--generation N]
       canvas type TEXT... | canvas type -
       canvas key NAME
       canvas scroll X Y DY [DX]
       canvas hover X Y [--generation N]
       canvas drag X Y TO_X TO_Y [--right|--middle] [--generation N]
       canvas --wait-response ACTION [ACTION OPTIONS]
       canvas interaction-start | canvas interaction-finish ID | canvas interaction-cancel ID
       canvas --interaction ID ACTION [ACTION OPTIONS]
       canvas receipt ID
       canvas response ID [--region X,Y,W,H] [--quiet MS] [--timeout MS]
       canvas mcp

Talks to the running Canvas app. Positions are in the primary monitor's physical
pixels. Pointing draws the LLM pointer on the overlay; it never moves the real cursor.

`scene` prints the authored objects (rect, ellipse, stroke, text, connector) with their
stable ids, in canvas units. `scene-edit` applies a list of operations, all or nothing,
made against the scene revision BASE that was read; when the scene has changed since, it
is refused (`stale_reference`, with `current`) and nothing changes. For example
`[{\"op\":\"create\",\"kind\":\"rect\",\"geometry\":{\"x\":0,\"y\":0,\"width\":80,\"height\":30},\"text\":\"api\"}]`;
`update` takes an `id` and what changes, `delete` an `id`. `scene-undo` undoes the
model's own newest change, unless someone changed those objects since.
`image` writes the frame a message referenced (its selection's observation frame), or
the newest, as PNG; an expired frame is reported, never replaced. It is lossless at full
size. `--scale` (10 to 100) makes it smaller, after masking; an image of half the width
and height costs a model about a quarter, and small text can become unreadable. The
answer then also says `scale` and `window_region` ([x, y, width, height]), what the image
shows: a point of it is at window x = region x + image x * region width / image width,
and y likewise.

`elements` and `text` read values of the designated window instead of pixels (Windows);
ask for as little as needed. `elements` lists what the application tells accessibility
tools: `type`, `name`, `depth` and `box` ([x, y, width, height] in the window's pixels),
and, only where they say something, `value`, `id`, `password` (true), `enabled` (false)
and `offscreen` (true): a key left out means the usual. `--name` matches part of a name,
`--at` gives what holds a point, innermost first. A web view may answer with little the
first time. `text` is what OCR reads, which can misread. Both are masked while the
person's masking is on, and a password field's value is never read. An element that can
be selected, expanded or checked says so (`selected`, `expanded`, `checked`: true, false
or \"mixed\"); the others have no such field.

`image` is masked too: password fields are painted black, and while masking is on so are
input fields a label marks as secret and the text OCR reads as a secret. On Windows an
image that cannot be checked is refused; `masking` in the answer says `on`, `off` or
`unsupported` (Linux). The whole frame is checked before a region is cut out.

`wait` returns when what is observed has changed since a frame (`--since`, for example a
receipt's frame_before; default: when the command starts) and has then stayed unchanged
for `--quiet` ms (500; 0: at the first change). `--still` does not ask for a change, only
for quiet. It gives up after `--timeout` ms (10000) and exits 1. The answer says `met`,
`changed`, the changed `area` (to the precision of 64 px tiles, so a blinking caret near
a region counts) and the newest `frame`. A hidden window delivers no frames and is never
taken as quiet. Quiet is not proof that an application has finished.

With `--name`, `--type`, `--value` or `--at`, `wait` waits for elements instead of
pixels (Windows): until some match and have stayed the same, boxes included, for
`--quiet` ms, so that something animating elsewhere does not matter; with `--gone`,
until none has matched for that long. It answers with `met`, `waited_ms` and the last
`elements` answer. `--value` matches part of a value, as masked. A hidden window is
never taken as gone. In PowerShell, quote numbers with commas (`--at \"3,4\"`).

`wait --text` does the same with the lines OCR reads, for what the application does not
tell accessibility tools. It and `text --contains` match part of one line, ignoring
spaces and case; a line's other readings (`also`) count. OCR misreads, splits and misses text: search for a short, distinctive
part, and use `elements` where they have it. `--gone` succeeds only for a text this wait
has read at least once; otherwise it ends unmet with `seen` false, which says nothing
about whether the text is there.

`motion` says what moved in the last seconds (the history keeps 10), or after a frame
(`--since`, for example a receipt's frame_before): `motions`, each with how long ago it
began and ended, how long it lasted, how many frames changed, the area, and `ongoing`.
A stretch ends at a pause of `--gap` ms (200). Times are those of the captured frames:
a change is seen up to about a frame (33 ms or more) after it happens, and a motion of
one frame has duration 0. Give `--region`, or other animation is counted too. It says
nothing about what the pixels showed; take an `image` for that.

`filmstrip` writes one PNG of several moments of a motion, left to right and top to
bottom, each under its number and its time after the first: the frame before the change
and `--frames` (6, at most 12) in all, spread over the held frames in which `--region`
changed. It is masked like `image`. Pixels are held far shorter than `motion`'s record,
for a large window that keeps changing only a second or two: ask soon, and see
`lost_frames`. A large window takes a second or two, as every frame is checked.

A password or secret input is painted where it is now, which describes the newest frame.
An older window frame (`filmstrip`, `image --frame`) is compared with the newest: the boxes
around the pixels that differ are painted black, unchecked, and listed (`past_changed`,
with reason `caret (native)` where the system says the caret is). When more than a
little differs it is refused (`past_not_masked`) unless the person allows unverified
older window frames in the Canvas window (`state`: `unverified_past`; the answer then
says `unverified_past: true`, and a field that has gone since a frame can show in it).
An older screen frame is always refused.

`measure` gives numbers for what the eye would judge, from the pixels of `--region`
(masked like `image`): the commonest `colors` with their share, the `background` (the
commonest colour on the region's edge), the box around everything that differs from it
by more than `--tolerance` (8) as `content`, `margins_in_region` from the region's edges
to that box, and the columns and rows that hold something (`x_spans`, `y_spans`: from,
up to but not including to; a gap is the next from less the previous to). For padding,
give an element's box as the region; for the gap between two things, a region holding
both with background around them. Rounded corners and borders count as content: when
`reaches_edge` is true, ask again with the same region and `--inset N`, which leaves the
outer N pixels out of the background, content and spans. Keep the region and inset it,
rather than shrinking it, so that the margins stay those of the box. Pixels are physical, as captured: divide by the display
scale for an application's own units. `painted_in_region` says that masking painted
there, so the numbers there are of the paint.

How to look, cheapest first: `elements` (names, values, states, boxes); `text` when
the elements do not have it; `image --region` for what only the eye tells, such as a
colour or an outline. To act, click the centre of a box either one gave. Then wait for
what should appear (`wait --name` or `--text`), or for a change with `--since` set to
the receipt's frame_before and `--region` where you expect it.

`hover` and `drag` show what the pointer and a held button do. A drag checks both ends
before pressing; if it cannot finish (the person moved the mouse, the window stopped
answering, or another window is over its end) the pointer returns to the start before the
release and the receipt says `partial`. A tooltip or menu that is a window of its own is
not in the observed frames; `elements` may still list a tooltip. What shows on hover can
take a moment: wait for it (`wait --type tooltip`, `--name` or `--text`) before
concluding that nothing showed.

Input goes only to the window the person designated, in its pixels, under a lease the
person grants in the canvas window (or the app was started with --input always). The
person takes control back by moving the mouse or typing; after that the next lease waits
for their answer, even with --input always. A lease lasts at most 60 s, busy or not:
after that actions are refused until the next `lease`. A receipt reports delivery,
not the UI's response: look at the window to see that. An action whose receipt does
not say `sent` (refused, or only partly sent) exits with status 1.
Prefix any input action with `--wait-response` to wait up to 5 seconds for the whole
window to change and then stay quiet for 500 ms. The output keeps the receipt separate
from the observation; timeout or observation failure exits 1 even when input was sent.
Do not retry an input solely because the response wait failed.

`response ID` says how the window answered the action ID: it waits until the pixels, or
those of `--region`, have changed and then stayed unchanged for `--quiet` ms (500, at
least 100), and gives `first_change_ms` and `last_change_ms`, counted from when the
input began to be sent (`send_ms` says how long sending took). A change is dated by the
first captured frame that shows it, to a frame or two, and by 64 px tiles; anything
moving in the region counts, and a pointer's hover effect is a change like any other.
`moving_before` true means it was already changing, so the times need not be an answer.
The history keeps 10 s: ask within a few seconds, or, for the whole window, later: the app
records the answer to each input as it comes, and `receipt` and `response` give it
(`recorded` true, `final` false while it is still being followed). Exit status 1 when
nothing changed, or it did not settle, before `--timeout` ms (5000).

`mcp` serves the commands for looking and acting as Model Context Protocol tools on
standard input and output, for a harness to start. Images come back in the answer and no
file is written. The same limits hold: the person designates the window, grants input
and keeps the masking settings.";

/// What to do with a successful response.
enum Output {
    Print,
    /// Return the input receipt together with the observed response.
    InputResponse,
    /// Ask again until what is observed changed and settled.
    Wait(Wait),
    /// Ask for elements again until the condition holds.
    Elements(ElementWait),
    /// Ask how the window answered an input until the answer has settled.
    Response {
        timeout_ms: u64,
    },
    /// Write the body to this file and print what was written.
    File(String),
}

type Parsed = (&'static str, String, Option<String>, Output);

/// What `canvas wait` waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wait {
    region: Option<String>,
    quiet_ms: u64,
    timeout_ms: u64,
    /// Only for quiet: no change is asked for.
    still: bool,
}

/// What `canvas wait` waits for among the elements.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ElementWait {
    quiet_ms: u64,
    timeout_ms: u64,
    /// Until none matches, instead of until some do.
    gone: bool,
    /// "Gone" only after it was found once: OCR can miss what is on screen, so not
    /// reading a text does not show that it is not there.
    must_see: bool,
}

/// The elements answered so far: what they were and since when.
#[derive(Debug, Default)]
struct Settling {
    /// The last answer that fits the condition, and when it was first seen so.
    held: Option<(String, u128)>,
    answers: u32,
    /// Whether any answer matched.
    seen: bool,
}

/// The `elements` or `lines` array of an answer, as text. A key inside a string cannot
/// match, as its quotes are escaped.
fn found_list(answer: &str) -> Option<&str> {
    let start = answer
        .find(r#""elements":["#)
        .or_else(|| answer.find(r#""lines":["#))?;
    let end = answer.find(r#","masked":"#)?;
    answer.get(start..end)
}

impl Settling {
    /// Adds an answer of `/v1/elements` or `/v1/text` seen `at_ms` after the start,
    /// and says whether the wait is over.
    fn add(&mut self, answer: &str, wait: &ElementWait, at_ms: u128) -> Result<bool, String> {
        let bad = || format!("unexpected answer: {answer}");
        let matched = field(answer, "matched").ok_or_else(bad)?;
        let list = found_list(answer).ok_or_else(bad)?;
        self.answers += 1;
        self.seen |= matched > 0;
        let hidden = answer.contains(r#""visibility":"hidden""#);
        let fits = !hidden
            && if wait.gone {
                // A tree not read to its end proves no absence.
                matched == 0
                    && answer.contains(r#""complete":true"#)
                    && (!wait.must_see || self.seen)
            } else {
                matched > 0
            };
        if !fits {
            self.held = None;
            return Ok(false);
        }
        let since = match &self.held {
            Some((held, since)) if held == list => *since,
            _ => {
                self.held = Some((list.to_owned(), at_ms));
                at_ms
            }
        };
        // A web view answers with little the first time it is asked, so one answer
        // alone never shows that something is gone.
        Ok(at_ms - since >= u128::from(wait.quiet_ms) && (!wait.gone || self.answers > 1))
    }
}

/// Asks `path` for elements or text until the condition holds or the time is over.
/// Returns the last answer, with `met` and `waited_ms`, and whether it was met.
fn wait_until_found(
    endpoint: &Endpoint,
    path: &str,
    body: &str,
    first: &str,
    wait: &ElementWait,
    cancel: &AtomicBool,
) -> Result<(String, bool), String> {
    let started = std::time::Instant::now();
    let mut settling = Settling::default();
    let mut answer = first.to_owned();
    loop {
        let waited = started.elapsed().as_millis();
        let met = settling.add(&answer, wait, waited)?;
        if met || waited >= u128::from(wait.timeout_ms) {
            let rest = answer
                .trim_start()
                .strip_prefix('{')
                .ok_or("not an object")?;
            let seen = settling.seen;
            return Ok((
                format!(r#"{{"met":{met},"seen":{seen},"waited_ms":{waited},{rest}"#),
                met,
            ));
        }
        std::thread::sleep(WAIT_STEP);
        loop {
            not_cancelled(cancel)?;
            let r = request(endpoint, "POST", path, Some(body))?;
            if (200..300).contains(&r.status) {
                answer = r.text();
                break;
            }
            // An application busy for a moment is asked again until the time is over.
            if r.status != 503 || started.elapsed().as_millis() >= u128::from(wait.timeout_ms) {
                return Err(format!(
                    "the Canvas app answered {}: {}",
                    r.status,
                    r.text()
                ));
            }
            std::thread::sleep(WAIT_STEP);
        }
    }
}

/// How often `wait` asks.
const WAIT_STEP: std::time::Duration = std::time::Duration::from_millis(100);

/// Ends a wait that whoever asked for it no longer wants.
fn not_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

/// The path asking what changed since `since`.
fn diff_path(since: Option<u64>, region: Option<&str>) -> String {
    let query: Vec<String> = since
        .map(|s| format!("since={s}"))
        .into_iter()
        .chain(region.map(|r| format!("region={r}")))
        .collect();
    if query.is_empty() {
        "/v1/diff".to_owned()
    } else {
        format!("/v1/diff?{}", query.join("&"))
    }
}

/// The number after `"key":` in a flat JSON object.
fn field(json: &str, key: &str) -> Option<u64> {
    let at = json.find(&format!("\"{key}\":"))? + key.len() + 3;
    let digits: String = json[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// What the answers so far add up to.
#[derive(Debug, Default, PartialEq, Eq)]
struct Seen {
    changed: bool,
    resized: bool,
    /// The box around every changed area: left, top, right, bottom.
    area: Option<(u64, u64, u64, u64)>,
    frame: u64,
    quiet_ms: u64,
}

impl Seen {
    /// Adds one answer of `/v1/diff`, and says whether the wait is over.
    fn add(&mut self, answer: &str, wait: &Wait) -> Result<bool, String> {
        let bad = || format!("unexpected answer: {answer}");
        self.frame = field(answer, "frame").ok_or_else(bad)?;
        self.quiet_ms = field(answer, "quiet_ms").ok_or_else(bad)?;
        self.changed |= answer.contains(r#""changed":true"#);
        self.resized |= answer.contains(r#""resized":true"#);
        if let Some(at) = answer.find(r#""area":{"#) {
            let area = &answer[at..];
            let area = &area[..area.find('}').ok_or_else(bad)?];
            let n = |key| field(area, key).ok_or_else(bad);
            let (x, y) = (n("x")?, n("y")?);
            let (right, bottom) = (x + n("width")?, y + n("height")?);
            self.area = Some(self.area.map_or((x, y, right, bottom), |a| {
                (a.0.min(x), a.1.min(y), a.2.max(right), a.3.max(bottom))
            }));
        }
        // A window that is hidden or no longer captured stays silent without being
        // still.
        let live =
            answer.contains(r#""capture":"alive""#) && !answer.contains(r#""visibility":"hidden""#);
        Ok(live && (wait.still || self.changed) && (self.quiet_ms >= wait.quiet_ms))
    }

    fn json(&self, met: bool, since: u64, waited_ms: u128) -> String {
        let area = self.area.map_or_else(
            || "null".to_owned(),
            |(x, y, right, bottom)| {
                format!(
                    r#"{{"x":{x},"y":{y},"width":{},"height":{}}}"#,
                    right - x,
                    bottom - y
                )
            },
        );
        format!(
            r#"{{"met":{met},"changed":{},"area":{area},"resized":{},"since":{since},"frame":{},"quiet_ms":{},"waited_ms":{waited_ms}}}"#,
            self.changed, self.resized, self.frame, self.quiet_ms
        )
    }
}

/// Asks what changed, from `first` on, until the wait is met or over. Returns the final
/// report and whether it was met. The baseline moves along with each answer, so a long
/// wait does not outlive the history.
fn wait_for_change(
    endpoint: &Endpoint,
    first: &str,
    wait: &Wait,
    cancel: &AtomicBool,
) -> Result<(String, bool), String> {
    let started = std::time::Instant::now();
    let since = field(first, "since").ok_or_else(|| format!("unexpected answer: {first}"))?;
    let mut seen = Seen::default();
    let mut answer = first.to_owned();
    loop {
        let met = seen.add(&answer, wait)?;
        let waited = started.elapsed().as_millis();
        if met || waited >= u128::from(wait.timeout_ms) {
            return Ok((seen.json(met, since, waited), met));
        }
        std::thread::sleep(WAIT_STEP);
        not_cancelled(cancel)?;
        let path = diff_path(Some(seen.frame), wait.region.as_deref());
        let r = request(endpoint, "GET", &path, None)?;
        if !(200..300).contains(&r.status) {
            return Err(format!(
                "the Canvas app answered {}: {}",
                r.status,
                r.text()
            ));
        }
        answer = r.text();
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    if args.first().is_some_and(|a| a == "--interaction") {
        let id = args
            .get(1)
            .ok_or("--interaction needs an id")?
            .parse::<u64>()
            .map_err(|_| "invalid interaction id")?;
        let mut command = parse(&args[2..])?;
        if !matches!(
            command.1.as_str(),
            "/v1/input/click"
                | "/v1/input/type"
                | "/v1/input/key"
                | "/v1/input/scroll"
                | "/v1/input/hover"
                | "/v1/input/drag"
        ) {
            return Err("--interaction needs an input action".into());
        }
        let mut body: serde_json::Value =
            serde_json::from_str(command.2.as_deref().ok_or("input needs a body")?)
                .map_err(|e| e.to_string())?;
        body["interaction"] = serde_json::json!(id);
        command.2 = Some(body.to_string());
        return Ok(command);
    }
    if args.first().is_some_and(|a| a == "--wait-response") {
        let mut command = parse(&args[1..])?;
        if !matches!(
            command.1.as_str(),
            "/v1/input/click"
                | "/v1/input/type"
                | "/v1/input/key"
                | "/v1/input/scroll"
                | "/v1/input/hover"
                | "/v1/input/drag"
        ) {
            return Err("--wait-response needs an input action".into());
        }
        command.3 = Output::InputResponse;
        return Ok(command);
    }
    let number = |s: &str| -> Result<f64, String> {
        s.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("not a number: {s}"))
    };
    match args.first().map(String::as_str) {
        Some("interaction-start") if args.len() == 1 => {
            Ok(("POST", "/v1/interaction/start".into(), None, Output::Print))
        }
        Some(kind @ ("interaction-finish" | "interaction-cancel")) if args.len() == 2 => {
            let id: u64 = args[1].parse().map_err(|_| "invalid interaction id")?;
            Ok((
                "POST",
                format!(
                    "/v1/interaction/{}",
                    if kind == "interaction-finish" {
                        "finish"
                    } else {
                        "cancel"
                    }
                ),
                Some(format!(r#"{{"interaction":{id}}}"#)),
                Output::Print,
            ))
        }
        Some("state") if args.len() == 1 => Ok(("GET", "/v1/state".into(), None, Output::Print)),
        Some("changes") => {
            let since = match &args[1..] {
                [] => 0,
                [flag, n] if flag == "--since" => n
                    .parse::<u64>()
                    .map_err(|_| format!("not a revision: {n}"))?,
                _ => return Err("usage: canvas changes [--since N]".into()),
            };
            Ok((
                "GET",
                format!("/v1/changes?since={since}"),
                None,
                Output::Print,
            ))
        }
        Some("point") if args.len() == 3 => {
            let (x, y) = (number(&args[1])?, number(&args[2])?);
            Ok((
                "POST",
                "/v1/pointer".into(),
                Some(format!(r#"{{"x":{x},"y":{y}}}"#)),
                Output::Print,
            ))
        }
        Some("hide") if args.len() == 1 => {
            Ok(("POST", "/v1/pointer/hide".into(), None, Output::Print))
        }
        Some("scene") if args.len() == 1 => Ok(("GET", "/v1/scene".into(), None, Output::Print)),
        Some(kind @ ("scene-edit" | "scene-undo")) => {
            let (base, ops) = match (kind, &args[1..]) {
                ("scene-edit", [base, ops]) => (base, Some(ops)),
                ("scene-undo", [base]) => (base, None),
                _ => {
                    return Err(
                        "usage: canvas scene-edit BASE OPS_JSON | canvas scene-undo BASE".into(),
                    );
                }
            };
            let base: u64 = base
                .parse()
                .map_err(|_| format!("not a scene revision: {base}"))?;
            Ok(match ops {
                // The operations are checked by the app; they go as given.
                Some(ops) => (
                    "POST",
                    "/v1/scene".into(),
                    Some(format!(r#"{{"base":{base},"ops":{ops}}}"#)),
                    Output::Print,
                ),
                None => (
                    "POST",
                    "/v1/scene/undo".into(),
                    Some(format!(r#"{{"base":{base}}}"#)),
                    Output::Print,
                ),
            })
        }
        Some("say") if args.len() > 1 => Ok((
            "POST",
            "/v1/messages".into(),
            Some(format!(
                r#"{{"text":{}}}"#,
                json_string(&args[1..].join(" "))
            )),
            Output::Print,
        )),
        Some("image") => {
            let (mut out, mut query) = (None, Vec::new());
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                match flag.as_str() {
                    "--out" => out = Some(value.clone()),
                    "--frame" => {
                        let n: u64 = value
                            .parse()
                            .map_err(|_| format!("not a frame id: {value}"))?;
                        query.push(format!("frame={n}"));
                    }
                    "--region" => {
                        let ok = value.split(',').count() == 4
                            && value.split(',').all(|p| p.parse::<u32>().is_ok());
                        if !ok {
                            return Err(format!("region must be X,Y,W,H: {value}"));
                        }
                        query.push(format!("region={value}"));
                    }
                    "--scale" => {
                        let percent = value.parse::<u32>().ok();
                        let percent = percent
                            .filter(|p| (10..=100).contains(p))
                            .ok_or_else(|| format!("scale must be 10 to 100: {value}"))?;
                        query.push(format!("scale={percent}"));
                    }
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            let out = out.ok_or("image needs --out FILE")?;
            let path = if query.is_empty() {
                "/v1/image".to_owned()
            } else {
                format!("/v1/image?{}", query.join("&"))
            };
            Ok(("GET", path, None, Output::File(out)))
        }
        Some("measure") => {
            let mut query = Vec::new();
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                let whole = || {
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("not a number: {value}"))
                };
                query.push(match flag.as_str() {
                    "--region" => format!("region={}", checked_region(value)?),
                    "--frame" => format!("frame={}", whole()?),
                    "--tolerance" => format!("tolerance={}", whole()?),
                    "--inset" => format!("inset={}", whole()?),
                    other => return Err(format!("unknown option: {other}")),
                });
            }
            if !query.iter().any(|q| q.starts_with("region=")) {
                return Err("measure needs --region X,Y,W,H".into());
            }
            let path = format!("/v1/measure?{}", query.join("&"));
            Ok(("GET", path, None, Output::Print))
        }
        Some("elements") => {
            let mut fields = Vec::new();
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                if flag == "--offscreen" {
                    fields.push(r#""offscreen":true"#.to_owned());
                    continue;
                }
                match element_field(flag, rest.next())? {
                    Some(field) => fields.push(field),
                    None => return Err(format!("unknown option: {flag}")),
                }
            }
            Ok((
                "POST",
                "/v1/elements".into(),
                Some(format!("{{{}}}", fields.join(","))),
                Output::Print,
            ))
        }
        Some("text") => {
            let (mut region, mut contains) = (None, None);
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                match flag.as_str() {
                    "--region" => region = Some(checked_region(value)?),
                    "--contains" => contains = Some(value.as_str()),
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            let body = text_body(region.as_deref(), contains);
            Ok(("POST", "/v1/text".into(), Some(body), Output::Print))
        }
        Some("wait") => {
            let mut wait = Wait {
                region: None,
                quiet_ms: 500,
                timeout_ms: 10_000,
                still: false,
            };
            let mut since = None;
            // The narrowing of elements; any of them makes it a wait for elements.
            let (mut fields, mut gone, mut offscreen) = (Vec::new(), false, false);
            // The text OCR is to read; it makes it a wait for text.
            let mut text = None;
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    "--still" => {
                        wait.still = true;
                        continue;
                    }
                    "--gone" => {
                        gone = true;
                        continue;
                    }
                    "--offscreen" => {
                        offscreen = true;
                        continue;
                    }
                    "--at" | "--name" | "--type" | "--value" | "--limit" => {
                        fields.extend(element_field(flag, rest.next())?);
                        continue;
                    }
                    _ => {}
                }
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                let whole = || {
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("not a number: {value}"))
                };
                match flag.as_str() {
                    "--since" => since = Some(whole()?),
                    "--quiet" => wait.quiet_ms = whole()?,
                    "--timeout" => wait.timeout_ms = whole()?,
                    "--region" => wait.region = Some(checked_region(value)?),
                    "--text" => text = Some(value.clone()),
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            if let Some(text) = text {
                if !fields.is_empty() || offscreen || since.is_some() || wait.still {
                    return Err(
                        "--text goes with --region, --gone, --quiet and --timeout only".into(),
                    );
                }
                let body = text_body(wait.region.as_deref(), Some(&text));
                let wait = ElementWait {
                    quiet_ms: wait.quiet_ms,
                    timeout_ms: wait.timeout_ms,
                    gone,
                    must_see: true,
                };
                return Ok((
                    "POST",
                    "/v1/text".into(),
                    Some(body),
                    Output::Elements(wait),
                ));
            }
            let narrowed = fields.iter().any(|f| !f.starts_with(r#""limit""#));
            if !narrowed {
                if gone || offscreen || !fields.is_empty() {
                    return Err(
                        "--gone needs --text, --name, --type, --value or --at; --offscreen \
                         and --limit one of the last four"
                            .into(),
                    );
                }
                let path = diff_path(since, wait.region.as_deref());
                return Ok(("GET", path, None, Output::Wait(wait)));
            }
            if since.is_some() || wait.region.is_some() || wait.still {
                return Err("--since, --region and --still wait for pixels, not elements".into());
            }
            if offscreen {
                fields.push(r#""offscreen":true"#.to_owned());
            }
            let wait = ElementWait {
                quiet_ms: wait.quiet_ms,
                timeout_ms: wait.timeout_ms,
                gone,
                must_see: false,
            };
            Ok((
                "POST",
                "/v1/elements".into(),
                Some(format!("{{{}}}", fields.join(","))),
                Output::Elements(wait),
            ))
        }
        Some("motion") => {
            let mut query = Vec::new();
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                let whole = || {
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("not a number: {value}"))
                };
                query.push(match flag.as_str() {
                    "--since" => format!("since={}", whole()?),
                    "--gap" => format!("gap={}", whole()?),
                    "--region" => format!("region={}", checked_region(value)?),
                    other => return Err(format!("unknown option: {other}")),
                });
            }
            let path = if query.is_empty() {
                "/v1/motion".to_owned()
            } else {
                format!("/v1/motion?{}", query.join("&"))
            };
            Ok(("GET", path, None, Output::Print))
        }
        Some("filmstrip") => {
            let (mut out, mut query) = (None, Vec::new());
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                let whole = || {
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("not a number: {value}"))
                };
                match flag.as_str() {
                    "--out" => out = Some(value.clone()),
                    "--since" => query.push(format!("since={}", whole()?)),
                    "--frames" => query.push(format!("frames={}", whole()?)),
                    "--region" => query.push(format!("region={}", checked_region(value)?)),
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            let out = out.ok_or("filmstrip needs --out FILE")?;
            let path = if query.is_empty() {
                "/v1/filmstrip".to_owned()
            } else {
                format!("/v1/filmstrip?{}", query.join("&"))
            };
            Ok(("GET", path, None, Output::File(out)))
        }
        Some("lease") => {
            let seconds = match &args[1..] {
                [] => 60,
                [flag, n] if flag == "--seconds" => n
                    .parse::<u64>()
                    .map_err(|_| format!("not a number of seconds: {n}"))?,
                _ => return Err("usage: canvas lease [--seconds N]".into()),
            };
            Ok((
                "POST",
                "/v1/input/lease".into(),
                Some(format!(r#"{{"seconds":{seconds}}}"#)),
                Output::Print,
            ))
        }
        Some("release") if args.len() == 1 => {
            Ok(("POST", "/v1/input/release".into(), None, Output::Print))
        }
        Some("click") if args.len() >= 3 => {
            let (x, y) = (number(&args[1])?, number(&args[2])?);
            let (mut button, mut count, mut generation) = ("left", 1, None);
            let mut rest = args[3..].iter();
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    "--right" => button = "right",
                    "--middle" => button = "middle",
                    "--double" => count = 2,
                    "--generation" => {
                        let n = rest.next().ok_or("--generation needs a value")?;
                        generation = Some(
                            n.parse::<u64>()
                                .map_err(|_| format!("not a generation: {n}"))?,
                        );
                    }
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            let generation = generation.map_or(String::new(), |g| format!(r#","generation":{g}"#));
            Ok((
                "POST",
                "/v1/input/click".into(),
                Some(format!(
                    r#"{{"x":{x},"y":{y},"button":"{button}","count":{count}{generation}}}"#
                )),
                Output::Print,
            ))
        }
        Some("type") if args.len() > 1 => {
            let text = if args[1..] == ["-".to_owned()] {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                    .map_err(|e| format!("cannot read standard input: {e}"))?;
                piped_text(&text).to_owned()
            } else {
                args[1..].join(" ")
            };
            Ok((
                "POST",
                "/v1/input/type".into(),
                Some(format!(r#"{{"text":{}}}"#, json_string(&text))),
                Output::Print,
            ))
        }
        Some("key") if args.len() == 2 => Ok((
            "POST",
            "/v1/input/key".into(),
            Some(format!(r#"{{"key":{}}}"#, json_string(&args[1]))),
            Output::Print,
        )),
        Some("scroll") if args.len() == 4 || args.len() == 5 => {
            let (x, y) = (number(&args[1])?, number(&args[2])?);
            let notches = |s: &str| {
                s.parse::<i64>()
                    .map_err(|_| format!("not a whole number: {s}"))
            };
            let dy = notches(&args[3])?;
            let dx = args.get(4).map_or(Ok(0), |s| notches(s))?;
            Ok((
                "POST",
                "/v1/input/scroll".into(),
                Some(format!(r#"{{"x":{x},"y":{y},"dx":{dx},"dy":{dy}}}"#)),
                Output::Print,
            ))
        }
        Some(kind @ ("hover" | "drag")) => {
            let drag = kind == "drag";
            let names: &[&str] = if drag {
                &["x", "y", "to_x", "to_y"]
            } else {
                &["x", "y"]
            };
            if args.len() <= names.len() {
                return Err(USAGE.into());
            }
            let mut fields = Vec::new();
            for (name, value) in names.iter().zip(&args[1..]) {
                fields.push(format!(r#""{name}":{}"#, number(value)?));
            }
            let mut rest = args[1 + names.len()..].iter();
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    "--right" if drag => fields.push(r#""button":"right""#.into()),
                    "--middle" if drag => fields.push(r#""button":"middle""#.into()),
                    "--generation" => {
                        let n = rest.next().ok_or("--generation needs a value")?;
                        let n: u64 = n.parse().map_err(|_| format!("not a generation: {n}"))?;
                        fields.push(format!(r#""generation":{n}"#));
                    }
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            let path = if drag {
                "/v1/input/drag"
            } else {
                "/v1/input/hover"
            };
            Ok((
                "POST",
                path.into(),
                Some(format!("{{{}}}", fields.join(","))),
                Output::Print,
            ))
        }
        Some("receipt") if args.len() == 2 => {
            let id: u64 = args[1]
                .parse()
                .map_err(|_| format!("not an action id: {}", args[1]))?;
            Ok((
                "GET",
                format!("/v1/input/receipt?action={id}"),
                None,
                Output::Print,
            ))
        }
        Some("response") if args.len() >= 2 => {
            let id: u64 = args[1]
                .parse()
                .map_err(|_| format!("not an action id: {}", args[1]))?;
            let (mut region, mut quiet, mut timeout_ms) = (None, 500, 5_000);
            let mut rest = args[2..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                let whole = || {
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("not a number: {value}"))
                };
                match flag.as_str() {
                    "--region" => region = Some(checked_region(value)?),
                    "--quiet" => quiet = whole()?,
                    "--timeout" => timeout_ms = whole()?,
                    other => return Err(format!("unknown option: {other}")),
                }
            }
            if !(100..=10_000).contains(&quiet) {
                return Err("--quiet must be 100 to 10000".into());
            }
            let region = region.map_or(String::new(), |r| format!("&region={r}"));
            Ok((
                "GET",
                format!("/v1/response?action={id}&quiet={quiet}{region}"),
                None,
                Output::Response { timeout_ms },
            ))
        }
        _ => Err(USAGE.into()),
    }
}

/// Asks `path` how an input was answered, from `first` on, until the answer has settled
/// or the time is over. Returns the last answer, with `met` and `waited_ms`.
fn wait_for_response(
    endpoint: &Endpoint,
    path: &str,
    first: &str,
    timeout_ms: u64,
    cancel: &AtomicBool,
) -> Result<(String, bool), String> {
    let started = std::time::Instant::now();
    let mut answer = first.to_owned();
    loop {
        let waited = started.elapsed().as_millis();
        // A window that is hidden or no longer captured stays silent without being
        // still.
        let met = answer.contains(r#""settled":true"#)
            && answer.contains(r#""capture":"alive""#)
            && !answer.contains(r#""visibility":"hidden""#);
        if met || waited >= u128::from(timeout_ms) {
            let rest = answer
                .trim_start()
                .strip_prefix('{')
                .ok_or("not an object")?;
            return Ok((format!(r#"{{"met":{met},"waited_ms":{waited},{rest}"#), met));
        }
        std::thread::sleep(WAIT_STEP);
        not_cancelled(cancel)?;
        let r = request(endpoint, "GET", path, None)?;
        if !(200..300).contains(&r.status) {
            return Err(answered(&r));
        }
        answer = r.text();
    }
}

/// One option that narrows `elements`, as a field of the request, or `None` when the
/// flag is not one of them.
fn element_field(flag: &str, value: Option<&String>) -> Result<Option<String>, String> {
    if !matches!(flag, "--at" | "--name" | "--type" | "--value" | "--limit") {
        return Ok(None);
    }
    let value = value.ok_or_else(|| format!("{flag} needs a value"))?;
    let number = |s: &str| {
        s.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("not a number: {s}"))
    };
    Ok(Some(match flag {
        "--at" => match value.split_once(',') {
            Some((x, y)) => format!(r#""at":[{},{}]"#, number(x)?, number(y)?),
            None => return Err(format!("at must be X,Y: {value}")),
        },
        "--limit" => {
            let n: u64 = value
                .parse()
                .map_err(|_| format!("not a number: {value}"))?;
            format!(r#""limit":{n}"#)
        }
        _ => format!(r#""{}":{}"#, &flag[2..], json_string(value)),
    }))
}

/// A `--region` value, checked to be four whole numbers.
fn checked_region(value: &str) -> Result<String, String> {
    let ok = value.split(',').count() == 4 && value.split(',').all(|p| p.parse::<u32>().is_ok());
    if ok {
        Ok(value.to_owned())
    } else {
        Err(format!("region must be X,Y,W,H: {value}"))
    }
}

/// The body of a `/v1/text` request.
fn text_body(region: Option<&str>, contains: Option<&str>) -> String {
    let fields: Vec<String> = region
        .map(|r| format!(r#""region":[{r}]"#))
        .into_iter()
        .chain(contains.map(|c| format!(r#""contains":{}"#, json_string(c))))
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// Text from standard input as it is to be typed: without the byte order marks some
/// shells put in front (Windows PowerShell sends two when its pipes are set to
/// `[Text.Encoding]::UTF8`) and without the newlines at the end.
fn piped_text(input: &str) -> &str {
    input
        .trim_start_matches('\u{feff}')
        .trim_end_matches(['\n', '\r'])
}

/// What an input state says about the lease just asked for: granted or refused, or
/// `None` while the person has not answered.
fn lease_answer(state: &str) -> Option<bool> {
    // The app clears the request when it grants it. A lease listed beside a pending
    // request is an earlier one, or the model's.
    if state.contains(r#""request":null"#) && state.contains(r#""holder":"harness""#) {
        Some(true)
    } else if state.contains(r#""request":null"#)
        && state.contains(r#""lease":null"#)
        && state.contains(r#""taken_back":true"#)
    {
        // Allowed and taken back again before we looked, or left unanswered.
        Some(false)
    } else if state.contains(r#""refused":true"#) {
        Some(false)
    } else {
        None
    }
}

/// After `canvas lease`, waits (up to 70 s) for the person's answer when the app asks
/// them. Returns the final input state, or an error when refused or unanswered.
fn wait_for_lease(endpoint: &Endpoint, first: &str) -> Result<String, String> {
    let mut state = first.to_owned();
    for _ in 0..140 {
        match lease_answer(&state) {
            Some(true) => return Ok(state),
            Some(false) => {
                return Err(format!(
                    "no input lease: the person refused it or has taken control back: {state}"
                ));
            }
            None => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        state = request(endpoint, "GET", "/v1/input/lease", None)?.text();
    }
    Err("the person did not answer the lease request".into())
}

/// Whether a successful response to `path` still means failure: an action whose receipt
/// does not say it was sent.
fn not_sent(path: &str, response: &str) -> bool {
    let action = matches!(
        path,
        "/v1/input/click"
            | "/v1/input/type"
            | "/v1/input/key"
            | "/v1/input/scroll"
            | "/v1/input/hover"
            | "/v1/input/drag"
    );
    action && !response.contains(r#""delivery":"sent""#)
}

/// What a command came to.
#[derive(Debug)]
enum Done {
    /// The app's answer, or the report of a wait. `ok` is false for a wait that was not
    /// met and for an action whose receipt does not say `sent`.
    Report { text: String, ok: bool },
    /// An image, with what its headers say about it.
    Picture(Response),
}

/// The app's refusal, as it is reported.
fn answered(r: &Response) -> String {
    format!("the Canvas app answered {}: {}", r.status, r.text())
}

/// Sends a command to the app and sees it through. `cancel` ends a wait for pixels,
/// elements or text; a lease asked for is waited for regardless, so that the caller
/// knows whether to give it back.
fn run(endpoint: &Endpoint, command: &Parsed, cancel: &AtomicBool) -> Result<Done, String> {
    let (method, path, body, output) = command;
    let r = request(endpoint, method, path, body.as_deref())?;
    if !(200..300).contains(&r.status) {
        return Err(answered(&r));
    }
    let report = |text, ok| Ok(Done::Report { text, ok });
    if path == "/v1/input/lease" {
        return report(wait_for_lease(endpoint, &r.text())?, true);
    }
    match output {
        Output::InputResponse => {
            let receipt: serde_json::Value = serde_json::from_str(&r.text())
                .map_err(|e| format!("invalid input receipt: {e}"))?;
            if receipt["delivery"] != "sent" {
                return report(receipt.to_string(), false);
            }
            let id = receipt["action"]
                .as_u64()
                .ok_or("input receipt has no action id")?;
            let response_path = format!("/v1/response?action={id}&quiet=500");
            let result = (|| {
                let first = request(endpoint, "GET", &response_path, None)?;
                if !(200..300).contains(&first.status) {
                    return Err(answered(&first));
                }
                let (answer, met) =
                    wait_for_response(endpoint, &response_path, &first.text(), 5_000, cancel)?;
                let answer: serde_json::Value =
                    serde_json::from_str(&answer).map_err(|e| e.to_string())?;
                Ok((answer, met))
            })();
            match result {
                Ok((answer, met)) => report(
                    serde_json::json!({"receipt": receipt, "response": answer}).to_string(),
                    met,
                ),
                Err(error) => report(
                    serde_json::json!({"receipt": receipt, "response_error": error}).to_string(),
                    false,
                ),
            }
        }
        Output::Elements(wait) => {
            let body = body.as_deref().unwrap_or("{}");
            let (text, met) = wait_until_found(endpoint, path, body, &r.text(), wait, cancel)?;
            report(text, met)
        }
        Output::Wait(wait) => {
            let (text, met) = wait_for_change(endpoint, &r.text(), wait, cancel)?;
            report(text, met)
        }
        Output::Response { timeout_ms } => {
            let (text, met) = wait_for_response(endpoint, path, &r.text(), *timeout_ms, cancel)?;
            report(text, met)
        }
        Output::Print => {
            let ok = !not_sent(path, &r.text());
            report(r.text(), ok)
        }
        Output::File(_) => Ok(Done::Picture(r)),
    }
}

/// What an image's headers say about it, as the fields of a JSON object.
fn picture_facts(r: &Response) -> String {
    let smaller = r.header("x-scale").zip(r.header("x-window-region"));
    format!(
        r#""bytes":{},"frame":{},"generation":{},"captured_at_ns":{},"overlay_in_frame":{},"masking":{},"painted":{},"unverified_past":{},"past_changed":{}{}{}"#,
        r.body.len(),
        r.header("x-frame-id").unwrap_or("null"),
        r.header("x-frame-generation").unwrap_or("null"),
        r.header("x-captured-at-ns").unwrap_or("null"),
        r.header("x-overlay-in-frame").unwrap_or("null"),
        r.header("x-masking")
            .map_or_else(|| "null".to_owned(), json_string),
        r.header("x-painted").unwrap_or("null"),
        r.header("x-unverified-past").unwrap_or("null"),
        // JSON from Canvas; anything else is not passed on.
        r.header("x-past-changed")
            .filter(|v| serde_json::from_str::<serde_json::Value>(v).is_ok())
            .unwrap_or("null"),
        r.header("x-filmstrip")
            .map_or_else(String::new, |f| format!(r#","filmstrip":{f}"#)),
        smaller.map_or_else(String::new, |(scale, region)| {
            format!(r#","scale":{scale},"window_region":[{region}]"#)
        }),
    )
}

/// Where the running app listens.
fn running_app() -> Result<Endpoint, String> {
    discovery_path()
        .ok_or_else(|| "cannot tell where the Canvas app writes its address".to_owned())
        .and_then(|p| Endpoint::read(&p).map_err(String::from))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["mcp".to_owned()] {
        mcp::serve(
            std::io::stdin().lock(),
            std::io::stdout(),
            std::sync::Arc::new(running_app),
        );
        return ExitCode::SUCCESS;
    }
    let command = match parse(&args) {
        Ok(r) => r,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let done = running_app().and_then(|e| run(&e, &command, &AtomicBool::new(false)));
    match done {
        Ok(Done::Report { text, ok }) => {
            println!("{text}");
            ExitCode::from(u8::from(!ok))
        }
        Ok(Done::Picture(r)) => {
            let Output::File(file) = &command.3 else {
                eprintln!("an image without a file to write it to");
                return ExitCode::from(1);
            };
            match std::fs::write(file, &r.body) {
                Ok(()) => {
                    println!(r#"{{"file":{},{}}}"#, json_string(file), picture_facts(&r));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("cannot write {file}: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn piped_text_loses_leading_byte_order_marks_and_final_newlines_only() {
        assert_eq!(piped_text("\u{feff}hello 한글\r\n"), "hello 한글");
        assert_eq!(piped_text("\u{feff}\u{feff}ab\r\n"), "ab");
        assert_eq!(piped_text(" a\n b \u{feff}\n\n"), " a\n b \u{feff}");
        assert_eq!(piped_text(""), "");
    }

    #[test]
    fn a_lease_is_answered_only_for_the_request_just_made() {
        let granted = r#"{"lease":{"holder":"harness","id":2},"policy":"ask","request":null}"#;
        assert_eq!(lease_answer(granted), Some(true));
        // An earlier lease while the new request waits is not the answer.
        let earlier = r#"{"granted":false,"input":{"lease":{"holder":"harness","id":1},"request":{"id":2,"refused":false}}}"#;
        assert_eq!(lease_answer(earlier), None);
        let models = r#"{"lease":{"holder":"model","id":1},"policy":"ask","request":null}"#;
        assert_eq!(lease_answer(models), None);
        let refused = r#"{"lease":null,"request":{"id":2,"refused":true}}"#;
        assert_eq!(lease_answer(refused), Some(false));
        // With the person in control, a waiting request is not yet answered; one that
        // is gone without a lease was not granted.
        let waiting = r#"{"lease":null,"request":{"id":2,"refused":false},"taken_back":true}"#;
        assert_eq!(lease_answer(waiting), None);
        let ended = r#"{"lease":null,"policy":"always","request":null,"taken_back":true}"#;
        assert_eq!(lease_answer(ended), Some(false));
    }

    #[test]
    fn an_action_not_sent_is_a_failure() {
        let sent = r#"{"action":1,"delivery":"sent"}"#;
        assert!(!not_sent("/v1/input/click", sent));
        for delivery in ["refused", "partial"] {
            let r = format!(r#"{{"action":1,"delivery":"{delivery}"}}"#);
            assert!(not_sent("/v1/input/type", &r), "{r}");
            // Reading an old receipt succeeds whatever it says.
            assert!(!not_sent("/v1/input/receipt?action=1", &r));
        }
    }

    #[test]
    fn a_wait_ends_on_a_change_that_settled() {
        let wait = Wait {
            region: None,
            quiet_ms: 300,
            timeout_ms: 1000,
            still: false,
        };
        let answer = |frame: u64, changed: bool, quiet: u64, area: &str, visibility: &str| {
            format!(
                r#"{{"area":{area},"capture":"alive","changed":{changed},"frame":{frame},"quiet_ms":{quiet},"resized":false,"since":1,"visibility":"{visibility}"}}"#
            )
        };
        let a = r#"{"height":10,"width":20,"x":0,"y":5}"#;
        let b = r#"{"height":10,"width":10,"x":30,"y":0}"#;
        let mut seen = Seen::default();
        // Quiet without a change, then a change still moving, then settled.
        assert!(
            !seen
                .add(&answer(1, false, 900, "null", "visible"), &wait)
                .unwrap()
        );
        assert!(!seen.add(&answer(2, true, 20, a, "visible"), &wait).unwrap());
        assert!(
            !seen
                .add(&answer(3, true, 100, b, "visible"), &wait)
                .unwrap()
        );
        assert!(
            !seen
                .add(&answer(3, false, 500, "null", "hidden"), &wait)
                .unwrap()
        );
        assert!(
            seen.add(&answer(3, false, 400, "null", "visible"), &wait)
                .unwrap()
        );
        assert_eq!(
            seen.json(true, 1, 700),
            r#"{"met":true,"changed":true,"area":{"x":0,"y":0,"width":40,"height":15},"resized":false,"since":1,"frame":3,"quiet_ms":400,"waited_ms":700}"#
        );
        // `--still` needs no change.
        let still = Wait {
            still: true,
            ..wait.clone()
        };
        let quiet = answer(1, false, 900, "null", "visible");
        assert!(Seen::default().add(&quiet, &still).unwrap());
        assert!(Seen::default().add("{}", &still).is_err());

        let (method, path, _, output) = parse(&args(
            "wait --since 4 --region 1,2,3,4 --quiet 0 --timeout 50 --still",
        ))
        .unwrap();
        assert_eq!(
            (method, path.as_str()),
            ("GET", "/v1/diff?since=4&region=1,2,3,4")
        );
        assert!(matches!(
            output,
            Output::Wait(Wait {
                quiet_ms: 0,
                timeout_ms: 50,
                still: true,
                ..
            })
        ));
        assert_eq!(parse(&args("wait")).unwrap().1, "/v1/diff");
    }

    #[test]
    fn a_wait_for_elements_ends_when_they_stay_or_are_gone() {
        let answer = |matched: u64, y: u64, complete: bool, visibility: &str| {
            let list = if matched == 0 {
                String::new()
            } else {
                format!(r#"{{"name":"Done","bounds":{{"y":{y}}}}}"#)
            };
            format!(
                r#"{{"complete":{complete},"elements":[{list}],"masked":0,"masking":true,"matched":{matched},"truncated":false,"visibility":"{visibility}"}}"#
            )
        };
        let there = ElementWait {
            quiet_ms: 300,
            timeout_ms: 1000,
            gone: false,
            must_see: false,
        };
        let mut s = Settling::default();
        // Not there; there but moving; then still for long enough.
        assert!(!s.add(&answer(0, 0, true, "visible"), &there, 0).unwrap());
        assert!(!s.add(&answer(1, 10, true, "visible"), &there, 100).unwrap());
        assert!(!s.add(&answer(1, 20, true, "visible"), &there, 450).unwrap());
        assert!(!s.add(&answer(1, 20, true, "visible"), &there, 700).unwrap());
        assert!(s.add(&answer(1, 20, true, "visible"), &there, 750).unwrap());
        // Hidden in between starts the quiet over.
        assert!(!s.add(&answer(1, 20, true, "hidden"), &there, 800).unwrap());
        assert!(!s.add(&answer(1, 20, true, "visible"), &there, 900).unwrap());

        let gone = ElementWait {
            quiet_ms: 0,
            gone: true,
            ..there
        };
        let mut s = Settling::default();
        assert!(
            !s.add(&answer(0, 0, true, "visible"), &gone, 0).unwrap(),
            "one answer alone"
        );
        assert!(!s.add(&answer(0, 0, false, "visible"), &gone, 100).unwrap());
        assert!(!s.add(&answer(0, 0, true, "hidden"), &gone, 200).unwrap());
        assert!(!s.add(&answer(1, 5, true, "visible"), &gone, 300).unwrap());
        assert!(s.add(&answer(0, 0, true, "visible"), &gone, 400).unwrap());
        assert!(Settling::default().add("{}", &gone, 0).is_err());

        let (method, path, body, output) = parse(&args(
            "wait --name 완료 --type text --value 1 --gone --offscreen --quiet 0 --timeout 9",
        ))
        .unwrap();
        assert_eq!((method, path.as_str()), ("POST", "/v1/elements"));
        assert_eq!(
            body.as_deref(),
            Some(r#"{"name":"완료","type":"text","value":"1","offscreen":true}"#)
        );
        assert!(matches!(
            output,
            Output::Elements(ElementWait {
                gone: true,
                quiet_ms: 0,
                timeout_ms: 9,
                must_see: false,
            })
        ));
    }

    #[test]
    fn text_is_searched_and_waited_for() {
        let (_, path, body, output) =
            parse(&args("text --contains 우선 --region 1,2,3,4")).unwrap();
        assert_eq!(path, "/v1/text");
        assert_eq!(
            body.as_deref(),
            Some(r#"{"region":[1,2,3,4],"contains":"우선"}"#)
        );
        assert!(matches!(output, Output::Print));

        let (_, path, body, output) =
            parse(&args("wait --text 우선 --gone --quiet 0 --timeout 5")).unwrap();
        assert_eq!(path, "/v1/text");
        assert_eq!(body.as_deref(), Some(r#"{"contains":"우선"}"#));
        assert!(matches!(
            output,
            Output::Elements(ElementWait { gone: true, .. })
        ));
        for bad in [
            "wait --text",
            "wait --text a --name b",
            "wait --text a --limit 2",
            "wait --text a --offscreen",
            "wait --text a --still",
            "wait --text a --since 3",
            "wait --text a --region 1,2",
            "text --contains",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }

        // Lines settle like elements: found and unchanged for long enough.
        let answer = |matched: u64, y: u64| {
            let list = if matched == 0 {
                String::new()
            } else {
                format!(r#"{{"bounds":{{"y":{y}}},"text":"a"}}"#)
            };
            format!(
                r#"{{"complete":true,"frame":{y},"lines":[{list}],"masked":0,"masking":true,"matched":{matched},"truncated":false,"visibility":"visible"}}"#
            )
        };
        let wait = ElementWait {
            quiet_ms: 200,
            timeout_ms: 1000,
            gone: false,
            must_see: false,
        };
        let mut s = Settling::default();
        assert!(!s.add(&answer(0, 1), &wait, 0).unwrap());
        assert!(!s.add(&answer(1, 5), &wait, 100).unwrap());
        // A later frame with the same line is the same finding.
        let again = answer(1, 5).replace(r#""frame":5"#, r#""frame":9"#);
        assert!(s.add(&again, &wait, 300).unwrap());

        // A text never read is not taken as gone, however long it stays unread.
        let gone = ElementWait {
            quiet_ms: 0,
            gone: true,
            must_see: true,
            ..wait
        };
        let mut s = Settling::default();
        for at in [0, 500, 900] {
            assert!(!s.add(&answer(0, 1), &gone, at).unwrap());
        }
        assert!(!s.add(&answer(1, 5), &gone, 950).unwrap());
        assert!(s.add(&answer(0, 1), &gone, 990).unwrap() && s.seen);
    }

    #[test]
    fn measure_asks_about_a_region() {
        let (method, path, _, output) = parse(&args(
            "measure --region 1,2,30,40 --frame 3 --tolerance 0 --inset 4",
        ))
        .unwrap();
        assert_eq!(
            (method, path.as_str()),
            (
                "GET",
                "/v1/measure?region=1,2,30,40&frame=3&tolerance=0&inset=4"
            )
        );
        assert!(matches!(output, Output::Print));
        for bad in [
            "measure",
            "measure --frame 1",
            "measure --region 1,2",
            "measure --region 1,2,3,4 --tolerance x",
            "measure --region 1,2,3,4 --out a",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn motion_asks_for_a_stretch_of_the_history() {
        assert_eq!(parse(&args("motion")).unwrap().1, "/v1/motion");
        assert_eq!(
            parse(&args("motion --since 7 --region 1,2,3,4 --gap 50"))
                .unwrap()
                .1,
            "/v1/motion?since=7&region=1,2,3,4&gap=50"
        );
        for bad in [
            "motion now",
            "motion --since x",
            "motion --region 1,2",
            "motion --gap",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn a_filmstrip_is_written_to_a_file() {
        let (_, path, _, output) = parse(&args(
            "filmstrip --out a.png --since 3 --region 1,2,3,4 --frames 8",
        ))
        .unwrap();
        assert_eq!(path, "/v1/filmstrip?since=3&region=1,2,3,4&frames=8");
        assert!(matches!(output, Output::File(f) if f == "a.png"));
        for bad in [
            "filmstrip",
            "filmstrip --out",
            "filmstrip --out a --frames x",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn commands_map_to_requests() {
        assert_eq!(parse(&args("state")).unwrap().1, "/v1/state");
        assert_eq!(parse(&args("changes")).unwrap().1, "/v1/changes?since=0");
        assert_eq!(
            parse(&args("changes --since 7")).unwrap().1,
            "/v1/changes?since=7"
        );
        let (m, p, b, _) = parse(&args("point 10 20.5")).unwrap();
        assert_eq!(
            (m, p.as_str(), b.as_deref()),
            ("POST", "/v1/pointer", Some(r#"{"x":10,"y":20.5}"#))
        );
        assert_eq!(parse(&args("scene")).unwrap().1, "/v1/scene");
        let (m, p, b, _) = parse(&args("scene-undo 4")).unwrap();
        assert_eq!(
            (m, p.as_str(), b.as_deref()),
            ("POST", "/v1/scene/undo", Some(r#"{"base":4}"#))
        );
        let edit = vec![
            "scene-edit".to_owned(),
            "2".to_owned(),
            r#"[{"op":"delete","id":1}]"#.to_owned(),
        ];
        let (_, p, b, _) = parse(&edit).unwrap();
        assert_eq!(
            (p.as_str(), b.as_deref()),
            (
                "/v1/scene",
                Some(r#"{"base":2,"ops":[{"op":"delete","id":1}]}"#)
            )
        );
        for bad in ["scene-edit 2", "scene-undo", "scene-undo x", "scene extra"] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }
        assert_eq!(
            parse(&args("say 이건 버튼입니다")).unwrap().2.as_deref(),
            Some(r#"{"text":"이건 버튼입니다"}"#)
        );
        assert_eq!(
            parse(&args("image --out f.png --frame 3 --region 1,2,3,4"))
                .unwrap()
                .1,
            "/v1/image?frame=3&region=1,2,3,4"
        );
        assert_eq!(parse(&args("image --out f.png")).unwrap().1, "/v1/image");
        assert_eq!(
            parse(&args("response 4")).unwrap().1,
            "/v1/response?action=4&quiet=500"
        );
        assert_eq!(
            parse(&args(
                "response 4 --region 1,2,3,4 --quiet 100 --timeout 50"
            ))
            .unwrap()
            .1,
            "/v1/response?action=4&quiet=100&region=1,2,3,4"
        );
        for refused in [
            "response",
            "response x",
            "response 4 --quiet 99",
            "response 4 --quiet 10001",
            "response 4 --still x",
        ] {
            assert!(parse(&args(refused)).is_err(), "{refused}");
        }
        assert_eq!(
            parse(&args("image --out f.png --region 1,2,3,4 --scale 50"))
                .unwrap()
                .1,
            "/v1/image?region=1,2,3,4&scale=50"
        );
        for refused in ["9", "101", "0.5", "half"] {
            assert!(parse(&args(&format!("image --out f.png --scale {refused}"))).is_err());
        }
        assert_eq!(
            parse(&args("click 10 20 --double --right --generation 3"))
                .unwrap()
                .2
                .as_deref(),
            Some(r#"{"x":10,"y":20,"button":"right","count":2,"generation":3}"#)
        );
        assert_eq!(
            parse(&args("type 안녕 하세요")).unwrap().2.as_deref(),
            Some(r#"{"text":"안녕 하세요"}"#)
        );
        assert_eq!(
            parse(&args("scroll 5 6 -2")).unwrap().2.as_deref(),
            Some(r#"{"x":5,"y":6,"dx":0,"dy":-2}"#)
        );
        assert_eq!(parse(&args("key enter")).unwrap().1, "/v1/input/key");
        assert!(matches!(
            parse(&args("--wait-response key enter")).unwrap().3,
            Output::InputResponse
        ));
        assert!(parse(&args("--wait-response lease")).is_err());
        assert_eq!(
            parse(&args("receipt 4")).unwrap().1,
            "/v1/input/receipt?action=4"
        );
        let (_, path, body, _) = parse(&args("hover 3 4.5 --generation 2")).unwrap();
        assert_eq!(
            (path.as_str(), body.as_deref()),
            ("/v1/input/hover", Some(r#"{"x":3,"y":4.5,"generation":2}"#))
        );
        let (_, path, body, _) = parse(&args("drag 1 2 30 40 --right")).unwrap();
        assert_eq!(
            (path.as_str(), body.as_deref()),
            (
                "/v1/input/drag",
                Some(r#"{"x":1,"y":2,"to_x":30,"to_y":40,"button":"right"}"#)
            )
        );
        assert!(not_sent(&path, r#"{"delivery":"partial"}"#));
        assert_eq!(
            parse(&args("lease --seconds 30")).unwrap().2.as_deref(),
            Some(r#"{"seconds":30}"#)
        );
        assert_eq!(
            parse(&args(
                "elements --at 3,4 --name 저장 --type button --limit 5 --offscreen"
            ))
            .unwrap()
            .2
            .as_deref(),
            Some(r#"{"at":[3,4],"name":"저장","type":"button","limit":5,"offscreen":true}"#)
        );
        assert_eq!(parse(&args("elements")).unwrap().2.as_deref(), Some("{}"));
        assert_eq!(
            parse(&args("text --region 1,2,30,40"))
                .unwrap()
                .2
                .as_deref(),
            Some(r#"{"region":[1,2,30,40]}"#)
        );
        for bad in [
            "image",
            "image --frame 1",
            "image --out f.png --region 1,2",
            "image --out f.png --frame x",
            "",
            "point 1",
            "point a b",
            "point 1 NaN",
            "say",
            "changes --since x",
            "fly",
            "click 1",
            "click 1 2 --triple",
            "click 1 2 --generation",
            "type",
            "key",
            "scroll 1 2",
            "scroll 1 2 x",
            "hover 1",
            "hover 1 2 --right",
            "hover 1 2 3",
            "drag 1 2 3",
            "drag 1 2 3 x",
            "drag 1 2 3 4 --double",
            "receipt x",
            "lease --seconds x",
            "elements --at 5",
            "elements --limit x",
            "elements --what 1",
            "text --region 1,2,3",
            "text --region 1,2,3,x",
            "text more",
            "wait --since x",
            "wait --quiet",
            "wait --region 1,2",
            "wait now",
            "wait --gone",
            "wait --limit 3",
            "wait --name x --still",
            "wait --name x --since 3",
            "wait --at 3",
            "wait --value",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }
    }
}
